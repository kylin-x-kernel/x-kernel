// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The bus instance: device and driver rosters backed by `klist`
//! rosters, both keyed by handle alone.
use alloc::{
    string::String,
    sync::{Arc, Weak},
};

use kida::Ida;
use klist::{KList, KWalk};
use kmutex::Mutex;
use kspin::SpinNoPreempt;

use crate::proto::{BusDevice, BusDriver, BusNaming, RegisterError};

/// One bus inventory.
///
/// Identity: a `BusInstance` is distinguished from every other by its own
/// allocation and by the handles it lists — it carries no numeric id
/// (display name only). Outward numbering, where some interface needs one,
/// is that layer's problem, not this model's.
///
/// The rosters are `KList`s from the klist base (util/klist, its owning
/// shape): the node ownership, the lock, the walk anchor protocol, the
/// count coherence and the thread-safety proof all live in the base
/// (`KList` docs carry the Linux klist counterpart and the departure
/// notes). What stays on the bus side is the contract that is NOT list
/// machinery: the detach notification (a bus protocol point — the base
/// is silent by ruling), link order as registration order for
/// deterministic enumeration, and no receipt ever issued: the handle a
/// registration takes IS the key that unregisters — matching Linux,
/// where `device_del(device)` takes the pointer and `knode_bus` is never
/// handed out.
///
/// Consumer contract inherited from the base walk, stated here where
/// teardown callers meet it: a walk STOPS when its current node is
/// concurrently unregistered, so walk-while-removing iterations may
/// TRUNCATE EARLY. Such consumers pick one of two shapes once, at their
/// design review — restart-style (sound because unregistering an absent
/// handle is a documented no-op) or pre-snapshot (`walk().collect()` the
/// handles first, then remove one by one; collected handles keep their
/// devices alive immune to roster churn).
///
/// Unlink by handle scans the list (O(n) pointer compares). If
/// unregistering ever lands on a hot path, revisit a node index — do
/// NOT build that layer ahead of the need.
pub struct BusInstance {
    /// Display name of the bus itself (logs); NOT an identity.
    name: &'static str,
    /// Fallback naming rule for registrants that carry no model name
    /// (Linux: `bus_type->dev_name`, device_add's fallback branch).
    naming: Option<Arc<dyn BusNaming>>,
    /// The bus's private fallback ordinal pool (counterpart of
    /// `dev->id`, allocated the Linux way: an `ida`, not a counter).
    /// It yields the LOWEST free ordinal per fallback composition. A
    /// refused composition returns its ordinal immediately; a settled
    /// name that never reaches a roster leaves its number spent, and
    /// gaps are accepted the way Linux `ida` gaps are.
    /// HONEST BOUNDARY: the release side for ADMITTED objects is the
    /// object-unregistration chain (planned with the device-object
    /// move); until that lands, settled ordinals are not handed back —
    /// alloc-ahead-of-free is the deliberate half, not a leak to fix
    /// here.
    ordinals: Mutex<Ida>,
    devices: KList<dyn BusDevice>,
    /// Drivers get no credential: the roster keeps them by handle alone,
    /// in link order (= registration order).
    drivers: KList<dyn BusDriver>,
    /// The producer, by generic protocol type on purpose: what the bus
    /// needs from it is identity (given by `BusDevice`) and life-or-death
    /// (given by `Weak`); no `BusController` trait exists.
    controller: SpinNoPreempt<Option<Weak<dyn BusDevice>>>,
}

impl BusInstance {
    /// Create an empty bus. `name` is the bus's display name; `naming`
    /// is the optional fallback rule for registrants that bring no model
    /// name (Linux: `bus_type->dev_name`).
    pub fn new(name: &'static str, naming: Option<Arc<dyn BusNaming>>) -> Self {
        Self {
            name,
            naming,
            ordinals: Mutex::new(Ida::new()),
            devices: KList::new(),
            drivers: KList::new(),
            controller: SpinNoPreempt::new(None),
        }
    }

    /// Display name (logs); NOT an identity.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Declare the producing device of this bus (the controller role).
    ///
    /// Contract: the caller attests that this device IS the bus's
    /// producer; kbus neither verifies nor can verify the claim — it
    /// knows no parent roster. Getting the relation right is the bus
    /// subsystem side's responsibility. The reference stays weak: the
    /// bus never keeps its controller alive, and an upgrade failure
    /// from then on means bus death.
    ///
    /// Linux counterpart: `pci_bus->bridge` is a plain `struct device *`
    /// (the `bridge` field of `struct pci_bus` in include/linux/pci.h) —
    /// the generic layer stores the role without a role type;
    /// bridge-specific expression (`struct pci_bus`'s `self` field, and
    /// bus numbers) lives in drivers/pci, never here.
    pub fn attach_controller(&self, controller: &Arc<dyn BusDevice>) {
        *self.controller.lock() = Some(Arc::downgrade(controller));
    }

    /// Whether an attached controller is still alive. `false` covers both
    /// shapes: never attached (assembly window) and attached-then-gone
    /// (the bus-death reading: `upgrade` failing = bus dead). Callers in
    /// the assembly phase must not read `false` as death — attachment is
    /// their next step, not a post-mortem fact.
    pub fn controller_alive(&self) -> bool {
        self.controller
            .lock()
            .as_ref()
            .is_some_and(|weak| weak.upgrade().is_some())
    }

    /// Clear the controller back-reference.
    pub fn clear_controller(&self) {
        *self.controller.lock() = None;
    }

    /// Settle a model name through the naming waterfall (the naming
    /// branches of Linux `device_add()`, split out as `dev_set_name`
    /// lands BEFORE the roster step — no allocation ever runs under a
    /// roster lock here or in the base):
    /// - `Some(name)` — an override (PCI BDF strings, firmware node
    ///   names): used verbatim, the fallback rule is not consulted;
    /// - `None` with a bus naming rule — the rule composes from this
    ///   bus's private kida ordinal pool (a refused composition returns
    ///   its ordinal at once; ida-style gaps accepted: a settled name
    ///   that never reaches a roster leaves its number spent until the
    ///   object-unregistration chain releases it — alloc-ahead-of-free
    ///   for admitted objects is the committed boundary);
    /// - `None` without a rule — refused `RegisterError::NoName` (the
    ///   `-EINVAL` arm: settlement fails closed).
    ///
    /// An empty result (override or composed) is `InvalidName`: a
    /// caller/rule bug, a different type from the absence case.
    ///
    /// The settled string belongs to the registration path; the roster
    /// keeps no copy (one authority, no double-entry bookkeeping).
    pub fn settle_model_name(
        &self,
        device: &dyn BusDevice,
        given: Option<String>,
    ) -> Result<String, RegisterError> {
        let name = match given {
            Some(explicit) => explicit,
            None => match self.naming.as_ref() {
                None => return Err(RegisterError::NoName),
                Some(rule) => {
                    // Composition allocates: by construction no roster
                    // lock is held here. The ordinal pool uses kmutex
                    // (sleeping lock) because kida allocation carries
                    // task-context (sleepable) obligations — the same
                    // context settle already demands of its caller.
                    let ordinal = self
                        .ordinals
                        .lock()
                        .alloc()
                        .ok_or(RegisterError::Exhausted)? as u64;
                    let composed = rule.name_for(device, ordinal);
                    if composed.is_empty() {
                        // A refused composition hands its ordinal straight
                        // back: the pool's free side serves in-settle
                        // refusals today; only the object-unregistration
                        // release chain waits for the object move.
                        self.ordinals.lock().free(ordinal as u32);
                        return Err(RegisterError::InvalidName);
                    }
                    composed
                }
            },
        };
        if name.is_empty() {
            return Err(RegisterError::InvalidName);
        }
        Ok(name)
    }

    /// Register a device (the roster step only; settle the model name
    /// first via [`BusInstance::settle_model_name`]). The base builds
    /// the node outside its lock and links it in at the tail,
    /// idempotent on the handle (re-registering the same allocation
    /// leaves the roster unchanged; a racing duplicate destroys its own
    /// freshly built node outside the lock).
    pub fn register_device(&self, device: Arc<dyn BusDevice>) {
        self.devices.insert(device);
    }

    /// Unregister a device by handle: the entry leaves the roster FIRST
    /// (the base's record-before-death shape), then the detach
    /// notification runs on the returned handle (a bus contract — the
    /// base carries no callbacks), then the handle goes back. An
    /// unlisted handle removes nothing and returns `None`.
    pub fn unregister_device(&self, device: &Arc<dyn BusDevice>) -> Option<Arc<dyn BusDevice>> {
        let device = self.devices.remove(device);
        if let Some(handle) = &device {
            handle.on_bus_detach();
        }
        device
    }

    /// Same-slot self-check lookup (Linux `pci_get_slot()` in
    /// drivers/pci/search.c, the predicate form of `bus_find_device()` in
    /// drivers/base/bus.c): the bus walks its OWN roster and answers with
    /// a pinned handle (the walk's refcount semantics — the Rust shape of
    /// `pci_get` taking the reference). The predicate runs outside any
    /// roster lock (the walk protocol never holds one across consumer
    /// code).
    ///
    /// Ghost probe built in (ruled): the walk does NOT stop at the first
    /// match — coordinates are supposed to be unique, and until the
    /// publication gate enforces that (the object move retires the global
    /// table), a duplicate IS the bug worth seeing. More than one match
    /// still returns the first, plus one named warning per extra hit.
    /// The walk cost is the detector's price; R4's rescan observations
    /// come free with it.
    pub fn find_device(
        &self,
        mut pred: impl FnMut(&Arc<dyn BusDevice>) -> bool,
    ) -> Option<Arc<dyn BusDevice>> {
        let mut first: Option<Arc<dyn BusDevice>> = None;
        for handle in self.walk_devices() {
            if !pred(&handle) {
                continue;
            }
            match &first {
                None => first = Some(handle),
                Some(kept) => log::warn!(
                    "kbus duplicate slot match: kept {}({:p}), also {}({:p})",
                    kept.name(),
                    Arc::as_ptr(kept),
                    handle.name(),
                    Arc::as_ptr(&handle)
                ),
            }
        }
        first
    }

    /// Driver-roster counterpart of [`BusInstance::find_device`] (Linux
    /// `bus_find_device()`'s `drivers`-list twin: the bus_type driver chain
    /// carries the same shape).
    pub fn find_driver(
        &self,
        mut pred: impl FnMut(&Arc<dyn BusDriver>) -> bool,
    ) -> Option<Arc<dyn BusDriver>> {
        let mut first: Option<Arc<dyn BusDriver>> = None;
        for handle in self.walk_drivers() {
            if !pred(&handle) {
                continue;
            }
            match &first {
                None => first = Some(handle),
                Some(kept) => log::warn!(
                    "kbus duplicate driver match: kept {}({:p}), also {}({:p})",
                    kept.name(),
                    Arc::as_ptr(kept),
                    handle.name(),
                    Arc::as_ptr(&handle)
                ),
            }
        }
        first
    }

    /// Walk the listed device handles (the base's klist anchor protocol;
    /// see the truncation contract on [`BusInstance`]).
    pub fn walk_devices(&self) -> KWalk<'_, dyn BusDevice> {
        self.devices.walk()
    }

    /// Count of listed devices (the base's lock-guarded count).
    pub fn device_count(&self) -> usize {
        self.devices.count()
    }

    /// Register a driver: same base-side discipline and handle
    /// idempotence as [`BusInstance::register_device`]. Drivers hold no
    /// credential — removal is by handle, order is link order.
    pub fn register_driver(&self, driver: Arc<dyn BusDriver>) {
        self.drivers.insert(driver);
    }

    /// Unregister a driver by handle: pointer-equality match against the
    /// roster, then the same detach-then-return contract as for devices.
    /// An unlisted handle returns `None`.
    pub fn unregister_driver(&self, driver: &Arc<dyn BusDriver>) -> Option<Arc<dyn BusDriver>> {
        let driver = self.drivers.remove(driver);
        if let Some(handle) = &driver {
            handle.on_bus_detach();
        }
        driver
    }

    /// Walk the listed driver handles, in link (registration) order.
    pub fn walk_drivers(&self) -> KWalk<'_, dyn BusDriver> {
        self.drivers.walk()
    }

    /// Count of listed drivers (see [`BusInstance::device_count`]).
    pub fn driver_count(&self) -> usize {
        self.drivers.count()
    }
}

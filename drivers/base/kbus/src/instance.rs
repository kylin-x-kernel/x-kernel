// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The bus instance: device and driver rosters backed by `klist`
//! rosters, both keyed by handle alone.
use alloc::sync::{Arc, Weak};

use klist::{KList, KWalk};
use kspin::SpinNoPreempt;

use crate::proto::{BusDevice, BusDriver};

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
    name: &'static str,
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
    /// Create an empty bus. `name` is display-only.
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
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
    /// (include/linux/pci.h:730) — the generic layer stores the role
    /// without a role type; bridge-specific expression (`pci_dev->self`,
    /// pci.h:707, and bus numbers) lives in drivers/pci, never here.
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

    /// Register a device: the base builds the node outside its lock and
    /// links it in at the tail, idempotent on the handle (re-registering
    /// the same allocation leaves the roster unchanged; a racing
    /// duplicate destroys its own freshly built node outside the lock).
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

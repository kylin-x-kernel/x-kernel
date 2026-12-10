// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The bus instance: device and driver rosters of bus-side intrusive
//! list nodes, both keyed by handle alone.
use alloc::sync::{Arc, Weak};

use intrusive_collections::{LinkedList, LinkedListLink, intrusive_adapter};
use kspin::SpinNoPreempt;

use crate::proto::{BusDevice, BusDriver};

/// One listed device: the bus-side roster node — the listing itself
/// (stand-in for Linux's `knode_bus`), keyed by handle.
///
/// Shape history: the rosters began as credential-keyed ordered maps
/// (`BTreeMap`); the map's under-lock node allocation contradicted this
/// crate's own no-allocation-in-critical-section rule, so they moved to
/// bus-side intrusive lists (precedents: the deferred-probe queue's node
/// discipline and the kirq Arc adapters).
///
/// The node lives under the bus's name, never inside the registrant:
/// Linux's `knode_bus` is embedded in `device_private`
/// (drivers/base/base.h:83) — opposite direction, same duty (both ARE
/// the listing itself). Registrants stay link-free, so the
/// [`BusDevice`] protocol carries no roster plumbing.
struct DeviceNode {
    handle: Arc<dyn BusDevice>,
    link: LinkedListLink,
}
intrusive_adapter!(DeviceAdapter = Arc<DeviceNode>: DeviceNode { link => LinkedListLink });

/// One listed driver (same bus-side node shape; drivers hold no
/// credential — link order IS registration order, so no sequence field
/// is needed).
struct DriverNode {
    handle: Arc<dyn BusDriver>,
    link: LinkedListLink,
}
intrusive_adapter!(DriverAdapter = Arc<DriverNode>: DriverNode { link => LinkedListLink });

/// Roster = list plus its length (the crate's lists carry no `len()`).
/// `count` is guarded by the same lock as the list, and no operation may
/// touch the list without it — the consistency of the two is pinned by
/// tests.
struct DeviceRoster {
    list: LinkedList<DeviceAdapter>,
    count: usize,
}

/// Driver-side roster.
struct DriverRoster {
    list: LinkedList<DriverAdapter>,
    count: usize,
}

// SAFETY: the only way to reach either roster is through its `SpinNoPreempt`
// lock — Cell-based list links are never touched by two threads at once.
// Everything reachable out of a node is send-shareable by contract: the
// handles are `Arc<dyn BusDevice>` / `Arc<dyn BusDriver>`, and both
// protocols require `Send + Sync`. This is the same argument the
// deferred-probe adapter states for its nodes (drvcore lifecycle).
// The compile-time pin lives in the host suite (`bus_instance_is_send_sync`).
//
// SAFETY: see the proof above.
unsafe impl Send for DeviceRoster {}
// SAFETY: see the proof above.
unsafe impl Sync for DeviceRoster {}
// SAFETY: see the proof above.
unsafe impl Send for DriverRoster {}
// SAFETY: see the proof above.
unsafe impl Sync for DriverRoster {}

/// One bus inventory.
///
/// Identity: a `BusInstance` is distinguished from every other by its own
/// allocation and by the handles it lists — it carries no numeric id
/// (display name only). Outward numbering, where some interface needs one,
/// is that layer's problem, not this model's.
///
/// Why the rosters are bus-side intrusive lists:
///
/// 1. no allocation inside the critical section: the node is built
///    before the lock is taken; the lock only links or unlinks. This is the same discipline the deferred-probe
///    queues state in their header, and it is what makes the
///    interrupt-reachability promise of the lock type actually hold —
///    an ordered map would malloc under the lock;
/// 2. iteration follows the Linux klist protocol: each step of a
///    [`DeviceWalk`] bumps one node refcount (the node's `Arc` is the
///    modern `n_ref`; the step is `klist_next`'s `kref_get`,
///    lib/klist.c:394) — held by the WALK as its cursor anchor, while
///    the yielded handle is a device-level clone on its own account.
///    No consumer code ever runs under the roster lock;
/// 3. link order is registration order, keeping enumeration
///    deterministic for tests and for replaying ledgers. Holding a
///    handle also rules out stale-address confusion (the allocation
///    cannot be recycled while pinned), which is why no numeric
///    receipt is needed to unregister — matching Linux, where
///    `device_del(device)` takes the pointer and `knode_bus` is never
///    handed out.
///
/// Unlink by handle scans the list (O(n) pointer compares). If
/// unregistering ever lands on a hot path, revisit a node index — do
/// NOT build that layer ahead of the need.
///
/// Why the lock type is `SpinNoPreempt`, in three lines:
///
/// 1. same family as the registry hot path — the driver-core bus lists
///    and registry state hold exactly this lock type;
/// 2. the roster API must stay interrupt-reachable, because hotplug
///    events are its long-term callers (and unlike an ordered map, the
///    critical sections truly never allocate);
/// 3. the critical sections are pure link/unlink work; anything that
///    allocates (building nodes, cloning arcs) happens outside the lock,
///    following the `device_desc_add` header precedent.
pub struct BusInstance {
    name: &'static str,
    devices: SpinNoPreempt<DeviceRoster>,
    /// Drivers get no credential: the roster keeps them by handle alone,
    /// in link order (= registration order).
    drivers: SpinNoPreempt<DriverRoster>,
    /// The producer, by generic protocol type on purpose: what the bus
    /// needs from it is identity (given by `BusDevice`) and life-or-death
    /// (given by `Weak`); no `BusController` trait exists.
    controller: SpinNoPreempt<Option<Weak<dyn BusDevice>>>,
}

/// Rebuild an owning `Arc` for a live device-node list member.
///
/// This is the walk's own anchor pin — the Rust stand-in for the
/// `klist_get` inside `klist_next` (lib/klist.c:394). The step handle
/// handed to the caller is a plain device-level clone: node life is
/// {roster, walk anchor}, handle life is its own.
///
/// SAFETY contract (upheld by every caller below):
/// - pointer source: `node` addresses a live member of the devices
///   roster, whose ownership handle is exactly `Arc<DeviceNode>` (the
///   adapter's pointer ops), so rebuilding that form is symmetric;
/// - pin lifetime: the count is incremented before the owning `Arc` is
///   handed out, so the node cannot die while a returned owner exists;
///   owners are dropped outside the roster lock;
/// - lock timing: called while the roster lock is held, never racing a
///   concurrent unlink of the same node.
unsafe fn pin(node: *const DeviceNode) -> Arc<DeviceNode> {
    debug_assert!(!node.is_null(), "pin requires a live node pointer");
    // SAFETY: caller-upheld contract above.
    unsafe {
        Arc::increment_strong_count(node);
        Arc::from_raw(node)
    }
}

/// Same contract as [`pin`] for driver nodes.
unsafe fn pin_driver(node: *const DriverNode) -> Arc<DriverNode> {
    debug_assert!(!node.is_null(), "pin requires a live node pointer");
    // SAFETY: caller-upheld contract above.
    unsafe {
        Arc::increment_strong_count(node);
        Arc::from_raw(node)
    }
}

/// Steady iterator over the device roster, Linux klist-protocol shape:
/// the cursor's node is pinned by the walk itself (never by anything
/// handed out), the roster is never emptied while walked, and consumer
/// code never runs under the roster lock.
///
/// The yielded handle is a device-level strong clone: it keeps the
/// DEVICE alive on its own, independent of the node. A device registered
/// after the walk started may or may not be seen (the same openness as
/// `klist_next`); if the walk's current node is concurrently
/// unregistered, the walk stops there — no completeness is promised
/// against races (Linux klist, racing the same way, moves on instead;
/// stopping is the shape this safe port can promise without a dead-node
/// relink machinery).
///
/// Consequence of stopping — a real behaviour difference from Linux
/// (P2 family), and a contract for its consumers: teardown-style
/// walk-while-removing iterations (detach walks, power transitions)
/// TRUNCATE EARLY when a concurrent unregister removes the cursor's
/// node. Such consumers must pick one of two shapes:
/// 1. restart-style — on truncation, restart the walk from the head;
///    sound because unregistering an absent handle is a documented
///    no-op (roster operations are idempotent);
/// 2. pre-snapshot — `walk().collect()` the handles first, then remove
///    one by one (collected handles keep their devices alive on their
///    own account, immune to roster churn).
/// Picking (1) or (2) is a per-consumer ruling, made once at its
/// design review — not silently at first use.
pub struct DeviceWalk<'a> {
    bus: &'a BusInstance,
    /// The walk's anchor: its OWN pin of the cursor's node, which is what
    /// keeps `cursor_from_ptr` legal across lock windows.
    current: Option<Arc<DeviceNode>>,
}

impl<'a> DeviceWalk<'a> {
    fn new(bus: &'a BusInstance) -> Self {
        Self { bus, current: None }
    }
}

impl Iterator for DeviceWalk<'_> {
    type Item = Arc<dyn BusDevice>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut step = None;
        {
            let roster = self.bus.devices.lock();
            match &self.current {
                None => {
                    if let Some(node) = roster.list.front().get() {
                        // SAFETY: list-front node, roster lock held —
                        // the pin contract above is fulfilled.
                        step = Some(unsafe { pin(core::ptr::from_ref(node)) });
                    }
                }
                Some(cur) => {
                    if cur.link.is_linked() {
                        // SAFETY: `is_linked` was just read under the
                        // same lock that unlinks, so `cur` is a live
                        // member of this list — exactly the
                        // cursor_from_ptr precondition.
                        let mut cursor = unsafe { roster.list.cursor_from_ptr(Arc::as_ptr(cur)) };
                        cursor.move_next();
                        if let Some(node) = cursor.get() {
                            // SAFETY: cursor node, roster lock held —
                            // the pin contract above is fulfilled.
                            step = Some(unsafe { pin(core::ptr::from_ref(node)) });
                        }
                    }
                }
            }
        }
        // The previous anchor is released here, outside the lock; a node
        // already unlinked dies at this point if the roster was gone too.
        self.current = step;
        self.current.as_ref().map(|node| Arc::clone(&node.handle))
    }
}

/// Steady iterator over the driver roster; see [`DeviceWalk`] for the
/// protocol. Link order is registration order (no credential is issued).
pub struct DriverWalk<'a> {
    bus: &'a BusInstance,
    /// See [`DeviceWalk::current`].
    current: Option<Arc<DriverNode>>,
}

impl<'a> DriverWalk<'a> {
    fn new(bus: &'a BusInstance) -> Self {
        Self { bus, current: None }
    }
}

impl Iterator for DriverWalk<'_> {
    type Item = Arc<dyn BusDriver>;

    fn next(&mut self) -> Option<Self::Item> {
        // Same anchor-pin protocol as [`DeviceWalk`].
        let mut step = None;
        {
            let roster = self.bus.drivers.lock();
            match &self.current {
                None => {
                    if let Some(node) = roster.list.front().get() {
                        // SAFETY: list-front node, roster lock held —
                        // the pin contract above is fulfilled.
                        step = Some(unsafe { pin_driver(core::ptr::from_ref(node)) });
                    }
                }
                Some(cur) => {
                    if cur.link.is_linked() {
                        // SAFETY: `is_linked` was just read under the
                        // same lock that unlinks, so `cur` is a live
                        // member of this list — exactly the
                        // cursor_from_ptr precondition.
                        let mut cursor = unsafe { roster.list.cursor_from_ptr(Arc::as_ptr(cur)) };
                        cursor.move_next();
                        if let Some(node) = cursor.get() {
                            // SAFETY: cursor node, roster lock held —
                            // the pin contract above is fulfilled.
                            step = Some(unsafe { pin_driver(core::ptr::from_ref(node)) });
                        }
                    }
                }
            }
        }
        self.current = step;
        self.current.as_ref().map(|node| Arc::clone(&node.handle))
    }
}

impl BusInstance {
    /// Create an empty bus. `name` is display-only.
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            devices: SpinNoPreempt::new(DeviceRoster {
                list: LinkedList::new(DeviceAdapter::NEW),
                count: 0,
            }),
            drivers: SpinNoPreempt::new(DriverRoster {
                list: LinkedList::new(DriverAdapter::NEW),
                count: 0,
            }),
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

    /// Register a device: its node is built OUTSIDE the roster lock,
    /// then linked in. Idempotent on the handle: re-registering the same
    /// allocation leaves the roster unchanged; a racing duplicate
    /// destroys its own freshly built node outside the lock.
    pub fn register_device(&self, device: Arc<dyn BusDevice>) {
        let node = Arc::new(DeviceNode {
            handle: device,
            link: LinkedListLink::new(),
        });
        let mut roster = self.devices.lock();
        let hit = roster
            .list
            .iter()
            .any(|listed| Arc::ptr_eq(&listed.handle, &node.handle));
        if hit {
            drop(roster);
            drop(node);
            return;
        }
        roster.list.push_back(node);
        roster.count += 1;
    }

    /// Unregister a device by handle: the node leaves the roster FIRST,
    /// then the detach notification runs (outside the lock), then the
    /// handle is returned. An unlisted handle removes nothing and
    /// returns `None`. A walker currently pinning the node keeps the
    /// node itself alive until the last handle release.
    pub fn unregister_device(&self, device: &Arc<dyn BusDevice>) -> Option<Arc<dyn BusDevice>> {
        let removed = {
            let mut roster = self.devices.lock();
            let mut cursor = roster.list.cursor_mut();
            cursor.move_next();
            let mut hit = None;
            while !cursor.is_null() {
                if cursor
                    .get()
                    .is_some_and(|node| Arc::ptr_eq(&node.handle, device))
                {
                    hit = cursor.remove();
                    roster.count -= 1;
                    break;
                }
                cursor.move_next();
            }
            hit
        };
        let device = removed.as_ref().map(|node| node.handle.clone());
        if let Some(node) = removed {
            node.handle.on_bus_detach();
            // Node destruction (if this was its last owner) happens
            // here, outside the lock.
            drop(node);
        }
        device
    }

    /// Walk the listed device handles (klist protocol; see
    /// [`DeviceWalk`]).
    pub fn walk_devices(&self) -> DeviceWalk<'_> {
        DeviceWalk::new(self)
    }

    /// Count of listed devices (lock-guarded, kept consistent with the
    /// roster by every operation).
    pub fn device_count(&self) -> usize {
        self.devices.lock().count
    }

    /// Register a driver: same build-outside-link-inside discipline and
    /// handle idempotence as [`BusInstance::register_device`]. Drivers
    /// hold no credential — removal is by handle, order is link order.
    pub fn register_driver(&self, driver: Arc<dyn BusDriver>) {
        let node = Arc::new(DriverNode {
            handle: driver,
            link: LinkedListLink::new(),
        });
        let mut roster = self.drivers.lock();
        let hit = roster
            .list
            .iter()
            .any(|listed| Arc::ptr_eq(&listed.handle, &node.handle));
        if hit {
            drop(roster);
            drop(node);
            return;
        }
        roster.list.push_back(node);
        roster.count += 1;
    }

    /// Unregister a driver by handle: pointer-equality match against the
    /// roster, then the same detach-then-return contract as for devices.
    /// An unlisted handle returns `None`.
    pub fn unregister_driver(&self, driver: &Arc<dyn BusDriver>) -> Option<Arc<dyn BusDriver>> {
        let removed = {
            let mut roster = self.drivers.lock();
            let mut cursor = roster.list.cursor_mut();
            cursor.move_next();
            let mut hit = None;
            while !cursor.is_null() {
                if cursor
                    .get()
                    .is_some_and(|node| Arc::ptr_eq(&node.handle, driver))
                {
                    hit = cursor.remove();
                    roster.count -= 1;
                    break;
                }
                cursor.move_next();
            }
            hit
        };
        let handle = removed.as_ref().map(|node| node.handle.clone());
        if let Some(node) = removed {
            node.handle.on_bus_detach();
            drop(node);
        }
        handle
    }

    /// Walk the listed driver handles, in link (registration) order;
    /// see [`DriverWalk`].
    pub fn walk_drivers(&self) -> DriverWalk<'_> {
        DriverWalk::new(self)
    }

    /// Count of listed drivers (lock-guarded; see
    /// [`BusInstance::device_count`]).
    pub fn driver_count(&self) -> usize {
        self.drivers.lock().count
    }
}

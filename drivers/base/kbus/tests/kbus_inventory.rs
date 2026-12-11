// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host-runnable suite for the bus roster contract: handle-keyed
//! devices and drivers on bus-side list nodes, walk-pinned klist
//! iteration, detach-notified, controller-weak.
//!
//! These tests need no kernel context (maps, arcs, atomics only), so kbus
//! rides the host lane (kerrno/kcompletion precedent): a crate without a
//! kernel consumer is not linked into the kernel test image at all.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use kbus::{BusDevice, BusDriver, BusInstance};

struct TestDevice {
    name: &'static str,
    detached: AtomicBool,
}

impl BusDevice for TestDevice {
    fn name(&self) -> &'static str {
        self.name
    }

    fn on_bus_detach(&self) {
        self.detached.store(true, Ordering::Relaxed);
    }
}

fn dev(name: &'static str) -> Arc<TestDevice> {
    Arc::new(TestDevice {
        name,
        detached: AtomicBool::new(false),
    })
}

struct TestDriver {
    name: &'static str,
    detached: AtomicBool,
}

impl TestDriver {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            detached: AtomicBool::new(false),
        })
    }
}

impl BusDriver for TestDriver {
    fn name(&self) -> &'static str {
        self.name
    }

    fn on_bus_detach(&self) {
        self.detached.store(true, Ordering::Relaxed);
    }
}

/// Group 1 — registration: the device lands on the roster and the walk
/// hands back the very handle registered.
#[test]
fn register_lists_by_credential() {
    let bus = BusInstance::new("test-bus");
    let d = dev("dev-a");
    bus.register_device(d.clone());
    assert_eq!(bus.device_count(), 1);
    let listed = bus.walk_devices().next().expect("one listing");
    let want: Arc<dyn BusDevice> = d;
    assert!(Arc::ptr_eq(&listed, &want));
    assert_eq!(bus.name(), "test-bus");
}

/// Group 2 — re-registration is idempotent on both sides: the same
/// device handle, the same driver handle; neither roster ever
/// double-lists.
#[test]
fn re_registration_is_idempotent() {
    let bus = BusInstance::new("test-bus");
    let d: Arc<dyn BusDevice> = dev("dev-a");
    bus.register_device(d.clone());
    bus.register_device(d);
    assert_eq!(bus.device_count(), 1, "the roster never double-lists");
    assert_eq!(bus.walk_devices().count(), 1, "and lists it exactly once");

    let drv = TestDriver::new("test-driver");
    bus.register_driver(drv.clone());
    bus.register_driver(drv);
    assert_eq!(bus.driver_count(), 1, "drivers are idempotent too");
}

/// Group 3 — unregistration: the entry leaves the inventory FIRST, the
/// detach hook sees a already-unlisted device, the handle comes back, and
/// the credential is single use; drivers unregister by handle alone.
#[test]
fn unregister_detaches_then_returns() {
    let bus = BusInstance::new("test-bus");
    let raw = dev("dev-a");
    let d: Arc<dyn BusDevice> = raw.clone();
    bus.register_device(d.clone());
    let back = bus
        .unregister_device(&d)
        .expect("listed handle unregisters");
    assert!(Arc::ptr_eq(&back, &d));
    assert!(raw.detached.load(Ordering::Relaxed), "detach ran");
    assert_eq!(bus.device_count(), 0);
    assert!(
        bus.unregister_device(&d).is_none(),
        "an unlisted handle removes nothing"
    );
    assert!(!bus.controller_alive(), "fresh bus has no live controller");

    let drv = TestDriver::new("test-driver");
    bus.register_driver(drv.clone());
    let dyn_drv: Arc<dyn BusDriver> = drv.clone();
    let back = bus
        .unregister_driver(&dyn_drv)
        .expect("listed handle unregisters");
    assert!(Arc::ptr_eq(&back, &dyn_drv));
    assert!(drv.detached.load(Ordering::Relaxed), "detach ran");
    assert_eq!(bus.driver_count(), 0);
    assert!(
        bus.unregister_driver(&dyn_drv).is_none(),
        "an unlisted handle removes nothing"
    );
}

/// Group 4 — the controller back-reference is weak: when the host dies,
/// the liveness probe flips to `None`-upgrade; the bus never keeps its
/// controller alive.
#[test]
fn controller_reference_is_weak() {
    let bus = BusInstance::new("test-bus");
    let controller: Arc<dyn BusDevice> = dev("host-bridge");
    bus.attach_controller(&controller);
    assert!(bus.controller_alive());
    drop(controller);
    assert!(
        !bus.controller_alive(),
        "a bus never keeps its controller alive (weak back-reference)"
    );
    bus.clear_controller();
    assert!(!bus.controller_alive());
}

/// Group 6 — bus-death self-recognition: with the producer attached and
/// the last strong reference dropped, the probe reports death, while the
/// listed inventory is untouched — controller death is not a device
/// unregister, and needs no role-typed field to be observable.
#[test]
fn bus_self_recognises_death_when_producer_gone() {
    let bus = BusInstance::new("test-bus");
    let product = dev("endpoint");
    bus.register_device(product.clone());
    let controller: Arc<dyn BusDevice> = dev("host-bridge");
    bus.attach_controller(&controller);
    assert!(bus.controller_alive());
    drop(controller);
    assert!(
        !bus.controller_alive(),
        "upgrade failure is exactly bus death"
    );
    assert_eq!(
        bus.device_count(),
        1,
        "death of the producer lists nothing out"
    );
    assert!(
        !product.detached.load(Ordering::Relaxed),
        "controller death never impersonates a detach notification"
    );
}

/// Group 5 — identity is the handle, not the name: twins never compare
/// equal, each listing is its own entry, and the driver
/// walk follows link (registration) order without issuing any credential.
#[test]
fn identity_is_handle_not_name() {
    let a: Arc<dyn BusDevice> = dev("twin");
    let b: Arc<dyn BusDevice> = dev("twin");
    assert!(!Arc::ptr_eq(&a, &b), "same name is not same device");
    assert!(
        Arc::ptr_eq(&a, &a.clone()),
        "same allocation is same device"
    );
    let bus = BusInstance::new("test-bus");
    bus.register_device(a.clone());
    bus.register_device(b.clone());
    assert_eq!(bus.device_count(), 2, "twins are two listings");
    let mut walk = bus.walk_devices();
    let w1 = walk.next().expect("first listed");
    let w2 = walk.next().expect("second listed");
    assert!(
        (Arc::ptr_eq(&w1, &a) && Arc::ptr_eq(&w2, &b))
            || (Arc::ptr_eq(&w1, &b) && Arc::ptr_eq(&w2, &a)),
        "both twins, each exactly once"
    );
    assert!(bus.unregister_device(&a).is_some());
    assert!(
        bus.unregister_device(&b).is_some(),
        "handles address listings"
    );

    let d1: Arc<dyn BusDriver> = TestDriver::new("twin");
    let d2: Arc<dyn BusDriver> = TestDriver::new("twin");
    assert!(!Arc::ptr_eq(&d1, &d2), "same name is not same driver");
    bus.register_driver(d1.clone());
    bus.register_driver(d2.clone());
    let mut walk = bus.walk_drivers();
    assert!(
        Arc::ptr_eq(&walk.next().expect("first listed"), &d1),
        "link order is registration order"
    );
    assert!(Arc::ptr_eq(&walk.next().expect("second listed"), &d2));
    assert!(walk.next().is_none(), "the walk ends where the roster does");
}

/// Group 7 — walk protocol under change, observed through refcount
/// probes: the cursor's node is pinned by the walk (its anchor), the
/// yielded handle is a device-level clone on its own account; removing
/// a node BEHIND the cursor is skipped over, removing the CURRENT node
/// ends the walk, and the node's memory dies exactly when roster and
/// walk have both let go — while held handles keep the DEVICE alive.
/// The lock-guarded count agrees with a fresh walk throughout.
#[test]
fn walk_pins_survive_concurrent_removal() {
    let bus = BusInstance::new("test-bus");
    let a = dev("a");
    let dyn_a: Arc<dyn BusDevice> = a.clone();
    bus.register_device(dyn_a.clone());
    let b = dev("b");
    let dyn_b: Arc<dyn BusDevice> = b.clone();
    bus.register_device(dyn_b.clone());
    let c = dev("c");
    let dyn_c: Arc<dyn BusDevice> = c.clone();
    bus.register_device(dyn_c.clone());
    assert_eq!(
        Arc::strong_count(&a),
        3,
        "local + unregister key + roster node"
    );

    let mut walk = bus.walk_devices();
    let first = walk.next().expect("a is first");
    assert_eq!(first.name(), "a");
    assert_eq!(
        Arc::strong_count(&a),
        4,
        "first rides the roster node's handle"
    );

    // Remove b while the cursor sits on a: the walk skips the hole.
    drop(
        bus.unregister_device(&dyn_b)
            .expect("b listed and unregisters"),
    );
    let second = walk.next().expect("a's successor skips unlinked b");
    assert_eq!(second.name(), "c");
    assert_eq!(
        Arc::strong_count(&a),
        4,
        "the anchor moving off changes nothing afoot: roster + public handles"
    );

    // Remove c while it IS the cursor's node: the walk ends there (the
    // documented stop-instead-of-relink shape), and a's node dies with
    // the anchor moving off it, never touching the held handle.
    drop(
        bus.unregister_device(&dyn_c)
            .expect("c listed and unregisters"),
    );
    assert!(
        walk.next().is_none(),
        "current-node removal ends the walk (documented contract)"
    );
    assert_eq!(
        Arc::strong_count(&c),
        3,
        "local + key + the yielded device-level handle"
    );
    drop(second);
    assert_eq!(Arc::strong_count(&c), 2, "c's node is gone; devices stay");

    // Unlisting a leaves only the public handles: the yielded `first`
    // keeps the DEVICE alive without ever having pinned the node.
    drop(
        bus.unregister_device(&dyn_a)
            .expect("a listed and unregisters"),
    );
    assert_eq!(Arc::strong_count(&a), 3, "local + key + first");
    drop(first);
    assert_eq!(Arc::strong_count(&a), 2);
    drop(walk);

    // Count ↔ walk consistency after the whole sequence (roster empty).
    assert_eq!(bus.device_count(), 0);
    assert_eq!(bus.device_count(), bus.walk_devices().count());
    bus.register_driver(TestDriver::new("d"));
    assert_eq!(bus.driver_count(), bus.walk_drivers().count());
}

/// Group 8 — compile-time threadability pin: the rosters are shared
/// across threads behind their locks (the xreview round-1 finding was
/// that Cell-based links silently un-Send the whole instance until the
/// roster safety proofs were stated).
#[test]
fn bus_instance_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BusInstance>();
}

/// Group 9 — detach timing spec (batch-1 addition; groups 1-8 untouched):
/// at the moment the bus runs the detach notification, the entry is
/// ALREADY off the roster (count probe taken inside the callback) and
/// the handle is fully live (value access) — pinning the migrated
/// shape "node retired, handle lives" as a spec, not a footnote.
#[test]
fn detach_callback_sees_clean_roster_and_live_handle() {
    use std::sync::{Mutex, Weak};

    struct Watched {
        name: &'static str,
        bus: Weak<BusInstance>,
        observed: Mutex<Option<usize>>,
    }

    impl BusDevice for Watched {
        fn name(&self) -> &'static str {
            self.name
        }

        fn on_bus_detach(&self) {
            // The bus is alive during detach (the roster held it via the
            // test's own Arc; upgrade is the probe's window).
            let bus = self.bus.upgrade().expect("bus outlives the callback");
            let count = bus.device_count();
            let _readable = self.name.len(); // handle usable inside the callback
            *self.observed.lock().unwrap() = Some(count);
        }
    }

    let bus = Arc::new(BusInstance::new("test-bus"));
    let watched = Arc::new(Watched {
        name: "watched",
        bus: Arc::downgrade(&bus),
        observed: Mutex::new(None),
    });
    let handle: Arc<dyn BusDevice> = watched.clone();
    bus.register_device(handle.clone());
    assert_eq!(bus.device_count(), 1);

    let back = bus
        .unregister_device(&handle)
        .expect("listed handle unregisters");
    assert_eq!(
        *watched.observed.lock().unwrap(),
        Some(0),
        "the roster is empty while the bus notifies (record-before-death)"
    );
    assert!(Arc::ptr_eq(&back, &handle));
    assert_eq!(back.name(), "watched", "the returned handle stays usable");
    assert_eq!(bus.device_count(), 0);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Kernel-lane contract suite for the bus roster: handle-keyed devices
//! and drivers on the klist base, walk-pinned iteration, detach-notified,
//! controller-weak, the model-name waterfall, and the same-slot
//! self-check ports.
//!
//! Ordinals come from kida, whose search enters the RCU read side, so
//! every registration here is kernel-coupled (CG-051). Execution vehicle:
//! kxarray-kernel-tests mounts this file via path_mod_test (temporary
//! reverse-edge debt, architect-approved; migrates to kbus's own mount
//! when P2 gives kbus a kernel consumer).

use alloc::{
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use unittest::{assert, assert_eq, def_test};

use kbus::{BusDevice, BusDriver, BusInstance, BusNaming, RegisterError};

fn nm(name: &str) -> Option<String> {
    Some(name.to_string())
}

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
#[def_test]
fn register_lists_by_credential() {
    let bus = BusInstance::new("test-bus", None);
    let d = dev("dev-a");
    bus.register_device(d.clone()).unwrap();
    assert_eq!(bus.device_count(), 1);
    let listed = bus.walk_devices().next().expect("one listing");
    let want: Arc<dyn BusDevice> = d;
    assert!(Arc::ptr_eq(&listed, &want));
    assert_eq!(bus.name(), "test-bus");
}

/// Group 2 — re-registration is idempotent on both sides: the same
/// device handle, the same driver handle; neither roster ever
/// double-lists.
#[def_test]
fn re_registration_is_idempotent() {
    let bus = BusInstance::new("test-bus", None);
    let d: Arc<dyn BusDevice> = dev("dev-a");
    bus.register_device(d.clone()).unwrap();
    bus.register_device(d).unwrap();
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
#[def_test]
fn unregister_detaches_then_returns() {
    let bus = BusInstance::new("test-bus", None);
    let raw = dev("dev-a");
    let d: Arc<dyn BusDevice> = raw.clone();
    bus.register_device(d.clone()).unwrap();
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
#[def_test]
fn controller_reference_is_weak() {
    let bus = BusInstance::new("test-bus", None);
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
#[def_test]
fn bus_self_recognises_death_when_producer_gone() {
    let bus = BusInstance::new("test-bus", None);
    let product = dev("endpoint");
    bus.register_device(product.clone()).unwrap();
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
#[def_test]
fn identity_is_handle_not_name() {
    let a: Arc<dyn BusDevice> = dev("twin-a");
    let b: Arc<dyn BusDevice> = dev("twin-b");
    assert!(!Arc::ptr_eq(&a, &b), "different handles are different devices");
    assert!(
        Arc::ptr_eq(&a, &a.clone()),
        "same allocation is same device"
    );
    let bus = BusInstance::new("test-bus", None);
    bus.register_device(a.clone()).unwrap();
    bus.register_device(b.clone()).unwrap();
    assert_eq!(bus.device_count(), 2, "two devices are two listings");
    let mut walk = bus.walk_devices();
    let w1 = walk.next().expect("first listed");
    let w2 = walk.next().expect("second listed");
    assert!(
        (Arc::ptr_eq(&w1, &a) && Arc::ptr_eq(&w2, &b))
            || (Arc::ptr_eq(&w1, &b) && Arc::ptr_eq(&w2, &a)),
        "both devices, each exactly once"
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
#[def_test]
fn walk_pins_survive_concurrent_removal() {
    let bus = BusInstance::new("test-bus", None);
    let a = dev("a");
    let dyn_a: Arc<dyn BusDevice> = a.clone();
    bus.register_device(dyn_a.clone()).unwrap();
    let b = dev("b");
    let dyn_b: Arc<dyn BusDevice> = b.clone();
    bus.register_device(dyn_b.clone()).unwrap();
    let c = dev("c");
    let dyn_c: Arc<dyn BusDevice> = c.clone();
    bus.register_device(dyn_c.clone()).unwrap();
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
#[def_test]
fn bus_instance_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BusInstance>();
}

/// Group 9 — detach timing spec (batch-1 addition; groups 1-8 untouched):
/// at the moment the bus runs the detach notification, the entry is
/// ALREADY off the roster (count probe taken inside the callback) and
/// the handle is fully live (value access) — pinning the migrated
/// shape "node retired, handle lives" as a spec, not a footnote.
#[def_test]
fn detach_callback_sees_clean_roster_and_live_handle() {
    // usize::MAX is the unobserved sentinel: the callback runs exactly
    // once on this single-threaded fixture, an atomic cell suffices.
    struct Watched {
        name: &'static str,
        bus: Weak<BusInstance>,
        observed: AtomicUsize,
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
            self.observed.store(count, Ordering::Release);
        }
    }

    let bus = Arc::new(BusInstance::new("test-bus", None));
    let watched = Arc::new(Watched {
        name: "watched",
        bus: Arc::downgrade(&bus),
        observed: AtomicUsize::new(usize::MAX),
    });
    let handle: Arc<dyn BusDevice> = watched.clone();
    bus.register_device(handle.clone()).unwrap();
    assert_eq!(bus.device_count(), 1);

    let back = bus
        .unregister_device(&handle)
        .expect("listed handle unregisters");
    assert_eq!(
        watched.observed.load(Ordering::Acquire),
        0,
        "the roster is empty while the bus notifies (record-before-death)"
    );
    assert!(Arc::ptr_eq(&back, &handle));
    assert_eq!(back.name(), "watched", "the returned handle stays usable");
    assert_eq!(bus.device_count(), 0);
}

/// Test fallback rule: composes "<display name>-<ordinal>" so both
/// inputs of the waterfall are observable.
struct PrefixNamer;

impl BusNaming for PrefixNamer {
    fn name_for(&self, device: &dyn BusDevice, ordinal: u64) -> String {
        format!("{}-{}", device.name(), ordinal)
    }
}

/// A rule that produces an empty name (simulated rule bug).
struct EmptyNamer;

impl BusNaming for EmptyNamer {
    fn name_for(&self, _device: &dyn BusDevice, _ordinal: u64) -> String {
        String::new()
    }
}

/// Group 10 — an over-ridden name (the registration path supplies one,
/// like PCI's BDF string) is used verbatim: the fallback rule is never
/// consulted and the ordinal does not move.
#[def_test]
fn naming_override_wins_and_skips_the_rule() {
    let bus = BusInstance::new("test-bus", Some(Arc::new(PrefixNamer)));
    let d: Arc<dyn BusDevice> = dev("ep");
    let settled = bus
        .settle_model_name(&*d, nm("0000:00:01.0"))
        .expect("override settles");
    assert_eq!(settled, "0000:00:01.0");
    let second: Arc<dyn BusDevice> = dev("ep2");
    assert_eq!(
        bus.settle_model_name(&*second, None).unwrap(),
        "ep2-0",
        "the override never touched the ordinal"
    );
}

/// Group 11 — the fallback composes from the rule; settling is pure
/// bookkeeping (it lists nothing), and roster idempotence lives on the
/// handle: double registration still lists exactly once.
#[def_test]
fn naming_fallback_composes_and_admission_stays_idempotent() {
    let bus = BusInstance::new("test-bus", Some(Arc::new(PrefixNamer)));
    let d: Arc<dyn BusDevice> = dev("serial");
    assert_eq!(bus.device_count(), 0, "settling alone admits nothing");
    assert_eq!(bus.settle_model_name(&*d, None).unwrap(), "serial-0");
    bus.register_device(d.clone()).unwrap();
    bus.register_device(d).unwrap();
    assert_eq!(bus.device_count(), 1, "the roster never double-lists");
}

/// Group 12 — the ordinal is per bus and advances once per fallback
/// composition (three newcomers get three distinct, increasing names).
#[def_test]
fn naming_ordinal_increments_per_composition() {
    let bus = BusInstance::new("test-bus", Some(Arc::new(PrefixNamer)));
    for (index, name) in ["a", "b", "c"].iter().enumerate() {
        let d: Arc<dyn BusDevice> = dev(name);
        assert_eq!(
            bus.settle_model_name(&*d, None).unwrap(),
            format!("{name}-{index}"),
            "fallback names carry the advancing ordinal"
        );
    }
}

/// Group 13 — fail-closed refusals on every source, and NOTHING is
/// admitted or left behind by any of them: no name + no rule is
/// `NoName` (the `-EINVAL` counterpart); an empty override or an empty
/// COMPOSED name is `InvalidName` (rule/caller bugs) — each checked on
/// its own bus, after attempts that could have left traces.
#[def_test]
fn naming_refusals_are_layered_and_leave_nothing_behind() {
    // Absence vs corruption, two types.
    let ruleless = BusInstance::new("test-bus", None);
    let d: Arc<dyn BusDevice> = dev("anon");
    assert_eq!(
        ruleless.settle_model_name(&*d, None),
        Err(RegisterError::NoName),
        "unnamed without a rule never settles"
    );
    assert_eq!(
        ruleless.settle_model_name(&*d, nm("")),
        Err(RegisterError::InvalidName),
        "an empty override is a caller bug, a different refusal"
    );
    // Composed-empty on a RULED bus: the refusal must not have listed
    // anything either, and it hands its ordinal back (group 17 pins the
    // retry); gaps remain only for settled-but-abandoned names.
    let ruled = BusInstance::new("test-bus", Some(Arc::new(EmptyNamer)));
    let e: Arc<dyn BusDevice> = dev("bad");
    assert_eq!(
        ruled.settle_model_name(&*e, None),
        Err(RegisterError::InvalidName),
        "an empty composed name is a rule bug"
    );
    assert_eq!(
        ruled.device_count(),
        0,
        "refused compositions admit nothing"
    );
    assert_eq!(ruleless.device_count(), 0);
}

/// Group 14 — same-slot self-check: predicate hit answers the pinned
/// handle, miss answers None; driver-side twin behaves identically.
#[def_test]
fn find_ports_answer_predicates() {
    let bus = BusInstance::new("test-bus", None);
    let a: Arc<dyn BusDevice> = dev("alpha");
    let b: Arc<dyn BusDevice> = dev("beta");
    bus.register_device(a.clone()).unwrap();
    bus.register_device(b).unwrap();
    let hit = bus.find_device(|d| d.name() == "alpha");
    assert!(
        hit.is_some_and(|h| Arc::ptr_eq(&h, &a)),
        "predicate hits by handle"
    );
    assert!(
        bus.find_device(|d| d.name() == "gamma").is_none(),
        "no match no answer"
    );

    let drv = TestDriver::new("match-me");
    let dyn_drv: Arc<dyn BusDriver> = drv.clone();
    bus.register_driver(dyn_drv.clone());
    assert!(
        bus.find_driver(|d| d.name() == "match-me")
            .is_some_and(|h| Arc::ptr_eq(&h, &dyn_drv)),
        "the driver twin behaves the same"
    );
}

/// Group 15 — find answers with a live reference of its own (pci_get's
/// refcount semantics through the walk anchor): the handle survives the
/// roster giving up its copy.
#[def_test]
fn find_answer_is_pinned() {
    let bus = BusInstance::new("test-bus", None);
    let raw = dev("pinned");
    let d: Arc<dyn BusDevice> = raw.clone();
    bus.register_device(d.clone()).unwrap();
    let found = bus.find_device(|dev| Arc::ptr_eq(dev, &d)).expect("found");
    bus.unregister_device(&d).expect("listed");
    assert_eq!(found.name(), "pinned", "the answer outlives the listing");
}

/// Group 16 — same-name rejection: the second handle with an existing
/// display name is refused (DuplicateName); the first survives, find
/// still answers it, and the roster count is unchanged.
#[def_test]
fn same_name_late_arrival_is_rejected() {
    let bus = BusInstance::new("test-bus", None);
    let first: Arc<dyn BusDevice> = dev("twin");
    let second: Arc<dyn BusDevice> = dev("twin");
    bus.register_device(first.clone()).unwrap();
    assert_eq!(
        bus.register_device(second.clone()),
        Err(RegisterError::DuplicateName),
        "same-name late arrival is refused"
    );
    assert_eq!(bus.device_count(), 1, "roster unchanged by rejection");
    let kept = bus.find_device(|d| d.name() == "twin").expect("first survives");
    assert!(Arc::ptr_eq(&kept, &first), "link-order first survives");
}

/// Group 18 — zero residue after rejection: the refused handle is not
/// listed (unregister returns None), its detach hook never fired, and
/// a subsequent unique-name device still admits cleanly.
#[def_test]
fn rejection_leaves_zero_residue() {
    let bus = BusInstance::new("test-bus", None);
    let first: Arc<dyn BusDevice> = dev("coord");
    let late: Arc<TestDevice> = dev("coord");
    bus.register_device(first.clone()).unwrap();
    assert!(bus.register_device(late.clone()).is_err());
    let late_dyn: Arc<dyn BusDevice> = late.clone();
    assert!(
        bus.unregister_device(&late_dyn).is_none(),
        "refused handle was never admitted"
    );
    assert!(
        !late.detached.load(Ordering::Relaxed),
        "no detach notification on rejection (admission never completed)"
    );
    let third: Arc<dyn BusDevice> = dev("unique-after");
    bus.register_device(third).unwrap();
    assert_eq!(bus.device_count(), 2, "first + third, no residue");
}

/// Group 19 — same-handle re-registration stays idempotent Ok even
/// after the gate exists (the find hit IS self → no rejection).
#[def_test]
fn same_handle_reregistration_is_ok() {
    let bus = BusInstance::new("test-bus", None);
    let d: Arc<dyn BusDevice> = dev("idem");
    bus.register_device(d.clone()).unwrap();
    bus.register_device(d.clone()).unwrap();
    assert_eq!(bus.device_count(), 1, "idempotent: one listing");
}

/// A rule that composes empty exactly once, then names normally: the
/// refusal/retry pair observable from the caller side.
struct FlakyNamer {
    fail_first: AtomicBool,
}

impl BusNaming for FlakyNamer {
    fn name_for(&self, device: &dyn BusDevice, ordinal: u64) -> String {
        if self.fail_first.swap(false, Ordering::Relaxed) {
            String::new()
        } else {
            format!("{}-{}", device.name(), ordinal)
        }
    }
}

/// Group 17 — a refused composition returns its ordinal: the retry
/// settles the SAME number (the pool's free side serves in-settle
/// refusals; only admitted-object release waits for the object move).
#[def_test]
fn refused_composition_returns_its_ordinal() {
    let bus = BusInstance::new(
        "test-bus",
        Some(Arc::new(FlakyNamer {
            fail_first: AtomicBool::new(true),
        })),
    );
    let d: Arc<dyn BusDevice> = dev("retry");
    assert_eq!(
        bus.settle_model_name(&*d, None),
        Err(RegisterError::InvalidName),
        "the first composition is refused"
    );
    assert_eq!(
        bus.settle_model_name(&*d, None).unwrap(),
        "retry-0",
        "the retry settles the returned ordinal, not a fresh one"
    );
}

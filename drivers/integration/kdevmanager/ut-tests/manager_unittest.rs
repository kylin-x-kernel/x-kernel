// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The publication-gate executor's detachment contract.
//!
//! Managed removal alone only requeues a descriptor to `Pending` — it stays
//! in the registry snapshot and would occupy its slot forever (every later
//! gate round would re-judge it, every detach would fail on the unbound
//! state). True detachment is unbind-then-unregister, and these pins hold
//! that shape: the book is actually freed, and the operation is idempotent.

use alloc::vec;

use unittest::{assert, assert_eq, def_test};

use super::*;
use drvcore::{
    DeviceDescSpec, DeviceIdentity, DeviceLocation, DiscoveryOrigin, PlatformIdentity, ResourceSet,
};

fn setup() -> drvcore::BusId {
    let (_bus_type, bus) =
        drvcore::reset_and_setup_platform_bus_for_tests("publication-executor-bus");
    bus.id()
}

fn platform_spec(bus: drvcore::BusId, slot: u16) -> DeviceDescSpec {
    DeviceDescSpec {
        bus_id: bus,
        parent: None,
        location: DeviceLocation::PlatformStatic { id: slot },
        origin: DiscoveryOrigin::PlatformStatic,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: None,
            firmware_id: None,
        }),
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    }
}

fn book_one(bus: drvcore::BusId, slot: u16) -> BookedObject {
    let desc = drvcore::device_desc_add(platform_spec(bus, slot)).expect("fixture descriptor");
    BookedObject {
        device: desc.device_id(),
        desc: desc.id(),
    }
}

fn on_book(device: drvcore::DeviceId) -> bool {
    drvcore::device_descs_snapshot()
        .iter()
        .any(|desc| desc.device_id() == device)
}

/// The F1 regression pin: detaching an unbound (never-probed) booking must
/// leave the registry — a requeue-only "detach" would keep it on the books.
#[def_test(serial)]
fn detach_frees_the_slot_book() {
    let bus = setup();
    let booked = book_one(bus, 1);
    assert!(on_book(booked.device), "fixture is on book");
    assert!(
        detach_booked(booked),
        "detaching a pending booking succeeds"
    );
    assert!(
        !on_book(booked.device),
        "the descriptor is off the books — the slot is free for the next round"
    );
}

/// Detachment is idempotent: re-running it on an already-freed booking
/// reports success instead of wedging the gate's cleared flag forever.
#[def_test(serial)]
fn detach_is_idempotent() {
    let bus = setup();
    let booked = book_one(bus, 2);
    assert!(detach_booked(booked));
    assert!(
        detach_booked(booked),
        "a repeated detach of a gone booking is a no-op success"
    );
}

/// The gate's deferral queue drains through the executor: a replace-shaped
/// deferral with a healthy booking clears the slot and publishes the spawn.
#[def_test(serial)]
fn replace_deferral_clears_then_publishes() {
    let bus = setup();
    let stale = book_one(bus, 3);
    let mut context = crate::enumeration::EnumerationContext::new();
    let spawn_spec = platform_spec(bus, 4);
    context.defer_publication(crate::enumeration::PublicationDeferral {
        remove: vec![stale],
        spawn: Some(spawn_spec.clone()),
    });
    // Drive the executor loop shape directly (the DeviceManager entry needs
    // the full singleton; the contract under test is the queue semantics).
    let mut cleared = true;
    for deferral in context.take_publication_deferrals() {
        for booked in deferral.remove {
            cleared &= detach_booked(booked);
        }
        if cleared
            && let Some(spec) = deferral.spawn
        {
            context.register_device(spec).expect("spawn publishes");
        }
    }
    assert!(cleared, "the stale booking detached cleanly");
    assert!(!on_book(stale.device), "stale generation is off the books");
    assert_eq!(context.registered_count(), 1, "the replacement published");
}

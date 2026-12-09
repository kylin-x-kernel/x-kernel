// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Publication-gate decision table: the slot address keys the gate, the
//! descriptor identity marks the generation.
//!
//! Each case registers real descriptors into the shared registry under a
//! private bus id (tests run serialized), then asks what the birthplace
//! should do about re-publishing the slot. Cells: K1 (reuse, mint nothing),
//! A4b (duplicates reclaim keep-lowest), A9 (generation change replaces),
//! A4d (same-model cards in different slots never interact).

use alloc::vec;

use unittest::{assert_eq, def_test};

use super::*;
use kdevice::{BusTypeId, DeviceDescSpec, DiscoveryOrigin, ResourceSet};

/// Each test resets the shared registry and registers a fresh bus instance:
/// deterministic isolation without depending on boot-time global state (a
/// serial reset elsewhere clears non-platform bus types, so the fixture
/// brings its own bus up every time).
fn fixture_bus() -> BusId {
    let (_bus_type, bus) =
        kdevice::reset_and_setup_platform_bus_for_tests("publication-gate-bus");
    bus.id()
}

fn pci_spec(bus: BusId, device: u8, vendor: u16, devid: u16) -> DeviceDescSpec {
    DeviceDescSpec {
        bus_id: bus,
        parent: None,
        location: DeviceLocation::Pci {
            segment: 0,
            bus: 0,
            device,
            function: 0,
        },
        origin: DiscoveryOrigin::PlatformStatic,
        identity: DeviceIdentity::Pci(PciIdentity {
            vendor_id: vendor,
            device_id: devid,
            class: 0x02,
            subclass: 0x00,
            subsystem_vendor_id: 0,
            subsystem_device_id: 0,
        }),
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    }
}

/// Register one fixture descriptor; returns its booked pair (object id +
/// descriptor id) — the shape the gate queues for detachment.
fn register(spec: DeviceDescSpec) -> BookedObject {
    let desc = kdevice::device_desc_add(spec).expect("fixture descriptor");
    BookedObject {
        device: desc.device_id(),
        desc: desc.id(),
    }
}

#[def_test(serial)]
fn gate_mints_unbooked_slot() {
    let mint_bus = fixture_bus();
    assert_eq!(
        publication_decision(&pci_spec(mint_bus, 1, 0x1AF4, 0x1001)),
        PublicationDecision::Mint
    );
}

/// K1: re-enumerating an unchanged slot reuses the published object — the
/// gate never mints a second object for the same hardware.
#[def_test(serial)]
fn gate_reuses_same_generation() {
    let bus = fixture_bus();
    let born = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    assert_eq!(
        publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1001)),
        PublicationDecision::Reuse {
            keep: born.device,
            victims: vec![]
        }
    );
}

/// A4b: duplicates of one generation collapse to the lowest id; the rest
/// are named for off-lock detachment (ordering is deterministic).
#[def_test(serial)]
fn gate_reclaims_duplicates_keep_lowest() {
    let bus = fixture_bus();
    let first = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    let second = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    let decision = publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1001));
    let (expected_low, expected_high) = if first.device < second.device {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(
        decision,
        PublicationDecision::Reuse {
            keep: expected_low.device,
            victims: vec![expected_high],
        }
    );
}

/// A9: a different identity at the same address is a generation change —
/// everything booked is detached before the fresh descriptor is published.
#[def_test(serial)]
fn gate_replaces_different_generation() {
    let bus = fixture_bus();
    let old = register(pci_spec(bus, 1, 0x8086, 0x100E));
    assert_eq!(
        publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1001)),
        PublicationDecision::Replace {
            remove: vec![old]
        },
        "old is the booked pair; unbind alone would leave it on the books"
    );
}

/// The r2-O2 family pin on the gate side: an old-generation leftover
/// (a swap whose teardown partially failed) shares the slot with the
/// live current generation. The living object is reused untouched —
/// never queued for detach, never re-published; only the leftover goes.
/// (Negative control: reverting to "clear the slot first" reds this pin.)
#[def_test(serial)]
fn gate_reuses_over_leftover_generation() {
    let bus = fixture_bus();
    let leftover = register(pci_spec(bus, 1, 0x8086, 0x100E));
    let living = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    let decision = publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1001));
    assert_eq!(
        decision,
        PublicationDecision::Reuse {
            keep: living.device,
            victims: vec![leftover]
        },
        "the live generation is reused; only the foreign leftover detaches"
    );
    if let PublicationDecision::Reuse { keep, victims } = decision {
        assert!(
            !victims.iter().any(|booked| booked.device == keep),
            "the kept object is never a victim"
        );
        assert!(!victims.contains(&living));
    }
}

/// Replace is the no-current-generation case only: every booked object is
/// foreign, so the slot is cleared before the fresh descriptor is published.
#[def_test(serial)]
fn gate_replaces_only_without_living_generation() {
    let bus = fixture_bus();
    let a = register(pci_spec(bus, 1, 0x8086, 0x100E));
    let b = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    let mut remove = vec![a, b];
    remove.sort_by_key(|booked| booked.device);
    assert_eq!(
        publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1002)),
        PublicationDecision::Replace { remove }
    );
}

/// A4d: two cards of the same model in different slots are independent
/// Mints — the gate keys on the slot address, never on the identity tuple.
/// (An identity-keyed gate would mis-reuse here; this is the living guard.)
#[def_test(serial)]
fn gate_keys_on_slot_address_not_identity() {
    let bus = fixture_bus();
    // Same model card in slot 1; a second identical card in slot 2 of the
    // SAME bus must be an independent Mint — the identity tuple is never a
    // key (this is the A4d living guard against exactly that misreading).
    let _twin_a = register(pci_spec(bus, 1, 0x1AF4, 0x1001));
    assert_eq!(
        publication_decision(&pci_spec(bus, 2, 0x1AF4, 0x1001)),
        PublicationDecision::Mint
    );
    // (fixture_bus resets per test, so the twin's own bus stays isolated)
    // And the first slot still resolves to Reuse of its own object.
    assert!(matches!(
        publication_decision(&pci_spec(bus, 1, 0x1AF4, 0x1001)),
        PublicationDecision::Reuse { .. }
    ));
}

/// The bus instance is part of the key: equal BDFs on another bus never
/// alias.
#[def_test(serial)]
fn gate_separates_bus_instances() {
    let bus_other = fixture_bus();
    // Second instance on the SAME (already reset) registry: a fresh fixture
    // reset would wipe the first bus's booking and weaken the assertion.
    let bus_here = kdevice::register_bus_instance(BusTypeId::PLATFORM, "publication-gate-2").id();
    let _on_other_bus = register(pci_spec(bus_other, 1, 0x1AF4, 0x1001));
    let mut here = pci_spec(bus_here, 1, 0x1AF4, 0x1001);
    // same slot address, different bus instance
    here.location = DeviceLocation::Pci {
        segment: 0,
        bus: 0,
        device: 1,
        function: 0,
    };
    assert_eq!(publication_decision(&here), PublicationDecision::Mint);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Matching for the split VirtIO MMIO roles.
//!
//! Platform descriptors carry only the `virtio,mmio` firmware identity. The
//! role is decided by the matcher: the transport owner claims parentless
//! descriptors, function drivers only claim children of a transport. The
//! concrete device type is decided from the transport capability during probe.

use driver_base::DeviceKind;
use kdevice::{
    BusTypeId, DeviceDesc, DeviceDescSpec, DeviceIdentity, DeviceLocation, DiscoveryOrigin,
    MatchResult, PciIdentity, PlatformIdentity, ResourceSet, TransportInfo, device_desc_add,
};
use unittest::{assert, assert_eq, assert_ne, def_test};

use super::make_virtio_driver;
use crate::driver_registry::virtio::ids::{VIRTIO_MMIO_COMPATIBLE, virtio_type};

fn mmio_desc(bus_id: kdevice::BusId) -> DeviceDesc {
    device_desc_add(DeviceDescSpec {
        bus_id,
        parent: None,
        location: DeviceLocation::Mmio {
            base: 0x1000,
            size: 0x200,
        },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: None,
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        // Discovery no longer records a transport for MMIO devices.
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap()
}

fn pci_desc(bus_id: kdevice::BusId, device_type: u32) -> DeviceDesc {
    device_desc_add(DeviceDescSpec {
        bus_id,
        parent: None,
        location: DeviceLocation::Pci {
            segment: 0,
            bus: 0,
            device: 1,
            function: 0,
        },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Pci(PciIdentity {
            vendor_id: 0x1af4,
            device_id: 0x1042,
            class: 0,
            subclass: 0,
            subsystem_vendor_id: 0,
            subsystem_device_id: 0,
        }),
        transport: Some(TransportInfo::Virtio { device_type }),
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap()
}

#[def_test(serial)]
fn function_driver_never_matches_transport_desc() {
    // B35: the parent guard is the F1 regression nail. A function driver must
    // never claim the parentless transport descriptor, even when the transport
    // probe failed and the descriptor is still probeable; only the transport
    // owner matches it. The transport owner likewise never matches a child.
    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-role-bus");
    let transport = mmio_desc(bus.id());
    let function = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: Some(transport.device_id()),
        location: DeviceLocation::FirmwareNode { id: 0x9301 },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-function"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap();

    let function_driver = make_virtio_driver(
        "virtio-blk-mmio",
        DeviceKind::Block,
        virtio_type::BLOCK,
        BusTypeId::PLATFORM,
    );
    let transport_driver = crate::driver_registry::virtio::virtio_mmio_transport_descriptor();

    assert_eq!(
        function_driver.matcher().matches(&transport),
        MatchResult::NoMatch,
        "function drivers must not match the parentless transport descriptor"
    );
    assert_eq!(
        function_driver.matcher().matches(&function),
        MatchResult::Match
    );
    assert_eq!(
        transport_driver.matcher().matches(&transport),
        MatchResult::Match
    );
    assert_eq!(
        transport_driver.matcher().matches(&function),
        MatchResult::NoMatch,
        "the transport owner must not match a child descriptor"
    );
    let spec = function_driver
        .matcher()
        .firmware_spec()
        .expect("MMIO function driver must expose a firmware spec");
    assert_eq!(spec.dt_compatibles, &[VIRTIO_MMIO_COMPATIBLE]);
    assert!(spec.acpi_ids.is_empty());
}

#[cfg(all(feature = "virtio-rng", feature = "virtio-socket"))]
#[def_test(serial)]
fn wrong_candidate_reads_only_then_the_matching_candidate_activates() -> unittest::TestResult {
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    run_wrong_candidate_scenario()
}

/// Probes a rejected candidate before the matching one and leaves no class
/// runtime or range claim behind.
///
/// Shared with the repeated/order test in `virtio_mmio_claim`, which runs this
/// scenario more than once in the same kernel instance.
#[cfg(all(feature = "virtio-rng", feature = "virtio-socket"))]
pub(super) fn run_wrong_candidate_scenario() -> unittest::TestResult {
    use kdevice::{
        ProbeOutcome, ProbeStats, probe_device_desc, register_driver_object, remove_device_managed,
    };

    use super::virtio_mmio_support::{Event, INITIAL_STATUS};

    const FIRST_MMIO_BASE: usize = 0x5b00_0000;
    const FIRST_MMIO_SIZE: usize = 0x200;

    /// Removes the published devices and clears the fixture table even if an
    /// assertion fails. Created right after the fixture is installed, so it
    /// also covers a failure before any device is published. Tracked ids are
    /// removed in reverse order so a function consumer is torn down before
    /// its transport supplier.
    struct Cleanup {
        devices: alloc::vec::Vec<kdevice::DeviceId>,
    }

    impl Cleanup {
        fn new() -> Self {
            Self { devices: alloc::vec::Vec::new() }
        }

        fn track(&mut self, id: kdevice::DeviceId) {
            self.devices.push(id);
        }

        fn remove(&mut self) {
            while let Some(id) = self.devices.pop() {
                if let Err(error) = remove_device_managed(id) {
                    log::warn!("failed to remove MMIO chain test device {id:?}: {error:?}");
                }
                // Resetting the device registry cleared kclass's one-shot
                // `Removed` subscription, so the bridge cannot drop the class
                // entry here. Withdraw it explicitly; fixture cleanup waits
                // for remaining readers to release the transport and claim.
                kclass::remove_class_device_for_tests(id);
            }
        }
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            self.remove();
            super::virtio_mmio_support::clear();
        }
    }

    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-chain-bus");
    kclass::reinstall_event_bridge_for_tests();

    // The transport owner binds the parentless descriptor and publishes the
    // capability that every function candidate reads.
    let _transport_owner = register_driver_object(
        crate::driver_registry::virtio::virtio_mmio_transport_descriptor(),
    );
    // Register the candidate that must be rejected before the one that owns
    // the device, so the round really probes a wrong candidate first.
    let wrong = register_driver_object(make_virtio_driver(
        "virtio-rng-mmio-chain",
        DeviceKind::Hwrng,
        virtio_type::RNG,
        BusTypeId::PLATFORM,
    ));
    let right = register_driver_object(make_virtio_driver(
        "virtio-vsock-mmio-chain",
        DeviceKind::Vsock,
        virtio_type::VSOCK,
        BusTypeId::PLATFORM,
    ));

    let handle = super::virtio_mmio_support::install(
        FIRST_MMIO_BASE,
        virtio_type::VSOCK,
        virtio::DeviceType::Socket,
    );
    // The fixture is installed: create the cleanup guard before anything else
    // can fail, and attach the published devices once they exist.
    let mut cleanup = Cleanup::new();
    let mut resources = ResourceSet::new();
    resources.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(
        FIRST_MMIO_BASE,
        FIRST_MMIO_SIZE,
    )));
    let transport = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: None,
        location: DeviceLocation::Mmio {
            base: FIRST_MMIO_BASE,
            size: FIRST_MMIO_SIZE,
        },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-transport"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources,
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap();
    let function = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: Some(transport.device_id()),
        location: DeviceLocation::FirmwareNode { id: 0x9302 },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-function"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap();

    // Boot may already have published class devices for the real QEMU
    // devices, so compare against the pre-probe snapshots instead of global
    // emptiness.
    let vsock_before = kclass::vsock_devices().len();
    let hwrng_before = kclass::hwrng_devices().len();
    let dma_before = super::virtio_mmio_support::DmaSnapshot::capture();

    // The transport binds first: it owns the range claim, the identification,
    // and the capability. Registers are touched exactly once here.
    assert_eq!(
        probe_device_desc(transport.id()).unwrap(),
        ProbeOutcome::Activated
    );

    // The wrong candidate checks the capability type without any register
    // access; only the matching candidate dispatches the device.
    let outcome = probe_device_desc(function.id()).unwrap();
    let hwrng_after = kclass::hwrng_devices();
    let device_id = function.device_id();
    cleanup.track(transport.device_id());
    cleanup.track(device_id);

    assert_eq!(outcome, ProbeOutcome::Activated);

    // The production HAL layer saw exactly the device's DMA traffic: the 128
    // RX buffers of the real 8192-byte configuration and the two ring blocks
    // of each of the three queues. Nothing was released while the device owns
    // them.
    let hal_after_probe = super::virtio_mmio_support::counts();
    assert_eq!(hal_after_probe.share_calls, 128);
    assert_eq!(hal_after_probe.share_bytes, 128 * 8192);
    assert_eq!(hal_after_probe.alloc_calls, 6);
    assert_eq!(hal_after_probe.unshare_calls, 0);
    assert_eq!(hal_after_probe.dealloc_calls, 0);
    assert_eq!(hal_after_probe.share_failures, 0);
    assert_eq!(hal_after_probe.alloc_failures, 0);

    // The provider, not just the HAL wrapper, holds exactly those mappings.
    // The bounce pool is initialized lazily by this first use, so its backing
    // region is the only coherent allocation allowed on top of the six queue
    // rings; account for it exactly instead of tolerating extra growth.
    let dma_after_probe = super::virtio_mmio_support::DmaSnapshot::capture();
    let probe_dma = dma_after_probe.since(dma_before);
    assert_eq!(probe_dma.active_mappings, 128);
    assert_eq!(probe_dma.active_mapping_bytes, 128 * 8192);
    // The pool's in-flight "used" bytes include other devices' transient
    // traffic and cannot be matched exactly against a shared pool; the
    // scenario's own backing is already proven device-domain by
    // active_mapping_bytes above. Assert the stable half: the one-time
    // pool grew to at least the RX footprint.
    assert!(
        dma_after_probe.bounce_total_bytes >= 128 * 8192,
        "the shared bounce pool must have backed the RX buffers: {probe_dma:?}"
    );
    let (bounce_backing_allocations, bounce_backing_bytes) =
        dma_after_probe.bounce_backing_growth(dma_before);
    assert_eq!(
        probe_dma.coherent_allocations,
        6 + bounce_backing_allocations,
        "only queue rings and the one-time bounce backing may be live: {probe_dma:?}"
    );
    assert_eq!(
        probe_dma.coherent_bytes,
        6 * 4096 + bounce_backing_bytes,
        "only queue rings and the one-time bounce backing may be live: {probe_dma:?}"
    );

    // Both function candidates were really probed once, in registration
    // order, and the transport was identified and opened exactly once: the
    // wrong candidate never reaches the registers through the lease.
    assert_eq!(
        wrong.probe_stats(),
        ProbeStats {
            attempts: 1,
            failures: 1,
            deferred: 0,
        }
    );
    assert_eq!(
        right.probe_stats(),
        ProbeStats {
            attempts: 1,
            failures: 0,
            deferred: 0,
        }
    );
    assert_eq!(handle.opens(), 1);
    let events = handle.events();
    assert_eq!(events.as_slice(), &[Event::Identify, Event::Open]);
    // The header starts with non-zero status bits and no access may clear
    // them: identification is read-only, and only the binding transport
    // owner constructs the device-resetting wrapper.
    let status_after_identify = handle.status_after_identify();
    assert_eq!(status_after_identify.as_slice(), &[INITIAL_STATUS]);
    let status_at_open = handle.status_at_open();
    assert_eq!(status_at_open.as_slice(), &[INITIAL_STATUS]);
    assert_eq!(handle.status(), INITIAL_STATUS);

    let vsock_after = kclass::vsock_devices();
    assert_eq!(vsock_after.len(), vsock_before + 1);
    // The rejected RNG candidate published no class device.
    assert_eq!(hwrng_after.len(), hwrng_before);
    assert!(wrong.bound_devices_snapshot().is_empty());
    assert_eq!(right.bound_devices_snapshot().len(), 1);

    let records = kdevice::device_records_snapshot();
    assert_eq!(records.len(), 2, "transport and function are separate devices");
    let published = vsock_after
        .iter()
        .find(|device| device.parent().id() == device_id)
        .expect("the matching candidate must publish on the function device");
    assert_eq!(published.driver_name(), "virtio-vsock-mmio-chain");

    // Release the test's own snapshots first, then remove the devices (child
    // first) and their class entries explicitly. The registry reset cleared
    // kclass's one-shot `Removed` subscription, so `Cleanup` withdraws the
    // class entries itself.
    drop(vsock_after);
    drop(hwrng_after);
    drop(records);
    cleanup.remove();
    assert_eq!(kclass::vsock_devices().len(), vsock_before);
    assert_eq!(kclass::hwrng_devices().len(), hwrng_before);
    // Unbind keeps both stable device objects and requeues their descriptors.
    let records_after_unbind = kdevice::device_records_snapshot();
    assert_eq!(records_after_unbind.len(), 2);
    let transport_device = transport.device_id();
    for record in records_after_unbind
        .iter()
        .filter(|record| record.id == device_id || record.id == transport_device)
    {
        assert_eq!(
            record.state,
            kdevice::DeviceState::Discovered,
            "unbind returns the stable object to the unbound state"
        );
        assert!(
            record.driver_name.is_none(),
            "unbind clears the binding metadata"
        );
    }
    assert!(kdevice::find_device(device_id).is_some());
    assert!(right.bound_devices_snapshot().is_empty());

    // The device-owner teardown released every mapping through the real HAL:
    // each share has one unshare and each ring allocation one deallocation.
    handle.wait_released();
    let hal_after_remove = super::virtio_mmio_support::counts();
    assert_eq!(hal_after_remove.unshare_calls, hal_after_remove.share_calls);
    assert_eq!(hal_after_remove.unshare_bytes, hal_after_remove.share_bytes);
    assert_eq!(hal_after_remove.dealloc_calls, hal_after_remove.alloc_calls);
    assert_eq!(hal_after_remove.share_failures, 0);
    assert_eq!(hal_after_remove.alloc_failures, 0);

    // The device-domain mappings returned to the pre-probe baseline (net
    // zero over the scenario's own counters) and the six queue rings were
    // released; the pool's capacity is checked to be unchanged.
    let dma_after_remove = super::virtio_mmio_support::DmaSnapshot::capture();
    assert_eq!(dma_after_remove.active_mappings, dma_before.active_mappings);
    assert_eq!(
        dma_after_remove.active_mapping_bytes,
        dma_before.active_mapping_bytes
    );
    // (no exact bounce in-flight equality: shared-pool usage is transient
    // under other devices; the stable capacity equality is asserted below.)
    assert_eq!(
        dma_after_remove.bounce_total_bytes,
        dma_after_probe.bounce_total_bytes
    );
    assert_eq!(
        dma_after_remove.coherent_allocations,
        dma_before.coherent_allocations + bounce_backing_allocations,
        "queue rings must return to the pre-probe baseline, leaving only the bounce backing: {dma_after_remove:?}"
    );
    assert_eq!(
        dma_after_remove.coherent_bytes,
        dma_before.coherent_bytes + bounce_backing_bytes,
        "queue rings must return to the pre-probe baseline, leaving only the bounce backing: {dma_after_remove:?}"
    );

    // The last device register write was the owner's reset to the empty
    // status, after the queues were detached.
    let status_history = handle.status_history();
    assert_eq!(
        status_history.last(),
        Some(&virtio::DeviceStatus::empty())
    );

    // Dropping the lease and the class runtime released the transport and its
    // range claim, even though both descriptors and the candidate drivers are
    // still registered.
    let reacquired = crate::resource::claim_mmio_region(
        kdevice::MmioRegion::new(FIRST_MMIO_BASE, FIRST_MMIO_SIZE),
        "chain-test-reacquired",
    )
    .unwrap();
    drop(reacquired);

    unittest::TestResult::Ok
}

#[def_test(serial)]
fn pci_driver_still_matches_by_transport_type_only() {
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-pci-match-bus");

    let driver = make_virtio_driver(
        "virtio-blk-pci",
        DeviceKind::Block,
        virtio_type::BLOCK,
        BusTypeId::PCI,
    );
    assert_eq!(
        driver.matcher().matches(&pci_desc(bus.id(), virtio_type::BLOCK)),
        MatchResult::Match
    );
    assert_eq!(
        driver.matcher().matches(&pci_desc(bus.id(), virtio_type::NET)),
        MatchResult::NoMatch
    );
    // A platform MMIO descriptor no longer carries a VirtIO type, so the PCI
    // matcher must not claim it.
    assert_eq!(
        driver.matcher().matches(&mmio_desc(bus.id())),
        MatchResult::NoMatch
    );
    assert!(driver.matcher().firmware_spec().is_none());
}

#[cfg(feature = "virtio-socket")]
#[def_test(serial)]
fn transport_supplier_activates_function_and_exit_orders() -> unittest::TestResult {
    use kdevice::{ProbeOutcome, probe_device_desc, register_driver_object, remove_device_managed};
    const BASE: usize = 0x5b30_0000;
    const SIZE: usize = 0x200;
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-split-bus");
    let _fixture = super::virtio_mmio_support::install(BASE, virtio_type::VSOCK, virtio::DeviceType::Socket);
    let _transport_driver = register_driver_object(crate::driver_registry::virtio::virtio_mmio_transport_descriptor());
    let _function_driver = register_driver_object(make_virtio_driver("virtio-vsock-mmio-split", DeviceKind::Vsock, virtio_type::VSOCK, BusTypeId::PLATFORM));
    let mut resources = ResourceSet::new();
    resources.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(BASE, SIZE)));
    let transport = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(), parent: None, location: DeviceLocation::Mmio { base: BASE, size: SIZE },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity { alias: Some("virtio-mmio-transport"), firmware_id: Some(VIRTIO_MMIO_COMPATIBLE) }),
        transport: None, resources, dma: None, intx: None, firmware_node: None,
    }).unwrap();
    let transport_device = kdevice::find_device_desc(transport.id()).unwrap().device_id();
    assert_eq!(probe_device_desc(transport.id()).unwrap(), ProbeOutcome::Activated);
    let function = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(), parent: Some(transport_device), location: DeviceLocation::FirmwareNode { id: 0x9101 },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity { alias: Some("virtio-mmio-function"), firmware_id: Some(VIRTIO_MMIO_COMPATIBLE) }),
        transport: None, resources: ResourceSet::new(), dma: None, intx: None, firmware_node: None,
    }).unwrap();
    let function_device = function.device_id();
    assert_eq!(probe_device_desc(function.id()).unwrap(), ProbeOutcome::Activated);
    assert_eq!(kdevice::dependency_edge_count_for_tests(function_device, transport_device), 1);
    let events = alloc::sync::Arc::new(ksync::Mutex::new(alloc::vec::Vec::new()));
    let event_sink = events.clone();
    kdevice::subscribe_device_removed(alloc::sync::Arc::new(move |id| {
        event_sink.lock().push(id);
    }));
    remove_device_managed(transport_device).unwrap();
    assert_ne!(kdevice::find_device(function_device).unwrap().state(), kdevice::DeviceState::Active);
    assert_eq!(kdevice::dependency_edge_count_for_tests(function_device, transport_device), 0);
    let events = events.lock();
    let function_pos = events.iter().position(|id| *id == function_device);
    let transport_pos = events.iter().position(|id| *id == transport_device);
    assert!(function_pos.is_some() && transport_pos.is_some());
    assert!(function_pos < transport_pos, "function Removed must precede transport Removed");
    drop(events);
    kclass::remove_class_device_for_tests(function_device);
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    unittest::TestResult::Ok
}

#[cfg(feature = "virtio-socket")]
#[def_test(serial)]
fn function_defers_until_transport_binds() -> unittest::TestResult {
    use kdevice::{ProbeOutcome, probe_device_desc, register_driver_object};
    const BASE: usize = 0x5b40_0000;
    const SIZE: usize = 0x200;
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    let (_bt, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-wait-bus");
    let _fixture = super::virtio_mmio_support::install(BASE, virtio_type::VSOCK, virtio::DeviceType::Socket);
    let _td = register_driver_object(crate::driver_registry::virtio::virtio_mmio_transport_descriptor());
    let _fd = register_driver_object(make_virtio_driver("virtio-vsock-mmio-wait", DeviceKind::Vsock, virtio_type::VSOCK, BusTypeId::PLATFORM));
    let mut res = ResourceSet::new();
    res.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(BASE, SIZE)));
    let t = device_desc_add(DeviceDescSpec { bus_id: bus.id(), parent: None, location: DeviceLocation::Mmio { base: BASE, size: SIZE }, origin: DiscoveryOrigin::DeviceTree, identity: DeviceIdentity::Platform(PlatformIdentity { alias: Some("virtio-mmio-transport"), firmware_id: Some(VIRTIO_MMIO_COMPATIBLE) }), transport: None, resources: res, dma: None, intx: None, firmware_node: None }).unwrap();
    let tid = kdevice::find_device_desc(t.id()).unwrap().device_id();
    let f = device_desc_add(DeviceDescSpec { bus_id: bus.id(), parent: Some(tid), location: DeviceLocation::FirmwareNode { id: 0x9201 }, origin: DiscoveryOrigin::DeviceTree, identity: DeviceIdentity::Platform(PlatformIdentity { alias: Some("virtio-mmio-function"), firmware_id: Some(VIRTIO_MMIO_COMPATIBLE) }), transport: None, resources: ResourceSet::new(), dma: None, intx: None, firmware_node: None }).unwrap();
    assert_eq!(probe_device_desc(f.id()).unwrap(), ProbeOutcome::Deferred);
    assert_eq!(probe_device_desc(t.id()).unwrap(), ProbeOutcome::Activated);
    assert!(matches!(
        probe_device_desc(f.id()).unwrap(),
        ProbeOutcome::Activated | ProbeOutcome::Skipped
    ));
    kclass::remove_class_device_for_tests(f.device_id());
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    super::virtio_mmio_support::clear();
    unittest::TestResult::Ok
}

// x86-only: the arm's queue IRQ is registered through the REAL provider,
// and `map_gsi` (a free legacy INTx line under the test QEMU) is the one
// source available without live per-arch domain ids — non-x86 providers
// refuse it, which panicked this test on the riscv64 CI lane. The degrade
// rule itself is architecture-neutral and pinned on every arch by
// `classifier_degrades_only_refusable_identity_views`; this nail adds the
// end-to-end arm wiring where a registrable line exists.
#[cfg(all(feature = "virtio-rng", target_arch = "x86_64"))]
#[def_test(serial)]
fn rng_non_coherent_view_refuses_load() -> unittest::TestResult {
    // MS-H-1a: a transport whose view the device-scoped backend cannot
    // drive (missing, or non-coherent on an identity window) must REFUSE
    // the load with a named error instead of silently degrading to a
    // legacy backend that performs no cache maintenance. The function
    // probe must surface the failure (descriptor stays unclaimed) and no
    // hwrng device may be published.
    use driver_os_api::{DmaInfo, DmaWindow, IrqOp, IrqTrigger};
    use kdevice::{ProbeOutcome, probe_device_desc, register_driver_object};
    const BASE: usize = 0x5b70_0000;
    const SIZE: usize = 0x200;
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    let (_bt, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-rng-degrade-bus");
    let _fixture = super::virtio_mmio_support::install(BASE, virtio_type::RNG, virtio::DeviceType::EntropySource);
    let _td = register_driver_object(
        crate::driver_registry::virtio::virtio_mmio_transport_descriptor(),
    );
    let _fd = register_driver_object(make_virtio_driver(
        "virtio-rng-mmio-degrade",
        DeviceKind::Hwrng,
        virtio_type::RNG,
        BusTypeId::PLATFORM,
    ));
    let incoherent = DmaInfo::new(u64::MAX, DmaWindow::IDENTITY, false)
        .expect("identity non-coherent view");
    let mut res = ResourceSet::new();
    res.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(BASE, SIZE)));
    // The rng arm registers its queue interrupt through the real provider,
    // so the transport descriptor needs a genuinely mapped line: take the
    // production route (map_gsi) instead of inventing a virq kirq cannot
    // know. GSI 11 is a free legacy INTx line under the test QEMU.
    let irq = crate::resource::resource_provider()
        .map_gsi(11, IrqTrigger::LevelHigh)
        .expect("GSI 11 must map in the unittest kernel");
    res.push(kdevice::ResourceDesc::Irq(irq));
    let t = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: None,
        location: DeviceLocation::Mmio { base: BASE, size: SIZE },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-transport"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources: res,
        dma: Some(incoherent),
        intx: None,
        firmware_node: None,
    })
    .unwrap();
    let tid = kdevice::find_device_desc(t.id()).unwrap().device_id();
    let f = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: Some(tid),
        location: DeviceLocation::FirmwareNode { id: 0x9401 },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-function"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources: ResourceSet::new(),
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap();
    // Transport binds first (publishes the capability with the bad view);
    // the function probe then exercises the rng dispatch arm end to end.
    assert_eq!(probe_device_desc(t.id()).unwrap(), ProbeOutcome::Activated);
    assert_ne!(
        probe_device_desc(f.id()).unwrap(),
        ProbeOutcome::Activated,
        "an undrivable view must refuse the load, never degrade"
    );
    kclass::remove_class_device_for_tests(f.device_id());
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    super::virtio_mmio_support::clear();
    unittest::TestResult::Ok
}

#[def_test(serial)]
fn bound_transport_owner_keeps_sleep_prepare_usable() -> unittest::TestResult {
    // O1 regression nail: a bound virtio-mmio transport owner holds only the
    // mapping and range claim, so it must not veto system sleep. Before the
    // fix `supports_suspend` was false and `PowerDevices::prepare` returned
    // `Unsupported` whenever any transport was Active.
    const BASE: usize = 0x5b50_0000;
    const SIZE: usize = 0x200;
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-pm-bus");
    let _fixture = super::virtio_mmio_support::install(
        BASE,
        virtio_type::VSOCK,
        virtio::DeviceType::Socket,
    );
    let _transport_driver = kdevice::register_driver_object(
        crate::driver_registry::virtio::virtio_mmio_transport_descriptor(),
    );
    let mut resources = kdevice::ResourceSet::new();
    resources.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(
        BASE, SIZE,
    )));
    let transport = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: None,
        location: DeviceLocation::Mmio { base: BASE, size: SIZE },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-transport"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources,
        dma: None,
        intx: None,
        firmware_node: None,
    })
    .unwrap();
    assert_eq!(
        kdevice::probe_device_desc(transport.id()).unwrap(),
        kdevice::ProbeOutcome::Activated
    );

    // The transport is the only bound participant; prepare must accept it.
    let power = crate::power::PowerDevices::prepare();
    assert!(
        power.is_ok(),
        "a bound transport owner must not veto system sleep"
    );
    drop(power);

    kdevice::remove_device_managed(transport.device_id()).unwrap();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    super::virtio_mmio_support::clear();
    unittest::TestResult::Ok
}

#[def_test(serial)]
fn transport_capability_carries_firmware_dma_view() -> unittest::TestResult {
    // Producer-side half of the round-2 High finding: the split moved the DMA
    // view to the transport descriptor, and the RNG dispatch once kept
    // reading it from the function's own (resource-less) descriptor, so
    // virtio-rng on the MMIO chain could never activate. The capability must
    // carry the transport descriptor's firmware DMA view (design §3).
    // The consumer side is pinned by the dispatch-level refusal nail
    // (rng_non_coherent_view_refuses_load) and the arm-shape seal;
    // end-to-end activation needs a real IRQ and is nailed by the aarch64
    // MMIO runtime evidence (virtio-rng listed as an entropy source).
    const BASE: usize = 0x5b60_0000;
    const SIZE: usize = 0x200;
    let _guard = super::virtio_mmio_support::MMIO_FIXTURE_LOCK.lock();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    let (_bus_type, bus) = kdevice::reset_and_setup_platform_bus_for_tests("virtio-mmio-dma-bus");
    let _fixture = super::virtio_mmio_support::install(
        BASE,
        virtio_type::RNG,
        virtio::DeviceType::EntropySource,
    );
    let _transport_driver = kdevice::register_driver_object(
        crate::driver_registry::virtio::virtio_mmio_transport_descriptor(),
    );
    let mut resources = ResourceSet::new();
    resources.push(kdevice::ResourceDesc::Mmio(kdevice::MmioRegion::new(
        BASE, SIZE,
    )));
    let dma = driver_os_api::DmaInfo::new(0xffff_ffff, driver_os_api::DmaWindow::IDENTITY, true)
        .expect("identity DMA window");
    let transport = device_desc_add(DeviceDescSpec {
        bus_id: bus.id(),
        parent: None,
        location: DeviceLocation::Mmio { base: BASE, size: SIZE },
        origin: DiscoveryOrigin::DeviceTree,
        identity: DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("virtio-mmio-transport"),
            firmware_id: Some(VIRTIO_MMIO_COMPATIBLE),
        }),
        transport: None,
        resources,
        dma: Some(dma),
        intx: None,
        firmware_node: None,
    })
    .unwrap();

    assert_eq!(
        kdevice::probe_device_desc(transport.id()).unwrap(),
        kdevice::ProbeOutcome::Activated
    );
    let supplier = kdevice::lookup_supplier_ref(transport.device_id())
        .expect("bound transport yields a supplier handle");
    let capability = super::capability::capability_for_supplier(&supplier)
        .expect("bound transport publishes its capability");
    assert_eq!(
        capability.dma_view(),
        Some(dma),
        "the capability must carry the transport descriptor's firmware DMA view"
    );
    assert_eq!(capability.device_type(), virtio_type::RNG);

    drop(capability);
    drop(supplier);
    kdevice::remove_device_managed(transport.device_id()).unwrap();
    crate::driver_registry::virtio::reset_capabilities_for_tests();
    super::virtio_mmio_support::clear();
    unittest::TestResult::Ok
}

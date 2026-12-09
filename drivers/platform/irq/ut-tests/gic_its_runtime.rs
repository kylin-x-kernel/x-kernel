// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::{assert_eq, def_test};

use super::runtime;

#[def_test(serial)]
fn qemu_its_mapc_mapd_and_creadr_advance_on_real_hardware() {
    if runtime::registered() {
        let devid = 1u32;
        runtime::qemu_mapc(0, 0).unwrap();
        let mapc_creadr = runtime::qemu_creadr().expect("CREADR");
        assert_ne!(mapc_creadr, 0);
        assert_eq!(mapc_creadr & 1, 0, "MAPC SYNC completion");
        let event = super::alloc_event_id().expect("event id");
        super::bind(devid, event, 0).expect("MAPD/MAPTI binding");
        let hwirq = 8192 + event as usize;

        assert!(runtime::lpi_flow(hwirq).is_some());
        let desc = kirq::IrqDesc::new(hwirq, kirq::IrqTrigger::Unknown(0))
            .with_controller(kirq::IrqController::Msi)
            .with_domain(kirq::MSI_DOMAIN);
        assert!(matches!(
            super::select_lpi_flow(desc),
            Some(kirq::IrqFlow::Fasteoi(_))
        ));
        assert!(runtime::test_lpi_enabled(hwirq));
        runtime::test_lpi_mask(hwirq);
        assert!(!runtime::test_lpi_enabled(hwirq));
        runtime::test_lpi_unmask(hwirq);
        assert!(runtime::test_lpi_enabled(hwirq));

        let itt_phys = runtime::qemu_itt_phys(devid).expect("ITT slot");
        let entry = runtime::qemu_device_entry(devid).unwrap();
        if entry == 0 {
            khal::kprintln!(
                "ITS: device table unavailable in this QEMU; MAPD table assertion skipped"
            );
        } else {
            assert_eq!(entry & 1, 1, "MAPD valid bit");
            assert_eq!(
                (entry & !1) << 2,
                itt_phys as u64,
                "device table ITT pointer"
            );
        }

        // A second devid must not rebind the same event/LPI.
        assert_eq!(
            super::bind(2, event, 0),
            Err(super::ItsBindingError::EventConflict)
        );
        super::teardown(devid, event).expect("binding teardown");
        let teardown_creadr = runtime::qemu_creadr().expect("CREADR");
        assert_ne!(teardown_creadr, 0);
        assert_eq!(teardown_creadr & 1, 0, "teardown SYNC completion");
        assert!(super::free_event_id(event));
    }
}

#[def_test(serial)]
fn qemu_lpi_unhandled_does_not_retrigger() {
    if runtime::registered() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        runtime::qemu_mapc(0, 0).unwrap();
        let allocation = kirq::alloc_msix(kirq::IrqAffinity::Any).expect("alloc_msix");
        let virq = allocation.virq();
        let event = allocation.message().data();
        super::bind(1, event, 0).expect("binding");
        let desc = kirq::descriptor(virq).expect("published desc");
        assert_eq!(kirq::try_map(desc).expect("try_map"), virq);
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let handler: kirq::Handler = Arc::new(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            kirq::IrqEvent::NOT_HANDLED
        });
        assert!(
            kirq::try_register_with_options(
                virq,
                handler,
                kirq::IrqRegisterOptions::auto_enable(),
            )
            .expect("register")
        );
        let before = runtime::retrigger_count();
        assert!(runtime::test_int(1, event));
        for _ in 0..200_000 {
            if count.load(Ordering::Relaxed) == 1 {
                break;
            }
            core::hint::spin_loop();
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(
            runtime::retrigger_count(),
            before,
            "unhandled MSE must not storm"
        );
        assert!(kirq::free_irq(virq).is_some());
        super::teardown(1, event).expect("teardown");
        assert!(kirq::free_msix(virq));
    }
}

#[def_test(serial)]
fn qemu_lpi_z_retrigger_capability() {
    if runtime::registered() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        runtime::qemu_mapc(0, 0).unwrap();
        let allocation = kirq::alloc_msix(kirq::IrqAffinity::Any).expect("alloc_msix");
        let virq = allocation.virq();
        let event = allocation.message().data();
        super::bind(1, event, 0).expect("binding");
        let hwirq = 8192 + event as usize;
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let handler: kirq::Handler = Arc::new(move |_| {
            observed.fetch_add(1, Ordering::Relaxed);
            kirq::IrqEvent::HANDLED
        });
        assert!(
            kirq::try_register_with_options(
                virq,
                handler,
                kirq::IrqRegisterOptions::auto_enable(),
            )
            .expect("register")
        );
        assert!(runtime::test_lpi_retrigger(hwirq));
        for _ in 0..200_000 {
            if count.load(Ordering::Relaxed) == 1 {
                break;
            }
            core::hint::spin_loop();
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(runtime::retrigger_count(), 1);
        assert!(kirq::free_irq(virq).is_some());
        super::teardown(1, event).expect("teardown");
        assert!(kirq::free_msix(virq));
    }
}

/// Consumer-shape mapping from r3-consumer-call-shape.md §4:
/// alloc(vector count) -> bind(devid, eventid) -> inject -> handler count ->
/// device unregister -> whole-batch release. The `+8192` adjustment is made by
/// the aarch64 backend when it returns Hwirq; the consumer sees only opaque
/// MsiAllocation handles. Single release is a capability test, not this flow.
#[def_test(serial)]
fn formal_alloc_msix_batch_maps_registers_and_releases_as_a_device() {
    if runtime::registered() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        let batch =
            kirq::alloc_msix_batch(2, kirq::IrqAffinity::Any).expect("formal alloc_msix_batch");
        let allocations: alloc::vec::Vec<_> = batch
            .iter()
            .map(|allocation| (allocation.virq(), allocation.message().data()))
            .collect();
        let mut counters = alloc::vec::Vec::new();
        for &(virq, event) in &allocations {
            assert_eq!(kirq::descriptor(virq).unwrap().hwirq, 8192 + event as usize);
            super::bind(2, event, 0).expect("binding");
            let desc = kirq::descriptor(virq).expect("published desc");
            assert_eq!(kirq::try_map(desc).expect("try_map"), virq);
            let count = Arc::new(AtomicUsize::new(0));
            let observed = count.clone();
            let handler: kirq::Handler = Arc::new(move |_| {
                observed.fetch_add(1, Ordering::Relaxed);
                kirq::IrqEvent::HANDLED
            });
            assert!(
                kirq::try_register_with_options(
                    virq,
                    handler,
                    kirq::IrqRegisterOptions::auto_enable(),
                )
                .expect("register")
            );
            counters.push(count);
        }
        for &(_, event) in &allocations {
            assert!(runtime::test_int(2, event));
        }
        for _ in 0..200_000 {
            if counters
                .iter()
                .all(|count| count.load(Ordering::Relaxed) == 1)
            {
                break;
            }
            core::hint::spin_loop();
        }
        for (index, count) in counters.iter().enumerate() {
            assert_eq!(
                count.load(Ordering::Relaxed),
                1,
                "event {index} must reach its own vector"
            );
        }
        for &(virq, _) in &allocations {
            assert!(kirq::free_irq(virq).is_some());
        }
        for &(_, event) in &allocations {
            super::teardown(2, event).expect("binding teardown");
        }
        assert!(kirq::free_msix_batch(batch));
    }
}

#[def_test(serial)]
fn single_msi_release_capability() {
    if runtime::registered() {
        use alloc::sync::Arc;

        let allocation = kirq::alloc_msix(kirq::IrqAffinity::Any).expect("alloc_msix");
        let virq = allocation.virq();
        assert!(kirq::can_free_msix(virq));
        let handler: kirq::Handler = Arc::new(|_| kirq::IrqEvent::HANDLED);
        assert!(
            kirq::try_register_with_options(
                virq,
                handler,
                kirq::IrqRegisterOptions::auto_enable(),
            )
            .expect("register")
        );
        assert!(
            !kirq::can_free_msix(virq),
            "busy vector must not be freeable"
        );
        assert!(kirq::free_irq(virq).is_some());
        assert!(kirq::can_free_msix(virq));
        assert!(kirq::free_msix(virq));
        assert!(!kirq::can_free_msix(virq), "released vector is unknown");
    }
}

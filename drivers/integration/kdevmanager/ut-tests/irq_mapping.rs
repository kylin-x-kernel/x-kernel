// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use driver_base::DriverError;
use driver_os_api::{IrqResource, Virq};
use khal::firmware::devices::FwError;
use pci_base::{
    IrqController, IrqTrigger, PciBusRange, PciConfigWindow, PciHostBridge, PciHostCam,
    PciHostSource, PciIntxKey, PciIntxRoute, PciIntxRouteKind, PciWindows,
};
use unittest::{assert_eq, def_test};

#[def_test]
fn unreadable_firmware_declarations_never_look_like_absent_irqs() {
    for (firmware, expected) in [
        (FwError::InvalidNode, DriverError::InvalidInput),
        (FwError::Missing, DriverError::InvalidInput),
        (FwError::InvalidValue, DriverError::InvalidInput),
        (FwError::BufferTooSmall, DriverError::InvalidInput),
        (FwError::Unsupported, DriverError::Unsupported),
    ] {
        assert_eq!(super::firmware_error_to_driver(firmware), expected);
    }
}

#[def_test]
fn gsi_route_goes_through_map_gsi_not_the_hwirq_path() {
    let seen = core::cell::Cell::new(None);
    let mapped = super::map_pci_legacy_irq(
        PciIntxRoute {
            kind: PciIntxRouteKind::Gsi { gsi: 28 },
            trigger: IrqTrigger::LevelLow,
        },
        |_| panic!("a GSI must not become an IrqRouteDesc hwirq"),
        |gsi, trigger| {
            seen.set(Some((gsi, trigger)));
            Ok(IrqResource::plain(Virq::new(9), trigger))
        },
    )
    .expect("GSI mapping accepted");
    assert_eq!(seen.get(), Some((28, kdevice::IrqTrigger::LevelLow)));
    assert_eq!(mapped.virq().raw(), 9);
}

#[def_test]
fn hwirq_route_keeps_the_irq_route_desc_path() {
    let seen = core::cell::Cell::new(None);
    let mapped = super::map_pci_legacy_irq(
        PciIntxRoute {
            kind: PciIntxRouteKind::Hwirq {
                hwirq: 35,
                controller: IrqController::Gic,
            },
            trigger: IrqTrigger::LevelHigh,
        },
        |route| {
            seen.set(Some(route));
            Ok(IrqResource::plain(Virq::new(7), route.trigger))
        },
        |_, _| panic!("a DT hwirq route must not be resolved as a GSI"),
    )
    .expect("hwirq mapping accepted");
    let route = seen.get().expect("map_irq was called");
    assert_eq!(route.hwirq, 35);
    assert_eq!(route.trigger, kdevice::IrqTrigger::LevelHigh);
    assert_eq!(route.controller, driver_os_api::IrqController::Gic);
    assert_eq!(route.domain, None);
    assert_eq!(mapped.virq().raw(), 7);
}

fn host(source: PciHostSource, hook: Option<pci_base::PciSwizzleIrq>) -> PciHostBridge {
    PciHostBridge {
        host_id: None,
        source,
        cam: PciHostCam::Ecam,
        config: PciConfigWindow { base: 0, size: 0 },
        bus: PciBusRange { start: 0, end: 0 },
        windows: PciWindows::new(),
        swizzle_irq: hook,
    }
}

fn key() -> PciIntxKey {
    PciIntxKey {
        bus: 0,
        device: 1,
        function: 0,
        pin: 1,
    }
}

fn fake_gic_hook(_host: &PciHostBridge, _key: PciIntxKey) -> Option<PciIntxRoute> {
    Some(PciIntxRoute {
        kind: PciIntxRouteKind::Hwirq {
            hwirq: 35,
            controller: IrqController::Gic,
        },
        trigger: IrqTrigger::LevelHigh,
    })
}

#[def_test]
fn installed_swizzle_returns_the_controller_route() {
    let host = host(PciHostSource::DeviceTree, Some(fake_gic_hook));
    assert_eq!(
        super::route_with_hook(&host, key()),
        Some(PciIntxRoute {
            kind: PciIntxRouteKind::Hwirq {
                hwirq: 35,
                controller: IrqController::Gic,
            },
            trigger: IrqTrigger::LevelHigh,
        })
    );
}

#[def_test]
fn missing_swizzle_fails_closed_for_a_device_tree_host() {
    let host = host(PciHostSource::DeviceTree, None);
    assert_eq!(super::route_with_hook(&host, key()), None);
}

#[def_test]
fn acpi_gsi_path_does_not_require_a_gic_swizzle() {
    let host = host(PciHostSource::Acpi, None);
    assert_eq!(super::route_with_hook(&host, key()), None);
    assert_eq!(
        host.source,
        PciHostSource::Acpi,
        "ACPI GSI routing is owned by the _PRT path, not this hook"
    );
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bus discovery backends (execution layer).
//!
//! This module contains concrete discovery implementations and probing glue.
//! Persistent metadata types (`BusId`, `BusTypeId`, `BusInfo`) stay in
//! `drvcore` as part of the shared model layer.

use driver_base::DriverError;
use driver_os_api::{IrqResource, IrqRouteDesc, ResResult};
use drvcore::IrqTrigger;
use khal::firmware::devices::FwError;
#[cfg(any(not(target_arch = "x86_64"), unittest))]
use pci_base::PciHostBridge;
#[cfg(any(not(target_arch = "x86_64"), unittest))]
use pci_base::PciIntxKey;
use pci_base::{PciIntxRoute, PciIntxRouteKind};

#[cfg(target_arch = "x86_64")]
pub(crate) mod acpi_owner;
pub(crate) mod backend;
#[cfg(target_arch = "x86_64")]
mod intx;
mod local_id;
pub(crate) mod manager;
pub(crate) mod pci_backend;
pub(crate) mod pci_support;
pub(crate) mod platform_backend;
pub(crate) mod slot_evidence;

/// Returns the firmware host bridge with the architecture's legacy INTx
/// decoder installed.
///
/// `khal` and ACPI remain pure fillers and return `swizzle_irq: None`. The PCI
/// integration layer owns the discovered bridge value and installs the one
/// controller-side compatibility hook here before any route is resolved.
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn firmware_host() -> Option<PciHostBridge> {
    let host = khal::firmware::devices::pci_host()?;
    #[cfg(target_arch = "aarch64")]
    let host = {
        let mut host = host;
        host.swizzle_irq = Some(gic_legacy_intx);
        host
    };
    #[cfg(target_arch = "riscv64")]
    let host = {
        let mut host = host;
        host.swizzle_irq = Some(plic_legacy_intx);
        host
    };
    #[cfg(target_arch = "loongarch64")]
    let host = {
        let mut host = host;
        host.swizzle_irq = Some(loong_legacy_intx);
        host
    };
    if host.source == pci_base::PciHostSource::DeviceTree && host.swizzle_irq.is_none() {
        log::warn!("PCI INTx unavailable: no controller swizzle hook for this device-tree host");
    }
    Some(host)
}

/// aarch64-only legacy GIC swizzle hook.
///
/// Compatibility is decided here, per key, so the injection path has no second
/// controller-selection authority.
#[cfg(target_arch = "aarch64")]
fn gic_legacy_intx(_host: &PciHostBridge, key: PciIntxKey) -> Option<PciIntxRoute> {
    let spec =
        khal::firmware::devices::pci_legacy_spec(key.bus, key.device, key.function, key.pin)?;
    let root = khal::firmware::fwnode_root()?;
    let controller = root
        .descendants()
        .find(|node| node.id() == spec.controller)?;
    if !irq_driver::gic::is_gic_compatible(controller) {
        return None;
    }
    let hardware = irq_driver::gic::GicXlate::decode_legacy_cells(spec.cells()).ok()?;
    Some(PciIntxRoute {
        kind: PciIntxRouteKind::Hwirq {
            hwirq: hardware.hwirq,
            controller: driver_os_api::IrqController::Gic,
        },
        trigger: hardware.trigger,
    })
}

/// riscv64 legacy PLIC swizzle hook.
#[cfg(target_arch = "riscv64")]
fn plic_legacy_intx(_host: &PciHostBridge, key: PciIntxKey) -> Option<PciIntxRoute> {
    let spec =
        khal::firmware::devices::pci_legacy_spec(key.bus, key.device, key.function, key.pin)?;
    let root = khal::firmware::fwnode_root()?;
    let controller = root
        .descendants()
        .find(|node| node.id() == spec.controller)?;
    if !irq_driver::riscv::is_plic_compatible(controller) {
        return None;
    }
    Some(PciIntxRoute {
        kind: PciIntxRouteKind::Hwirq {
            hwirq: *spec.cells().first()? as usize,
            controller: driver_os_api::IrqController::Plic,
        },
        trigger: driver_os_api::IrqTrigger::Unknown(0),
    })
}

/// loongarch64 legacy PCH PIC fallback, preserving the QEMU virt range.
#[cfg(target_arch = "loongarch64")]
fn loong_legacy_intx(_host: &PciHostBridge, key: PciIntxKey) -> Option<PciIntxRoute> {
    // The PCH PIC range is a platform-static mapping, not a controller-cell
    // decoder. Require a matching firmware interrupt-map entry before using
    // it, so an un-routed BDF still fails closed.
    let _spec =
        khal::firmware::devices::pci_legacy_spec(key.bus, key.device, key.function, key.pin)?;
    Some(PciIntxRoute {
        kind: PciIntxRouteKind::Hwirq {
            hwirq: 0x10 + usize::from(key.device & 3),
            controller: driver_os_api::IrqController::LoongArchExtioi,
        },
        trigger: driver_os_api::IrqTrigger::LevelHigh,
    })
}

/// Resolves a route through the bridge's installed hook, failing closed when
/// no decoder was installed.
#[cfg(unittest)]
pub(crate) fn route_with_hook(host: &PciHostBridge, key: PciIntxKey) -> Option<PciIntxRoute> {
    host.swizzle_irq?(host, key)
}

/// Map a PCI legacy INTx route.
///
/// The route kind decides the provider entry point: an ACPI GSI is resolved by
/// the platform through `map_gsi`, while a DT compatibility route keeps the
/// controller-local `IrqRouteDesc`/`map_irq` path. New firmware paths must use
/// `IrqOp::map_fw_irq`, which preserves the controller node and full binding
/// cells.
fn map_pci_legacy_irq(
    route: PciIntxRoute,
    map_irq: impl FnOnce(IrqRouteDesc) -> ResResult<IrqResource>,
    map_gsi: impl FnOnce(u32, IrqTrigger) -> ResResult<IrqResource>,
) -> ResResult<IrqResource> {
    match route.kind {
        PciIntxRouteKind::Gsi { gsi } => map_gsi(gsi, route.trigger),
        PciIntxRouteKind::Hwirq { hwirq, controller } => map_irq(IrqRouteDesc {
            hwirq,
            trigger: route.trigger,
            controller,
            domain: None,
        }),
    }
}

/// A firmware declaration that could not even be read is a device-description
/// error, not "no interrupt": callers must not fall back to polling or to a
/// raw firmware number.
fn firmware_error_to_driver(error: FwError) -> DriverError {
    match error {
        FwError::Unsupported => DriverError::Unsupported,
        FwError::InvalidNode
        | FwError::Missing
        | FwError::InvalidValue
        | FwError::BufferTooSmall => DriverError::InvalidInput,
    }
}

unittest::path_mod_test!(tests_irq_mapping, "../../ut-tests/irq_mapping.rs");

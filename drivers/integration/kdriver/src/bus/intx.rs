// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PCI legacy INTx route resolution for x86.
//!
//! This is the PCI integration seam: it reads the Interrupt Pin register, asks
//! [`acpi_owner`] for the published firmware route, and maps that route
//! through the resource provider. It returns either the mapped resource or a
//! driver-neutral discovery status. Firmware-specific failures are logged here
//! and never escape as ACPI types.

use driver_os_api::{IrqOp, IrqResource, IrqTrigger};
use kdevice::{DiscoveryOrigin, IntxRouteStatus};
use pci::{DeviceFunction, PciConfigAccess};

use super::{acpi_owner, map_pci_legacy_irq};

/// Resolves one function's legacy INTx route.
///
/// `Ok(resource)` is a mapped IRQ, `Err(NotConnected)` means the device or
/// firmware explicitly reports no legacy interrupt, and `Err(Failed)` means
/// the route could not be read, queried, or mapped. The failure detail is
/// logged here; the caller stores the neutral status with the device.
pub(super) fn resolve(
    config: &PciConfigAccess,
    bdf: DeviceFunction,
    origin: DiscoveryOrigin,
) -> Result<IrqResource, IntxRouteStatus> {
    let pin = match pci::interrupt_pin(config, bdf) {
        Ok(pin) => pin,
        Err(error) => {
            log::warn!("PCI {bdf:?}: Interrupt Pin read failed: {error:?}");
            return Err(IntxRouteStatus::Failed);
        }
    };
    if pin == 0 || pin == 0xff {
        return Err(IntxRouteStatus::NotConnected);
    }
    if origin != DiscoveryOrigin::Acpi {
        // i440fx / emulator `ranchu` machines reach PCI config through port-I/O
        // and have no ACPI _PRT or DT interrupt-map. The BIOS programs the
        // Interrupt Line register (0x3C) with the GSI it routed the pin to, so
        // use that as the legacy INTx route (PCI INTx is active-low level).
        if origin == DiscoveryOrigin::PlatformStatic {
            const INTERRUPT_LINE_OFFSET: u16 = 0x3c;
            let line = (config.read_word(bdf, INTERRUPT_LINE_OFFSET) & 0xff) as u8;
            if line != 0 && line != 0xff {
                let provider = crate::resource::resource_provider();
                return provider
                    .map_gsi(u32::from(line), IrqTrigger::LevelLow)
                    .map_err(|error| {
                        log::warn!(
                            "PCI {bdf:?}: static INTx line {line} mapping failed: {error:?}"
                        );
                        IntxRouteStatus::Failed
                    });
            }
        }
        log::warn!("PCI {bdf:?}: INTx pin {pin} present but routing origin is {origin:?}");
        return Err(IntxRouteStatus::Failed);
    }

    let route = match acpi_owner::route(bdf, pin) {
        Ok(Some(route)) => route,
        Ok(None) => return Err(IntxRouteStatus::NotConnected),
        Err(error) => {
            log::warn!("PCI {bdf:?}: INTx route lookup failed: {error:?}");
            return Err(IntxRouteStatus::Failed);
        }
    };

    let provider = crate::resource::resource_provider();
    match map_pci_legacy_irq(
        route,
        |route| provider.map_irq(route),
        |gsi, trigger| provider.map_gsi(gsi, trigger),
    ) {
        Ok(irq) => Ok(irq),
        Err(error) => {
            log::warn!("PCI {bdf:?}: INTx mapping failed: {error:?}");
            Err(IntxRouteStatus::Failed)
        }
    }
}

unittest::path_mod_test!(pci_intx_unittest, "../../ut-tests/pci_intx_unittest.rs");

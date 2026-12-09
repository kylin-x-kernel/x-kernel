// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PCI-side activation for virtio endpoints (ECAM bridge dependency, INTx
//! arming, and the shared INTx mask helper).

use driver_base::{DeviceKind, DriverError, DriverResult};
use kdevice::{BusTypeId, DeviceLocation, DeviceObject};

#[cfg(feature = "virtio-input")]
use super::input;
use super::{VirtioBindingData, activate_mmio::activate_virtio_mmio, dispatch_virtio_try_new};
pub(super) fn activate_virtio_device(
    ctx: &kdevice::ProbeContext<'_>,
    bus_type: BusTypeId,
    device_kind: DeviceKind,
    vtype: u32,
) -> DriverResult<VirtioBindingData> {
    if bus_type == BusTypeId::PCI {
        activate_virtio_pci(ctx, device_kind)
    } else if bus_type == BusTypeId::PLATFORM {
        activate_virtio_mmio(ctx, device_kind, vtype)
    } else {
        log::warn!(
            "virtio {device_kind:?} at {:?}: unsupported bus type {}",
            ctx.device().location(),
            bus_type.name()
        );
        Err(DriverError::Unsupported)
    }
}

fn activate_virtio_pci(
    ctx: &kdevice::ProbeContext<'_>,
    device_kind: DeviceKind,
) -> DriverResult<VirtioBindingData> {
    use pci::{DeviceFunction, PciBus};

    let device = ctx.device();
    let (segment, bus_nr, dev_nr, function) = match device.location() {
        DeviceLocation::Pci {
            segment,
            bus,
            device,
            function,
        } => (segment, bus, device, function),
        _ => return Err(DriverError::InvalidInput),
    };

    let _ = segment; // segment 0 only for now

    // ECAM access is a real dependency on the PCI host bridge: the endpoint
    // must not probe while the bridge is exiting and must be unbound first if
    // the bridge is removed.
    if let Some(bridge) = ctx.parent_supplier() {
        match ctx.add_dependency(bridge)? {
            kdevice::DependencyResult::Ready => {}
            kdevice::DependencyResult::Waiting => return Err(DriverError::Deferred),
        }
    }

    // Re-open the bus to get a `PciRoot` for `probe_pci_device`. The ECAM
    // mapping is idempotent (`memspace::iomap_device` returns the cached
    // mapping) and `configure_pci_device_if_needed` is a no-op because BAR
    // configuration was already performed during PCI bus discovery.
    let mut pci_bus = PciBus::new(crate::bus::pci_support::pci_cam_kind()).map_err(|err| {
        log::warn!("virtio PCI activate: PciBus::new failed: {:?}", err);
        DriverError::Io
    })?;
    let bdf = DeviceFunction {
        bus: bus_nr,
        device: dev_nr,
        function,
    };

    let (root, config) = pci_bus.parts_mut();
    crate::bus::pci_support::configure_pci_device_if_needed(root, bdf)?;
    let dev_info = root
        .enumerate_bus(bus_nr)
        .find(|(b, _)| *b == bdf)
        .map(|(_, info)| info)
        .ok_or(DriverError::BadState)?;

    let intx = device.first_irq();
    #[cfg(not(target_arch = "x86_64"))]
    let intx_host = crate::bus::firmware_host();

    let probed = virtio::probe_pci_device::<super::glue::VirtIoHalImpl, pci::MmioCam<'static>>(
        root,
        bdf,
        &dev_info,
        config,
        intx,
        #[cfg(not(target_arch = "x86_64"))]
        intx_host.as_ref(),
        crate::resource::resource_provider(),
    );

    // Only an explicit "no interrupt" probe result is related to this
    // device's INTx discovery status. A transport failure stays a transport
    // failure even when the device also has no routed interrupt.
    let (ty, transport, irq) = match probed {
        Ok(probed) => probed,
        Err(virtio::PciProbeError::NotVirtio) => return Err(DriverError::Unsupported),
        Err(virtio::PciProbeError::Transport) => return Err(DriverError::Io),
        Err(virtio::PciProbeError::NoInterrupt) => {
            return Err(no_interrupt_error(device.as_ref(), device_kind));
        }
    };

    if ty != device_kind {
        return Err(DriverError::Unsupported);
    }

    #[cfg(feature = "virtio-gpu")]
    if device_kind == DeviceKind::Display {
        return super::gpu::activate(ctx, transport, Some(irq), Some((config, bdf)))
            .map(|_| VirtioBindingData::NoPrivateState);
    }
    #[cfg(feature = "virtio-pvclock")]
    if device_kind == DeviceKind::Clock {
        return super::pvclock::activate(ctx, transport, irq, config, bdf)
            .map(|()| VirtioBindingData::NoPrivateState);
    }
    #[cfg(feature = "virtio-input")]
    if device_kind == DeviceKind::Input {
        return input::activate_pci(ctx, transport, irq, config, bdf)
            .map(|_| VirtioBindingData::NoPrivateState);
    }

    #[cfg(feature = "virtio-socket")]
    if device_kind == DeviceKind::Vsock {
        return super::vsock::activate_pci(ctx, transport, irq, config, bdf)
            .map(|_| VirtioBindingData::NoPrivateState);
    }

    #[cfg(feature = "virtio-net")]
    if device_kind == DeviceKind::Net {
        let config_irq = transport.config_irq();
        // c8 (xreview Ldd04039): under MSI-X the queue vector fires with
        // queue meaning and the shared ISR register is invalid (§2.1.2) —
        // the shell shim must dispatch directly instead of gating on it.
        let delivery = if transport.msix_active() {
            virtio::ops_shell::InterruptDelivery::DirectScan
        } else {
            virtio::ops_shell::InterruptDelivery::SharedIsrFanout
        };
        kclass::publish_net(
            ctx,
            super::glue::VirtIoNet::try_new_with_config_irq(
                transport,
                Some(irq),
                config_irq,
                ctx.device().dma(),
                delivery,
            )?,
        )?;
        return Ok(VirtioBindingData::NoPrivateState);
    }

    dispatch_virtio_try_new(ctx, device_kind, transport, Some(irq), ctx.device().dma())
}

/// Arm this function after its handler is live. LIFO cleanup masks just the
/// function before its shared IRQ action is removed.
#[cfg(any(
    feature = "virtio-gpu",
    feature = "virtio-input",
    feature = "virtio-pvclock",
    feature = "virtio-socket"
))]
pub(super) fn arm_pci_intx(
    ctx: &kdevice::ProbeContext<'_>,
    config: &mut pci::PciConfigAccess,
    bdf: pci::DeviceFunction,
) -> DriverResult<()> {
    let mut cleanup_config = *config;
    ctx.add_cleanup(move || set_pci_intx_disabled(&mut cleanup_config, bdf, true))?;
    set_pci_intx_disabled(config, bdf, false);
    Ok(())
}

/// Converts an explicit `NoInterrupt` probe result into an activation error.
///
/// The discovery status stored on the device is driver-neutral; this policy
/// layer is the only place that relates it to the activation failure. The
/// detailed firmware error was logged by the PCI INTx resolver.
fn no_interrupt_error(device: &DeviceObject, device_kind: DeviceKind) -> DriverError {
    #[cfg(target_arch = "x86_64")]
    {
        match device.intx_route() {
            Some(kdevice::IntxRouteStatus::NotConnected) => {
                log::warn!(
                    "virtio {device_kind:?} at {:?}: no interrupt and firmware reports no INTx \
                     connection",
                    device.location()
                );
                DriverError::Unsupported
            }
            Some(kdevice::IntxRouteStatus::Failed) => {
                log::error!(
                    "virtio {device_kind:?} at {:?}: no interrupt and INTx route resolution failed",
                    device.location()
                );
                DriverError::Io
            }
            Some(kdevice::IntxRouteStatus::Routed) => {
                log::error!(
                    "virtio {device_kind:?} at {:?}: no interrupt despite a routed INTx resource",
                    device.location()
                );
                DriverError::Io
            }
            None => {
                log::warn!(
                    "virtio {device_kind:?} at {:?}: no interrupt and no INTx discovery result",
                    device.location()
                );
                DriverError::Io
            }
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        log::warn!(
            "virtio {device_kind:?} at {:?}: no interrupt available",
            device.location()
        );
        DriverError::BadState
    }
}

/// Masks or unmasks legacy INTx delivery for one PCI function.
///
/// A transport that has reached `DRIVER_OK` may assert its level-triggered
/// line at any time. Activation that installs the interrupt owner later masks
/// INTx first and unmasks it only once the action is registered, so a shared
/// line never sees an unrouted assertion.
///
/// Every caller belongs to a device kind that installs its interrupt owner
/// late, so a configuration that enables `virtio` but none of those kinds —
/// virtcca enables virtio without display or input — has no user of this.
///
/// Only the device kinds that mask INTx at probe and unmask it after
/// registering their handler call this. A configuration with `virtio` but
/// none of them (virtcca enables virtio without display or input) has no
/// caller, so the definition is expected to be dead there. `unittest` alone is
/// not a caller either: the input test module that names it is gated on
/// `virtio-input` as well.
#[cfg_attr(
    not(any(
        feature = "virtio-gpu",
        feature = "virtio-input",
        feature = "virtio-pvclock",
        feature = "virtio-socket"
    )),
    expect(
        dead_code,
        reason = "CG-024-lint-exceptions: dead_code: probe-time INTx masking is shared by every \
                  device kind that installs its interrupt owner late; a virtio configuration may \
                  disable all late INTx registrations (as virtcca does), leaving the helper \
                  unused. It is used as soon as any of those kinds is enabled, including \
                  configurations with a display, input, pvclock, or socket device"
    )
)]
pub(super) fn set_pci_intx_disabled(
    config: &mut pci::PciConfigAccess,
    bdf: pci::DeviceFunction,
    is_disabled: bool,
) {
    const INTERRUPT_DISABLE: u16 = 1 << 10;
    const STATUS_COMMAND_OFFSET: u16 = 0x04;

    let status_command = config.read_word(bdf, STATUS_COMMAND_OFFSET);
    let command = if is_disabled {
        status_command as u16 | INTERRUPT_DISABLE
    } else {
        status_command as u16 & !INTERRUPT_DISABLE
    };
    // Status has write-one-to-clear bits in the same 32-bit word. Only write
    // the Command halfword so a pending Status bit is not cleared here.
    config.write_halfword(bdf, STATUS_COMMAND_OFFSET, command);
}

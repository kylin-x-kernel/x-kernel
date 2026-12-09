// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VirtIO vsock activation: devm IRQ ownership, PCI INTx arming, and the
//! no-IRQ polling fallback.
//!
//! IRQ-backed activation owns a strict order: construct the device, register
//! its hard-IRQ handler through devm, arm PCI INTx (which unmasks the line),
//! and only then publish the class device. Every step failing after the
//! previous one rolls back through the binding's LIFO cleanup batch, which
//! masks INTx before the shared IRQ action is released.

use alloc::boxed::Box;

use driver_base::DriverResult;
use driver_os_api::IrqResource;
use kdevice::ProbeContext;
use virtio::Transport;

use super::activate_pci::arm_pci_intx;
use crate::resource::DeviceResourceExt;

/// HAL used by vsock activation: the counting wrapper in unit-test builds, the
/// production HAL otherwise.
///
/// The counting wrapper forwards every operation unchanged, so activation
/// semantics are identical either way; unit-test dispatch always routes VSOCK
/// through it so claim/DMA scenarios can attribute buffer traffic.
#[cfg(not(unittest))]
type ActivationHal = super::glue::VirtIoHalImpl;
#[cfg(unittest)]
type ActivationHal = super::virtio_mmio_support::CountingVirtIoHal;

/// PCI activation: construct, register the IRQ handler, arm INTx, publish.
pub(super) fn activate_pci<T: Transport + 'static>(
    ctx: &ProbeContext<'_>,
    transport: T,
    irq: IrqResource,
    config: &mut pci::PciConfigAccess,
    bdf: pci::DeviceFunction,
) -> DriverResult<()> {
    activate::<ActivationHal, T>(ctx, transport, irq, Some((config, bdf)))
}

/// MMIO activation: IRQ-backed when the transport capability carries an IRQ,
/// otherwise the polling fallback.
pub(super) fn activate_mmio<T: Transport + 'static>(
    ctx: &ProbeContext<'_>,
    transport: T,
    irq: Option<IrqResource>,
) -> DriverResult<()> {
    match irq {
        Some(irq) => activate::<ActivationHal, T>(ctx, transport, irq, None),
        None => activate_polled::<ActivationHal, T>(ctx, transport),
    }
}

/// IRQ-backed activation: the interrupt-driven path, mirroring the plain
/// `activate` naming of the other virtio device kinds.
///
/// Ordering contract:
/// 1. construct the IRQ-backed device;
/// 2. register the hard-IRQ handler through devm, so the handler is live
///    before the line can fire;
/// 3. arm PCI INTx, whose LIFO cleanup masks the line before the devm IRQ
///    action release;
/// 4. publish the class device.
fn activate<H: virtio::VirtIoHal + 'static, T: Transport + 'static>(
    ctx: &ProbeContext<'_>,
    transport: T,
    irq: IrqResource,
    pci_intx: Option<(&mut pci::PciConfigAccess, pci::DeviceFunction)>,
) -> DriverResult<()> {
    let device = virtio::VirtIoVsockDev::<H, T>::try_new_with_irq(transport, irq)?;
    let handler = device.irq_handler()?;
    ctx.devm_request_irq(irq, handler)?;
    // The handler is live: unmask INTx. `arm_pci_intx` registers the mask
    // cleanup after devm registered the IRQ action release, so the LIFO drain
    // masks the line before the action is removed.
    if let Some((config, bdf)) = pci_intx {
        arm_pci_intx(ctx, config, bdf)?;
    }
    kclass::publish_vsock(ctx, Box::new(device)).map(drop)
}

/// Activation without an interrupt: the device is published with no handler
/// registered; consumers keep polling it.
fn activate_polled<H: virtio::VirtIoHal + 'static, T: Transport + 'static>(
    ctx: &ProbeContext<'_>,
    transport: T,
) -> DriverResult<()> {
    let device = virtio::VirtIoVsockDev::<H, T>::try_new(transport)?;
    kclass::publish_vsock(ctx, Box::new(device)).map(drop)
}

unittest::path_mod_test!(
    virtio_vsock_unittest,
    "../../../ut-tests/virtio_vsock_unittest.rs"
);

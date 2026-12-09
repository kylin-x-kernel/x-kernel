// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! MMIO function activation and class dispatch (design §2.1/§3/§5.1).
//!
//! The function-side probe path: dependency edge first, capability type
//! check second (fail-closed), then construction of the concrete device
//! over a transport lease. PCI activation stays in `mod.rs` until its own
//! extraction step.

use driver_base::{DeviceKind, DriverError, DriverResult};
use driver_os_api::{DmaInfo, IrqResource};

use super::{VirtioBindingData, capability::capability_for_supplier};
/// Activate a platform VirtIO function through its transport's capability.
///
/// A function descriptor is constructed without MMIO resources: every register
/// access goes through the transport-owned [`TransportLease`] after the
/// dependency edge reaches Ready. The type check happens against the
/// capability's recorded device type, so a wrong candidate never opens the
/// transport (whose `Drop` resets the device) and never touches registers.
///
/// Fail-closed contract: a function descriptor that still carries an MMIO
/// resource would let the probe claim the transport range directly, bypassing
/// the transport/function split. That is an invariant violation, never a
/// production state, so it returns `BadState` instead of mapping anything.
pub(super) fn activate_virtio_mmio(
    ctx: &kdevice::ProbeContext<'_>,
    device_kind: DeviceKind,
    vtype: u32,
) -> DriverResult<VirtioBindingData> {
    let device = ctx.device();
    if device.first_mmio().is_some() {
        log::warn!(
            "virtio {device_kind:?} at {:?}: function descriptor carries MMIO; refusing to claim \
             the transport range directly",
            device.location()
        );
        return Err(DriverError::BadState);
    }
    let supplier = ctx.parent_supplier().ok_or(DriverError::InvalidInput)?;
    match ctx.add_dependency(supplier.clone())? {
        kdevice::DependencyResult::Ready => {}
        kdevice::DependencyResult::Waiting => return Err(DriverError::Deferred),
    }
    // A `Ready` edge means the transport is bound, and transport bind inserts
    // the capability before returning, so a miss here is an invariant
    // violation, not a retry condition. Reporting `Deferred` would launder the
    // violation into unbounded requeue (the M1 contract forbids it): fail
    // closed with `BadState` per design §6.1.
    let capability = capability_for_supplier(&supplier).ok_or(DriverError::BadState)?;
    if capability.device_type() != vtype {
        log::debug!(
            "virtio {device_kind:?} at {:?}: transport capability type {} is not virtio type \
             {vtype}",
            device.location(),
            capability.device_type()
        );
        return Err(DriverError::Unsupported);
    }
    dispatch_virtio_try_new(
        ctx,
        device_kind,
        capability.lease(),
        capability.irq(),
        capability.dma_view(),
    )
}

/// `dma_view` carries the resolved firmware DMA window for the function:
/// MMIO functions receive it from the transport capability (their own
/// descriptor holds no resources), PCI endpoints from their own descriptor.
#[cfg_attr(
    not(any(
        feature = "virtio-net",
        feature = "virtio-blk",
        feature = "virtio-9p",
        feature = "virtio-rng"
    )),
    expect(
        unused_variables,
        reason = "CG-024-lint-exceptions: dma_view is consumed by the net/blk/9p/rng dispatch \
                  arms; the hit exists only in configurations without any of them"
    )
)]
pub(super) fn dispatch_virtio_try_new<T: virtio::Transport + Send + 'static>(
    ctx: &kdevice::ProbeContext<'_>,
    kind: DeviceKind,
    transport: T,
    irq: Option<IrqResource>,
    dma_view: Option<DmaInfo>,
) -> DriverResult<VirtioBindingData> {
    match kind {
        #[cfg(feature = "virtio-net")]
        DeviceKind::Net => {
            use super::glue::VirtIoNet;
            kclass::publish_net(ctx, VirtIoNet::try_new(transport, irq, dma_view)?)?;
            Ok(VirtioBindingData::NoPrivateState)
        }
        #[cfg(feature = "virtio-blk")]
        DeviceKind::Block => {
            super::block::activate(ctx, transport, irq, dma_view).map(VirtioBindingData::Block)
        }
        #[cfg(feature = "virtio-gpu")]
        DeviceKind::Display => {
            super::gpu::activate(ctx, transport, irq, None)?;
            Ok(VirtioBindingData::NoPrivateState)
        }
        #[cfg(feature = "virtio-input")]
        DeviceKind::Input => {
            super::input::activate_mmio(ctx, transport, irq)?;
            Ok(VirtioBindingData::NoPrivateState)
        }
        #[cfg(feature = "virtio-socket")]
        DeviceKind::Vsock => {
            super::vsock::activate_mmio(ctx, transport, irq)?;
            Ok(VirtioBindingData::NoPrivateState)
        }
        #[cfg(feature = "virtio-9p")]
        DeviceKind::Fs9p => {
            use super::glue::VirtIo9p;
            kclass::publish_virtio_9p(ctx, VirtIo9p::try_new(transport, irq, dma_view)?)?;
            Ok(VirtioBindingData::NoPrivateState)
        }
        #[cfg(feature = "virtio-rng")]
        DeviceKind::Hwrng => {
            // MS-H-1a: one path, one failure mode. A view that can drive the
            // device-scoped backend publishes; anything else (no view, or an
            // identity view the backend rejects as non-coherent) refuses the
            // load by name — matching the net/blk/9p arms. The classifier
            // errors on a non-identity window (unmodeled translation) before
            // any of this. The retired no-view special-casing helper (the
            // round-2 regression pin) is subsumed: EVERY function kind now
            // refuses the same way, and dma_view keeps exactly one consumer.
            let provider = crate::resource::resource_provider();
            let completion = crate::rng_completion::new_rng_completion();
            match super::device_ops::dma_backend_or_degrade(dma_view)? {
                Some(backend) => {
                    let ops = <virtio::ops_shell::OpsShell<
                        _,
                        super::glue::VirtIoHalImpl,
                        virtio::DeviceDmaBackend,
                        { super::device_ops::RNG_QUEUE_DEPTH },
                    >>::new(transport, irq, backend, provider);
                    let device = virtio::VirtIoRngDev::try_new(ops, completion)?;
                    kclass::publish_hwrng(ctx, device)?;
                }
                None => {
                    log::error!(
                        "virtio-rng: refusing load — no drivable DMA view (missing or \
                         non-coherent)"
                    );
                    return Err(DriverError::Unsupported);
                }
            }
            Ok(VirtioBindingData::NoPrivateState)
        }
        _ => Err(DriverError::Unsupported),
    }
}

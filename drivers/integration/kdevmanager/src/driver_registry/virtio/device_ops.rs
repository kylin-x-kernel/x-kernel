// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Platform services for the shared `virtio::ops_shell::OpsShell`.
//!
//! The queue/IRQ handshake implementation lives in the device crate
//! (`virtio::ops_shell`) so feature-driver unit tests exercise the SAME code
//! as production (equivalence pins, design §9). This file adapts the one
//! platform service the seam must not name (design §purity gate): the DMA
//! capability built from the transport descriptor's firmware view
//! (identity-window restriction, same contract the retired glue RNG branch
//! documented). Constructor call sites live in the activate dispatch arms.

use alloc::sync::Arc;

use driver_base::DriverError;
use driver_os_api::{DeviceDma, DmaInfo, ResError};
use driver_os_api_xkernel::XKernelDeviceDma;

/// net historical depth (pre-c4 kdevmanager passed QS=64; c4 keeps the value
/// so this knife changes shape, not depth behavior).
#[cfg(feature = "virtio-net")]
pub(crate) const NET_QUEUE_DEPTH: usize = 64;

/// rng golden depth (vendor device/rng.rs QUEUE_SIZE=8).
#[cfg(feature = "virtio-rng")]
pub(crate) const RNG_QUEUE_DEPTH: usize = 8;
/// blk golden depth, re-exported for the shell monomorph (the device
/// crate owns the value: virtio::BLK_QUEUE_SIZE, vendor device/blk.rs:13).
#[cfg(feature = "virtio-blk")]
pub(crate) const BLK_QUEUE_SIZE: u16 = virtio::BLK_QUEUE_SIZE;

/// Classify an optional resolved DMA view for the consumer arms.
///
/// - `Ok(Some(backend))`: a usable identity view drove the device-scoped
///   coherent backend — the normal production path.
/// - `Ok(None)`: no view, or an identity view the backend refuses because the
///   endpoint is non-coherent. There is no fallback backend anymore: the
///   consumer REFUSES the load by name (MS-H-1a). The legacy silent-degrade
///   arm programmed devices with global bus addresses and no cache
///   maintenance — a corruption path on unproven platforms, so a firmware-
///   silent device now stays unclaimed until its DT declaration or a
///   board-proven platform default makes the view drivable.
/// - `Err`: a non-identity window means an unmodeled address translation. It
///   fails the probe at the gate rather than DMA'ing to untranslated global
///   addresses (data corruption, never a slow path).
///
/// Every virtio consumer arm routes through this so the refuse decision is one
/// tested rule, not four ad-hoc `match`es that can drift.
pub(crate) fn dma_backend_or_degrade(
    view: Option<DmaInfo>,
) -> Result<Option<virtio::DeviceDmaBackend>, DriverError> {
    let Some(view) = view else {
        return Ok(None);
    };
    match dma_backend_from_view(Some(view)) {
        Ok(backend) => Ok(Some(backend)),
        Err(_) if view.window().is_identity() => Ok(None),
        Err(err) => Err(err),
    }
}

fn map_dma_config_error(error: ResError) -> DriverError {
    match error {
        ResError::InvalidResource => DriverError::InvalidInput,
        ResError::Unsupported => DriverError::Unsupported,
        ResError::NoMemory => DriverError::NoMemory,
        ResError::Busy | ResError::AlreadyExists => DriverError::ResourceBusy,
        ResError::BadState
        | ResError::NotFound
        | ResError::MappingFailed
        | ResError::Io
        | ResError::Interrupted => DriverError::Io,
    }
}

/// Builds the device-scoped DMA backend from the transport capability's
/// firmware view. Identity-window only: this wiring cannot pin the
/// negotiated DMA mode nor program IOMMU-aware translation (the same
/// consumer restriction the glue RNG branch documents).
pub(crate) fn dma_backend_from_view(
    view: Option<DmaInfo>,
) -> Result<virtio::DeviceDmaBackend, DriverError> {
    let info = view.ok_or(DriverError::Unsupported)?;
    if !info.window().is_identity() {
        return Err(DriverError::Unsupported);
    }
    let capability: Arc<dyn DeviceDma> =
        Arc::new(XKernelDeviceDma::new(info).map_err(map_dma_config_error)?);
    // SAFETY: streaming map/unmap run under the feature driver's request
    // lock (IRQ-safe, non-sleeping); coherent ring allocation happens in
    // sleepable probe context; coherent release is a task-context duty
    // executed by del_vqs before the capability drops.
    Ok(unsafe { virtio::DeviceDmaBackend::new(capability) })
}

unittest::path_mod_test!(
    virtio_device_ops_unittest,
    "../../../ut-tests/virtio_device_ops_unittest.rs"
);

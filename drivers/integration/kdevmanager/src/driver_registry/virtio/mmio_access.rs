// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! MMIO transport access for virtio-mmio devices: the register core, the
//! mapping/claim guard, and the consumer-side lease.
//!
//! The unsafe touchpoint surface (M3-④ security-boundary owner): everything
//! here either maps memory, claims a range, or reads/writes transport
//! registers. Capability-table lifecycle (provider side) lives in
//! `capability.rs`; register access through a lease holds only the
//! `SpinNoIrq` core for a single register operation (design §6 lock order).

use alloc::sync::Arc;

use driver_base::{DriverError, DriverResult};
use driver_os_api::MmioClaim;
use zerocopy::{FromBytes, Immutable, IntoBytes};
pub(super) fn mmio_error(error: virtio::MmioError) -> DriverError {
    match error {
        virtio::MmioError::MmioRegionTooSmall | virtio::MmioError::Misaligned => {
            DriverError::InvalidInput
        }
        _ => DriverError::Io,
    }
}

/// One reference to an MMIO mapping obtained from [`crate::iomap_mmio`],
/// together with the exclusive claim on the mapped physical range.
///
/// [`crate::iomap_mmio`] takes a reference on every call, including cached
/// hits, so the probe owns exactly this reference. The successful transport
/// owns this guard, which makes the release happen after the transport's last
/// register access and its `Drop` reset; failed probes drop it on return.
/// The claim is released after `iounmap` because fields drop in declaration
/// order after this type's `Drop` body.
pub(super) struct MmioMapping {
    vaddr: memaddr::VirtAddr,
    _claim: MmioClaim,
}

impl MmioMapping {
    pub(super) fn new(vaddr: memaddr::VirtAddr, claim: MmioClaim) -> Self {
        Self {
            vaddr,
            _claim: claim,
        }
    }
}

impl Drop for MmioMapping {
    fn drop(&mut self) {
        let _ = memspace::iounmap(self.vaddr);
    }
}

#[cfg(feature = "virtio")]
pub(super) enum MmioTransportCore {
    Real(virtio::OwnedMmioTransport<MmioMapping>),
    #[cfg(unittest)]
    Fixture(super::virtio_mmio_support::FixtureTransport),
}

#[cfg(feature = "virtio")]
impl virtio::Transport for MmioTransportCore {
    fn device_type(&self) -> virtio::DeviceType {
        match self {
            Self::Real(t) => t.device_type(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.device_type(),
        }
    }

    fn read_device_features(&mut self) -> u64 {
        match self {
            Self::Real(t) => t.read_device_features(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.read_device_features(),
        }
    }

    fn write_driver_features(&mut self, f: u64) {
        match self {
            Self::Real(t) => t.write_driver_features(f),
            #[cfg(unittest)]
            Self::Fixture(t) => t.write_driver_features(f),
        }
    }

    fn max_queue_size(&mut self, q: u16) -> u32 {
        match self {
            Self::Real(t) => t.max_queue_size(q),
            #[cfg(unittest)]
            Self::Fixture(t) => t.max_queue_size(q),
        }
    }

    fn notify(&mut self, q: u16) {
        match self {
            Self::Real(t) => t.notify(q),
            #[cfg(unittest)]
            Self::Fixture(t) => t.notify(q),
        }
    }

    fn get_status(&self) -> virtio::DeviceStatus {
        match self {
            Self::Real(t) => t.get_status(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.get_status(),
        }
    }

    fn set_status(&mut self, s: virtio::DeviceStatus) {
        match self {
            Self::Real(t) => t.set_status(s),
            #[cfg(unittest)]
            Self::Fixture(t) => t.set_status(s),
        }
    }

    fn set_guest_page_size(&mut self, s: u32) {
        match self {
            Self::Real(t) => t.set_guest_page_size(s),
            #[cfg(unittest)]
            Self::Fixture(t) => t.set_guest_page_size(s),
        }
    }

    fn requires_legacy_layout(&self) -> bool {
        match self {
            Self::Real(t) => t.requires_legacy_layout(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.requires_legacy_layout(),
        }
    }

    fn queue_set(
        &mut self,
        q: u16,
        size_elements: u32,
        d: virtio::PhysAddr,
        dr: virtio::PhysAddr,
        de: virtio::PhysAddr,
    ) {
        match self {
            Self::Real(t) => t.queue_set(q, size_elements, d, dr, de),
            #[cfg(unittest)]
            Self::Fixture(t) => t.queue_set(q, size_elements, d, dr, de),
        }
    }

    fn queue_unset(&mut self, q: u16) {
        match self {
            Self::Real(t) => t.queue_unset(q),
            #[cfg(unittest)]
            Self::Fixture(t) => t.queue_unset(q),
        }
    }

    fn queue_used(&mut self, q: u16) -> bool {
        match self {
            Self::Real(t) => t.queue_used(q),
            #[cfg(unittest)]
            Self::Fixture(t) => t.queue_used(q),
        }
    }

    /// Acknowledges pending interrupts. Reachable from IRQ context through a
    /// function lease: a single register access, never sleeps, never
    /// allocates, holds no locks above the `SpinNoIrq` core.
    fn ack_interrupt(&mut self) -> virtio::InterruptStatus {
        match self {
            Self::Real(t) => t.ack_interrupt(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.ack_interrupt(),
        }
    }

    fn read_config_generation(&self) -> u32 {
        match self {
            Self::Real(t) => t.read_config_generation(),
            #[cfg(unittest)]
            Self::Fixture(t) => t.read_config_generation(),
        }
    }

    fn read_config_space<U: FromBytes + IntoBytes>(
        &self,
        offset_bytes: usize,
    ) -> virtio::VirtioResult<U> {
        match self {
            Self::Real(t) => t.read_config_space(offset_bytes),
            #[cfg(unittest)]
            Self::Fixture(t) => t.read_config_space(offset_bytes),
        }
    }

    fn write_config_space<U: IntoBytes + Immutable>(
        &mut self,
        offset_bytes: usize,
        value: U,
    ) -> virtio::VirtioResult<()> {
        match self {
            Self::Real(t) => t.write_config_space(offset_bytes, value),
            #[cfg(unittest)]
            Self::Fixture(t) => t.write_config_space(offset_bytes, value),
        }
    }
}

/// Shared register core retained by the transport binding.
/// Function-side handle over a capability owned by the transport binding.
///
/// # Execution context
///
/// Every method is reachable from IRQ context (queue interrupt handlers own a
/// lease, and `ack_interrupt` by definition runs in a handler). All access is
/// a single register read or write serialized on the `SpinNoIrq` core, so it
/// never sleeps, never allocates, and is safe to call from task or interrupt
/// context with interrupts disabled. Callers must not hold the device
/// descriptor lock, the capability table, or any registry lock while calling
/// (lock order §6: `D(function) -> Cap -> Irq core` only).
pub(crate) struct TransportLease<T: virtio::Transport> {
    pub(super) core: Arc<kspin::SpinNoIrq<T>>,
}

impl<T: virtio::Transport> Clone for TransportLease<T> {
    fn clone(&self) -> Self {
        Self {
            core: self.core.clone(),
        }
    }
}

impl<T: virtio::Transport> virtio::Transport for TransportLease<T> {
    fn device_type(&self) -> virtio::DeviceType {
        self.core.lock().device_type()
    }

    fn read_device_features(&mut self) -> u64 {
        self.core.lock().read_device_features()
    }

    fn write_driver_features(&mut self, driver_features: u64) {
        self.core.lock().write_driver_features(driver_features);
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.core.lock().max_queue_size(queue)
    }

    fn notify(&mut self, queue: u16) {
        self.core.lock().notify(queue);
    }

    fn get_status(&self) -> virtio::DeviceStatus {
        self.core.lock().get_status()
    }

    fn set_status(&mut self, status: virtio::DeviceStatus) {
        self.core.lock().set_status(status);
    }

    fn set_guest_page_size(&mut self, guest_page_size: u32) {
        self.core.lock().set_guest_page_size(guest_page_size);
    }

    fn requires_legacy_layout(&self) -> bool {
        self.core.lock().requires_legacy_layout()
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size_elements: u32,
        descriptors: virtio::PhysAddr,
        driver_area: virtio::PhysAddr,
        device_area: virtio::PhysAddr,
    ) {
        self.core
            .lock()
            .queue_set(queue, size_elements, descriptors, driver_area, device_area);
    }

    fn queue_unset(&mut self, queue: u16) {
        self.core.lock().queue_unset(queue);
    }

    fn queue_used(&mut self, queue: u16) -> bool {
        self.core.lock().queue_used(queue)
    }

    /// See [`TransportLease`] execution-context contract: IRQ-reachable,
    /// single register access under the `SpinNoIrq` core, no sleeping.
    fn ack_interrupt(&mut self) -> virtio::InterruptStatus {
        self.core.lock().ack_interrupt()
    }

    fn read_config_generation(&self) -> u32 {
        self.core.lock().read_config_generation()
    }

    fn read_config_space<U: FromBytes + IntoBytes>(
        &self,
        offset_bytes: usize,
    ) -> virtio::VirtioResult<U> {
        self.core.lock().read_config_space(offset_bytes)
    }

    fn write_config_space<U: IntoBytes + Immutable>(
        &mut self,
        offset_bytes: usize,
        value: U,
    ) -> virtio::VirtioResult<()> {
        self.core.lock().write_config_space(offset_bytes, value)
    }
}

/// Probe-time access to a VirtIO MMIO region.
///
/// The production implementation maps a physical region and holds the shared
/// [`MmioClaim`] on its range; unit tests substitute a fixture so the real
/// candidate chain, claim ordering and decision order can be exercised without
/// hardware.
pub(super) trait MmioAccess {
    /// Transport opened by [`MmioAccess::open`].
    type Transport: virtio::Transport + Send + 'static;

    /// Identifies the device from read-only header fields.
    fn identify(&mut self, reg_size: usize) -> Result<virtio::MmioIdentification, DriverError>;

    /// Opens the transport. Must only be called after identification matched.
    fn open(self, reg_size: usize) -> DriverResult<Self::Transport>;
}

/// A mapped MMIO region plus the reference that keeps it mapped.
pub(super) struct MappedMmio {
    pub(super) regs: core::ptr::NonNull<u8>,
    pub(super) mapping: MmioMapping,
}

impl MmioAccess for MappedMmio {
    type Transport = virtio::OwnedMmioTransport<MmioMapping>;

    fn identify(&mut self, reg_size: usize) -> Result<virtio::MmioIdentification, DriverError> {
        // SAFETY: `regs` is the valid, aligned mapping described by
        // `mmio.size`. `mapping` holds the shared exclusive claim on this
        // physical range from before this call. Every participant of the
        // `driver_os_api::MmioClaimOp` contract is refused overlapping claims,
        // including a duplicate descriptor that `DeviceManager::rescan` may
        // register while a live transport still owns the range. Discovery no
        // longer maps or reads VirtIO MMIO registers, and no transport or
        // interrupt handler exists for this descriptor before this call, so no
        // other participant can alias the region while the read-only
        // `UniqueMmioPointer` exists.
        unsafe { virtio::identify_mmio_device(self.regs, reg_size) }.map_err(|error| {
            log::warn!("read-only MMIO identification failed: {error:?}");
            mmio_error(error)
        })
    }

    fn open(self, reg_size: usize) -> DriverResult<Self::Transport> {
        // SAFETY: Same mapping and exclusive-claim argument as `identify`; the
        // header matched this driver, so this is the device it describes. The
        // returned transport owns `mapping`, so both the mapping and its claim
        // outlive the transport's last access and `Drop`.
        let transport =
            unsafe { virtio::open_mmio_transport(self.regs, reg_size) }.map_err(|error| {
                log::warn!("failed to open MMIO transport: {error:?}");
                mmio_error(error)
            })?;
        Ok(virtio::OwnedMmioTransport::new(transport, self.mapping))
    }
}

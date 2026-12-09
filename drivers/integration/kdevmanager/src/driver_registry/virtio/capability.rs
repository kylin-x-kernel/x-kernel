// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The transport-side capability table (design §6.1): provider lifecycle.
//!
//! A fixed table of capabilities published by bound virtio-mmio transports
//! and looked up by function probes after their dependency edge reaches
//! `Ready`. Entries are removed by the exact `(DeviceId, BindingRef)` token,
//! never a bare id; the table lock is never held across registry lookups or
//! drops (lock order §6: G/E/F do not take Cap). The consumer-side access
//! (lease + register core) lives in `mmio_access.rs`.

use alloc::sync::Arc;

use driver_base::{DriverError, DriverResult};
use driver_os_api::{DmaInfo, IrqResource};

use super::mmio_access::{MmioTransportCore, TransportLease};

/// Converts a read-only identification error into a driver error.
pub(super) struct MmioCapability<T: virtio::Transport> {
    core: Arc<kspin::SpinNoIrq<T>>,
    device_type: u32,
    irq: Option<IrqResource>,
    /// Firmware DMA view fixed at transport discovery (design §3): functions
    /// allocate their own queues against this view; the transport never owns
    /// DMA buffers itself.
    dma: Option<DmaInfo>,
}

impl<T: virtio::Transport + Send + 'static> MmioCapability<T> {
    pub(crate) fn new(
        core: T,
        device_type: u32,
        irq: Option<IrqResource>,
        dma: Option<DmaInfo>,
    ) -> Self {
        Self {
            core: Arc::new(kspin::SpinNoIrq::new(core)),
            device_type,
            irq,
            dma,
        }
    }

    /// Firmware DMA view carried by the transport descriptor.
    pub(crate) fn dma_view(&self) -> Option<DmaInfo> {
        self.dma
    }

    pub(crate) fn device_type(&self) -> u32 {
        self.device_type
    }

    pub(crate) fn irq(&self) -> Option<IrqResource> {
        self.irq
    }

    pub(crate) fn lease(&self) -> TransportLease<T> {
        TransportLease {
            core: self.core.clone(),
        }
    }
}

#[cfg(feature = "virtio")]
pub(super) const MAX_MMIO_TRANSPORTS: usize = 64;

#[cfg(feature = "virtio")]
struct CapabilitySlot {
    device: kdevice::DeviceId,
    binding: kdevice::BindingRef,
    capability: Arc<MmioCapability<MmioTransportCore>>,
}

#[cfg(feature = "virtio")]
kspin::static_lock! {
    static MMIO_CAPABILITIES: kspin::SpinNoPreempt<[Option<CapabilitySlot>; MAX_MMIO_TRANSPORTS]> =
        kspin::SpinNoPreempt::new([const { None }; MAX_MMIO_TRANSPORTS]);
}

#[cfg(feature = "virtio")]
pub(super) fn insert_capability(
    device: kdevice::DeviceId,
    binding: kdevice::BindingRef,
    capability: Arc<MmioCapability<MmioTransportCore>>,
) -> DriverResult<()> {
    let mut table = MMIO_CAPABILITIES.lock();
    if table
        .iter()
        .flatten()
        .any(|slot| slot.device == device && slot.binding.same_instance(&binding))
    {
        return Err(DriverError::BadState);
    }
    let Some(slot) = table.iter_mut().find(|slot| slot.is_none()) else {
        return Err(DriverError::NoMemory);
    };
    *slot = Some(CapabilitySlot {
        device,
        binding,
        capability,
    });
    Ok(())
}

#[cfg(feature = "virtio")]
pub(super) fn remove_capability(device: kdevice::DeviceId, binding: &kdevice::BindingRef) {
    let removed = {
        let mut table = MMIO_CAPABILITIES.lock();
        let mut removed = None;
        for slot in table.iter_mut() {
            if slot.as_ref().is_some_and(|current| {
                current.device == device && current.binding.same_instance(binding)
            }) {
                removed = slot.take();
                break;
            }
        }
        removed
    };
    drop(removed);
}

#[cfg(feature = "virtio")]
pub(super) fn capability_for_supplier(
    supplier: &kdevice::SupplierRef,
) -> Option<Arc<MmioCapability<MmioTransportCore>>> {
    let binding = supplier.binding_ref()?;
    let table = MMIO_CAPABILITIES.lock();
    table.iter().flatten().find_map(|slot| {
        (slot.device == supplier.device_id() && slot.binding.same_instance(&binding))
            .then(|| slot.capability.clone())
    })
}

#[cfg(unittest)]
pub(super) fn reset_capabilities_for_tests() {
    // Detach under the lock, drop outside it: the last `Arc` reference
    // releases the transport mapping and its range claim, which must not run
    // inside the capability-table spinlock.
    let mut old = [const { None }; MAX_MMIO_TRANSPORTS];
    {
        let mut table = MMIO_CAPABILITIES.lock();
        core::mem::swap(&mut *table, &mut old);
    }
    drop(old);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Task-owned virtio block activation, publication and drained removal.
//!
//! The block device runs on the transport seam (M3 cut 3b): the shell
//! establishes the queue and owns the single device interrupt (D2 — this
//! module no longer calls `request_irq`; the retired `block_irq` helper's
//! acknowledgement duty moved into the shell's Q3 ISR shim). The hard-IRQ
//! completion signal reaches the deferred reclaimer through a weak wake
//! slot installed after construction (same handoff shape as the rng
//! knife), so the shim callback never keeps the device alive by itself.

use alloc::sync::{Arc, Weak};
#[cfg(unittest)]
use core::sync::atomic::{AtomicBool, Ordering};

use block::{Gendisk, GendiskRef, completion::BlockCompletionOperations};
use driver_base::{Device, DriverError, DriverResult};
use driver_os_api::{DmaInfo, IrqResource};
use kdevice::ProbeContext;
use kspin::SpinNoIrq;
use virtio::{Transport, VirtIoBlkDev, ops::VirtioDeviceOps};

use super::{
    device_ops::{BLK_QUEUE_SIZE, dma_backend_or_degrade},
    glue::VirtIoHalImpl,
};
use crate::{block_completion, block_completion_dispatch::BlockIoReclaimer};

/// Close operations needed after the transport type is erased.
pub(super) trait BlockActivationOps: Send + Sync {
    fn suspend(&self) -> DriverResult<()>;
    fn resume(&self) -> DriverResult<()>;
    fn begin_close(&self, notification: Arc<dyn block::completion::BlockSignals>);
    fn disable_interrupts(&self);
    fn finish_close(&self);
}

impl<D: VirtioDeviceOps + Sync + 'static> BlockActivationOps for VirtIoBlkDev<D> {
    fn suspend(&self) -> DriverResult<()> {
        VirtIoBlkDev::suspend(self)
    }

    fn resume(&self) -> DriverResult<()> {
        VirtIoBlkDev::resume(self)
    }

    fn begin_close(&self, notification: Arc<dyn block::completion::BlockSignals>) {
        VirtIoBlkDev::begin_close(self, notification)
    }

    fn disable_interrupts(&self) {
        VirtIoBlkDev::disable_interrupts(self)
    }

    fn finish_close(&self) {
        VirtIoBlkDev::finish_close(self)
    }
}

pub(super) struct BlockActivation {
    pub(super) device: Arc<dyn BlockActivationOps>,
    reclaimer: Arc<BlockIoReclaimer>,
    disk: Option<GendiskRef>,
    closed: bool,
}

impl BlockActivation {
    pub(super) fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        // Prepare on the removing task, not the original probe task. No
        // recoverable failure may let device-core continue tearing down live DMA.
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: Device removal runs in sleepable task \
                      context; each newly created completion has a fresh ID and four inline \
                      waiter slots"
        )]
        let mut drain = block_completion::prepare_block_wait().expect("block close task context");
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: Device removal runs in sleepable task \
                      context; each newly created completion has a fresh ID and four inline \
                      waiter slots"
        )]
        let mut stop = block_completion::prepare_block_wait().expect("block close task context");
        self.device.begin_close(drain.signals());
        if let Some(disk) = &self.disk {
            block::del_gendisk(disk.device_number());
        }
        drain.wait_completion();
        self.device.disable_interrupts();
        // The device interrupt itself retires with the shell inside
        // finish_close (del_vqs releases the last dispatch slot, design §4
        // remove ordering) — there is no separate DevIrq handle here.
        self.reclaimer.stop_and_wait(stop.as_mut());
        self.device.finish_close();
    }
}

impl Drop for BlockActivation {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(unittest)]
static FAIL_NEXT_DISK_ALLOC: AtomicBool = AtomicBool::new(false);

#[cfg(unittest)]
pub(super) fn fail_next_disk_alloc() {
    FAIL_NEXT_DISK_ALLOC.store(true, Ordering::Release);
}

#[cfg(unittest)]
fn take_disk_alloc_failure() -> bool {
    FAIL_NEXT_DISK_ALLOC.swap(false, Ordering::AcqRel)
}

/// Weak wake slot: the shim's hard-IRQ callback marks the reclaimer
/// pending through it; installed right after construction (the shell
/// registers the interrupt inside `find_vqs`, before the reclaimer
/// exists, hence the slot handoff — same shape as the rng knife).
type WakeSlot = Arc<SpinNoIrq<Option<Weak<BlockIoReclaimer>>>>;

pub(super) fn activate<T: Transport + Send + 'static>(
    ctx: &ProbeContext<'_>,
    transport: T,
    irq: Option<IrqResource>,
    dma_view: Option<DmaInfo>,
) -> DriverResult<BlockActivation> {
    let irq = irq.ok_or(DriverError::InvalidInput)?;
    let provider = crate::resource::resource_provider();
    // The device-backend arm is its own monomorph; it is also the only arm
    // that flows into the type-erased activation tail (the rng knife's
    // shape) — the no-view arm refuses the load below and returns.
    if let Some(backend) = dma_backend_or_degrade(dma_view)? {
        let wake: WakeSlot = Arc::new(SpinNoIrq::new(None));
        let signal_wake = wake.clone();
        let ops = virtio::ops_shell::OpsShell::<
            T,
            VirtIoHalImpl,
            virtio::DeviceDmaBackend,
            { BLK_QUEUE_SIZE as usize },
        >::new(transport, Some(irq), backend, provider);
        let device = Arc::new(VirtIoBlkDev::try_new_irq(
            ops,
            Arc::new(move || {
                if let Some(reclaimer) = signal_wake.lock().as_ref().and_then(Weak::upgrade) {
                    reclaimer.mark_pending();
                }
            }),
        )?);
        activate_device(ctx, device, wake)
    } else {
        // Named load refusal (MS-H-1a): missing view, or an identity view
        // the device backend rejects (non-coherent). A non-identity window
        // already errored in the classifier. The legacy silent-degrade arm
        // is retired — a block device must not run without cache
        // maintenance guarantees.
        log::error!("virtio-blk: refusing load — no drivable DMA view (missing or non-coherent)");
        Err(DriverError::Unsupported)
    }
}

fn activate_device<D: VirtioDeviceOps + Sync + 'static>(
    ctx: &ProbeContext<'_>,
    device: Arc<VirtIoBlkDev<D>>,
    wake: WakeSlot,
) -> DriverResult<BlockActivation> {
    let completion: Arc<dyn BlockCompletionOperations> = device.clone();
    let reclaimer = BlockIoReclaimer::new(Arc::downgrade(&completion));
    // Install the wake target BEFORE enabling delivery: from this point the
    // shim callback (registered at find_vqs) can reach the reclaimer.
    *wake.lock() = Some(Arc::downgrade(&reclaimer));
    let close_device: Arc<dyn BlockActivationOps> = device.clone();
    let mut activation = BlockActivation {
        device: close_device,
        reclaimer,
        disk: None,
        closed: false,
    };
    #[cfg(unittest)]
    if take_disk_alloc_failure() {
        return Err(DriverError::NoMemory);
    }
    let disk = Gendisk::alloc_mq(
        device.name().into(),
        virtio::VIRTIO_BLK_MAJOR,
        device.index() << virtio::VIRTIO_BLK_PART_BITS,
        1 << virtio::VIRTIO_BLK_PART_BITS,
        device.clone(),
    )?;
    activation.disk = Some(disk.clone());
    device.enable_interrupts();
    kclass::publish_block(ctx, disk)?;
    Ok(activation)
}

unittest::path_mod_test!(
    virtio_block_activation_unittest,
    "../../../ut-tests/virtio_block_activation_unittest.rs"
);

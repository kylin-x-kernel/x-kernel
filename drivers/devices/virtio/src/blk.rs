// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VirtIO block driver adapter.
use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use block::{BlockDeviceOperations, completion::BlockSignals};
use driver_base::{Device, DeviceKind, DriverError, DriverResult};
use kspin::{SpinNoIrq, static_lock};
use virtio_drivers::{
    Hal,
    device::blk::{SECTOR_SIZE, VirtIOBlk as InnerDev},
    transport::{Doorbell, Transport},
};

use crate::as_driver_error;

mod requests;
use requests::BlockRequests;
pub use requests::enable_blk_diag;
#[cfg(unittest)]
pub use requests::requests_unittest::{
    Hardware as BlockTestHardware, QueueTransport as BlockTestTransport,
    TrackedHal as BlockTestHal, block_test_disk,
};

struct BlockState<H: Hal, T: Transport> {
    device: Option<InnerDev<H, T>>,
    requests: BlockRequests,
    is_irq_driven: bool,
    is_accepting: bool,
    is_suspended: bool,
    active_requests: usize,
    drain_notification: Option<Arc<dyn BlockSignals>>,
    /// G43: last observed device `used.idx` for one-shot stall detection.
    stall_last_used: u16,
    /// G43: consecutive poll passes with in-flight work but no `used.idx` advance.
    stall_polls: u32,
    /// G43: one-shot latch so a sustained stall is reported once, not per poll.
    stall_dumped: bool,
}

/// Number of minor bits reserved for partitions of one virtio disk.
pub const PART_BITS: u32 = 4;
/// Block major used by the current X-Kernel virtio disk namespace.
pub const VIRTIO_BLK_MAJOR: u32 = 254;

/// Global virtio-blk index allocator.
///
/// Assigned in discovery order by [`VirtIoBlkDev::try_new`] and used to derive
/// the Linux-style `vdX` device name. `Relaxed` ordering suffices because each
/// device only needs a unique index, not a globally synchronized counter value.
static VD_INDEX: AtomicU32 = AtomicU32::new(0);

/// Converts a zero-based index into a base26 suffix for Linux-style
/// virtio-blk device names (0 -> "a", 25 -> "z", 26 -> "aa").
/// The caller will prepend the "vd" prefix separately.
fn vd_name(index: u32) -> String {
    let mut suffix = String::new();
    let mut n = index;
    loop {
        let digit = (n % 26) as u8;
        suffix.push((b'a' + digit) as char);
        n /= 26;
        if n == 0 {
            break;
        }
        n -= 1;
    }
    suffix.chars().rev().collect()
}

/// The VirtIO block device driver.
///
/// Wraps `VirtIOBlk` from `virtio-drivers` and implements the
/// [`BlockDeviceOperations`] control contract and [`block::BlkMqOperations`]
/// owned-request contract for a virtual block device.
///
/// # Type Parameters
///
/// - `H` - VirtIO HAL implementation for DMA allocation.
/// - `T` - Transport layer (MMIO or PCI).
///
/// # Example
///
/// ```ignore
/// let (kind, transport, irq) = virtio::probe_pci_device::<HalImpl, _>(...).unwrap();
/// let blk = Arc::new(VirtIoBlkDev::<HalImpl, _>::try_new(transport)?);
/// let disk = block::Gendisk::alloc_mq("vda".into(), 253, 0, 1, blk)?;
/// let mut buf = [0u8; 512];
/// disk.part0().read_block(0, &mut buf)?;
/// ```
pub struct VirtIoBlkDev<H: Hal, T: Transport> {
    state: SpinNoIrq<BlockState<H, T>>,
    /// Cached queue doorbell for notifying the device outside the IRQ-disabled
    /// `state` lock (G46). `None` falls back to kicking under the lock. Stable
    /// for the device lifetime; the notify VM-exit must not be held IRQ-off.
    doorbell: Option<Doorbell>,
    num_blocks: u64,
    is_read_only: bool,
    name: String,
    index: u32,
}

// SAFETY: VirtIoBlkDev serializes all access to the inner VirtIOBlk through
// its own `SpinNoIrq` lock. The inner VirtIOBlk is not auto Send due to
// PhantomData, but it is safe to transfer across threads behind that lock.
// It also protects the intrusive request links, token pointers and request
// state in IRQ mode. Each pointer indexes a device-owned boxed node; terminal
// publication removes all external node references before the completion callback runs.
// Legacy polling still masks interrupts to avoid shared-level IRQ livelock.
// IRQ mode holds this lock only for submission/ack/reclamation, never waiting.
unsafe impl<H: Hal, T: Transport> Send for VirtIoBlkDev<H, T> {}
// SAFETY: shared access to the device is serialized by the IRQ-safe lock
// described above, so immutable references may be shared across threads safely.
unsafe impl<H: Hal, T: Transport> Sync for VirtIoBlkDev<H, T> {}

impl<H: Hal, T: Transport> VirtIoBlkDev<H, T> {
    /// Creates a new driver instance and initializes the device, or returns
    /// an error if any step fails.
    ///
    /// # Errors
    ///
    /// Returns `DriverError` if the device fails to initialize (e.g. feature
    /// negotiation failure, queue allocation failure, DMA error).
    /// Returns Unsupported if one data segment cannot hold a sector.
    pub fn try_new(transport: T) -> DriverResult<Self> {
        let device = Self::init_device(transport)?;
        Ok(Self::from_device(device, false))
    }

    /// Prepares interrupt-driven request handling without publishing the disk.
    ///
    /// Call in task context. The host must install its shared IRQ handler and
    /// completion executor, then enable interrupts before allowing I/O. Setup
    /// failure must not fall back to the polling constructor. The host retains
    /// this device until all admitted calls and completion callbacks retire.
    ///
    /// # Errors
    /// Returns initialization errors from the transport, or Unsupported if one
    /// data segment cannot hold a sector or the build uses unwinding: submitted
    /// request nodes cannot unwind through DMA.
    pub fn try_new_irq(transport: T) -> DriverResult<Self> {
        if cfg!(panic = "unwind") {
            return Err(DriverError::Unsupported);
        }
        let mut device = Self::init_device(transport)?;
        device.disable_interrupts();
        Ok(Self::from_device(device, true))
    }

    fn from_device(mut device: InnerDev<H, T>, is_irq_driven: bool) -> Self {
        let num_blocks = device.capacity();
        let is_read_only = device.readonly();
        let index = VD_INDEX.fetch_add(1, Ordering::Relaxed);
        let requests = BlockRequests::new(device.virt_queue_size());
        // Cache the doorbell once at init (queue notify index is already set up)
        // so completion/submission can notify the device outside the IRQ-off
        // lock, keeping the slow notify VM-exit out of the critical section.
        let doorbell = device.doorbell();
        Self {
            state: SpinNoIrq::new(BlockState {
                device: Some(device),
                requests,
                is_irq_driven,
                is_accepting: true,
                is_suspended: false,
                active_requests: 0,
                drain_notification: None,
                stall_last_used: 0,
                stall_polls: 0,
                stall_dumped: false,
            }),
            doorbell,
            num_blocks,
            is_read_only,
            name: alloc::format!("vd{}", vd_name(index)),
            index,
        }
    }

    /// Quiesces a drained disk while retaining publication and request storage.
    /// The host must exclude new producers and serialize PM against removal.
    /// Busy leaves the device accepting so the coordinator can roll back/retry.
    ///
    /// # Errors
    /// Returns ResourceBusy while closing or with outstanding requests, BadState
    /// after transport removal, or the transport quiescence error.
    pub fn suspend(&self) -> DriverResult<()> {
        let mut state = self.state.lock();
        if !state.is_accepting || state.active_requests != 0 || !state.requests.is_drained() {
            return Err(DriverError::ResourceBusy);
        }
        let device = state.device.as_mut().ok_or(DriverError::BadState)?;
        device.suspend().map_err(as_driver_error)?;
        state.is_accepting = false;
        state.is_suspended = true;
        Ok(())
    }

    /// Rebuilds the drained disk after power loss, retaining its identity.
    /// IRQ routing must already be accessible and producers remain excluded
    /// until this succeeds. Failure leaves admission closed for fatal recovery.
    ///
    /// # Errors
    /// Returns BadState without owned suspended transport, or the transport
    /// reset/feature/geometry error. The host must keep producers excluded.
    pub fn resume(&self) -> DriverResult<()> {
        let mut state = self.state.lock();
        if !state.is_suspended {
            return Err(DriverError::BadState);
        }
        let is_irq_driven = state.is_irq_driven;
        let device = state.device.as_mut().ok_or(DriverError::BadState)?;
        device.resume().map_err(as_driver_error)?;
        if is_irq_driven {
            device.enable_interrupts();
        }
        state.is_suspended = false;
        state.is_accepting = true;
        Ok(())
    }

    /// Enables queue interrupts after the host installed IRQ/completion handling.
    ///
    /// # Panics
    /// Panics if closing has begun or the transport has been destroyed.
    pub fn enable_interrupts(&self) {
        let mut state = self.state.lock();
        assert!(state.is_accepting);
        state
            .device
            .as_mut()
            .expect("live block transport")
            .enable_interrupts();
    }

    /// Suppresses queue interrupts after admitted I/O has drained during close.
    /// This does not unregister the host IRQ action or stop an in-flight callback.
    pub fn disable_interrupts(&self) {
        if let Some(device) = self.state.lock().device.as_mut() {
            device.disable_interrupts();
            device.ack_interrupt();
        }
    }

    /// Rejects new I/O and signals when every previously admitted request retires.
    ///
    /// The host serializes close, supplies a fresh closing-task notification,
    /// then withdraws disk lookup and waits without device/registry locks. Keep
    /// IRQ and completion processing active until the drain signal is observed.
    /// Closing a suspended disk keeps admission closed and cancels resume before
    /// releasing the state lock. The transport remains owned until finish_close.
    ///
    /// # Panics
    /// Panics if another close is already draining this device.
    pub fn begin_close(&self, notification: Arc<dyn BlockSignals>) {
        let is_drained = {
            let mut state = self.state.lock();
            assert!(
                state.is_accepting || state.is_suspended || state.device.is_none(),
                "concurrent block close"
            );
            state.is_suspended = false;
            state.is_accepting = false;
            if state.active_requests == 0 {
                true
            } else {
                state.drain_notification = Some(notification.clone());
                false
            }
        };
        if is_drained {
            notification.notify_completion();
        }
    }

    /// Destroys a drained transport in task context, leaving retained disks inert.
    ///
    /// The host must first suppress device interrupts, release/synchronize its
    /// native IRQ action and stop the device reclaimer. Never call in a callback.
    /// Repeated calls after close are harmless. Cached geometry remains available.
    ///
    /// # Panics
    /// Panics if admission is still open, requests remain active, or request
    /// reclamation has not finished.
    pub fn finish_close(&self) {
        let device = {
            let mut state = self.state.lock();
            assert!(!state.is_accepting && state.active_requests == 0);
            assert!(state.requests.is_drained());
            state.device.take()
        };
        // Transport reset and coherent queue deallocation require task context.
        drop(device);
    }

    /// Returns the discovery-order disk index retained for driver cleanup and
    /// `gendisk` minor allocation.
    pub const fn index(&self) -> u32 {
        self.index
    }

    fn init_device(transport: T) -> DriverResult<InnerDev<H, T>> {
        let device = InnerDev::new(transport).map_err(as_driver_error)?;
        // The adapter's fragmented-sector fallback submits one sector in one
        // data segment. This is an adapter limit, not a Virtio protocol rule.
        if device.max_segment_size() < SECTOR_SIZE {
            return Err(DriverError::Unsupported);
        }
        Ok(device)
    }
}

impl<H: Hal, T: Transport> Device for VirtIoBlkDev<H, T> {
    fn name(&self) -> &str {
        &self.name
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Block
    }
}

impl<H: Hal, T: Transport> BlockDeviceOperations for VirtIoBlkDev<H, T> {
    #[inline]
    fn num_blocks(&self) -> u64 {
        self.num_blocks
    }

    #[inline]
    fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn is_inherently_read_only(&self) -> bool {
        self.is_read_only
    }
}

/// Gated block-I/O stall diagnostic (G42): type-erased state dump so a host
/// periodic dumper can log every device's queue state even when submissions
/// have stopped (the submission-time `BLKDIAG` cannot sample a frozen queue).
pub trait BlockDiag: Send + Sync {
    /// Logs the current queue state under the device lock.
    fn diag_dump(&self);
}

impl<H: Hal, T: Transport> BlockDiag for VirtIoBlkDev<H, T> {
    fn diag_dump(&self) {
        let mut state = self.state.lock();
        let used_pending = state
            .device
            .as_mut()
            .is_some_and(|device| device.peek_used().is_some());
        log::warn!(
            "BLKSTATE {} active={} pend={} inflight={} used_pending={} irq_driven={} accepting={} \
             suspended={}",
            self.name,
            state.active_requests,
            state.requests.pending_len(),
            state.requests.in_flight_count(),
            used_pending,
            state.is_irq_driven,
            state.is_accepting,
            state.is_suspended,
        );
    }
}

static_lock! {
    static BLK_DIAG_REGISTRY: SpinNoIrq<Vec<Weak<dyn BlockDiag>>> = SpinNoIrq::new(Vec::new());
}

/// Registers a device for periodic stall-state dumping (G42 diagnostic).
pub fn register_blk_diag(device: Arc<dyn BlockDiag>) {
    BLK_DIAG_REGISTRY.lock().push(Arc::downgrade(&device));
}

/// Dumps every live registered device's queue state. Called periodically by the
/// host dumper; upgraded Arcs are collected under the registry lock and dumped
/// after releasing it so the device lock is never nested under the registry.
pub fn dump_blk_diag() {
    let devices: Vec<Arc<dyn BlockDiag>> = {
        let mut registry = BLK_DIAG_REGISTRY.lock();
        registry.retain(|weak| weak.strong_count() > 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    for device in devices {
        device.diag_dump();
    }
}

/// Always-on periodic completion reclaim (G42 safety net): type-erased so a host
/// poll thread can retire orphaned completions on every device without relying on
/// a new I/O submission or a (possibly lost) completion IRQ.
pub trait BlockPoll: Send + Sync {
    /// Reclaims already-completed used entries and resubmits replenishment.
    /// No-op (and no kick) when the queue is idle and drained.
    fn poll_completions(&self);
}

impl<H: Hal, T: Transport> BlockPoll for VirtIoBlkDev<H, T> {
    fn poll_completions(&self) {
        VirtIoBlkDev::poll_completions(self);
    }
}

static_lock! {
    static BLOCK_POLL_REGISTRY: SpinNoIrq<Vec<Weak<dyn BlockPoll>>> = SpinNoIrq::new(Vec::new());
}

/// Registers a device for the always-on completion poll safety net (G42).
pub fn register_block_poll(device: Arc<dyn BlockPoll>) {
    BLOCK_POLL_REGISTRY.lock().push(Arc::downgrade(&device));
}

/// Polls every live registered device for orphaned completions. Called
/// periodically by the host poll thread; upgraded Arcs are collected under the
/// registry lock and polled after releasing it so the device lock is never
/// nested under the registry lock.
pub fn poll_all_completions() {
    let devices: Vec<Arc<dyn BlockPoll>> = {
        let mut registry = BLOCK_POLL_REGISTRY.lock();
        registry.retain(|weak| weak.strong_count() > 0);
        registry.iter().filter_map(Weak::upgrade).collect()
    };
    for device in devices {
        device.poll_completions();
    }
}

unittest::path_mod_test!(blk_unittest, "../ut-tests/blk_unittest.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VirtIO block driver adapter on the transport seam (c3b).
//!
//! The adapter owns the blk protocol state machine (request chains with
//! the 16-byte header + data segments + 1-byte status tail, the bounce
//! fallback, the FIFO node tables); the transport seam
//! ([`VirtioDeviceOps`]) owns the queue lifecycle, the device-level
//! interrupt (registered once at establishment through `find_vqs`, D2),
//! and the power-loss resume round trip (c3a building blocks: mask/ack,
//! reset acknowledgement, `begin_init` re-entry, `restore_empty` ring
//! republish, re-arm). The retired vendor `VirtIOBlk` device object is no
//! longer referenced; protocol layout constants live in-tree with spec
//! anchors and layout assertions (see `blk/protocol.rs`).
use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use block::{BlockDeviceOperations, completion::BlockSignals};
use driver_base::{Device, DeviceKind, DriverError, DriverResult};
use kspin::SpinNoIrq;
use virtio_drivers::transport::DeviceStatus;

use crate::{
    as_driver_error,
    ops::{IrqMode, QueueSpec, VirtioDeviceOps, VirtqueueOps},
};

pub(crate) mod protocol;
mod requests;
use protocol::{BlkLimits, MAX_DATA_SEGMENTS, SECTOR_SIZE};
#[cfg(unittest)]
pub use requests::requests_unittest::{
    Hardware as BlockTestHardware, QueueTransport as BlockTestTransport,
    TrackedHal as BlockTestHal, block_test_disk, block_test_disk_try_with, block_test_disk_with,
    block_test_disk_with_hw, fire_block_test_irq,
};
use requests::{BlockRequests, RequestAdapter, RequestList};

/// Depth of the single blk request queue (vendor device/blk.rs:13
/// `QUEUE_SIZE`; the segment ceiling derives from it:
/// MAX_DATA_SEGMENTS = QUEUE_SIZE - 2). Public for the platform shell's
/// monomorphized depth parameter (kdevmanager block activation).
pub const QUEUE_SIZE: u16 = 16;

/// Feature bits this adapter negotiates (virtio 1.x spec §5.2.3; the
/// vendor SUPPORTED_FEATURES union at device/blk.rs:16-23 re-expressed on
/// raw bits — the protocol follows the spec, not the library).
const BLK_F_SIZE_MAX: u64 = 1 << 1;
const BLK_F_SEG_MAX: u64 = 1 << 2;
const BLK_F_RO: u64 = 1 << 5;
const BLK_F_FLUSH: u64 = 1 << 9;
const SUPPORTED_FEATURES: u64 = BLK_F_RO
    | BLK_F_SIZE_MAX
    | BLK_F_SEG_MAX
    | BLK_F_FLUSH
    | crate::features::RING_F_INDIRECT_DESC
    | crate::features::RING_F_EVENT_IDX
    | crate::features::F_VERSION_1
    | crate::features::F_ACCESS_PLATFORM;
// Compile-time pin: the named constants must recompute the exact bitmap
// the raw-shift form carried (bits 1,2,5,9,28,29,32,33).
const _: () = assert!(SUPPORTED_FEATURES == 0x3_3000_0226);

struct BlockState<D: VirtioDeviceOps> {
    queue: Option<D::Queue>,
    /// None only transiently during `finish_close`, while the seam
    /// teardown (sleepable ring/coherent release) runs OUTSIDE the
    /// state lock (c8 xreview Lbfc89321e: SpinNoIrq critical sections
    /// must not carry deallocation; c3a lease discipline).
    ops: Option<D>,
    requests: BlockRequests,
    is_irq_driven: bool,
    is_accepting: bool,
    is_suspended: bool,
    active_requests: usize,
    drain_notification: Option<Arc<dyn BlockSignals>>,
    /// Set when reclaim met an unattributable used head (ring contract
    /// violation). The tables can no longer be trusted to advance, so
    /// `begin_close` force-retires every unfinished node instead of
    /// waiting on a drain that would deadlock (c8/r4, xreview L36d806b).
    ring_violated: bool,
}

impl<D: VirtioDeviceOps> BlockState<D> {
    /// The ops handle is present on every live path; only the
    /// close teardown temporarily moves it out (see the field doc).
    fn ops_mut(&mut self) -> &mut D {
        self.ops
            .as_mut()
            .expect("device ops live until close teardown")
    }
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
/// Implements the [`BlockDeviceOperations`] control contract and
/// [`block::BlkMqOperations`] owned-request contract on the transport
/// seam.
///
/// # Type Parameters
///
/// - `D` - the device-operations implementation (platform shell).
///
/// # Example
///
/// ```ignore
/// let ops = mmio_ops::<16>(lease, irq, dma_view, provider)?;
/// let blk = Arc::new(VirtIoBlkDev::try_new_irq(ops, signal)?);
/// let disk = block::Gendisk::alloc_mq("vda".into(), 253, 0, 1, blk)?;
/// ```
pub struct VirtIoBlkDev<D: VirtioDeviceOps> {
    state: SpinNoIrq<BlockState<D>>,
    limits: BlkLimits,
    /// Negotiated feature bits captured at establishment — the exact
    /// `begin_init` re-entry input for resume (the device layer owns the
    /// consistency check; the seam makes no idempotence promise).
    negotiated: u64,
    num_blocks: u64,
    is_read_only: bool,
    name: String,
    index: u32,
}

// SAFETY: VirtIoBlkDev serializes all access to the seam and the request
// tables through its own `SpinNoIrq` lock, which also protects the
// intrusive request links, slot pointers and request state in IRQ mode.
// Each pointer indexes a device-owned boxed node; terminal publication
// removes all external node references before the completion callback
// runs. Legacy polling still masks interrupts to avoid shared-level IRQ
// livelock. IRQ mode holds this lock only for submission/ack/reclamation,
// never waiting.
unsafe impl<D: VirtioDeviceOps> Send for VirtIoBlkDev<D> {}
// SAFETY: shared access to the device is serialized by the IRQ-safe lock
// described above, so immutable references may be shared across threads safely.
unsafe impl<D: VirtioDeviceOps> Sync for VirtIoBlkDev<D> {}

impl<D: VirtioDeviceOps> VirtIoBlkDev<D> {
    /// Creates a polling-mode driver instance (no completion executor at
    /// early boot: submissions are reaped inline under the state lock).
    ///
    /// # Errors
    ///
    /// Returns `DriverError` if the device fails to initialize (feature
    /// negotiation failure, queue allocation failure, DMA error) or
    /// Unsupported if one data segment cannot hold a sector.
    pub fn try_new(ops: D) -> DriverResult<Self> {
        Self::build(ops, false, None)
    }

    /// Prepares interrupt-driven request handling without publishing the disk.
    ///
    /// Call in task context. `find_vqs` registers the device interrupt
    /// through the shell (D2: the feature driver never calls request_irq);
    /// `completion_signal` runs in hard-IRQ context when the shim
    /// acknowledges a queue interrupt, and must wake the host's deferred
    /// reclaimer without sleeping. The host enables queue interrupts
    /// ([`Self::enable_interrupts`]) only after installing its completion
    /// executor. Setup failure must not fall back to the polling
    /// constructor. The host retains this device until all admitted calls
    /// and completion callbacks retire.
    ///
    /// # Errors
    /// Returns initialization errors from the transport, or Unsupported if one
    /// data segment cannot hold a sector or the build uses unwinding: submitted
    /// request nodes cannot unwind through DMA.
    pub fn try_new_irq(
        ops: D,
        completion_signal: Arc<dyn Fn() + Send + Sync>,
    ) -> DriverResult<Self> {
        if cfg!(panic = "unwind") {
            return Err(DriverError::Unsupported);
        }
        Self::build(ops, true, Some(completion_signal))
    }

    fn build(
        mut ops: D,
        is_irq_driven: bool,
        completion_signal: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> DriverResult<Self> {
        let negotiated = ops.begin_init(SUPPORTED_FEATURES);
        // Geometry and limits come from config space at the device layer
        // (c3b ruling: the seam carries no blk concepts; spec §5.2.4 field
        // offsets, BlkConfig layout asserted in protocol.rs).
        // r7b (xreview Lc74b45226): the two capacity words are read as
        // one generation-stable sample (vendor read_consistent wrapper,
        // device/blk.rs:66), so a torn u64 across a config change cannot
        // produce a phantom disk size.
        // SAFETY: offsets 0/4 are BlkConfig::capacity_{low,high}
        // (spec §5.2.4), in-bounds aligned u32s read before any I/O.
        let ops_ref = &ops;
        let num_blocks = crate::read_config_stable(ops_ref, || {
            // SAFETY: offset 0 is BlkConfig::capacity_low (spec §5.2.4,
            // in-bounds aligned u32; layout asserted in protocol.rs).
            let low = unsafe { ops_ref.read_config::<u32>(0) }?;
            // SAFETY: offset 4 is BlkConfig::capacity_high (spec §5.2.4).
            let high = unsafe { ops_ref.read_config::<u32>(4) }?;
            Ok((u64::from(high) << 32) | u64::from(low))
        })
        .map_err(as_driver_error)?;
        // Spec §5.2.4 field order (vendor BlkConfig parity, device/blk.rs:648-653):
        // capacity u64@0, size_max u32@8, seg_max u32@12.
        let size_max: u32 = if negotiated & (1 << 1) != 0 {
            // SAFETY: offset 8 is BlkConfig::size_max (spec §5.2.4).
            unsafe { ops.read_config::<u32>(8).map_err(as_driver_error)? }
        } else {
            u32::MAX
        };
        let seg_max: u32 = if negotiated & (1 << 2) != 0 {
            // SAFETY: offset 12 is BlkConfig::seg_max (spec §5.2.4).
            unsafe { ops.read_config::<u32>(12).map_err(as_driver_error)? }
        } else {
            1
        };
        let limits = BlkLimits {
            max_segments: (seg_max as usize).clamp(1, MAX_DATA_SEGMENTS),
            max_segment_size: size_max as usize,
            supports_flush: negotiated & (1 << 9) != 0,
        };
        if limits.max_segment_size == 0 || limits.max_segment_size < SECTOR_SIZE {
            // The adapter's fragmented-sector fallback submits one sector in
            // one data segment. This is an adapter limit, not a Virtio
            // protocol rule.
            return Err(DriverError::Unsupported);
        }
        let is_read_only = negotiated & (1 << 5) != 0;
        let mode = match completion_signal {
            Some(signal) => IrqMode::Irq(signal),
            None => IrqMode::Polled,
        };
        let mut queues = ops.find_vqs(&[QueueSpec {
            index: 0,
            depth: QUEUE_SIZE,
            mode,
        }])?;
        if queues.len() != 1 {
            ops.del_vqs(queues);
            return Err(DriverError::BadState);
        }
        let mut queue = queues.pop().expect("length checked");
        if is_irq_driven {
            // Delivery stays masked until the host installs its completion
            // executor and calls enable_interrupts (old try_new_irq shape).
            queue.mask_interrupt();
        }
        ops.finish_init();
        let index = VD_INDEX.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            state: SpinNoIrq::new(BlockState {
                queue: Some(queue),
                ops: Some(ops),
                requests: BlockRequests::new(QUEUE_SIZE),
                is_irq_driven,
                is_accepting: true,
                is_suspended: false,
                active_requests: 0,
                drain_notification: None,
                ring_violated: false,
            }),
            limits,
            negotiated,
            num_blocks,
            is_read_only,
            name: alloc::format!("vd{}", vd_name(index)),
            index,
        })
    }

    /// Quiesces a drained disk while retaining publication and request storage.
    /// The host must exclude new producers and serialize PM against removal.
    /// Busy leaves the device accepting so the coordinator can roll back/retry.
    ///
    /// # Errors
    /// Returns ResourceBusy while closing or with outstanding requests, BadState
    /// after transport removal.
    pub fn suspend(&self) -> DriverResult<()> {
        let mut state = self.state.lock();
        if !state.is_accepting || state.active_requests != 0 || !state.requests.is_drained() {
            return Err(DriverError::ResourceBusy);
        }
        let queue = state.queue.as_mut().ok_or(DriverError::BadState)?;
        // c3a suspend building block: mask the queue, then acknowledge at
        // the device level (vendor device/blk.rs:107-113 shape — the drain
        // precondition is checked above exactly like the vendor's
        // queue.is_empty() gate).
        queue.mask_interrupt();
        state.ops_mut().ack_interrupt();
        state.is_accepting = false;
        state.is_suspended = true;
        Ok(())
    }

    /// Rebuilds the drained disk after power loss, retaining its identity.
    /// IRQ routing must already be accessible and producers remain excluded
    /// until this succeeds. Failure leaves admission closed for fatal recovery.
    ///
    /// The round trip is the c3a contract sequence: device reset with
    /// spin-loop acknowledgement, `begin_init` re-entry with the stored
    /// negotiated bits (the device layer owns the consistency check — a
    /// feature drift is Unsupported), geometry re-read, ring republish
    /// through `restore_empty` (zero allocation), re-arm.
    ///
    /// # Errors
    /// Returns BadState without owned suspended transport, Unsupported on
    /// negotiated-feature or capacity drift, or the transport/ring error.
    pub fn resume(&self) -> DriverResult<()> {
        let mut state = self.state.lock();
        if !state.is_suspended {
            return Err(DriverError::BadState);
        }
        let is_irq_driven = state.is_irq_driven;
        let negotiated = self.negotiated;
        // Reset acknowledgement spin (vendor device/blk.rs:124-127 shape):
        // the device may delay clearing the status register.
        state.ops_mut().set_status(DeviceStatus::empty());
        while state.ops_mut().status() != DeviceStatus::empty() {
            core::hint::spin_loop();
        }
        let again = state.ops_mut().begin_init(negotiated);
        if again != negotiated {
            return Err(DriverError::Unsupported);
        }
        // Geometry must not drift across the power loss (vendor
        // device/blk.rs:132-138 capacity check, r7b: read generation-
        // stable like the establishment sample).
        // SAFETY: offsets 0/4 as at establishment (spec §5.2.4).
        let resumed = {
            let ops_ref = &mut *state.ops_mut();
            crate::read_config_stable(ops_ref, || {
                // SAFETY: virtio-blk config space exposes at least the
                // 16-byte common capacity prefix (spec §5.2.4 offset 0);
                // the transport clamps reads beyond the probed window and
                // u32 alignment holds for 4-byte offsets.
                let low = unsafe { ops_ref.read_config::<u32>(0) }?;
                // SAFETY: offset 4 is the capacity high word paired with
                // the low read above (spec §5.2.4, same window guarantee).
                let high = unsafe { ops_ref.read_config::<u32>(4) }?;
                Ok((u64::from(high) << 32) | u64::from(low))
            })
            .map_err(as_driver_error)?
        };
        if resumed != self.num_blocks {
            return Err(DriverError::Unsupported);
        }
        {
            let queue = state.queue.as_mut().ok_or(DriverError::BadState)?;
            queue.restore_empty().map_err(as_driver_error)?;
        }
        state.ops_mut().finish_init();
        if is_irq_driven && let Some(queue) = state.queue.as_mut() {
            queue.arm_interrupt();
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
            .queue
            .as_mut()
            .expect("live block transport")
            .arm_interrupt();
    }

    /// Suppresses queue interrupts after admitted I/O has drained during close.
    /// This does not unregister the shell's device interrupt or stop an
    /// in-flight callback.
    pub fn disable_interrupts(&self) {
        let mut state = self.state.lock();
        if let Some(queue) = state.queue.as_mut() {
            queue.mask_interrupt();
        }
        state.ops_mut().ack_interrupt();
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
        let mut completed = RequestList::new(RequestAdapter::NEW);
        let is_drained = {
            let mut state = self.state.lock();
            assert!(
                state.is_accepting || state.is_suspended || state.queue.is_none(),
                "concurrent block close"
            );
            state.is_suspended = false;
            state.is_accepting = false;
            // c8/r4 teardown fallback: after a ring violation no reclaim
            // will ever retire the outstanding nodes, so waiting for the
            // drain would deadlock the close (active_requests could never
            // reach zero). Force-retire every unfinished node with a
            // terminal Io error — same terminal semantics as the boot
            // lane — while the ring/DMA stay leak-clean for the sentinel
            // log. finish_requests below decrements active per node and
            // fires the drain notification through the normal path.
            // r7a (xreview Lc4ca97b0f High): force_retire must not FREE
            // nodes while the violating device may still DMA into them.
            // Collect first (nodes parked in `completed`, memory held,
            // no BIO returned yet); the release below happens only after
            // the acknowledged reset made the device relinquish the ring.
            let violated = state.ring_violated;
            if violated {
                state.requests.force_retire(&mut completed);
            }
            let is_drained = if violated || state.active_requests == 0 {
                violated || state.active_requests == 0
            } else {
                state.drain_notification = Some(notification.clone());
                false
            };
            if violated {
                // Violation lane SKIPS the normal drain wait (waiting for
                // a violator to complete normally is itself the dead end —
                // architect timing note): acknowledged reset right here,
                // MMIO spin under the lock in the suspend shape (blk.rs
                // resume uses the same), then the nodes retire safely.
                state.ops_mut().set_status(DeviceStatus::empty());
                while state.ops_mut().status() != DeviceStatus::empty() {
                    core::hint::spin_loop();
                }
            }
            is_drained
        };
        // Retire the collected nodes OUTSIDE the state lock (complete()
        // may run waiter wakeups). Reached only after the reset above for
        // the violation lane, so the device has relinquished every buffer.
        self.finish_requests(completed);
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
        let (queue, mut ops) = {
            let mut state = self.state.lock();
            assert!(!state.is_accepting && state.active_requests == 0);
            assert!(state.requests.is_drained());
            // Move the seam handle out so the teardown below runs with no
            // state lock held (c8 xreview Lbfc89321e: the old code
            // deliberately deallocated outside the lock; the migration
            // had pulled it back in).
            (state.queue.take(), state.ops.take())
        };
        // del_vqs masks delivery, releases the ring through the queue's Drop
        // (no outstanding submissions: asserted drained above) and retires the
        // dispatch slot; the shell's device interrupt goes with the last slot
        // (remove-ordering duty, design §4). Task context required and NO
        // lock held: ring deallocation and the coherent release are
        // sleepable-path duties (c3a lease discipline).
        if let (Some(queue), Some(ops)) = (queue, ops.as_mut()) {
            ops.del_vqs(Vec::from([queue]));
        }
        let mut state = self.state.lock();
        if state.ops.is_none() {
            state.ops = ops;
        }
    }

    /// Returns the discovery-order disk index retained for driver cleanup and
    /// `gendisk` minor allocation.
    pub const fn index(&self) -> u32 {
        self.index
    }
}

impl<D: VirtioDeviceOps> Device for VirtIoBlkDev<D> {
    fn name(&self) -> &str {
        &self.name
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Block
    }
}

impl<D: VirtioDeviceOps> BlockDeviceOperations for VirtIoBlkDev<D> {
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

unittest::path_mod_test!(blk_unittest, "../ut-tests/blk_unittest.rs");

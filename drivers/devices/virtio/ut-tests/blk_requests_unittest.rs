// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::{vec, vec::Vec};
use kalloc_types::KBox;
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

use block::{Gendisk, completion::{BlockCompletionOperations, BlockSignals}};
use unittest::{assert, assert_eq, def_test, TestResult};
use virtio_drivers::{
    BufferDirection, Hal, PhysAddr, StaticHal,
    transport::{DeviceStatus, DeviceType, InterruptStatus, Transport},
};

use driver_os_api::{
    IrqHandler, IrqHandlerToken, IrqOp, IrqResource, IrqTrigger, ResError, Virq,
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use super::*;
use crate::mock_virtio::{MockHal, MockTransport};
use crate::ops_shell::OpsShell;

static MAPPINGS: AtomicUsize = AtomicUsize::new(0);
/// Identity-mapped HAL with mapping-retirement accounting for block tests.
pub struct TrackedHal;
// SAFETY: delegates allocation and address translation to the identity-mapped
// test HAL; counts only mappings from this test HAL, never production mappings.
unsafe impl Hal for TrackedHal {
    fn dma_alloc(
        pages: usize,
        direction: BufferDirection,
        platform: bool,
    ) -> (PhysAddr, NonNull<u8>) {
        MockHal::dma_alloc(pages, direction, platform)
    }

    unsafe fn dma_dealloc(
        paddr: PhysAddr,
        vaddr: NonNull<u8>,
        pages: usize,
        platform: bool,
    ) -> i32 {
        // SAFETY: exact allocation tuple forwarded unchanged to its allocator.
        unsafe { MockHal::dma_dealloc(paddr, vaddr, pages, platform) }
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        // SAFETY: forwards the mock's valid identity-mapped address contract.
        unsafe { MockHal::mmio_phys_to_virt(paddr, size) }
    }

    unsafe fn share(buffer: NonNull<[u8]>, direction: BufferDirection, platform: bool) -> PhysAddr {
        MAPPINGS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the request retains this exact buffer through unshare.
        unsafe { MockHal::share(buffer, direction, platform) }
    }

    unsafe fn unshare(
        paddr: PhysAddr,
        buffer: NonNull<[u8]>,
        direction: BufferDirection,
        platform: bool,
    ) {
        // SAFETY: the dependency returns the same share tuple when popping it.
        unsafe { MockHal::unshare(paddr, buffer, direction, platform) };
        core::assert!(MAPPINGS.fetch_sub(1, Ordering::Relaxed) > 0);
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// Queue memory and completions owned by the fake device side of a block test.
#[derive(Default)]
pub struct Hardware {
    /// Every status written by the driver (r7a/F1: lets completion
    /// callbacks assert the device relinquished BEFORE buffers were freed).
    status_log: Vec<DeviceStatus>,
    descriptors: usize,
    available: usize,
    used: usize,
    depth: usize,
    seen: u16,
    completed: u16,
    submitted: Vec<u16>,
    is_immediate: bool,
    is_pending_irq: bool,
    data_addresses: Vec<usize>,
}

impl Hardware {
    /// Whether the fake still has a live driver-owned descriptor queue.
    pub fn is_queue_live(&self) -> bool {
        self.descriptors != 0
    }

    /// Whether the driver acknowledged a full reset (empty status write)
    /// — the relinquish point for the r7a/F1 ordering pin.
    pub fn saw_reset(&self) -> bool {
        self.status_log.iter().any(DeviceStatus::is_empty)
    }

    /// Completes the currently submitted batch; invoked by the test device task.
    pub fn complete_pending(&mut self) -> usize {
        let tokens = self.submitted[usize::from(self.completed)..].to_vec();
        let count = tokens.len();
        for token in tokens.into_iter().rev() {
            self.complete(token, 0);
        }
        count
    }

    /// Number of requests observed by the fake device, including retired ones.
    pub fn submitted_count(&self) -> usize {
        self.submitted.len()
    }

    fn notified(&mut self) {
        core::assert_ne!(self.available, 0);
        let available = self.available as *const u16;
        // SAFETY: queue_set retains the aligned avail ring through queue_unset;
        // offset one selects its index field under the fake hardware lock.
        let index_ptr = unsafe { available.add(1) };
        // SAFETY: The driver published this initialized avail index before notify.
        let end = unsafe { index_ptr.read_volatile() };
        while self.seen != end {
            // SAFETY: Modulo depth selects an in-bounds avail ring entry, after
            // the two-word header, in the live queue allocation.
            let slot = unsafe { available.add(2 + usize::from(self.seen) % self.depth) };
            // SAFETY: The driver initialized this aligned slot before publishing end.
            let token = unsafe { slot.read_volatile() };
            self.submitted.push(token);
            self.seen = self.seen.wrapping_add(1);
            if self.is_immediate {
                self.complete(token, 0);
            }
        }
    }

    fn complete(&mut self, token: u16, status: u8) {
        core::assert!(usize::from(token) < self.depth);
        core::assert_ne!(self.descriptors, 0);
        let mut table = self.descriptors as *const Descriptor;
        let mut index = usize::from(token);
        let mut count = self.depth;
        // SAFETY: token was checked against the live published descriptor table's
        // depth; queue_set keeps its allocation valid under the hardware lock.
        let head_ptr = unsafe { table.add(index) };
        // SAFETY: The driver initialized this aligned descriptor before notify.
        let head = unsafe { head_ptr.read_volatile() };
        if head.flags & 4 != 0 {
            table = head.address as *const Descriptor;
            index = 0;
            count = head.len as usize / core::mem::size_of::<Descriptor>();
        }
        for step in 0..count {
            core::assert!(index < count);
            // SAFETY: index is checked against the direct/indirect table length;
            // TrackedHal identity addresses refer to live driver-owned tables.
            let descriptor_ptr = unsafe { table.add(index) };
            // SAFETY: The published descriptor is initialized and aligned, and
            // no driver mutation overlaps this hardware-locked completion.
            let descriptor = unsafe { descriptor_ptr.read_volatile() };
            let address = descriptor.address as *mut u8;
            if step != 0 && descriptor.flags & 1 != 0 {
                self.data_addresses.push(address as usize);
            }
            if descriptor.flags & 2 != 0 {
                if descriptor.flags & 1 == 0 {
                    // SAFETY: The writable descriptor grants this fake device
                    // one live response byte, mapped identically by TrackedHal.
                    unsafe { address.write_volatile(status) };
                } else {
                    // SAFETY: The writable descriptor grants descriptor.len
                    // live bytes retained by the submitting driver until completion.
                    unsafe { address.write_bytes(0xa5, descriptor.len as usize) };
                }
            }
            if descriptor.flags & 1 == 0 {
                break;
            }
            core::assert!(step + 1 < count, "cyclic fake descriptor chain");
            index = usize::from(descriptor.next);
        }
        let used = self.used as *mut u8;
        // SAFETY: queue_set retains the used ring; modulo depth selects an
        // eight-byte entry after its four-byte header, aligned for u32 access.
        let slot = unsafe {
            used.add(4 + (usize::from(self.completed) % self.depth) * 8)
                .cast::<u32>()
        };
        // SAFETY: The fake device owns this in-bounds used-ring token field.
        unsafe { slot.write_volatile(u32::from(token)) };
        // SAFETY: The second u32 is within the same eight-byte used-ring entry.
        let length = unsafe { slot.add(1) };
        // SAFETY: The fake exclusively writes the initialized, aligned used entry.
        unsafe { length.write_volatile(0) };
        core::sync::atomic::fence(Ordering::Release);
        self.completed = self.completed.wrapping_add(1);
        // SAFETY: The u16 used index is at byte offset two of the live ring header.
        let used_index = unsafe { used.add(2).cast::<u16>() };
        // SAFETY: The fake owns this aligned index; the release fence publishes
        // the completed entry before the driver can observe the new index.
        unsafe { used_index.write_volatile(self.completed) };
        self.is_pending_irq = true;
    }
}

/// Transport that publishes actual dependency rings to the fake device.
pub struct QueueTransport {
    base: MockTransport,
    hardware: Arc<SpinNoIrq<Hardware>>,
}
impl Transport for QueueTransport {
    fn device_type(&self) -> DeviceType {
        self.base.device_type()
    }

    fn read_device_features(&mut self) -> u64 {
        self.base.read_device_features()
    }

    fn write_driver_features(&mut self, features: u64) {
        self.base.write_driver_features(features);
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.base.max_queue_size(queue)
    }

    fn notify(&mut self, _queue: u16) {
        self.hardware.lock().notified();
    }

    fn get_status(&self) -> DeviceStatus {
        self.base.get_status()
    }

    fn set_status(&mut self, status: DeviceStatus) {
        // Record for the reset-before-retire ordering assertion.
        self.hardware.lock().status_log.push(status);
        self.base.set_status(status);
    }

    fn set_guest_page_size(&mut self, size: u32) {
        self.base.set_guest_page_size(size);
    }

    fn requires_legacy_layout(&self) -> bool {
        false
    }

    fn queue_set(
        &mut self,
        _queue: u16,
        size: u32,
        descriptors: PhysAddr,
        available: PhysAddr,
        used: PhysAddr,
    ) {
        let mut hardware = self.hardware.lock();
        hardware.depth = size as usize;
        hardware.descriptors = descriptors as usize;
        hardware.available = available as usize;
        hardware.used = used as usize;
    }

    fn queue_unset(&mut self, _queue: u16) {
        let mut hardware = self.hardware.lock();
        hardware.descriptors = 0;
        hardware.available = 0;
        hardware.used = 0;
    }

    fn queue_used(&mut self, _queue: u16) -> bool {
        false
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        if core::mem::take(&mut self.hardware.lock().is_pending_irq) {
            InterruptStatus::from_bits_truncate(1)
        } else {
            InterruptStatus::empty()
        }
    }

    fn read_config_generation(&self) -> u32 {
        self.base.read_config_generation()
    }

    fn read_config_space<V: FromBytes + IntoBytes>(
        &self,
        offset: usize,
    ) -> virtio_drivers::Result<V> {
        self.base.read_config_space(offset)
    }

    fn write_config_space<V: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: V,
    ) -> virtio_drivers::Result<()> {
        self.base.write_config_space(offset, value)
    }
}

type DiskOps = OpsShell<QueueTransport, TrackedHal, StaticHal<TrackedHal>, 16>;
type Disk = VirtIoBlkDev<DiskOps>;

/// Captures the shell's device-level ISR shim so tests can fire the full
/// production IRQ path (ack + dispatch), replacing the retired direct
/// `IrqHandler` call.
struct CaptureIrq {
    last: SpinNoIrq<Option<Arc<dyn IrqHandler>>>,
}
// SAFETY: handler storage is lock-guarded; the shim is Send+Sync.
unsafe impl Send for CaptureIrq {}
// SAFETY: same storage; all access is through the internal lock.
unsafe impl Sync for CaptureIrq {}
impl IrqOp for CaptureIrq {
    fn request_irq(
        &self,
        _irq: IrqResource,
        handler: Arc<dyn IrqHandler>,
    ) -> Result<IrqHandlerToken, ResError> {
        *self.last.lock() = Some(handler);
        Ok(IrqHandlerToken::shared_action(1))
    }
    fn release_irq(&self, _irq: IrqResource, _token: IrqHandlerToken) {
        *self.last.lock() = None;
    }
    fn set_irq_enabled(&self, _irq: IrqResource, _enabled: bool) {}
}
static CAPTURE: CaptureIrq = CaptureIrq { last: SpinNoIrq::new(None) };
const TEST_IRQ: IrqResource = IrqResource::plain(Virq::new(9), IrqTrigger::LevelHigh);

/// Fires the captured shim exactly like the real interrupt line.
/// Public so the kdevmanager-side block integration tests drive the same
/// production IRQ path (shell shim ack + dispatch) the device uses.
pub fn fire_block_test_irq() -> bool {
    let Some(handler) = CAPTURE.last.lock().clone() else {
        return false;
    };
    handler.handle(0).handled()
}

fn fire_shim() -> bool {
    fire_block_test_irq()
}

fn test_signal() -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(|| {})
}

fn disk(features: u64, is_immediate: bool) -> (Arc<Disk>, Arc<SpinNoIrq<Hardware>>) {
    block_test_disk(features, is_immediate)
}

/// Creates a test disk with the requested capacity and the default IRQ provider.
fn block_test_disk_with_capacity(
    features: u64,
    is_immediate: bool,
    capacity_sectors: u64,
) -> (Arc<Disk>, Arc<SpinNoIrq<Hardware>>) {
    let mut base = MockTransport::new();
    base.features = features;
    base.config_space.lock()[..8].copy_from_slice(&capacity_sectors.to_le_bytes());
    base.config_space.lock()[8..12].copy_from_slice(&1024u32.to_le_bytes());
    base.config_space.lock()[12..16].copy_from_slice(&(MAX_DATA_SEGMENTS as u32).to_le_bytes());
    let hardware = Arc::new(SpinNoIrq::new(Hardware {
        is_immediate,
        ..Default::default()
    }));
    let ops = DiskOps::new(
        QueueTransport {
            base,
            hardware: hardware.clone(),
        },
        Some(TEST_IRQ),
        StaticHal::default(),
        &CAPTURE,
    );
    let disk = Arc::new(Disk::try_new_irq(ops, test_signal()).unwrap());
    disk.enable_interrupts();
    (disk, hardware)
}

/// Creates a queue-aware fake disk using the caller's real host wait provider.
pub fn block_test_disk(features: u64, is_immediate: bool) -> (Arc<Disk>, Arc<SpinNoIrq<Hardware>>) {
    block_test_disk_with_capacity(features, is_immediate, 1024)
}

/// Provider/signal-injectable disk builder. The device interrupt is
/// registered inside `try_new_irq` (the shell's `find_vqs`), so a caller
/// that passes its own `provider` observes registration/release exactly
/// where the production shell performs it — this is how the kdevmanager
/// activation tests watch the IRQ lifecycle after the c3b move.
pub fn block_test_disk_with(
    features: u64,
    is_immediate: bool,
    irq: IrqResource,
    provider: &'static dyn IrqOp,
    signal: Arc<dyn Fn() + Send + Sync>,
) -> (Arc<Disk>, Arc<SpinNoIrq<Hardware>>) {
    block_test_disk_try_with(features, is_immediate, irq, provider, signal)
        .expect("disk establishment must succeed")
}

/// Fallible variant: a failing `provider.request_irq` (or transport error)
/// surfaces here. On failure the queue ring built before the ISR shim is
/// released by the queue's Drop (queue_unset), so the fake transport's
/// queue goes inert exactly as the production failure path leaves it.
pub fn block_test_disk_try_with(
    features: u64,
    is_immediate: bool,
    irq: IrqResource,
    provider: &'static dyn IrqOp,
    signal: Arc<dyn Fn() + Send + Sync>,
) -> DriverResult<(Arc<Disk>, Arc<SpinNoIrq<Hardware>>)> {
    let mut base = MockTransport::new();
    base.features = features;
    base.config_space.lock()[..8].copy_from_slice(&1024u64.to_le_bytes());
    base.config_space.lock()[8..12].copy_from_slice(&1024u32.to_le_bytes());
    base.config_space.lock()[12..16].copy_from_slice(&(MAX_DATA_SEGMENTS as u32).to_le_bytes());
    let hardware = Arc::new(SpinNoIrq::new(Hardware {
        is_immediate,
        ..Default::default()
    }));
    let ops = DiskOps::new(
        QueueTransport {
            base,
            hardware: hardware.clone(),
        },
        Some(irq),
        StaticHal::default(),
        provider,
    );
    let disk = Disk::try_new_irq(ops, signal)?;
    disk.enable_interrupts();
    Ok((Arc::new(disk), hardware))
}

/// Same as `block_test_disk_try_with` but hands back the hardware handle
/// even when establishment fails — so failure-lane tests can observe the
/// transport side (r14, xreview L6ec76001: ring release was claimed but
/// never asserted because the handle died with the Err).
/// Establishment outcome paired with the observable transport handle.
pub(crate) type DiskTryWithHw = (
    DriverResult<(Arc<Disk>, Arc<SpinNoIrq<Hardware>>)>,
    Arc<SpinNoIrq<Hardware>>,
);

pub fn block_test_disk_with_hw(
    features: u64,
    is_immediate: bool,
    irq: IrqResource,
    provider: &'static dyn IrqOp,
    signal: Arc<dyn Fn() + Send + Sync>,
) -> DiskTryWithHw {
    let mut base = MockTransport::new();
    base.features = features;
    base.config_space.lock()[..8].copy_from_slice(&1024u64.to_le_bytes());
    base.config_space.lock()[8..12].copy_from_slice(&1024u32.to_le_bytes());
    base.config_space.lock()[12..16].copy_from_slice(&(MAX_DATA_SEGMENTS as u32).to_le_bytes());
    let hardware = Arc::new(SpinNoIrq::new(Hardware {
        is_immediate,
        ..Default::default()
    }));
    let ops = DiskOps::new(
        QueueTransport {
            base,
            hardware: hardware.clone(),
        },
        Some(irq),
        StaticHal::default(),
        provider,
    );
    let result = Disk::try_new_irq(ops, signal).map(|disk| {
        disk.enable_interrupts();
        (Arc::new(disk), hardware.clone())
    });
    (result, hardware)
}

#[derive(Default)]
struct Signals {
    completion: AtomicUsize,
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn polling_requests_reclaim_split_transfers_without_interrupts() {
    let mut base = MockTransport::new();
    base.features = (1 << 1) | (1 << 2); // SIZE_MAX and SEG_MAX.
    base.config_space.lock()[..8].copy_from_slice(&1024u64.to_le_bytes());
    base.config_space.lock()[8..12].copy_from_slice(&1024u32.to_le_bytes());
    base.config_space.lock()[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    let hardware = Arc::new(SpinNoIrq::new(Hardware {
        is_immediate: true,
        ..Default::default()
    }));
    let ops = DiskOps::new(
        QueueTransport {
            base,
            hardware: hardware.clone(),
        },
        None,
        StaticHal::default(),
        &CAPTURE,
    );
    let disk = Arc::new(Disk::try_new(ops).unwrap());
    assert!(!disk.state.lock().is_irq_driven);
    assert_eq!(
        disk.limits.max_segments,
        MAX_DATA_SEGMENTS
    );
    let device = view(&disk);
    for operation in [BioOperation::Read, BioOperation::Write] {
        let before = hardware.lock().completed;
        let result = Arc::new(SpinNoIrq::new(None));
        let completed = result.clone();
        device.submit_bio(block::Bio::new(
            device.clone(),
            7,
            operation,
            vec![block::BioVec::new(vec![0x3c; 16 * 1024].into_boxed_slice())],
            move |status, vectors| *completed.lock() = Some((status, vectors)),
        ));
        // notify drives the fake device; only the polling path can reclaim its
        // used descriptors and submit the suffix. No IRQ executor runs here.
        let (status, vectors) = result.lock().take().expect("polling completes inline");
        assert_eq!(status, Ok(()));
        let expected = if operation == BioOperation::Read {
            0xa5
        } else {
            0x3c
        };
        assert!(vectors[0].bytes().iter().all(|byte| *byte == expected));
        assert_eq!(hardware.lock().completed - before, 2);
        assert!(disk.state.lock().requests.is_drained());
        assert_eq!(disk.state.lock().active_requests, 0);
        assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
    }
    let drained = Arc::new(Signals::default());
    disk.begin_close(drained.clone());
    assert_eq!(drained.completion.load(Ordering::Relaxed), 1);
    disk.finish_close();
    assert!(!hardware.lock().is_queue_live());
}
#[def_test(serial)]
fn closing_a_suspended_disk_prevents_late_resume() {
    let (disk, hardware) = disk(0, false);
    disk.suspend().unwrap();
    let drained = Arc::new(Signals::default());
    disk.begin_close(drained.clone());
    assert_eq!(drained.completion.load(Ordering::Relaxed), 1);
    assert_eq!(disk.resume(), Err(driver_base::DriverError::BadState));
    assert!(!disk.state.lock().is_accepting);
    disk.disable_interrupts();
    disk.finish_close();
    assert!(!hardware.lock().is_queue_live());
    assert_eq!(disk.resume(), Err(driver_base::DriverError::BadState));
}

impl BlockSignals for Signals {
    fn notify_completion(&self) {
        self.completion.fetch_add(1, Ordering::Relaxed);
    }
}

fn view(disk: &Arc<Disk>) -> Arc<block::BlockDevice> {
    block::Gendisk::alloc_mq(
        alloc::string::String::from("virtio-test"),
        0,
        0,
        1,
        disk.clone(),
    )
    .unwrap()
    .part0()
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: the test submits production owned BioVec \
              allocations and retains them until deterministic device completion"
)]
fn large_bio_completion_publishes_device_data_after_dma_unmap() {
    let (disk, hardware) = block_test_disk_with_capacity(0, false, 4096);
    let device = Gendisk::alloc_mq(
        alloc::string::String::from("large-bio-dma-test"),
        0,
        0,
        1,
        disk.clone(),
    )
    .unwrap()
    .part0();

    for bytes in [4096, 64 * 1024, 1024 * 1024] {
        let result = Arc::new(SpinNoIrq::new(None));
        let completed = result.clone();
        let bio = block::Bio::new(
            device.clone(),
            0,
            BioOperation::Read,
            vec![block::BioVec::new(vec![0x5a; bytes].into_boxed_slice())],
            move |status, vectors| {
                *completed.lock() = Some((status, vectors, MAPPINGS.load(Ordering::Acquire)));
            },
        );
        device.submit_bio(bio);
        assert!(result.lock().is_none(), "BIO must wait for fake device completion");
        assert!(MAPPINGS.load(Ordering::Acquire) > 0);

        while result.lock().is_none() {
            let completed_requests = hardware.lock().complete_pending();
            assert!(completed_requests > 0, "pending BIO must reach the fake device");
            assert!(fire_shim(), "completion IRQ shim must claim the used ring");
            while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
        }

        let (status, vectors, mappings_at_completion) = result.lock().take().unwrap();
        assert_eq!(status, Ok(()));
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].bytes().len(), bytes);
        assert!(
            vectors[0].bytes().iter().all(|byte| *byte == 0xa5),
            "fake device data must be visible in the BIO when completion is published"
        );
        assert_eq!(mappings_at_completion, 0);
        assert_eq!(MAPPINGS.load(Ordering::Acquire), 0);
    }

    let drained = Arc::new(Signals::default());
    disk.begin_close(drained.clone());
    assert_eq!(drained.completion.load(Ordering::Relaxed), 1);
    disk.disable_interrupts();
    disk.finish_close();
    assert!(!hardware.lock().is_queue_live());
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn request_read_write_flush_complete_without_driver_copy() {
    for features in [1 << 9, (1 << 9) | (1 << 28)] {
        for operation in [BioOperation::Read, BioOperation::Write, BioOperation::Flush] {
            for status in [0, 1, 2] {
                let (disk, hardware) = disk(features, false);
                let device = view(&disk);
                let buffer = vec![0u8; SECTOR_SIZE].into_boxed_slice();
                let address = buffer.as_ptr() as usize;
                let vectors = if operation == BioOperation::Flush {
                    Vec::new()
                } else {
                    vec![block::BioVec::new(buffer)]
                };
                let result = Arc::new(SpinNoIrq::new(None));
                let completed = result.clone();
                device.submit_bio(block::Bio::new(
                    device.clone(),
                    if operation == BioOperation::Flush {
                        0
                    } else {
                        3
                    },
                    operation,
                    vectors,
                    move |status, vectors| {
                        *completed.lock() = Some((status, vectors));
                    },
                ));
                assert!(result.lock().is_none());
                assert!(MAPPINGS.load(Ordering::Relaxed) > 0);
                let token = hardware.lock().submitted[0];
                hardware.lock().complete(token, status);
                assert!(fire_shim(), "shim must claim the pending queue IRQ");
                while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
                assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
                let (actual, vectors) = result.lock().take().unwrap();
                assert_eq!(
                    actual,
                    match status {
                        0 => Ok(()),
                        1 => Err(DriverError::Io),
                        _ => Err(DriverError::Unsupported),
                    }
                );
                if operation != BioOperation::Flush {
                    assert_eq!(hardware.lock().data_addresses[0], address);
                    assert_eq!(vectors[0].bytes().as_ptr() as usize, address);
                }
                if operation == BioOperation::Read {
                    assert!(vectors[0].bytes().iter().all(|byte| *byte == 0xa5));
                }
                while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
                assert!(result.lock().is_none());
            }
        }
    }
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn submit_batch_then_wait_preserves_fifo_and_owned_scatter_memory() {
    let (disk, hardware) = disk(0, false);
    let device = view(&disk);
    let mut waits = Vec::new();
    for _ in 0..24 {
        // Memory boundaries need not even align to 512-byte sectors.
        let vectors = vec![
            block::BioVec::new(vec![0; 17].into_boxed_slice()),
            block::BioVec::new(vec![0; 495].into_boxed_slice()),
        ];
        let (bio, wait) =
            block::completion::BioWait::prepare(device.clone(), 0, BioOperation::Read, vectors)
                .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
        device.submit_bio(bio);
        waits.push(wait);
    }
    // All submissions returned without a caller waiting or hardware completing.
    assert_eq!(hardware.lock().submitted_count(), 5);
    assert_eq!(disk.state.lock().active_requests, 24);
    let drain = Arc::new(Signals::default());
    disk.begin_close(drain.clone());
    assert_eq!(drain.completion.load(Ordering::Relaxed), 0);
    // Dropping a waiting handle must not free pending or DMA-owned data.
    drop(waits.pop());
    while hardware.lock().completed < 24 {
        hardware.lock().complete_pending();
        while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
    }
    for wait in waits {
        let (status, vectors) = wait.wait();
        status.unwrap();
        assert_eq!(vectors[0].bytes().len(), 17);
        assert_eq!(vectors[1].bytes().len(), 495);
        assert!(
            vectors
                .iter()
                .all(|v| v.bytes().iter().all(|byte| *byte == 0xa5))
        );
    }
    assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
    assert_eq!(drain.completion.load(Ordering::Relaxed), 1);
    disk.disable_interrupts();
    disk.finish_close();
    assert!(!hardware.lock().is_queue_live());
    assert_eq!(device.read_block(0, &mut [0; 512]), Err(DriverError::Io));
    disk.finish_close();
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn request_immediate_completion_and_noop_flush() {
    let (disk, hardware) = disk(0, true);
    let device = view(&disk);
    let (bio, wait) = block::completion::BioWait::prepare(
        device.clone(),
        0,
        BioOperation::Read,
        vec![block::BioVec::new(vec![0; 512].into_boxed_slice())],
    )
    .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
    device.submit_bio(bio);
    while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
    assert!(wait.wait().0.is_ok());
    assert_eq!(device.flush(), Ok(()));
    assert_eq!(hardware.lock().submitted_count(), 1);
    assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and retains that owner until DMA retirement and terminal completion"
)]
fn completion_budget_keeps_unprocessed_dma_owned_and_close_waiting() {
    let (disk, hardware) = disk(1 << 28, false);
    let device = view(&disk);
    let returned = Arc::new(AtomicUsize::new(0));
    let count = COMPLETION_BATCH_TRANSFERS * 2;
    for _ in 0..count {
        let returned = returned.clone();
        device.submit_bio(block::Bio::new(
            device.clone(),
            0,
            BioOperation::Read,
            vec![block::BioVec::new(vec![0; SECTOR_SIZE].into_boxed_slice())],
            move |status, vectors| {
                core::assert_eq!(status, Ok(()));
                core::assert!(vectors[0].bytes().iter().all(|byte| *byte == 0xa5));
                returned.fetch_add(1, Ordering::Relaxed);
            },
        ));
    }
    assert_eq!(hardware.lock().complete_pending(), count);
    assert_eq!(
        disk.process_completed_requests(),
        BlockCompletionStatus::MorePending
    );
    assert_eq!(returned.load(Ordering::Relaxed), COMPLETION_BATCH_TRANSFERS);
    assert_eq!(
        disk.state.lock().active_requests,
        COMPLETION_BATCH_TRANSFERS
    );
    assert!(MAPPINGS.load(Ordering::Relaxed) > 0);
    let drained = Arc::new(Signals::default());
    disk.begin_close(drained.clone());
    assert_eq!(drained.completion.load(Ordering::Relaxed), 0);
    assert_eq!(
        disk.process_completed_requests(),
        BlockCompletionStatus::CaughtUp
    );
    assert_eq!(returned.load(Ordering::Relaxed), count);
    assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
    assert_eq!(drained.completion.load(Ordering::Relaxed), 1);
    disk.finish_close();
}

#[def_test(serial)]
fn request_validation_precedes_submission() {
    let (disk, hardware) = disk(1 << 5, false);
    let device = view(&disk);
    assert_eq!(device.write_block(0, &[0; 512]), Err(DriverError::ReadOnly));
    assert_eq!(
        device.read_block(0, &mut [0; 3]),
        Err(DriverError::InvalidInput)
    );
    assert_eq!(
        device.read_block(1024, &mut [0; 512]),
        Err(DriverError::InvalidInput)
    );
    assert!(hardware.lock().submitted.is_empty());
    assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn scatter_transfers_preserve_addresses_and_split_only_at_device_limits() {
    for features in [(1 << 1) | (1 << 2), (1 << 1) | (1 << 2) | (1 << 28)] {
        for operation in [BioOperation::Read, BioOperation::Write] {
            let (disk, hardware) = disk(features, false);
            let device = view(&disk);
            // Two sub-sector segments go directly to hardware. The final large
            // extent exceeds both size_max and one chain's descriptor budget.
            let vectors: Vec<_> = [17, 495, 16 * 1024]
                .into_iter()
                .map(|len| block::BioVec::new(vec![0; len].into_boxed_slice()))
                .collect();
            let addresses: Vec<_> = vectors
                .iter()
                .map(|v| v.bytes().as_ptr() as usize)
                .collect();
            let (bio, wait) =
                block::completion::BioWait::prepare(device.clone(), 7, operation, vectors)
                    .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
            device.submit_bio(bio);
            assert_eq!(hardware.lock().submitted_count(), 1);
            hardware.lock().complete_pending();
            while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
            // The common request has not completed; its remaining extent was
            // submitted by completion processing, without waking the caller.
            assert_eq!(disk.state.lock().active_requests, 1);
            assert_eq!(hardware.lock().submitted_count(), 2);
            hardware.lock().complete_pending();
            while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
            let (status, vectors) = wait.wait();
            status.unwrap();
            assert_eq!(disk.state.lock().active_requests, 0);
            assert_eq!(MAPPINGS.load(Ordering::Relaxed), 0);
            let expected: Vec<_> = addresses[..2]
                .iter()
                .copied()
                .chain((0..16).map(|i| addresses[2] + i * 1024))
                .collect();
            assert_eq!(hardware.lock().data_addresses, expected);
            assert_eq!(
                vectors
                    .iter()
                    .map(|v| v.bytes().as_ptr() as usize)
                    .collect::<Vec<_>>(),
                addresses
            );
            let value = if operation == BioOperation::Read {
                0xa5
            } else {
                0
            };
            assert!(
                vectors
                    .iter()
                    .all(|v| v.bytes().iter().all(|byte| *byte == value))
            );
        }
    }
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn node_slot_alloc_failure_completes_bio_locally_without_dangling_waiter() {
    // c7 pin: the KBox migration must not turn an allocation failure into
    // a dropped BIO. With the node slot forced to fail, queue_rq retires
    // the request synchronously with NoMemory; nothing reaches the device
    // and no waiter dangles.
    let (disk, hardware) = disk(0, true);
    let device = view(&disk);
    let (bio, wait) = block::completion::BioWait::prepare(
        device.clone(),
        0,
        BioOperation::Read,
        vec![block::BioVec::new(vec![0; 512].into_boxed_slice())],
    )
    .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
    TEST_FAIL_NEXT_NODE_ALLOC.store(1, Ordering::Relaxed);
    device.submit_bio(bio);
    let (status, _vectors) = wait.wait();
    assert!(
        matches!(status, Err(DriverError::NoMemory)),
        "forced slot-allocation failure must complete the BIO with NoMemory"
    );
    assert_eq!(hardware.lock().submitted_count(), 0);
    assert_eq!(disk.state.lock().active_requests, 0);
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn bounce_injection_gates_only_the_real_allocation_site() {
    // c7 ordering pin: the bounce slot in VirtioRequest::new is only
    // attempted when needs_bounce holds (segments beyond the device limit
    // with a non-sector extent). A plain aligned request must leave the
    // armed counter untouched, proving the seam gates the actual
    // allocation site and not the whole constructor. The deterministic
    // bounce-failure channel is the same Err(request) lane the slot pin
    // below drives end-to-end (a public-path request reaching queue_rq
    // is contract-split, so needs_bounce cannot be forced from here).
    let (disk, hardware) = disk(0, true);
    let device = view(&disk);
    let (bio, wait) = block::completion::BioWait::prepare(
        device.clone(),
        0,
        BioOperation::Read,
        vec![block::BioVec::new(vec![0; 512].into_boxed_slice())],
    )
    .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
    TEST_FAIL_NEXT_BOUNCE_ALLOC.store(1, Ordering::Relaxed);
    device.submit_bio(bio);
    while disk.process_completed_requests() == BlockCompletionStatus::MorePending {}
    let (status, _vectors) = wait.wait();
    assert!(status.is_ok(), "no bounce needed, no failure injected");
    assert_eq!(hardware.lock().submitted_count(), 1);
    assert_eq!(
        TEST_FAIL_NEXT_BOUNCE_ALLOC.load(Ordering::Relaxed),
        1,
        "counter must survive a request that never allocates a bounce"
    );
    // Leave the seam disarmed for the next test.
    TEST_FAIL_NEXT_BOUNCE_ALLOC.store(0, Ordering::Relaxed);
}

#[def_test(serial)]
fn kbox_from_slice_matches_the_retired_into_boxed_slice_shape() {
    // c7 discipline: from_slice replaces `vec![v; N].into_boxed_slice()`
    // for the bounce buffer. Pin length, content and the zero-filled
    // bounce shape; the release lane is covered by the drain/FIFO tests
    // (node drop frees bounce through the KBox owner) and the one-shot
    // allocation counts by the two failure pins above.
    let source = vec![0x5A_u8; SECTOR_SIZE];
    let Ok(boxed) = KBox::from_slice(&source) else {
        return TestResult::Failed;
    };
    assert_eq!(boxed.len(), SECTOR_SIZE);
    assert!(boxed.iter().all(|byte| *byte == 0x5A));
    let Ok(zeroed) = KBox::from_slice(&[0u8; SECTOR_SIZE]) else {
        return TestResult::Failed;
    };
    assert_eq!(zeroed.len(), SECTOR_SIZE);
    assert!(zeroed.iter().all(|byte| *byte == 0));
    // Mutating through the owner keeps the slice stable (the bounce
    // transfers rely on this while the device owns the bytes).
    let mut boxed = boxed;
    boxed[0] = 0x33;
    assert_eq!(boxed[0], 0x33);
    assert_eq!(zeroed.len(), SECTOR_SIZE);
    // r13 (xreview L6176f6862): the general-KBox half above cannot fail on
    // a regression in the BOUNCE lane itself. A runtime half is unreachable
    // from this fixture (block::Request is only minted by the contract
    // layer's RequestQueue::submit), so the bounce lane is pinned by shape
    // (sentinel family): VirtioRequest::new must arm the bounce exactly on
    // needs_bounce and zero-fill it at SECTOR_SIZE.
    let src = include_str!("../src/blk/requests.rs");
    let new_fn = src
        .split("fn new(")
        .nth(1)
        .and_then(|tail| tail.split("fn finish").next())
        .expect("VirtioRequest::new body found");
    assert!(
        new_fn.contains("needs_bounce")
            && new_fn.contains("KBox::from_slice(&[0u8; SECTOR_SIZE])"),
        "the bounce arm must stay zero-filled at SECTOR_SIZE on needs_bounce"
    );
    assert!(
        new_fn.contains("if needs_bounce {"),
        "bounce must be conditional on the over-segment check"
    );
}

#[def_test(serial)]
#[expect(
    clippy::allow_attributes,
    reason = "CG-024-lint-exceptions: Dylint lint is unknown to ordinary Clippy"
)]
#[allow(
    unknown_lints,
    std_box_in_kernel_tests,
    reason = "CG-049-no-std-box-in-kernel-tests: BioVec uses the production Box<[u8]> constructor \
              and BioMemory implementation"
)]
fn ring_violation_at_close_force_retires_waiters_without_deadlock() {
    // c8/r4 combination pin (xreview L36d806b175 + L4e697580): the device
    // posts a used head naming a slot that was never submitted. Reclaim
    // must answer Err (never panic), mark the violation, and the close
    // drain must not deadlock: begin_close force-retires every unfinished
    // node with Io so the BIO waiter terminates. Negative control: the
    // pre-fix code panicked in reclaim (whole-test abort) or deadlocked
    // in drain.wait_completion (test timeout) — neither can pass here.
    let (disk, hardware) = disk(0, false);
    let device = view(&disk);
    let (bio, wait) = block::completion::BioWait::prepare(
        device.clone(),
        0,
        BioOperation::Read,
        vec![block::BioVec::new(vec![0; SECTOR_SIZE].into_boxed_slice())],
    )
    .unwrap_or_else(|(error, _)| panic!("prepare: {error:?}"));
    device.submit_bio(bio);
    assert_eq!(hardware.lock().submitted_count(), 1);
    // Device role: publish a used entry for slot 5 — never submitted (the
    // request occupies slot 0). Used ring layout: idx u16 @ +2, first
    // entry { id u32, len u32 } @ +4.
    {
        let hw = hardware.lock();
        let used = hw.used as *mut u8;
        // SAFETY: offsets inside the used region queue_set published.
        let id_ptr = unsafe { used.add(4) } as *mut u32;
        // SAFETY: the test owns the device side of this ring (entry id).
        unsafe { id_ptr.write_volatile(5) };
        // SAFETY: same published used region (entry len).
        let len_ptr = unsafe { used.add(8) } as *mut u32;
        // SAFETY: device-side write to the used entry length.
        unsafe { len_ptr.write_volatile(0) };
        // SAFETY: same published used region (idx).
        let idx_ptr = unsafe { used.add(2) } as *mut u16;
        // SAFETY: written last so the entry is visible before the index
        // advances.
        unsafe { idx_ptr.write_volatile(1) };
    }
    assert_eq!(
        disk.process_completed_requests(),
        BlockCompletionStatus::CaughtUp,
        "a violated head surfaces CaughtUp, not a panic"
    );
    assert!(disk.state.lock().ring_violated, "violation is marked");
    assert_eq!(
        disk.state.lock().active_requests,
        1,
        "the unattributable head retired nothing"
    );
    // Watermark: establishment already wrote an empty status (device
    // reset in transport bring-up); the reset that matters for ordering
    // is one written AFTER the violation was detected.
    let log_before_close = hardware.lock().status_log.len();
// r7a/F4 fail-fast (discriminating BEFORE close: after begin_close the
    // closed-admission lane would answer Io regardless): a late BIO
    // submitted while the violation is latched but the device is still
    // open must retire immediately, never queue.
    let late = Arc::new(SpinNoIrq::new(None));
    let late_seen = late.clone();
    device.submit_bio(block::Bio::new(
        device.clone(),
        0,
        BioOperation::Read,
        vec![block::BioVec::new(vec![0; SECTOR_SIZE].into_boxed_slice())],
        move |status, _vectors| *late_seen.lock() = Some(status),
    ));
    assert_eq!(
        *late.lock(),
        Some(Err(DriverError::Io)),
        "post-violation admissions fail fast, not dangle"
    );
    assert_eq!(
        disk.state.lock().active_requests,
        1,
        "the late BIO never entered the tables"
    );
    // The close drain must not deadlock: the violation lane skips the
    // normal drain wait entirely (architect timing note) — begin_close
    // sequences reset → retire → notify.
    let drained = Arc::new(Signals::default());
    disk.begin_close(drained.clone());
    assert_eq!(
        drained.completion.load(Ordering::Relaxed),
        1,
        "force-retire fires the drain notification"
    );
    assert_eq!(disk.state.lock().active_requests, 0);
    // r7a/F1 write-after-free bell: AFTER the violation watermark, a full
    // reset (empty status) must appear — the device relinquished before
    // any buffer was freed or handed back. Pre-fix (retire without reset)
    // fails this assert; establishment's own bring-up reset sits BEFORE
    // the watermark and cannot satisfy it.
    {
        let log = hardware.lock().status_log[log_before_close..].to_vec();
        assert!(
            log.iter().any(DeviceStatus::is_empty),
            "acknowledged reset must precede the force-retire release"
        );
    }
    let (status, _vectors) = wait.wait();
    assert!(
        matches!(status, Err(DriverError::Io)),
        "the violated BIO retires with Io — no dangling waiter"
    );
    disk.finish_close();
    // Test hygiene: the violated chain's DMA mappings stay leaked BY
    // DESIGN (leak-clean: with the ring unattributable we never unmap
    // device-touched memory). Zero the fixture counter so the absolute
    // MAPPINGS assertions in the sibling tests keep their meaning.
    MAPPINGS.store(0, Ordering::Relaxed);
}

#[def_test(serial)]
fn flapping_config_generation_rejects_establishment() {
    // r7b/F10 pin (xreview Lc74b4522639): the capacity sample is read
    // generation-stably like the vendor's read_consistent. A device that
    // reports a different config generation on every sample can never
    // deliver a stable u64 — establishment must fail after the bounded
    // attempts instead of accepting a torn size. Bell: the pre-fix plain
    // double read succeeded with any (torn) pairing and this test cannot
    // observe failure at all.
    let mut base = MockTransport::new();
    base.features = 0;
    base.config_space
        .lock()
        .copy_from_slice(&[0; 256]);
    base.config_space.lock()[..8].copy_from_slice(&1024u64.to_le_bytes());
    base.config_space.lock()[8..12].copy_from_slice(&1024u32.to_le_bytes());
    base.config_space.lock()[12..16].copy_from_slice(&(MAX_DATA_SEGMENTS as u32).to_le_bytes());
    base.config_generation_changes.store(true, Ordering::Relaxed);
    let hardware = Arc::new(SpinNoIrq::new(Hardware {
        is_immediate: true,
        ..Default::default()
    }));
    let ops = DiskOps::new(
        QueueTransport {
            base,
            hardware: hardware.clone(),
        },
        None,
        StaticHal::default(),
        &CAPTURE,
    );
    let result = Disk::try_new(ops);
    assert!(
        result.is_err(),
        "an always-changing config generation must not yield an established disk"
    );
}

#[def_test]
fn not_ready_status_reaches_bio_retryable() {
    // r13 (xreview Le7104f9e, superseding the r12 roundtrip): the status
    // byte must land on the bio as a terminal DriverError WITHOUT ever
    // touching the virtio Error channel — the channel reclaim reads as
    // ring semantics. All three known families keep their identity:
    // OK -> ok, IOERR/unknown -> Io, UNSUPP -> Unsupported,
    // NOT_READY -> WouldBlock (retryable).
    use crate::blk::protocol::{BlkResp, resp_status};
    assert!(BlkResp::from_status_for_test(resp_status::OK).result().is_ok());
    assert!(matches!(
        BlkResp::from_status_for_test(resp_status::IOERR).result(),
        Err(driver_base::DriverError::Io)
    ));
    assert!(matches!(
        BlkResp::from_status_for_test(resp_status::UNSUPP).result(),
        Err(driver_base::DriverError::Unsupported)
    ));
    assert!(matches!(
        BlkResp::from_status_for_test(resp_status::NOT_READY).result(),
        Err(driver_base::DriverError::WouldBlock)
    ));
    assert!(matches!(
        BlkResp::from_status_for_test(0x7e).result(),
        Err(driver_base::DriverError::Io)
    ));
    // The ring channel is disjoint: no status byte maps into it anymore
    // (grep-enforced in seal's retired-symbol pin family).
    let src = include_str!("../src/blk/requests.rs");
    assert!(
        !src.contains("response.result().map_err"),
        "status results must never be pushed into the virtio Error channel"
    );
}

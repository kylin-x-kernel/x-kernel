// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Stable folio ownership and synchronized content access.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use kalloc::{PageRef, UsageKind, alloc_zeroed_page_ref};
use kerrno::{KError, KResult};
use khal::{
    mem::{PhysAddr, VirtAddr, p2v},
    paging::{MappingFlags, PageSize, PageTableMut, PagingError},
};
use ktask::completion::CompletionWait;
use log::warn;
use memaddr::PAGE_SIZE_4K;

use crate::PageIndex;

mod wait;
use wait::{FolioWaitBit, WaitMode};
pub(crate) mod read_parts;
pub use read_parts::FolioReadPart;

const LOCKED: u8 = 1;
const WRITEBACK: u8 = 2;
const REFERENCED: u8 = 4;
const DIRTY: u8 = 8;
const INVALIDATED: u8 = 16;
const UPTODATE: u8 = 32;

/// A reference to one stable, initialized cache page object.
///
/// Removing the cache identity does not revoke this reference or freeze its
/// bytes. Copies remain serialized with every data access to that same object.
/// Mapping owners must validate file extent under their invalidation guard.
#[derive(Clone, Debug)]
pub struct PinnedFolio {
    folio: Arc<Folio>,
}

impl PinnedFolio {
    pub(crate) fn new(folio: Arc<Folio>) -> Self {
        Self { folio }
    }

    /// Consumes this pin and publishes a read-only PTE with an ownership token.
    ///
    /// The PTE receives its own physical hold; its retirement belongs to the
    /// page table. The returned token retains this exact content object for COW.
    /// No access permissions returns None and installs no leaf or token.
    ///
    /// # Errors
    ///
    /// Rejects WRITE, DEVICE, UNCACHED and SHARED with PermissionDenied,
    /// unaligned addresses with InvalidInput, and existing PTEs with AlreadyExists.
    /// Other page-table errors retain their ordinary kernel error meaning.
    ///
    /// # Safety
    ///
    /// The caller must exclude file invalidation and validate the current file
    /// extent while publishing. Contents require their own access protocol;
    /// neither this token nor the PTE's lifetime hold grants write permission.
    pub unsafe fn map_readonly(
        self,
        page_table: &mut PageTableMut,
        vaddr: VirtAddr,
        flags: MappingFlags,
    ) -> KResult<Option<MappedFolio>> {
        if flags.intersects(
            MappingFlags::WRITE
                | MappingFlags::DEVICE
                | MappingFlags::UNCACHED
                | MappingFlags::SHARED,
        ) {
            return Err(KError::PermissionDenied);
        }
        let paddr = self.folio.paddr();
        if !PageSize::Size4K.is_aligned(vaddr.as_usize())
            || !PageSize::Size4K.is_aligned(paddr.as_usize())
        {
            return Err(KError::InvalidInput);
        }
        // The pin retains initialized backing. Cloning physical lifetime does
        // not access bytes and must not wait for the content lock.
        let reference = self
            .folio
            .page
            .try_clone_ref()
            .map_err(|_| KError::NoMemory)?;
        let has_access =
            flags.intersects(MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE);
        page_table
            .map(
                vaddr,
                reference,
                if has_access {
                    flags
                } else {
                    MappingFlags::empty()
                },
            )
            .map_err(|error| match error {
                PagingError::NoMemory => KError::NoMemory,
                PagingError::NotAligned => KError::InvalidInput,
                PagingError::NotMapped | PagingError::InvalidAddress => KError::BadAddress,
                PagingError::AlreadyMapped => KError::AlreadyExists,
                PagingError::MappedToHugePage => KError::InvalidInput,
            })?;
        Ok(has_access.then_some(MappedFolio { pin: self }))
    }

    /// Returns whether a page-table address refers to this stable page.
    pub fn matches_paddr(&self, paddr: PhysAddr) -> bool {
        self.folio.paddr() == paddr
    }

    /// Copies the original page, including after its cache identity is removed.
    ///
    /// The page's own lock synchronizes the copy with all writers. Truncate
    /// may update a retained tail, so this is not an immutable snapshot. The
    /// caller must separately validate EOF when exposing bytes to a file mapping.
    /// Must run in sleepable task context without already holding this folio.
    ///
    /// The destination type requires exactly one page and expresses the full
    /// initialization guarantee without a runtime length check.
    ///
    /// # Errors
    /// Returns [`KError::InvalidInput`] if contention requires waiting outside
    /// sleepable task context. Failure leaves the destination untouched.
    pub fn copy_to_uninit(&self, destination: &mut [MaybeUninit<u8>; PAGE_SIZE_4K]) -> KResult<()> {
        let _guard = self.folio.lock()?;
        // SAFETY: this object owns the initialized allocation for the pin's
        // lifetime; its lock serializes every safe access to these bytes.
        // The destination is writable for one page; ptr::copy permits overlap.
        unsafe {
            core::ptr::copy(
                self.folio.addr().as_ptr(),
                destination.as_mut_ptr().cast::<u8>(),
                PAGE_SIZE_4K,
            );
        }
        Ok(())
    }
}

/// Stable content identity for a file page published in a managed PTE.
///
/// Clones retain the same content object and its lock for private-file COW.
/// The PTE independently owns its physical hold. Removing this token never
/// waits for TLB retirement and cannot release a page still held by a PTE.
#[must_use = "retain the content token while private COW may read this page"]
#[derive(Clone, Debug)]
pub struct MappedFolio {
    pin: PinnedFolio,
}

impl MappedFolio {
    /// Returns whether this retained content object backs the physical page.
    pub fn matches_paddr(&self, paddr: PhysAddr) -> bool {
        self.pin.matches_paddr(paddr)
    }

    /// Copies the retained page under its content lock; see PinnedFolio::copy_to_uninit.
    pub fn copy_to_uninit(&self, destination: &mut [MaybeUninit<u8>; PAGE_SIZE_4K]) -> KResult<()> {
        self.pin.copy_to_uninit(destination)
    }

    /// Publishes another mapping of this same retained object.
    ///
    /// # Safety
    ///
    /// The publication and returned token obey PinnedFolio::map_readonly's
    /// invalidation, file-extent and PTE/TLB lifetime requirements.
    pub unsafe fn map_readonly(
        &self,
        page_table: &mut PageTableMut,
        vaddr: VirtAddr,
        flags: MappingFlags,
    ) -> KResult<Option<Self>> {
        // SAFETY: the caller supplies the same publication and lifetime proof.
        unsafe { PinnedFolio::clone(&self.pin).map_readonly(page_table, vaddr, flags) }
    }
}

/// A stable page object combining allocation, immutable identity and its lock.
#[derive(Debug)]
pub struct Folio {
    index: PageIndex,
    page: PageRef,
    flags: AtomicU8,
    state: UnsafeCell<FolioState>,
    /// G59: self-reference armed once after the folio is wrapped in its `Arc`,
    /// so `wait_for_bit` can register the folio it waits on with the
    /// abandoned-lock watchdog regardless of which lock path parked the waiter.
    me: UnsafeCell<Weak<Folio>>,
}

// SAFETY: bytes and non-atomic state require the unique folio lock token.
// Acquire/Release transfers that access between tokens, independently of tasks.
// Lock-free reads use immutable identity or atomic flags; final drop is exclusive.
unsafe impl Sync for Folio {}

#[derive(Debug, Default)]
struct FolioState {
    readahead: bool,
}

impl Folio {
    /// Allocates a zeroed, non-uptodate page not yet associated with a mapping.
    pub fn new_zeroed(index: PageIndex) -> KResult<Self> {
        let page = alloc_zeroed_page_ref(UsageKind::PageCache).map_err(|_| KError::NoMemory)?;
        crate::diag::folio_alloc();
        Ok(Self {
            index,
            page,
            flags: AtomicU8::new(0),
            state: UnsafeCell::new(FolioState::default()),
            me: UnsafeCell::new(Weak::new()),
        })
    }

    /// G59: arm the self-reference once the folio lives in its `Arc`. Called at
    /// every `Arc::new(Folio)` publication site before the folio is shared.
    ///
    /// # Safety
    /// Caller holds the only `Arc` to this freshly created folio (no concurrent
    /// reader of `me` yet), so writing the self-reference is exclusive.
    pub(crate) unsafe fn arm_self(arc: &Arc<Self>) {
        // SAFETY: the caller guarantees exclusive access to this just-created
        // folio before publication; `me` is written once here and only read
        // afterwards under the folio's publication ordering.
        unsafe { *arc.me.get() = Arc::downgrade(arc) };
    }

    fn addr(&self) -> VirtAddr {
        p2v(self.page.phys_addr())
    }

    /// Returns the immutable page index, independently of cache residency.
    pub fn index(&self) -> PageIndex {
        self.index
    }

    /// Returns the physical allocation identity without granting content access.
    pub fn paddr(&self) -> PhysAddr {
        self.page.phys_addr()
    }

    pub(crate) fn lock(&self) -> KResult<FolioGuard<'_>> {
        if let Some(guard) = self.try_lock() {
            return Ok(guard);
        }
        let wait = CompletionWait::prepare()?;
        Ok(self.lock_with(&wait))
    }

    pub(crate) fn lock_killable(&self) -> KResult<FolioGuard<'_>> {
        if let Some(guard) = self.try_lock() {
            return Ok(guard);
        }
        let wait = CompletionWait::prepare()?;
        self.lock_killable_with(&wait)
    }

    pub(super) fn lock_killable_with(&self, wait: &CompletionWait) -> KResult<FolioGuard<'_>> {
        if !self.wait_for_bit(FolioWaitBit::Locked, wait, WaitMode::Killable) {
            return Err(KError::Interrupted);
        }
        Ok(self.locked_guard())
    }

    // The operation validates sleepable context before any mutation requiring
    // mandatory cleanup. Its callbacks restore that context before returning.
    pub(super) fn lock_with(&self, wait: &CompletionWait) -> FolioGuard<'_> {
        self.wait_for_bit(FolioWaitBit::Locked, wait, WaitMode::Uninterruptible);
        self.locked_guard()
    }

    pub(crate) fn try_lock(&self) -> Option<FolioGuard<'_>> {
        self.acquire_lock().then(|| self.locked_guard())
    }

    fn acquire_lock(&self) -> bool {
        let acquired = self.flags.fetch_or(LOCKED, Ordering::Acquire) & LOCKED == 0;
        #[cfg(feature = "stats")]
        if acquired {
            wait::FOLIO_STATS.record_acquisitions(1);
        }
        acquired
    }

    fn locked_guard(&self) -> FolioGuard<'_> {
        // Both callers just acquired the unique lock token.
        FolioGuard { folio: self }
    }

    fn unlock(&self) {
        // Publish initialized bytes and state before another token acquires
        // access. No task-owned mutex or mapping lock participates in completion.
        self.clear_bit_and_wake(FolioWaitBit::Locked);
    }

    pub(super) fn is_under_writeback(&self) -> bool {
        self.flags.load(Ordering::Acquire) & WRITEBACK != 0
    }

    /// Marks this folio recently accessed, for second-chance reclaim.
    ///
    /// One relaxed atomic OR on the access path (the cost Linux's
    /// `mark_page_accessed` pays); it publishes no other state, so `Relaxed` is
    /// sufficient. Reclaim clears it via [`Self::take_referenced`] and gives a
    /// set folio one pass of grace before evicting it.
    pub(crate) fn mark_referenced(&self) {
        self.flags.fetch_or(REFERENCED, Ordering::Relaxed);
    }

    /// Clears the referenced mark, returning whether it was set.
    ///
    /// Reclaim uses this as the clock hand: a folio that was accessed since the
    /// last pass survives this pass (second chance); an unmarked one is evicted.
    pub(crate) fn take_referenced(&self) -> bool {
        self.flags.fetch_and(!REFERENCED, Ordering::Relaxed) & REFERENCED != 0
    }

    pub(super) fn wait_writeback(&self, wait: &CompletionWait) {
        // A shared bit wait observes one completion. Without the folio lock,
        // writeback may restart before this task runs, so recheck here.
        while self.is_under_writeback() {
            self.wait_for_bit(FolioWaitBit::Writeback, wait, WaitMode::Uninterruptible);
        }
    }

    // Cache residency can end while a read token retains initialization. Flags
    // keep detachment independent of that content lock; the token still owns
    // the allocation and all resources needed by completion, independently of
    // cache-residency quota released when its identity is detached.
    pub(super) fn invalidate(&self) {
        let _previous = self
            .flags
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |flags| {
                Some((flags | INVALIDATED) & !DIRTY)
            });
    }

    // Shared atomic state lets completion redirty without taking the content lock.
    pub(super) fn set_dirty(&self) {
        // Detached objects may still have pins, but cannot acquire new cache
        // dirtiness after the mapping owner has discarded their identity.
        let _previous = self
            .flags
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |flags| {
                (flags & INVALIDATED == 0).then_some(flags | DIRTY)
            });
    }

    // Publish completion with the mapping's writeback mark under its index
    // lock, then notify outside that lock when the returned hint is set.
    #[must_use = "wake writeback waiters after releasing the index lock"]
    pub(super) fn end_writeback(&self) -> bool {
        self.clear_bit(FolioWaitBit::Writeback)
    }

    pub(super) fn wake_writeback(&self) {
        self.wake_waiters(FolioWaitBit::Writeback);
    }

    /// Accesses a page before publication; published objects expose only guards.
    pub fn data(&mut self) -> &mut [u8] {
        // SAFETY: exclusive ownership of the whole object excludes all guards
        // and pins; this initialized allocation is owned by the object.
        unsafe { core::slice::from_raw_parts_mut(self.addr().as_mut_ptr(), PAGE_SIZE_4K) }
    }

    /// Marks this privately owned page initialized before publication.
    pub fn mark_uptodate(&mut self) {
        *self.flags.get_mut() |= UPTODATE;
    }

    /// Marks this privately owned page dirty before publication.
    pub fn mark_dirty(&mut self) {
        *self.flags.get_mut() |= DIRTY;
    }

    /// Returns whether this page is dirty.
    pub fn is_dirty(&self) -> bool {
        self.flags.load(Ordering::Acquire) & DIRTY != 0
    }

    /// Returns whether this page is initialized.
    pub fn is_uptodate(&self) -> bool {
        self.flags.load(Ordering::Acquire) & UPTODATE != 0
    }
}

impl Drop for Folio {
    fn drop(&mut self) {
        crate::diag::folio_drop();
        debug_assert_eq!(*self.flags.get_mut() & LOCKED, 0);
        let writeback = *self.flags.get_mut() & WRITEBACK != 0;
        let dirty = *self.flags.get_mut() & DIRTY != 0;
        if dirty || writeback {
            warn!(
                "dropping folio {} with dirty={} writeback={}",
                self.index, dirty, writeback
            );
        }
        // Cache quota ended when the index entry was detached. Physical backing
        // follows PageRef; managed PTEs can retain it after this object drops.
    }
}

/// Restricted mutable access while the folio's task-independent lock is held.
///
/// It never exposes a mutable reference to the owning Folio, so callbacks
/// cannot replace or move out a published allocation or its synchronization.
pub struct FolioGuard<'a> {
    folio: &'a Folio,
}

impl Drop for FolioGuard<'_> {
    fn drop(&mut self) {
        self.folio.unlock();
    }
}

impl FolioGuard<'_> {
    fn state(&self) -> &FolioState {
        // SAFETY: constructing this guard acquired the folio lock. The state
        // lives in the borrowed folio; no other owner can access it until drop.
        unsafe { &*self.folio.state.get() }
    }

    fn state_mut(&mut self) -> &mut FolioState {
        // SAFETY: the guard holds the unique folio lock token. This exclusive
        // borrow cannot coexist with another state borrow or outlive the guard.
        unsafe { &mut *self.folio.state.get() }
    }

    pub(super) fn into_read(self, folio: &Arc<Folio>) -> FolioRead {
        debug_assert!(core::ptr::eq(self.folio, Arc::as_ptr(folio)));
        debug_assert!(!self.is_uptodate());
        let read = FolioRead {
            folio: folio.clone(),
        };
        note_read_lock(folio);
        // Transfer the existing lock token; never unlock between publication
        // and handing initialization to the filesystem.
        core::mem::forget(self);
        read
    }

    /// Acquires a physical lifetime hold for one managed file mapping.
    ///
    /// Contents remain protected by this guard. The caller separately validates
    /// file extent and permissions under its invalidation guard before mapping.
    /// Returns NoMemory on reference overflow. Failure leaves the owner intact.
    pub fn try_clone_mapping_ref(&self) -> KResult<PageRef> {
        self.folio
            .page
            .try_clone_ref()
            .map_err(|_| KError::NoMemory)
    }

    /// Returns whether backing data has been initialized successfully.
    pub fn is_uptodate(&self) -> bool {
        self.folio.is_uptodate()
    }

    /// Makes a completely initialized folio available to cache readers.
    #[cfg(unittest)]
    pub(crate) fn mark_uptodate(&mut self) {
        self.folio.flags.fetch_or(UPTODATE, Ordering::Release);
    }

    /// Marks this newly reserved page as a trigger for the next read window.
    pub fn mark_readahead(&mut self) {
        self.state_mut().readahead = true;
    }

    /// Returns whether this folio carries a shared read-window trigger.
    pub fn is_readahead(&self) -> bool {
        self.state().readahead
    }

    /// Consumes a window trigger while holding the folio lock.
    /// Writeback pages retain the marker for a later read.
    pub fn take_readahead(&mut self) -> bool {
        if self.is_under_writeback() {
            return false;
        }
        core::mem::take(&mut self.state_mut().readahead)
    }

    /// Returns the immutable page index; this does not prove mapping residency.
    pub fn index(&self) -> PageIndex {
        self.folio.index
    }

    /// Marks a removed cache entry unusable by previously collected readers.
    pub(crate) fn invalidate(&mut self) {
        self.folio.invalidate();
    }

    pub(crate) fn is_invalidated(&self) -> bool {
        self.folio.flags.load(Ordering::Acquire) & INVALIDATED != 0
    }

    /// Returns the physical address of this folio.
    pub fn paddr(&self) -> PhysAddr {
        self.folio.paddr()
    }

    /// Marks the folio dirty unless its cache identity has been invalidated.
    ///
    /// `dirty_marks` is a derived index reconciled when the pagecache
    /// folio-locking wrapper exits. Dirtying outside such a wrapper must
    /// publish the index entry before returning: writeback selects candidates
    /// from `dirty_marks`, not from this bit.
    ///
    /// Locking: caller holds this folio's lock through the guard; the mapping
    /// index lock is not taken here.
    pub fn mark_dirty(&mut self) {
        self.folio.set_dirty();
    }

    /// Returns whether the folio is currently dirty.
    pub fn is_dirty(&self) -> bool {
        self.folio.is_dirty()
    }

    /// Returns whether a writeback pass is writing this folio.
    pub fn is_under_writeback(&self) -> bool {
        self.folio.is_under_writeback()
    }

    pub(super) fn start_writeback(&mut self) {
        debug_assert!(!self.is_under_writeback());
        self.folio.flags.fetch_or(WRITEBACK, Ordering::Relaxed);
    }

    #[cfg(unittest)]
    pub(super) fn end_writeback(&mut self) {
        if self.folio.end_writeback() {
            self.folio.wake_writeback();
        }
    }

    /// Clears the dirty bit after successful writeback or truncation cleanup.
    pub fn clear_dirty(&mut self) {
        self.folio.flags.fetch_and(!DIRTY, Ordering::Release);
    }

    /// Returns the folio contents as a mutable 4 KiB slice.
    pub fn data(&mut self) -> &mut [u8] {
        // SAFETY: the restricted guard holds this stable folio's lock, so no
        // other Folio access can read or mutate this allocation during the
        // returned borrow. The guard borrows the stable object that owns the allocation.
        unsafe { core::slice::from_raw_parts_mut(self.folio.addr().as_mut_ptr(), PAGE_SIZE_4K) }
    }
}

/// Owns one locked folio until its read completes, possibly on another CPU.
///
/// This token retains the allocation and exclusive initialization access. It
/// contains no mapping pointer or second read state. Complete it only after all
/// I/O has relinquished the page; dropping it without completion leaves the
/// folio non-uptodate and wakes waiters so a later demand read can retry.
/// Implements [`block::BioMemory`] so submission can transfer this token and
/// completion can recover it from [`block::BioVec`] without copying the page.
#[must_use = "complete the folio after I/O or drop it to abandon initialization"]
pub struct FolioRead {
    folio: Arc<Folio>,
}

impl FolioRead {
    /// Returns this folio's immutable index.
    pub fn index(&self) -> PageIndex {
        self.folio.index()
    }

    /// Borrows the full page while the initialization token owns exclusive access.
    pub fn data(&mut self) -> &mut [u8] {
        // SAFETY: the token retains the stable allocation and the unique folio
        // lock. The exclusive borrow prevents completion while this slice lives.
        unsafe { core::slice::from_raw_parts_mut(self.folio.addr().as_mut_ptr(), PAGE_SIZE_4K) }
    }

    /// Marks this reserved page as a trigger for the next read window.
    pub fn mark_readahead(&mut self) {
        // SAFETY: initialization owns the unique folio lock token.
        unsafe { (*self.folio.state.get()).readahead = true };
    }

    /// Publishes whole-page read success, unlocks and wakes waiting users.
    ///
    /// Success requires every byte initialized, including holes and the EOF
    /// tail. Failure leaves the page non-uptodate. May run in task or ordinary
    /// I/O completion context (not NMI); it never acquires a sleepable lock.
    ///
    /// # Errors
    /// Returns the supplied read error unchanged after releasing the lock.
    pub fn complete(self, result: KResult<()>) -> KResult<()> {
        self.publish_result(result.is_ok());
        result
    }

    fn publish_result(&self, is_success: bool) {
        if is_success {
            self.folio.flags.fetch_or(UPTODATE, Ordering::Release);
        } else {
            self.folio.flags.fetch_and(!UPTODATE, Ordering::Release);
        }
    }
}

impl Drop for FolioRead {
    fn drop(&mut self) {
        forget_read_lock(&self.folio);
        self.folio.unlock();
    }
}

// Tracks live read-initialization locks so a watchdog can release one whose
// owning token was abandoned (e.g. the initializing task died mid-read, freeing
// its stack without running `Drop`). Without this, the folio stays locked
// forever and every later demand read of that page wedges. Normal synchronous
// nested bio reads complete in microseconds, so a lock held past the threshold
// is treated as abandoned: the folio is invalidated and unlocked, letting
// waiters retry with a fresh identity. The abandoned allocation itself leaks
// but no longer blocks the cache.
ksync::static_lock! {
    static READ_LOCKS: ksync::spin::SpinNoIrq<Vec<(Weak<Folio>, u64)>> =
        ksync::spin::SpinNoIrq::new(Vec::new());
}
// G59: folios a task is *waiting* to lock for read-in, tracked separately from
// READ_LOCKS so a concurrent holder's `forget_read_lock` (which removes every
// READ_LOCKS entry for the folio) cannot erase the waiter's registration. The
// watchdog sweeps both registries; a `ReadWaitGuard` removes its own entry on
// drop. This catches the nested-bio ABBA case where the folio is locked by a
// plain `FolioGuard` holder absent from READ_LOCKS.
ksync::static_lock! {
    static WAIT_LOCKS: ksync::spin::SpinNoIrq<Vec<(Weak<Folio>, u64)>> =
        ksync::spin::SpinNoIrq::new(Vec::new());
}
static READ_LOCK_WATCHDOG: AtomicBool = AtomicBool::new(false);

fn abandoned_lock_threshold_ns() -> u64 {
    if cfg!(unittest) {
        return 50_000_000;
    }
    // G59: allow A/B tuning of the abandoned-read-lock release threshold via
    // `xkernel.foliowd_ms=N` (default 10000ms). A shorter threshold lets the
    // watchdog break a stuck nested-bio folio lock sooner; used to confirm the
    // abandoned-lock theory behind the PMS parallel-parser stall.
    ksync::static_lock! {
        static CACHED: ksync::spin::SpinNoIrq<Option<u64>> = ksync::spin::SpinNoIrq::new(None);
    }
    let mut cached = CACHED.lock();
    if let Some(ns) = *cached {
        return ns;
    }
    let ms = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.foliowd_ms="))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(10_000);
    let ns = ms.saturating_mul(1_000_000);
    *cached = Some(ns);
    ns
}

pub(crate) fn note_read_lock(folio: &Arc<Folio>) {
    READ_LOCKS
        .lock()
        .push((Arc::downgrade(folio), khal::time::monotonic_time_nanos()));
    if !READ_LOCK_WATCHDOG.swap(true, Ordering::Relaxed) {
        ktask::spawn_with_name(
            || loop {
                ktask::sleep(ktime_types::TimeSpan::from_millis(if cfg!(unittest) {
                    10
                } else {
                    1000
                }));
                sweep_abandoned_read_locks();
            },
            alloc::string::String::from("folio-read-watchdog"),
        );
    }
}

pub(crate) fn forget_read_lock(folio: &Folio) {
    let ptr = core::ptr::from_ref(folio);
    READ_LOCKS
        .lock()
        .retain(|(weak, _)| !core::ptr::eq(weak.as_ptr(), ptr));
}

/// G59: registers a folio that a task is *waiting* to lock for read-in with the
/// abandoned-read-lock watchdog. A nested-bio ABBA deadlock (folio lock held by
/// a task blocked on the mapping lock while a package-parsing thread holds the
/// mapping lock and waits the folio) leaves the folio locked with no active
/// reader and, when the holder used a plain `FolioGuard` rather than `into_read`,
/// absent from `READ_LOCKS`. Tracking the waited folio lets the watchdog release
/// the abandoned lock so the waiter retries and the cycle breaks. The guard
/// forgets the registration when the wait ends.
pub(crate) struct ReadWaitGuard<'a> {
    folio: &'a Arc<Folio>,
}

impl<'a> ReadWaitGuard<'a> {
    pub(crate) fn new(folio: &'a Arc<Folio>) -> Self {
        WAIT_LOCKS
            .lock()
            .push((Arc::downgrade(folio), khal::time::monotonic_time_nanos()));
        Self { folio }
    }
}

impl Drop for ReadWaitGuard<'_> {
    fn drop(&mut self) {
        // G60: remove exactly ONE registration for this folio, not every entry
        // sharing its pointer. Multiple tasks can wait on the same folio; the
        // old `retain` erased all of them when any one waiter finished, leaving
        // a still-parked sibling untracked so the watchdog could never rescue
        // it (the FOLIOWAITSTUCK index=8221 stranded-waiter boot wedge). Each
        // waiter pushes one entry and drops one, so removing a single matching
        // entry keeps the registry balanced while preserving sibling tracking.
        let ptr = Arc::as_ptr(self.folio);
        let mut locks = WAIT_LOCKS.lock();
        if let Some(pos) = locks
            .iter()
            .position(|(weak, _)| core::ptr::eq(weak.as_ptr(), ptr))
        {
            locks.remove(pos);
        }
    }
}

/// G59: register the folio a `wait_for_bit` is about to park on with the
/// watchdog, using the folio's armed self-reference. This covers every lock
/// path (killable, uninterruptible, readahead, truncate, invalidate) without
/// each caller having to wrap the wait. Returns a guard that removes the entry
/// when the wait ends; `None` if the self-reference is not armed yet.
pub(crate) fn note_wait_lock(folio: &Folio) -> Option<WaitLockReg> {
    // SAFETY: `me` is armed once at publication before the folio is shared and
    // only read afterwards; this read races no writer.
    let me = unsafe { (*folio.me.get()).clone() };
    let Some(arc) = me.upgrade() else {
        if folio.flags.load(Ordering::Acquire) & LOCKED != 0
            && khal::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|arg| arg == "xkernel.foliostuck=1")
        {
            warn!(
                "FOLIOWAITREG-FAIL index={} (me upgrade failed)",
                folio.index
            );
        }
        return None;
    };
    let ptr = Arc::as_ptr(&arc);
    WAIT_LOCKS
        .lock()
        .push((Arc::downgrade(&arc), khal::time::monotonic_time_nanos()));
    Some(WaitLockReg { ptr })
}

/// Removes a `note_wait_lock` registration when the wait ends.
pub(crate) struct WaitLockReg {
    ptr: *const Folio,
}

impl Drop for WaitLockReg {
    fn drop(&mut self) {
        // G60: remove exactly one matching registration (see ReadWaitGuard::drop)
        // so a finishing waiter does not erase a still-parked sibling's tracking.
        let mut locks = WAIT_LOCKS.lock();
        if let Some(pos) = locks
            .iter()
            .position(|(weak, _)| core::ptr::eq(weak.as_ptr(), self.ptr))
        {
            locks.remove(pos);
        }
    }
}

/// G59 unittest helpers: inspect/age the abandoned-read-lock registry so a test
/// can prove the watchdog releases a folio tracked only via `ReadWaitGuard`.
#[cfg(unittest)]
pub(crate) fn test_read_lock_registered(folio: &Arc<Folio>) -> bool {
    WAIT_LOCKS
        .lock()
        .iter()
        .any(|(weak, _)| weak.as_ptr() == Arc::as_ptr(folio))
}

#[cfg(unittest)]
pub(crate) fn test_age_and_sweep_read_locks(folio: &Arc<Folio>) {
    for entry in WAIT_LOCKS.lock().iter_mut() {
        if entry.0.as_ptr() == Arc::as_ptr(folio) {
            entry.1 = 0;
        }
    }
    sweep_abandoned_read_locks();
}

fn sweep_abandoned_read_locks() {
    let now = khal::time::monotonic_time_nanos();
    let threshold = abandoned_lock_threshold_ns();
    let diag = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.foliostuck=1");
    if diag {
        wait::dump_stuck_waits(3_000_000_000);
    }
    // G43: collect the folios to release/wake under the registry spinlock, then
    // perform invalidate + bucket-lock wake OUTSIDE it. Holding the IRQ-off
    // READ_LOCKS/WAIT_LOCKS spinlock across `clear_bit_and_wake`/`wake_waiters`
    // (which take the hashed wait-bucket spinlock) stalls every concurrent
    // `note_read_lock` — i.e. every folio read-in registration — system-wide for
    // as long as the sweep walks the registry, wedging binder transaction file
    // reads until the Android Watchdog fires. The registry lock now only protects
    // the Vec retain; the slow wake path runs lock-free.
    let mut release: Vec<(Arc<Folio>, u64)> = Vec::new();
    let mut stranded: Vec<(Arc<Folio>, u64)> = Vec::new();
    let classify = |locks: &mut alloc::vec::Vec<(Weak<Folio>, u64)>,
                    keep_unlocked: bool,
                    release: &mut Vec<(Arc<Folio>, u64)>,
                    stranded: &mut Vec<(Arc<Folio>, u64)>| {
        locks.retain(|(weak, since)| {
            let Some(folio) = weak.upgrade() else {
                return false;
            };
            let age = now.saturating_sub(*since);
            let flags = folio.flags.load(Ordering::Acquire);
            if diag && age > 1_000_000_000 && flags & LOCKED != 0 {
                warn!(
                    "FOLIOSTUCK index={} age_ms={} locked=true uptodate={} strong={}",
                    folio.index,
                    age / 1_000_000,
                    flags & UPTODATE != 0,
                    weak.strong_count()
                );
            }
            if age <= threshold {
                return true;
            }
            if flags & LOCKED == 0 {
                // A WAIT_LOCKS entry whose folio is already unlocked but whose
                // waiter waited past the threshold is a stranded waiter; force a
                // wake (outside the registry lock) and keep the registration (the
                // live WaitLockReg removes it on drop). READ_LOCKS entries are
                // holder-owned and reclaimed here once unlocked.
                if keep_unlocked {
                    stranded.push((folio, age / 1_000_000));
                    return true;
                }
                return false;
            }
            release.push((folio, age / 1_000_000));
            false
        });
    };
    classify(&mut READ_LOCKS.lock(), false, &mut release, &mut stranded);
    classify(&mut WAIT_LOCKS.lock(), true, &mut release, &mut stranded);
    for (folio, age_ms) in release {
        warn!(
            "folio read-watchdog: release abandoned read lock index={} age_ms={}",
            folio.index, age_ms
        );
        folio.invalidate();
        folio.clear_bit_and_wake(FolioWaitBit::Locked);
    }
    for (folio, age_ms) in stranded {
        warn!(
            "folio read-watchdog: wake stranded waiter index={} age_ms={}",
            folio.index, age_ms
        );
        folio.wake_waiters(FolioWaitBit::Locked);
    }
}

// SAFETY: the initialization token retains the allocation and exclusive folio
// lock until completion/drop. Moving the token does not move the page. Both
// views cover that same initialized allocation; their borrows exclude consuming
// the token, and Drop unlocks without sleeping in ordinary I/O completion context.
unsafe impl block::BioMemory for FolioRead {
    fn bytes(&self) -> &[u8] {
        // SAFETY: the token owns the stable page and its exclusive lock. This
        // shared borrow excludes data()/completion until the view expires.
        unsafe { core::slice::from_raw_parts(self.folio.addr().as_ptr(), PAGE_SIZE_4K) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        self.data()
    }
}

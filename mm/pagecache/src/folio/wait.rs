// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Folio-and-bit keyed waits, with no task owner stored in the folio.
//!
//! Initialization can finish in another context, so there is no task owner to
//! inspect for mutex-style spinning or recursive locking. Contenders retry
//! under the bucket lock before parking; holding a token forbids reentry.

use core::{
    marker::PhantomPinned,
    pin::{Pin, pin},
    ptr::NonNull,
    sync::atomic::{AtomicU8, Ordering},
};

use intrusive_collections::{LinkedList, LinkedListAtomicLink, UnsafeRef, intrusive_adapter};
use kcompletion::SyncWake;
use ksync::spin::SpinNoIrq;
use ktask::completion::CompletionWait;

use super::{Folio, LOCKED, WRITEBACK};

// G43: WAITERS must not alias any folio state bit. It previously shared bit 4
// with `REFERENCED`, so reclaim's `take_referenced` cleared the wait hint while a
// waiter was enrolled and `mark_referenced` set it spuriously. Bit 6 is free
// (LOCKED=1, WRITEBACK=2, REFERENCED=4, DIRTY=8, INVALIDATED=16, UPTODATE=32).
const WAITERS: u8 = 64;

// G59: track in-flight Locked-bit waits so the folio-read-watchdog can name a
// folio that wedges a waiter even when the abandoning read-init token is not in
// READ_LOCKS (e.g. a page_mkwrite read-in whose owner died mid-bio). Gated by
// `xkernel.foliostuck=1`; the registry is only populated when the gate is on, so
// the hot path pays one relaxed load when disabled.
static STUCK_TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static STUCK_CHECKED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
ksync::static_lock! {
    static STUCK_WAITS: SpinNoIrq<alloc::vec::Vec<(u64, usize, u64)>> =
        SpinNoIrq::new(alloc::vec::Vec::new());
}

fn stuck_trace_enabled() -> bool {
    if !STUCK_CHECKED.load(Ordering::Relaxed) {
        let on = khal::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.foliostuck=1");
        STUCK_TRACE.store(on, Ordering::Relaxed);
        STUCK_CHECKED.store(true, Ordering::Relaxed);
    }
    STUCK_TRACE.load(Ordering::Relaxed)
}

/// Dumps Locked-bit waits older than `min_age_ns` (index, address, age). Called
/// from the folio-read-watchdog sweep so a permanently-parked waiter (whose
/// post-park FOLIOWAIT dump never fires) is still named.
pub(crate) fn dump_stuck_waits(min_age_ns: u64) {
    if !stuck_trace_enabled() {
        return;
    }
    let now = khal::time::monotonic_time_nanos();
    let waits = STUCK_WAITS.lock();
    for (index, address, since) in waits.iter() {
        let age = now.saturating_sub(*since);
        if age >= min_age_ns {
            log::warn!(
                "FOLIOWAITSTUCK index={} addr={:#x} age_ms={}",
                index,
                address,
                age / 1_000_000
            );
        }
    }
}

struct StuckWaitRegistration {
    address: usize,
}

impl Drop for StuckWaitRegistration {
    fn drop(&mut self) {
        if stuck_trace_enabled() {
            STUCK_WAITS
                .lock()
                .retain(|(_, addr, _)| *addr != self.address);
        }
    }
}

/// G59: combined registration of a `Locked` folio wait with the stuck-wait
/// diagnostic registry and the abandoned-lock watchdog. Both guards remove their
/// entries when the wait ends. Factored out of `wait_for_bit` to keep it within
/// the line budget.
struct LockedWaitTracking {
    _stuck: Option<StuckWaitRegistration>,
    _wait: Option<super::WaitLockReg>,
}

fn track_locked_wait(
    folio: &Folio,
    bit: FolioWaitBit,
    address: usize,
    since: u64,
) -> LockedWaitTracking {
    if bit != FolioWaitBit::Locked {
        return LockedWaitTracking {
            _stuck: None,
            _wait: None,
        };
    }
    let stuck = if stuck_trace_enabled() {
        STUCK_WAITS.lock().push((folio.index, address, since));
        Some(StuckWaitRegistration { address })
    } else {
        None
    };
    LockedWaitTracking {
        _stuck: stuck,
        _wait: super::note_wait_lock(folio),
    }
}

// Per-wait progress, separate from the folio's state and the task wake latch.
const WOKEN: u8 = 1;
const GRANTED: u8 = 2;
const HANDOFF: u8 = 4;
// Match the initial unfairness budget of the page-lock wait protocol.
const LOCK_RETRY_BUDGET: usize = 5;

#[repr(u8)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum FolioWaitBit {
    Locked    = LOCKED,
    Writeback = WRITEBACK,
}

impl FolioWaitBit {
    fn try_complete(self, folio: &Folio) -> bool {
        match self {
            Self::Locked => folio.acquire_lock(),
            Self::Writeback => !folio.is_under_writeback(),
        }
    }
}

struct FolioWaitQueue {
    entries: SpinNoIrq<LinkedList<FolioWaitAdapter>>,
}

impl FolioWaitQueue {
    const fn new() -> Self {
        Self {
            #[cfg(not(feature = "stats"))]
            entries: SpinNoIrq::new(LinkedList::new(FolioWaitAdapter::NEW)),
            #[cfg(feature = "stats")]
            entries: SpinNoIrq::new_with_stats(
                LinkedList::new(FolioWaitAdapter::NEW),
                &BUCKET_STATS,
            ),
        }
    }
}

#[cfg(feature = "stats")]
static BUCKET_STATS: ksync::LockClassStats =
    ksync::LockClassStats::new("folio wait buckets", "SpinNoIrq");
#[cfg(feature = "stats")]
#[linkme::distributed_slice(ksync::LOCK_CLASSES)]
static BUCKET_CLASS: &ksync::LockClassStats = &BUCKET_STATS;
#[cfg(feature = "stats")]
pub(super) static FOLIO_STATS: ksync::LockClassStats =
    ksync::LockClassStats::new("folio lock", "Folio");
#[cfg(feature = "stats")]
#[linkme::distributed_slice(ksync::LOCK_CLASSES)]
static FOLIO_CLASS: &ksync::LockClassStats = &FOLIO_STATS;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum WaitMode {
    Uninterruptible,
    Killable,
}

static FOLIO_WAITERS: [FolioWaitQueue; 256] = [const { FolioWaitQueue::new() }; 256];

fn wait_queue(address: usize) -> &'static FolioWaitQueue {
    &FOLIO_WAITERS[((address >> 3) ^ (address >> 11)) % FOLIO_WAITERS.len()]
}

// Like a page wait entry, this exists only on the waiting task's stack. The
// address is an equality key, never dereferenced. The wait call borrows the
// folio until removal; pinning and Drop keep the intrusive link valid.
struct FolioWaiter {
    link: LinkedListAtomicLink,
    address: usize,
    bit: FolioWaitBit,
    progress: AtomicU8,
    wake: NonNull<()>,
    notify: unsafe fn(NonNull<()>),
    _pin: PhantomPinned,
}

// SAFETY: the bucket serializes link access and notification against removal.
// The private registration retains the pinned node and its borrowed SyncWake
// until removal. Progress is atomic; all other fields are immutable.
unsafe impl Send for FolioWaiter {}
// SAFETY: shared access follows the same bucket and atomic-progress protocol.
unsafe impl Sync for FolioWaiter {}

impl FolioWaiter {
    fn new<W: SyncWake>(address: usize, bit: FolioWaitBit, wake: &W) -> Self {
        Self {
            link: LinkedListAtomicLink::new(),
            address,
            bit,
            progress: AtomicU8::new(0),
            wake: NonNull::from(wake).cast(),
            notify: notify_borrowed::<W>,
            _pin: PhantomPinned,
        }
    }
}

/// # Safety
/// `data` points to a live shared `W`. The caller holds the bucket lock,
/// excluding registration cleanup and keeping that wake borrow alive.
unsafe fn notify_borrowed<W: SyncWake>(data: NonNull<()>) {
    // SAFETY: new pairs the pointer and trampoline, and registration teardown
    // takes the same bucket lock before the wake owner can be destroyed.
    unsafe { data.cast::<W>().as_ref() }.notify();
}

intrusive_adapter!(FolioWaitAdapter = UnsafeRef<FolioWaiter>: FolioWaiter {
    link => LinkedListAtomicLink
});

// Unlink before Rust drops the pinned node itself: the queue may still be
// borrowing that node while this registration starts its destruction.
struct FolioWaitRegistration<'a>(Pin<&'a FolioWaiter>);

impl Drop for FolioWaitRegistration<'_> {
    fn drop(&mut self) {
        let mut entries = wait_queue(self.0.address).entries.lock();
        if !self.0.link.is_linked() {
            return;
        }
        // SAFETY: this pinned entry is inserted only into its address's bucket,
        // and that lock serializes removal against wakeup. It remains alive
        // through removal, including early return or unwinding from the wait.
        unsafe { entries.cursor_mut_from_ptr(&*self.0) }.remove();
    }
}

impl Folio {
    pub(super) fn wait_for_bit(
        &self,
        bit: FolioWaitBit,
        task_wait: &CompletionWait,
        mode: WaitMode,
    ) -> bool {
        if bit.try_complete(self) {
            return true;
        }
        // Both waits are block-I/O stalls: the content lock is held across
        // read-in, and the writeback bit is held across writeout. The guard
        // spans every retry below, so the whole wait is billed once.
        let _stall = ktask::stall_guard(ktask::StallResource::Io);
        let address = core::ptr::from_ref(self) as usize;
        let waiter = pin!(FolioWaiter::new(address, bit, task_wait.notifier()));
        let registration = FolioWaitRegistration(waiter.as_ref());
        let mut retries = LOCK_RETRY_BUDGET;
        let stall_start_ns = khal::time::monotonic_time_nanos();
        let _tracking = track_locked_wait(self, bit, address, stall_start_ns);
        let mut stall_dumped = false;
        #[cfg(feature = "stats")]
        let mut counted_contention = false;
        #[cfg(feature = "stats")]
        let mut record_contention = || {
            if !counted_contention && bit == FolioWaitBit::Locked {
                FOLIO_STATS.record_contentions(1);
                counted_contention = true;
            }
        };
        loop {
            let mut entries = wait_queue(address).entries.lock();
            debug_assert!(!waiter.link.is_linked());
            let progress = if bit == FolioWaitBit::Locked && retries == 0 {
                HANDOFF
            } else {
                0
            };
            waiter.progress.store(progress, Ordering::Relaxed);
            // Serialize enrollment with wakeup and recheck after setting the
            // hint. A completion either sees WAITERS or precedes this recheck.
            self.flags.fetch_or(WAITERS, Ordering::Relaxed);
            if bit.try_complete(self) {
                return true;
            }
            if mode == WaitMode::Killable && task_wait.is_killed() {
                return false;
            }
            // SAFETY: pin! keeps this shared node stable; the registration
            // unlinks it before destruction. This bucket lock serializes all
            // link access; a notified entry was removed before reenrollment.
            let entry = unsafe { UnsafeRef::from_raw(&*waiter) };
            entries.push_back(entry);
            #[cfg(unittest)]
            wait_unittest::observe_post_enroll(self, bit);
            // G60: recheck AFTER enrollment under the bucket lock. The
            // pre-enroll recheck runs outside the lock, so a wake racing it
            // finds no enrolled waiter and is lost (FOLIOSTUCK locked=0
            // stranded waiter). Under the lock a completion either precedes
            // this recheck or follows enrollment (wake finds this waiter).
            self.flags.fetch_or(WAITERS, Ordering::Relaxed);
            if bit.try_complete(self) {
                // SAFETY: bucket lock held since push_back, so this is the back
                // entry; remove() unlinks it (registration drop sees unlinked).
                entries.back_mut().remove();
                drop(entries);
                return true;
            }
            drop(entries);
            #[cfg(unittest)]
            match bit {
                FolioWaitBit::Locked => {
                    crate::pagecache_unittest::observe_read_wait(self);
                    wait_unittest::observe_enrollment(self);
                }
                FolioWaitBit::Writeback => crate::pagecache_unittest::observe_writeback_wait(self),
            }
            loop {
                // A scheduler wake alone neither completes this wait nor
                // consumes its budget. The folio waker publishes progress.
                let progress = waiter.progress.load(Ordering::Acquire);
                if progress & WOKEN == 0 {
                    if mode == WaitMode::Killable && task_wait.is_killed() {
                        // Grant and cancellation are serialized by the bucket.
                        // A granted lock belongs to this waiter even if a signal raced.
                        drop(registration);
                        return waiter.progress.load(Ordering::Acquire) & GRANTED != 0;
                    }
                    #[cfg(feature = "stats")]
                    let on_block = &mut record_contention;
                    #[cfg(not(feature = "stats"))]
                    let on_block = || {};
                    match mode {
                        WaitMode::Uninterruptible => task_wait.park_lock(address, on_block),
                        WaitMode::Killable => task_wait.park_lock_killable(address, on_block),
                    };
                    if !stall_dumped
                        && bit == FolioWaitBit::Locked
                        && khal::time::monotonic_time_nanos().saturating_sub(stall_start_ns)
                            > 3_000_000_000
                    {
                        stall_dumped = true;
                        self.dump_locked_stall(address, waiter.as_ref());
                    }
                    continue;
                }
                #[cfg(unittest)]
                if bit == FolioWaitBit::Locked {
                    wait_unittest::observe_notification(self);
                }
                if bit == FolioWaitBit::Writeback || progress & GRANTED != 0 || self.acquire_lock()
                {
                    return true;
                }
                // Only a notified lock waiter which lost the acquisition
                // retries. Granted ownership must never be acquired again.
                retries = retries.saturating_sub(1);
                break;
            }
        }
    }

    /// G43: name the exact wedge state of a Locked waiter parked past 3s — folio
    /// flags, the waiter's progress, and whether it is still enrolled in its
    /// bucket. locked=0+enrolled+progress0 = lost wake; locked=1 = holder not
    /// unlocking; unlinked = removed without re-enrollment.
    fn dump_locked_stall(&self, address: usize, waiter: Pin<&FolioWaiter>) {
        let flags = self.flags.load(Ordering::Acquire);
        let waiter_ptr: *const FolioWaiter = &*waiter;
        let linked = wait_queue(address)
            .entries
            .lock()
            .iter()
            .any(|w| core::ptr::eq(w, waiter_ptr));
        log::warn!(
            "FOLIOWAIT stall index={} addr={:#x} >3s flags={:#x} locked={} uptodate={} waiters={} \
             progress={:#x} enrolled={}",
            self.index,
            address,
            flags,
            flags & LOCKED != 0,
            flags & super::UPTODATE != 0,
            flags & WAITERS != 0,
            waiter.progress.load(Ordering::Acquire),
            linked,
        );
        super::read_parts::dump_stale_parts(1_000_000_000);
    }

    pub(super) fn clear_bit_and_wake(&self, bit: FolioWaitBit) {
        // G43: always walk the wait bucket after clearing the bit instead of
        // trusting the relaxed WAITERS hint. The hint can be stale-clear while a
        // waiter is enrolled (a prior wake cleared it, or the hint RMW raced
        // enrollment), so a hint-gated wake strands the waiter until the watchdog
        // rescues it seconds later — long enough to trip the Android Watchdog.
        // Walking the bucket under its lock is race-free: an enrolled waiter is
        // either woken here or its post-enroll recheck acquires the freed bit.
        self.clear_bit(bit);
        self.wake_waiters(bit);
    }

    // Return the hint from the clearing RMW: enrollment either precedes it,
    // or sees the cleared bit in its predicate recheck under the bucket lock.
    pub(super) fn clear_bit(&self, bit: FolioWaitBit) -> bool {
        self.flags.fetch_and(!(bit as u8), Ordering::Release) & WAITERS != 0
    }

    pub(super) fn wake_waiters(&self, bit: FolioWaitBit) {
        let address = core::ptr::from_ref(self) as usize;
        let mut entries = wait_queue(address).entries.lock();
        let mut cursor = entries.front_mut();
        let mut has_waiters = false;
        while let Some(waiter) = cursor.get() {
            if waiter.address != address {
                cursor.move_next();
                continue;
            }
            if waiter.bit != bit {
                has_waiters = true;
                cursor.move_next();
                continue;
            }
            let mut progress = waiter.progress.load(Ordering::Relaxed);
            if bit == FolioWaitBit::Locked && progress & HANDOFF != 0 {
                // A handoff waiter is granted ownership by the next unlock that
                // finds the bit clear. If a fast-path locker barged, keep this
                // waiter's position and let that unlock grant it.
                if !self.acquire_lock() {
                    return;
                }
                progress |= GRANTED;
            }
            // G43: a non-handoff waiter is always woken, even when a fast-path
            // locker re-set LOCKED after `clear_bit`. It must wake to re-check
            // `acquire_lock`, burn a retry, and eventually reach HANDOFF. The old
            // early return deferred its wake to the current holder, but a
            // progress=0 waiter that never wakes never burns retries toward
            // HANDOFF: continuous fast-path barging stranded it parked forever
            // (folio read-in waiter wedge → Android Watchdog). Waking it lets the
            // bounded retry budget transfer ownership instead.
            // A handoff acquires the previous owner's Release before this
            // Release publishes ownership to the waiter's Acquire load.
            waiter.progress.store(progress | WOKEN, Ordering::Release);
            let wake = waiter.wake;
            let notify = waiter.notify;
            cursor.remove();
            // SAFETY: the scoped registration cannot retire its wake borrow
            // until it acquires this bucket. SyncWake requires IRQ-safe,
            // nonblocking notification, and parking holds no bucket lock.
            unsafe { notify(wake) };
            if bit == FolioWaitBit::Locked {
                // WAITERS is a conservative hint. Stop after one exclusive
                // wake instead of scanning the tail to make the hint exact.
                return;
            }
        }
        if !has_waiters {
            self.flags.fetch_and(!WAITERS, Ordering::Relaxed);
        }
    }
}

unittest::path_mod_test!(wait_unittest, "../../ut-tests/folio_wait_unittest.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Wake selection across lock/writeback bits and colliding folio keys.

use alloc::sync::Arc;
use core::sync::atomic::AtomicUsize;

use ksync::{Mutex, static_lock};
use ktask::WaitQueue;
use unittest::{assert, assert_eq, def_test};

use super::*;

struct WakeCount(AtomicUsize);

// SAFETY: notification only increments an atomic counter, with no blocking or retention.
unsafe impl SyncWake for WakeCount {
    fn notify(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn waiter(address: usize, bit: FolioWaitBit, count: &WakeCount) -> FolioWaiter {
    FolioWaiter::new(address, bit, count)
}

#[def_test]
fn wake_matches_folio_and_bit_with_exclusive_lock_waiters() {
    let folio = Folio::new_zeroed(0).unwrap();
    let address = core::ptr::from_ref(&folio) as usize;
    // These key bits cancel in the hash. The address is never dereferenced,
    // so a synthetic second identity deterministically exercises a collision.
    let collision = address ^ (1 << 3) ^ (1 << 11);
    assert!(core::ptr::eq(wait_queue(address), wait_queue(collision)));
    let locks = Arc::new(WakeCount(AtomicUsize::new(0)));
    let writebacks = Arc::new(WakeCount(AtomicUsize::new(0)));
    let unrelated = Arc::new(WakeCount(AtomicUsize::new(0)));
    let first = pin!(waiter(address, FolioWaitBit::Locked, &locks));
    let second = pin!(waiter(address, FolioWaitBit::Locked, &locks));
    let wb_first = pin!(waiter(address, FolioWaitBit::Writeback, &writebacks));
    let wb_second = pin!(waiter(address, FolioWaitBit::Writeback, &writebacks));
    let other = pin!(waiter(collision, FolioWaitBit::Locked, &unrelated));
    let registrations = [
        FolioWaitRegistration(first.as_ref()),
        FolioWaitRegistration(wb_first.as_ref()),
        FolioWaitRegistration(other.as_ref()),
        FolioWaitRegistration(second.as_ref()),
        FolioWaitRegistration(wb_second.as_ref()),
    ];
    {
        let mut entries = wait_queue(address).entries.lock();
        folio
            .flags
            .store(LOCKED | WRITEBACK | WAITERS, Ordering::Relaxed);
        for registration in &registrations {
            // SAFETY: all entries are pinned and their scoped registrations
            // unlink them before destruction. Both keys select this bucket.
            let entry = unsafe { UnsafeRef::from_raw(&*registration.0) };
            entries.push_back(entry);
        }
    }

    folio.clear_bit_and_wake(FolioWaitBit::Writeback);
    assert_eq!(writebacks.0.load(Ordering::Relaxed), 2);
    assert_eq!(locks.0.load(Ordering::Relaxed), 0);
    assert_eq!(unrelated.0.load(Ordering::Relaxed), 0);
    assert!(folio.flags.load(Ordering::Relaxed) & WAITERS != 0);

    folio.clear_bit_and_wake(FolioWaitBit::Locked);
    assert_eq!(locks.0.load(Ordering::Relaxed), 1);
    assert!(folio.flags.load(Ordering::Relaxed) & WAITERS != 0);
    assert!(folio.acquire_lock());
    // A new locker can win before an earlier unlock reaches the bucket.
    // That wake must preserve the next waiter's position and notification.
    second.progress.store(HANDOFF, Ordering::Relaxed);
    folio.wake_waiters(FolioWaitBit::Locked);
    assert_eq!(locks.0.load(Ordering::Relaxed), 1);
    assert!(second.link.is_linked());
    assert_eq!(second.progress.load(Ordering::Relaxed), HANDOFF);
    folio.unlock();
    assert_eq!(locks.0.load(Ordering::Relaxed), 2);
    assert_eq!(writebacks.0.load(Ordering::Relaxed), 2);
    assert_eq!(unrelated.0.load(Ordering::Relaxed), 0);
    // Exclusive wake stops at the selected entry, retaining the hint even
    // though only an unrelated identity remains. A later unlock clears it.
    assert_eq!(
        second.progress.load(Ordering::Acquire),
        HANDOFF | WOKEN | GRANTED
    );
    assert_eq!(folio.flags.load(Ordering::Relaxed), LOCKED | WAITERS);
    assert!(!folio.acquire_lock(), "handoff already reserved ownership");
    folio.unlock();
    assert_eq!(folio.flags.load(Ordering::Relaxed), 0);
}

#[def_test]
fn unlock_wakes_enrolled_waiter_even_when_waiters_hint_stale_clear() {
    // G43 regression: the relaxed WAITERS hint can be stale-clear while a lock
    // waiter is enrolled (a prior wake cleared it, or the hint RMW raced
    // enrollment). A hint-gated `clear_bit_and_wake` would then skip the wake and
    // strand the waiter until the watchdog rescues it seconds later. The wake must
    // walk the bucket unconditionally so an enrolled waiter is always notified.
    let folio = Folio::new_zeroed(0).unwrap();
    let address = core::ptr::from_ref(&folio) as usize;
    let locks = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waiter = pin!(waiter(address, FolioWaitBit::Locked, &locks));
    let _registration = FolioWaitRegistration(waiter.as_ref());
    {
        let mut entries = wait_queue(address).entries.lock();
        // LOCKED held, WAITERS hint deliberately clear (stale).
        folio.flags.store(LOCKED, Ordering::Relaxed);
        // SAFETY: the entry is pinned and its scoped registration unlinks it
        // before destruction; the address selects this bucket.
        let entry = unsafe { UnsafeRef::from_raw(&*waiter) };
        entries.push_back(entry);
    }
    assert_eq!(folio.flags.load(Ordering::Relaxed) & WAITERS, 0);

    folio.clear_bit_and_wake(FolioWaitBit::Locked);

    assert_eq!(
        locks.0.load(Ordering::Relaxed),
        1,
        "enrolled waiter must be woken despite stale-clear WAITERS hint"
    );
    assert_eq!(waiter.progress.load(Ordering::Acquire) & WOKEN, WOKEN);
    assert!(!waiter.link.is_linked());
}

#[def_test]
fn handoff_exposes_data_written_after_waiter_enrollment() {
    use kcompletion::Completion;

    let folio = Arc::new(Folio::new_zeroed(0).unwrap());
    let start = Arc::new(Completion::new());
    let writer_folio = folio.clone();
    let writer_start = start.clone();
    let writer = ktask::spawn(move || {
        CompletionWait::prepare().unwrap().wait(&writer_start);
        let mut owner = writer_folio.try_lock().unwrap();
        owner.data().fill(0x6d);
        // Unlock is the only publication to the waiting reader after the write.
        drop(owner);
    });
    let wait = CompletionWait::prepare().unwrap();
    let address = Arc::as_ptr(&folio) as usize;
    let waiter = pin!(FolioWaiter::new(
        address,
        FolioWaitBit::Locked,
        wait.notifier()
    ));
    let _registration = FolioWaitRegistration(waiter.as_ref());
    waiter.progress.store(HANDOFF, Ordering::Relaxed);
    {
        let mut entries = wait_queue(address).entries.lock();
        folio.flags.fetch_or(WAITERS, Ordering::Relaxed);
        // SAFETY: the pinned waiter and borrowed notifier outlive registration;
        // the bucket serializes all access and cleanup unlinks before drop.
        entries.push_back(unsafe { UnsafeRef::from_raw(&*waiter) });
    }
    start.complete();
    while waiter.progress.load(Ordering::Acquire) & WOKEN == 0 {
        wait.park_lock(address, || {});
    }
    assert_eq!(
        waiter.progress.load(Ordering::Acquire),
        HANDOFF | WOKEN | GRANTED
    );
    let mut owned = folio.locked_guard();
    assert!(owned.data().iter().all(|&byte| byte == 0x6d));
    drop(owned);
    assert_eq!(writer.join(), 0);
}

// Pause only this test's reader after notification, before it can acquire or
// accept ownership. This lets the controller force each lost race without
// relying on timing, scheduler priority, or a loop polling task state.
struct HandoffObservation {
    folio: Arc<Folio>,
    enrolled: AtomicUsize,
    notified: AtomicUsize,
    resume: AtomicUsize,
    events: WaitQueue,
}

static_lock! {
    static HANDOFF_OBSERVATION: Mutex<Option<Arc<HandoffObservation>>> = Mutex::new(None);
}

struct HandoffRegistration;
impl Drop for HandoffRegistration {
    fn drop(&mut self) {
        HANDOFF_OBSERVATION.lock().take();
    }
}

fn observation(folio: &Folio) -> Option<Arc<HandoffObservation>> {
    HANDOFF_OBSERVATION
        .lock()
        .as_ref()
        .filter(|observed| core::ptr::eq(Arc::as_ptr(&observed.folio), folio))
        .cloned()
}

pub(super) fn observe_enrollment(folio: &Folio) {
    if let Some(observed) = observation(folio) {
        observed.enrolled.fetch_add(1, Ordering::Release);
        observed.events.notify_all(false);
    }
}

pub(super) fn observe_notification(folio: &Folio) {
    if let Some(observed) = observation(folio) {
        let round = observed.notified.fetch_add(1, Ordering::AcqRel) + 1;
        observed.events.notify_all(false);
        observed
            .events
            .wait_until(|| observed.resume.load(Ordering::Acquire) >= round);
    }
}

/// G60: when armed, simulate a waker that cleared the wait bit and lost the
/// wake in the window between the pre-enroll recheck and enrollment (it saw the
/// WAITERS hint but no enrolled waiter). Clearing the bit WITHOUT waking here,
/// right after `push_back`, lets the post-enroll recheck prove it recovers the
/// stranded waiter instead of parking on an already-clear bit.
static POST_ENROLL_CLEAR: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub(super) fn observe_post_enroll(folio: &Folio, bit: FolioWaitBit) {
    if POST_ENROLL_CLEAR.swap(false, Ordering::AcqRel) {
        folio.clear_bit(bit);
    }
}

#[def_test(serial)]
fn repeated_lost_acquisitions_transfer_ownership_to_the_waiter() {
    let folio = Arc::new(Folio::new_zeroed(0).unwrap());
    let observed = Arc::new(HandoffObservation {
        folio: folio.clone(),
        enrolled: AtomicUsize::new(0),
        notified: AtomicUsize::new(0),
        resume: AtomicUsize::new(0),
        events: WaitQueue::new(),
    });
    assert!(HANDOFF_OBSERVATION.lock().is_none());
    *HANDOFF_OBSERVATION.lock() = Some(observed.clone());
    let _registration = HandoffRegistration;
    let mut owner = Some(folio.lock().unwrap());
    owner.as_mut().unwrap().data()[0] = 0xa5;
    let reader_folio = folio.clone();
    let reader = ktask::spawn(move || {
        let mut locked = reader_folio.lock().unwrap();
        // This test checks reservation after bounded contention. Data
        // publication without a post-write test rendezvous is checked separately.
        core::assert_eq!(locked.data()[0], 0xa5);
    });

    for round in 1..=LOCK_RETRY_BUDGET {
        observed
            .events
            .wait_until(|| observed.enrolled.load(Ordering::Acquire) >= round);
        drop(owner.take());
        observed
            .events
            .wait_until(|| observed.notified.load(Ordering::Acquire) >= round);
        owner = folio.try_lock();
        core::assert!(
            owner.is_some(),
            "ordinary notification still permits barging"
        );
        observed.resume.store(round, Ordering::Release);
        observed.events.notify_all(false);
    }

    let handoff_round = LOCK_RETRY_BUDGET + 1;
    observed
        .events
        .wait_until(|| observed.enrolled.load(Ordering::Acquire) >= handoff_round);
    drop(owner.take());
    observed
        .events
        .wait_until(|| observed.notified.load(Ordering::Acquire) >= handoff_round);
    let competitor = folio.try_lock();
    let was_granted = competitor.is_none();
    drop(competitor);
    observed.resume.store(handoff_round, Ordering::Release);
    observed.events.notify_all(false);
    assert_eq!(reader.join(), 0);
    assert!(was_granted, "a notified handoff must already own the lock");
    assert!(folio.try_lock().is_some());
}

#[def_test]
fn contended_folio_wait_rejects_irq_context_without_losing_the_owner() {
    let folio = Folio::new_zeroed(0).unwrap();
    let owner = folio.lock().unwrap();
    {
        let _irq = kirq::context::test_support::ScopedHardIrqContext::enter();
        core::assert!(matches!(folio.lock(), Err(kerrno::KError::InvalidInput)));
        core::assert!(matches!(
            folio.lock_killable(),
            Err(kerrno::KError::InvalidInput)
        ));
        core::assert!(folio.try_lock().is_none());
    }
    drop(owner);
    core::assert!(folio.try_lock().is_some());
}

#[def_test(serial)]
fn killed_reader_leaves_initialization_owned_by_the_completion_token() {
    use kalloc_types::KBox;
    use kcompletion::Completion;
    use kerrno::KError;

    struct SignalRuntime {
        pending: Arc<SpinNoIrq<bool>>,
        parked: Arc<Completion>,
    }
    impl ktask::UserTaskRuntime for SignalRuntime {
        fn fatal_signal_pending(&self) -> bool {
            let pending = *self.pending.lock();
            if ktask::current().state() == ktask::TaskState::BlockedKillable {
                self.parked.complete();
            }
            pending
        }

        fn as_any(&self) -> &dyn core::any::Any {
            self
        }
    }

    let cache = Arc::new(crate::MappingPages::new());
    let mut pending_read = None;
    cache
        .readahead_folios(0..1, |folios| pending_read = folios.next())
        .unwrap();
    let resident = cache.state.lock().entries[&0].clone();
    let signal = Arc::new(SpinNoIrq::new(false));
    let parked = Arc::new(Completion::new());
    let reader_cache = cache.clone();
    let reader = ktask::prepare_task(ktask::TaskInner::new_user(
        ktask::PreparedTaskEntry::new(move || {
            core::assert!(matches!(
                reader_cache
                    .pin_folio_or_create(0, |_| panic!("initialization still has an owner")),
                Err(KError::Interrupted)
            ));
        })
        .unwrap(),
        "killable-folio-read".into(),
        kidentity::allocate_root_pid_handle().unwrap(),
        KBox::new(SignalRuntime {
            pending: signal.clone(),
            parked: parked.clone(),
        })
        .unwrap(),
    ));
    ktask::activate_task(&reader);
    CompletionWait::prepare().unwrap().wait(&parked);
    *signal.lock() = true;
    ktask::signal_task(&reader);
    assert_eq!(reader.join(), 0);
    assert!(resident.try_lock().is_none());
    assert!(!resident.is_uptodate());
    assert_eq!(cache.nrpages(), 1);
    let mut read = pending_read.unwrap();
    read.data().fill(0x7b);
    read.complete(Ok(())).unwrap();
    cache
        .with_folio(0, |folio| {
            core::assert_eq!(folio.unwrap().data()[0], 0x7b);
        })
        .unwrap();
}

/// G59: a folio locked by a plain `FolioGuard` holder that abandoned it (never
/// ran `into_read`, so absent from the read-init tracking) must still be
/// releasable by the watchdog once a stalled waiter registers it via
/// `ReadWaitGuard`. This is the nested-bio ABBA case: a package-parsing thread
/// holds the mapping lock and waits the folio while the folio holder is blocked
/// on the mapping lock; without tracking the waited folio the watchdog never
/// releases it and PMS package parsing wedges forever.
#[def_test]
fn watchdog_releases_waited_folio_locked_without_into_read() {
    let folio = Arc::new(Folio::new_zeroed(643).unwrap());
    // Abandoned holder: acquire the lock and leak the guard so the folio stays
    // locked without an `into_read` registration.
    let guard = folio.try_lock().unwrap();
    core::mem::forget(guard);
    assert!(folio.try_lock().is_none());

    // A stalled waiter registers the folio it waits on.
    let _wait = crate::folio::ReadWaitGuard::new(&folio);
    assert!(
        crate::folio::test_read_lock_registered(&folio),
        "ReadWaitGuard must register the waited folio with the watchdog"
    );

    // Age the registration past the abandoned-lock threshold and sweep.
    crate::folio::test_age_and_sweep_read_locks(&folio);

    assert!(
        folio.try_lock().is_some(),
        "watchdog must release the abandoned lock the waiter waits on"
    );
    assert!(!folio.is_uptodate());
}

/// G60: a wake lost between the pre-enroll recheck and enrollment must be
/// recovered by the post-enroll recheck under the bucket lock, not strand the
/// waiter on an already-clear bit (the FOLIOSTUCK locked=0 PMS stall).
#[def_test(serial)]
fn post_enroll_recheck_recovers_lost_wake() {
    let folio = Arc::new(Folio::new_zeroed(777).unwrap());
    // SAFETY: freshly created folio, sole Arc, not yet shared.
    unsafe { Folio::arm_self(&folio) };
    // Mark locked so the pre-enroll recheck fails and the waiter enrolls.
    folio.flags.store(LOCKED, Ordering::Relaxed);
    // Arm the lost-wake simulation: the hook clears LOCKED without a wake right
    // after enrollment, exactly the window the G60 recheck closes.
    POST_ENROLL_CLEAR.store(true, Ordering::Release);
    let reader_folio = folio.clone();
    let reader = ktask::spawn(move || {
        let guard = reader_folio.lock().unwrap();
        drop(guard);
    });
    assert_eq!(reader.join(), 0, "reader must recover the lost wake, not park");
    assert_eq!(
        folio.flags.load(Ordering::Acquire) & LOCKED,
        0,
        "reader acquired and released the lock via the post-enroll recheck"
    );
    assert!(!POST_ENROLL_CLEAR.load(Ordering::Acquire));
}

/// G43: a non-handoff (progress=0) lock waiter must be woken even when a
/// fast-path locker re-set LOCKED between `clear_bit` and `wake_waiters`. The old
/// early return deferred its wake to the current holder, so a progress=0 waiter
/// that never wakes never burns retries toward HANDOFF and stays parked forever
/// under continuous fast-path barging (the folio read-in waiter boot wedge).
#[def_test]
fn non_handoff_waiter_woken_even_when_fastpath_relocks() {
    let folio = Folio::new_zeroed(0).unwrap();
    let address = core::ptr::from_ref(&folio) as usize;
    let locks = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waiter = pin!(waiter(address, FolioWaitBit::Locked, &locks));
    let _registration = FolioWaitRegistration(waiter.as_ref());
    {
        let mut entries = wait_queue(address).entries.lock();
        folio.flags.store(LOCKED | WAITERS, Ordering::Relaxed);
        // SAFETY: the entry is pinned and its scoped registration unlinks it
        // before destruction; the address selects this bucket.
        let entry = unsafe { UnsafeRef::from_raw(&*waiter) };
        entries.push_back(entry);
    }
    // The unlock clears LOCKED, then a fast-path locker barges before the wake
    // walks the bucket. The progress=0 waiter must still be notified so it can
    // re-check, burn a retry, and progress toward HANDOFF.
    folio.clear_bit(FolioWaitBit::Locked);
    assert!(folio.acquire_lock(), "fast-path locker barges after clear_bit");
    folio.wake_waiters(FolioWaitBit::Locked);
    assert_eq!(
        locks.0.load(Ordering::Relaxed),
        1,
        "non-handoff waiter must be woken despite a fast-path re-lock"
    );
    assert_eq!(waiter.progress.load(Ordering::Acquire) & WOKEN, WOKEN);
    assert!(!waiter.link.is_linked());
}

/// G60: a finishing waiter must not erase a still-parked sibling's watchdog
/// registration on the same folio (the old `retain`-by-pointer removed every
/// entry, stranding the sibling — FOLIOWAITSTUCK index=8221 boot wedge).
#[def_test]
fn sibling_waiter_registration_survives_another_waiter_drop() {
    let folio = Arc::new(Folio::new_zeroed(888).unwrap());
    let wait_a = crate::folio::ReadWaitGuard::new(&folio);
    let wait_b = crate::folio::ReadWaitGuard::new(&folio);
    assert!(crate::folio::test_read_lock_registered(&folio));
    drop(wait_a);
    assert!(
        crate::folio::test_read_lock_registered(&folio),
        "a finishing waiter must not erase a still-parked sibling's tracking"
    );
    drop(wait_b);
    assert!(!crate::folio::test_read_lock_registered(&folio));
}

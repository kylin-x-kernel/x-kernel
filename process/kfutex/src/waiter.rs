// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Type-owned futex waiter state.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU8, Ordering},
    task::Waker,
};

use kspin::SpinNoPreempt;

use crate::FutexKey;

const INIT: u8 = 0;
const QUEUED: u8 = 1;
const WOKEN: u8 = 2;
const CANCELLED: u8 = 3;

/// Index of one permanently allocated futex bucket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BucketId(pub(crate) usize);

#[derive(Clone, Copy, Debug)]
struct WaiterRoute {
    key: FutexKey,
    bucket: BucketId,
    generation: u64,
}

/// One task blocked by a futex wait operation.
///
/// The waiter is shared by the bucket and the waiting future. It never stores
/// a pointer or reference to a bucket; requeue only changes the checked route.
pub(crate) struct FutexWaiter {
    state: AtomicU8,
    /// Mutated only by [`Self::requeue_to`] while holding bucket lock(s) and
    /// [`Self::route_lock`].
    route: UnsafeCell<WaiterRoute>,
    /// Synchronizes [`Self::route`] (used before the bucket lock is held) with
    /// [`Self::requeue_to`]. Hot paths that already hold the bucket lock use
    /// [`Self::route_unlocked`] instead.
    route_lock: SpinNoPreempt<()>,
    waker: SpinNoPreempt<Waker>,
    pub(crate) match_mask: u32,
    /// Gated diagnostic (`xkernel.futextrace=1`): waiting task TID + user address,
    /// recorded at enqueue so a stall dump can name the monitor a task blocks on.
    pub(crate) diag_tid: u64,
    pub(crate) diag_uaddr: usize,
    /// Gated diagnostic: the value the waiter expects at `diag_uaddr`. A stall
    /// dump compares it against the live user word; a mismatch while still
    /// queued reveals a lost FUTEX_WAKE (the word changed but the waiter slept).
    pub(crate) diag_expected: u32,
}

// SAFETY: `route` is only read/written under `route_lock` or under the
// waiter's current bucket lock(s). Those exclusion sets cover all concurrent
// accessors, so sharing `&FutexWaiter` across threads is sound.
unsafe impl Sync for FutexWaiter {}

impl FutexWaiter {
    pub(crate) fn new(key: FutexKey, bucket: BucketId, match_mask: u32, waker: Waker) -> Self {
        Self {
            state: AtomicU8::new(INIT),
            route: UnsafeCell::new(WaiterRoute {
                key,
                bucket,
                generation: 0,
            }),
            route_lock: SpinNoPreempt::new(()),
            waker: SpinNoPreempt::new(waker),
            match_mask,
            diag_tid: 0,
            diag_uaddr: 0,
            diag_expected: 0,
        }
    }

    /// Records the waiting TID + user address + expected word for the gated
    /// stall dump. Called at enqueue (task context); zero overhead beyond three
    /// stores when unused.
    pub(crate) fn set_diag(&mut self, tid: u64, uaddr: usize, expected: u32) {
        self.diag_tid = tid;
        self.diag_uaddr = uaddr;
        self.diag_expected = expected;
    }

    pub(crate) fn mark_queued(&self) {
        self.state.store(QUEUED, Ordering::Release);
    }

    pub(crate) fn is_queued(&self) -> bool {
        self.state.load(Ordering::Acquire) == QUEUED
    }

    pub(crate) fn is_woken(&self) -> bool {
        self.state.load(Ordering::Acquire) == WOKEN
    }

    pub(crate) fn try_wake(&self) -> bool {
        self.state
            .compare_exchange(QUEUED, WOKEN, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn try_cancel(&self) -> bool {
        self.state
            .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn update_waker(&self, waker: &Waker) {
        let mut current = self.waker.lock();
        if !current.will_wake(waker) {
            *current = waker.clone();
        }
    }

    pub(crate) fn wake_task(&self) {
        let waker = self.waker.lock().clone();
        waker.wake();
    }

    /// Snapshot of the route for callers that do not hold the bucket lock.
    pub(crate) fn route(&self) -> (FutexKey, BucketId, u64) {
        let _guard = self.route_lock.lock();
        // SAFETY: exclusive access via `route_lock`.
        let route = unsafe { &*self.route.get() };
        (route.key, route.bucket, route.generation)
    }

    /// Reads the route without acquiring [`Self::route_lock`].
    ///
    /// The caller must hold the bucket lock for this waiter's current bucket
    /// (both source and target buckets during cross-bucket requeue). That is
    /// the same exclusion set `requeue_to` uses before mutating the route, so
    /// the value cannot change concurrently.
    pub(crate) fn route_unlocked(&self) -> (FutexKey, BucketId, u64) {
        // SAFETY: caller holds the covering bucket lock(s), excluding
        // `requeue_to` writers. Concurrent `route()` readers only observe a
        // stable snapshot under `route_lock` and do not mutate.
        let route = unsafe { &*self.route.get() };
        (route.key, route.bucket, route.generation)
    }

    /// Updates routing while the source and destination bucket locks are held.
    pub(crate) fn requeue_to(&self, key: FutexKey, bucket: BucketId) {
        let _guard = self.route_lock.lock();
        // SAFETY: exclusive access via `route_lock`; caller also holds bucket
        // lock(s) so `route_unlocked` readers on those buckets are excluded.
        let route = unsafe { &mut *self.route.get() };
        route.key = key;
        route.bucket = bucket;
        route.generation = route.generation.wrapping_add(1);
    }
}

unittest::path_mod_test!(tests, "../ut-tests/waiter.rs");

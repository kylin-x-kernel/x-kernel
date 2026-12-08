// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Permanently allocated, sharded futex waiter table.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    future::Future,
    hash::{Hash, Hasher},
    pin::Pin,
    task::{Context, Poll},
};

use kerrno::{KError, KResult};
use kspin::SpinNoPreempt;
use ktask::future::{self, block_on, interruptible};
use ktime_types::TimeSpan;
use kuaccess::{atomic_cmpxchg_u32_nofault, atomic_load_u32, atomic_u32_eq, atomic_u32_eq_nofault};

use crate::{
    FutexKey, FutexWakeOp,
    waiter::{BucketId, FutexWaiter},
};

const BUCKET_COUNT: usize = 256;
const HASH_MIX: u64 = 0x9e37_79b9_7f4a_7c15;

#[path = "pi.rs"]
mod pi;
pub use pi::PiFutexContext;

struct BucketState {
    waiters: VecDeque<Arc<FutexWaiter>>,
    pi: pi::PiStates,
}

impl BucketState {
    fn require_non_pi(&self, key: FutexKey) -> KResult<()> {
        if self.pi.contains_key(&key.pi_index()) {
            return Err(KError::InvalidInput);
        }
        Ok(())
    }
}

struct FutexBucket {
    state: SpinNoPreempt<BucketState>,
}

impl FutexBucket {
    fn new() -> Self {
        Self {
            state: SpinNoPreempt::new(BucketState {
                waiters: VecDeque::with_capacity(8),
                pi: Default::default(),
            }),
        }
    }
}

/// Global futex waiter table.
///
/// Buckets live for the lifetime of the kernel. Ordinary waiters and PI states
/// have separate lifetimes; free PI states are retired after their last call.
pub(crate) struct FutexTable {
    buckets: [FutexBucket; BUCKET_COUNT],
    hash_seed: u64,
}

impl FutexTable {
    fn new() -> Self {
        let seed = khal::time::monotonic_time().as_nanos_u64_saturating() ^ HASH_MIX;
        Self {
            buckets: core::array::from_fn(|_| FutexBucket::new()),
            hash_seed: seed,
        }
    }

    fn bucket_id(&self, key: FutexKey) -> BucketId {
        let mut hash = self.hash_seed;
        key.hash(&mut FutexHasher(&mut hash));
        BucketId((hash as usize) & (BUCKET_COUNT - 1))
    }

    fn bucket(&self, id: BucketId) -> &FutexBucket {
        &self.buckets[id.0]
    }

    /// Gated PI stall diagnostic: dump every PI lock's owner + queued waiters.
    pub(crate) fn dump_pi(&self) {
        for bucket in &self.buckets {
            let state = bucket.state.lock();
            for (idx, pi) in &state.pi {
                pi.debug_dump(idx);
            }
        }
    }

    /// Gated regular-futex stall diagnostic (`xkernel.futextrace=1`): dump every
    /// queued (non-PI) waiter's TID + user address so a silent system_server main
    /// thread blocked on a Java monitor can be correlated with the monitor's
    /// owner/waker. Read-only; takes each bucket lock briefly.
    pub(crate) fn dump_waiters(&self) {
        for bucket in &self.buckets {
            let state = bucket.state.lock();
            for waiter in &state.waiters {
                if waiter.is_queued() {
                    log::warn!(
                        "[futextrace] WAIT tid={} uaddr={:#x} mask={:#x}",
                        waiter.diag_tid,
                        waiter.diag_uaddr,
                        waiter.match_mask,
                    );
                }
            }
        }
    }

    /// Gated regular-futex stall diagnostic (`xkernel.futextrace=1`): collect
    /// every queued (non-PI) waiter's (TID, uaddr, expected) so the caller can
    /// read the live user word through the waiter's own address space and spot a
    /// lost wake (word already changed while the waiter still sleeps).
    pub(crate) fn queued_waiter_diag(&self) -> alloc::vec::Vec<(u64, usize, u32)> {
        let mut out = alloc::vec::Vec::new();
        for bucket in &self.buckets {
            let state = bucket.state.lock();
            for waiter in &state.waiters {
                if waiter.is_queued() {
                    out.push((waiter.diag_tid, waiter.diag_uaddr, waiter.diag_expected));
                }
            }
        }
        out
    }

    /// Blocks while `uaddr` still equals `expected`.
    ///
    /// Returns `false` when the value mismatched before enqueueing and `true`
    /// when a matching wake operation selected this waiter.
    pub(crate) fn wait(
        &'static self,
        key: FutexKey,
        uaddr: usize,
        expected: u32,
        match_mask: u32,
        timeout: Option<TimeSpan>,
    ) -> KResult<bool> {
        if !atomic_u32_eq(uaddr, expected).map_err(KError::from)? {
            return Ok(false);
        }

        block_on(async {
            let mut wait = core::pin::pin!(FutexWaitFuture {
                table: self,
                key,
                bucket: self.bucket_id(key),
                uaddr,
                expected,
                match_mask,
                waiter: None,
            });
            let terminal_error = match interruptible(future::timeout(timeout, wait.as_mut())).await
            {
                Ok(Ok(result)) => return result,
                Ok(Err(elapsed)) => KError::from(elapsed),
                Err(interrupted) => KError::from(interrupted),
            };

            // Signal and timeout selection happen outside the bucket lock. The
            // terminal result is valid only if cancellation wins the same
            // Queued -> Cancelled race used by WAKE. If WAKE won first, report
            // success so one wake cannot be consumed by an error return.
            if wait.as_ref().get_ref().cancel_before_return() {
                Err(terminal_error)
            } else {
                Ok(true)
            }
        })
    }

    /// Wakes at most `count` waiters matching `key` and `mask`.
    pub(crate) fn wake(&self, key: FutexKey, count: usize, mask: u32) -> usize {
        self.wake_checked(key, count, mask).unwrap_or(0)
    }

    fn wake_checked(&self, key: FutexKey, count: usize, mask: u32) -> KResult<usize> {
        if count == 0 {
            return Ok(0);
        }

        let bucket_id = self.bucket_id(key);
        let mut selected = 0;
        {
            let bucket = self.bucket(bucket_id).state.lock();
            bucket.require_non_pi(key)?;
            let queue = &bucket.waiters;
            for waiter in queue.iter() {
                let (waiter_key, ..) = waiter.route_unlocked();
                if selected < count
                    && waiter_key == key
                    && (waiter.match_mask & mask) != 0
                    && waiter.try_wake()
                {
                    selected += 1;
                }
            }
        }
        self.drain_inactive(bucket_id);
        Ok(selected)
    }

    /// Applies an atomic operation to `uaddr2`, wakes `source_count` waiters,
    /// and conditionally wakes `target_count` waiters.
    pub(crate) fn wake_op(
        &self,
        source: FutexKey,
        target: FutexKey,
        uaddr2: usize,
        source_count: usize,
        target_count: usize,
        operation: FutexWakeOp,
    ) -> KResult<usize> {
        let source_id = self.bucket_id(source);
        let target_id = self.bucket_id(target);
        let count = self.wake_op_attempt(
            source,
            target,
            uaddr2,
            source_count,
            target_count,
            operation,
        )?;
        // A nofault fault returns before this point, with both bucket locks
        // already dropped and no waiter marked. The syscall fault-in path
        // re-resolves keys before calling again.
        self.drain_inactive(source_id);
        if target_id != source_id {
            self.drain_inactive(target_id);
        }
        Ok(count)
    }

    fn wake_op_attempt(
        &self,
        source: FutexKey,
        target: FutexKey,
        uaddr2: usize,
        source_count: usize,
        target_count: usize,
        operation: FutexWakeOp,
    ) -> KResult<usize> {
        let source_id = self.bucket_id(source);
        let target_id = self.bucket_id(target);
        let result = if source_id == target_id {
            let mut bucket = self.bucket(source_id).state.lock();
            bucket.require_non_pi(source)?;
            bucket.require_non_pi(target)?;
            let queue = &mut bucket.waiters;
            let old = Self::apply_wake_op_locked(uaddr2, operation)?;
            let mut count = Self::mark_wake_locked(queue, source, source_count, u32::MAX);
            if operation.compare(old) {
                count += Self::mark_wake_locked(queue, target, target_count, u32::MAX);
            }
            count
        } else if source_id.0 < target_id.0 {
            let mut source_bucket = self.bucket(source_id).state.lock();
            let mut target_bucket = self.bucket(target_id).state.lock();
            source_bucket.require_non_pi(source)?;
            target_bucket.require_non_pi(target)?;
            let source_queue = &mut source_bucket.waiters;
            let target_queue = &mut target_bucket.waiters;
            let old = Self::apply_wake_op_locked(uaddr2, operation)?;
            let mut count = Self::mark_wake_locked(source_queue, source, source_count, u32::MAX);
            if operation.compare(old) {
                count += Self::mark_wake_locked(target_queue, target, target_count, u32::MAX);
            }
            count
        } else {
            let mut target_bucket = self.bucket(target_id).state.lock();
            let mut source_bucket = self.bucket(source_id).state.lock();
            source_bucket.require_non_pi(source)?;
            target_bucket.require_non_pi(target)?;
            let source_queue = &mut source_bucket.waiters;
            let target_queue = &mut target_bucket.waiters;
            let old = Self::apply_wake_op_locked(uaddr2, operation)?;
            let mut count = Self::mark_wake_locked(source_queue, source, source_count, u32::MAX);
            if operation.compare(old) {
                count += Self::mark_wake_locked(target_queue, target, target_count, u32::MAX);
            }
            count
        };
        Ok(result)
    }

    /// Wakes waiters on `source` and requeues further waiters to `target`.
    ///
    /// When `compare` is present, the comparison is serialized with the
    /// queue operation. A mismatch returns `EAGAIN`.
    pub(crate) fn requeue(
        &self,
        source: FutexKey,
        target: FutexKey,
        wake_count: usize,
        requeue_count: usize,
        compare: Option<(usize, u32)>,
    ) -> KResult<usize> {
        if let Some((uaddr, expected)) = compare {
            if !atomic_u32_eq(uaddr, expected).map_err(KError::from)? {
                return Err(KError::WouldBlock);
            }
            // Fault the compare word in before bucket locks; the locked path
            // remains nofault so it cannot sleep while ordering locks are held.
            atomic_load_u32(uaddr).map_err(KError::from)?;
        }

        let source_id = self.bucket_id(source);
        let target_id = self.bucket_id(target);
        let result = if source_id == target_id {
            let mut bucket = self.bucket(source_id).state.lock();
            bucket.require_non_pi(source)?;
            bucket.require_non_pi(target)?;
            let queue = &mut bucket.waiters;
            if let Some((uaddr, expected)) = compare {
                Self::compare_locked(uaddr, expected)?;
            }
            Self::requeue_same_bucket(queue, source, target, target_id, wake_count, requeue_count)
        } else if source_id.0 < target_id.0 {
            let mut source_bucket = self.bucket(source_id).state.lock();
            let mut target_bucket = self.bucket(target_id).state.lock();
            source_bucket.require_non_pi(source)?;
            target_bucket.require_non_pi(target)?;
            let source_queue = &mut source_bucket.waiters;
            let target_queue = &mut target_bucket.waiters;
            if let Some((uaddr, expected)) = compare {
                Self::compare_locked(uaddr, expected)?;
            }
            Self::requeue_distinct_buckets(
                source_queue,
                target_queue,
                source,
                target,
                target_id,
                wake_count,
                requeue_count,
            )
        } else {
            let mut target_bucket = self.bucket(target_id).state.lock();
            let mut source_bucket = self.bucket(source_id).state.lock();
            source_bucket.require_non_pi(source)?;
            target_bucket.require_non_pi(target)?;
            let source_queue = &mut source_bucket.waiters;
            let target_queue = &mut target_bucket.waiters;
            if let Some((uaddr, expected)) = compare {
                Self::compare_locked(uaddr, expected)?;
            }
            Self::requeue_distinct_buckets(
                source_queue,
                target_queue,
                source,
                target,
                target_id,
                wake_count,
                requeue_count,
            )
        };

        self.drain_inactive(source_id);
        Ok(result)
    }

    fn compare_locked(uaddr: usize, expected: u32) -> KResult<()> {
        if atomic_u32_eq_nofault(uaddr, expected).map_err(KError::from)? {
            Ok(())
        } else {
            Err(KError::WouldBlock)
        }
    }

    fn apply_wake_op_locked(uaddr: usize, operation: FutexWakeOp) -> KResult<u32> {
        // One attempt while the bucket locks are held. A changed word is
        // `EAGAIN` so the caller can drop those locks and retry. The
        // architecture compare-exchange already retries a failed exclusive
        // store; this does not spin on a userspace race.
        let old = kuaccess::atomic_load_u32_nofault(uaddr).map_err(KError::from)?;
        let new = operation.apply(old);
        let (exchanged, _) = atomic_cmpxchg_u32_nofault(uaddr, old, new).map_err(KError::from)?;
        if exchanged {
            Ok(old)
        } else {
            Err(KError::WouldBlock)
        }
    }

    fn mark_wake_locked(
        queue: &mut VecDeque<Arc<FutexWaiter>>,
        key: FutexKey,
        count: usize,
        mask: u32,
    ) -> usize {
        let mut selected = 0;
        for waiter in queue.iter() {
            let (waiter_key, ..) = waiter.route_unlocked();
            if selected < count
                && waiter_key == key
                && (waiter.match_mask & mask) != 0
                && waiter.try_wake()
            {
                selected += 1;
            }
        }
        selected
    }

    fn requeue_same_bucket(
        queue: &mut VecDeque<Arc<FutexWaiter>>,
        source: FutexKey,
        target: FutexKey,
        target_id: BucketId,
        wake_count: usize,
        requeue_count: usize,
    ) -> usize {
        let original_len = queue.len();
        let mut woken = 0;
        let mut moved = 0;
        for _ in 0..original_len {
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: The locked bucket is visited \
                          exactly its original length times, removing at most one original waiter \
                          per iteration"
            )]
            let waiter = queue
                .pop_front()
                .expect("original futex bucket length must remain available");
            let (key, ..) = waiter.route_unlocked();
            if key == source && waiter.is_queued() {
                if woken < wake_count && waiter.try_wake() {
                    woken += 1;
                } else if moved < requeue_count {
                    waiter.requeue_to(target, target_id);
                    moved += 1;
                }
            }
            queue.push_back(waiter);
        }
        woken + moved
    }

    fn requeue_distinct_buckets(
        source_queue: &mut VecDeque<Arc<FutexWaiter>>,
        target_queue: &mut VecDeque<Arc<FutexWaiter>>,
        source: FutexKey,
        target: FutexKey,
        target_id: BucketId,
        wake_count: usize,
        requeue_count: usize,
    ) -> usize {
        let original_len = source_queue.len();
        let mut woken = 0;
        let mut moved = 0;
        for _ in 0..original_len {
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: The locked bucket is visited \
                          exactly its original length times, removing at most one original waiter \
                          per iteration"
            )]
            let waiter = source_queue
                .pop_front()
                .expect("original futex bucket length must remain available");
            let (key, ..) = waiter.route_unlocked();
            if key == source && waiter.is_queued() {
                if woken < wake_count && waiter.try_wake() {
                    woken += 1;
                    source_queue.push_back(waiter);
                    continue;
                }
                if moved < requeue_count {
                    waiter.requeue_to(target, target_id);
                    target_queue.push_back(waiter);
                    moved += 1;
                    continue;
                }
            }
            source_queue.push_back(waiter);
        }
        woken + moved
    }

    /// Cancels a queued waiter.
    ///
    /// Returns `false` when a wake operation won the terminal-state race.
    fn cancel(&self, waiter: &Arc<FutexWaiter>) -> bool {
        loop {
            if waiter.is_woken() {
                return false;
            }
            if !waiter.is_queued() {
                return true;
            }
            let (_, bucket_id, generation) = waiter.route();
            let mut bucket = self.bucket(bucket_id).state.lock();
            let queue = &mut bucket.waiters;
            // Must use the locked snapshot: this bucket may be stale if the
            // waiter was already requeued elsewhere, so bucket-lock exclusion
            // alone does not cover `requeue_to` writers.
            let (_, current_bucket, current_generation) = waiter.route();
            if bucket_id != current_bucket || generation != current_generation {
                drop(bucket);
                continue;
            }
            if waiter.try_cancel() {
                queue.retain(|queued| !Arc::ptr_eq(queued, waiter));
                return true;
            }
        }
    }

    /// Removes inactive waiters from `bucket_id` and wakes tasks marked `Woken`.
    ///
    /// Runs in a single O(n) pass under the bucket lock, then invokes wakers
    /// after the lock is released (scheduler work must not run while holding
    /// a non-preemptible bucket lock). A batch with at most one wake needs no
    /// temporary heap allocation.
    fn drain_inactive(&self, bucket_id: BucketId) {
        let mut first_wake = None;
        let mut remaining_wakes = Vec::new();
        {
            let mut bucket = self.bucket(bucket_id).state.lock();
            let queue = &mut bucket.waiters;
            let len = queue.len();
            for _ in 0..len {
                #[expect(
                    clippy::expect_used,
                    reason = "CG-021-no-panic-on-reachable-failure: The locked bucket is visited \
                              exactly its original length times, removing at most one original \
                              waiter per iteration"
                )]
                let waiter = queue
                    .pop_front()
                    .expect("futex bucket length must remain available");
                if waiter.is_queued() {
                    queue.push_back(waiter);
                } else if waiter.is_woken() {
                    // Most futex handoffs wake one waiter; keep that case off
                    // the allocator while retaining batch wake order.
                    if first_wake.is_none() {
                        first_wake = Some(waiter);
                    } else {
                        remaining_wakes.push(waiter);
                    }
                }
                // Cancelled waiters are dropped here.
            }
        }
        // Futex wake implies the waker often sleeps next (Linux WF_SYNC).
        ktask::with_wake_sync(|| {
            for waiter in first_wake.into_iter().chain(remaining_wakes) {
                waiter.wake_task();
            }
        });
    }

    #[cfg(unittest)]
    pub(crate) fn enqueue_waiter_for_test(&self, key: FutexKey, waiter: Arc<FutexWaiter>) {
        let bucket_id = self.bucket_id(key);
        waiter.mark_queued();
        self.bucket(bucket_id)
            .state
            .lock()
            .waiters
            .push_back(waiter);
    }

    #[cfg(unittest)]
    pub(crate) fn cancel_waiter_for_test(&self, waiter: &Arc<FutexWaiter>) -> bool {
        self.cancel(waiter)
    }
}

struct FutexWaitFuture {
    table: &'static FutexTable,
    key: FutexKey,
    bucket: BucketId,
    uaddr: usize,
    expected: u32,
    match_mask: u32,
    waiter: Option<Arc<FutexWaiter>>,
}

impl Future for FutexWaitFuture {
    type Output = KResult<bool>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(waiter) = &self.waiter {
            if waiter.is_woken() {
                return Poll::Ready(Ok(true));
            }
            waiter.update_waker(cx.waker());
            return Poll::Pending;
        }

        // Fault the word in before taking the bucket lock. A transient eviction
        // between the syscall-level precheck and enqueue should retry instead
        // of surfacing EFAULT when the mapping is still valid.
        match atomic_u32_eq(self.uaddr, self.expected) {
            Ok(false) => return Poll::Ready(Ok(false)),
            Ok(true) => {}
            Err(err) => return Poll::Ready(Err(KError::from(err))),
        }

        let mut waiter = Arc::new(FutexWaiter::new(
            self.key,
            self.bucket,
            self.match_mask,
            cx.waker().clone(),
        ));
        if let Some(w) = Arc::get_mut(&mut waiter) {
            w.set_diag(
                ktask::current()
                    .task_number()
                    .map_or(0, |h| h.root_nr() as u64),
                self.uaddr,
                self.expected,
            );
        }
        let waiter = waiter;
        {
            let mut bucket = self.table.bucket(self.bucket).state.lock();
            if let Err(error) = bucket.require_non_pi(self.key) {
                return Poll::Ready(Err(error));
            }
            let queue = &mut bucket.waiters;
            match atomic_u32_eq_nofault(self.uaddr, self.expected) {
                Ok(true) => {}
                Ok(false) => return Poll::Ready(Ok(false)),
                Err(_) => {
                    drop(bucket);
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
            }
            waiter.mark_queued();
            queue.push_back(waiter.clone());
        }
        self.waiter = Some(waiter);
        Poll::Pending
    }
}

impl FutexWaitFuture {
    fn cancel_before_return(&self) -> bool {
        self.waiter
            .as_ref()
            .is_none_or(|waiter| self.table.cancel(waiter))
    }
}

impl Drop for FutexWaitFuture {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter.take() {
            let _ = self.table.cancel(&waiter);
        }
    }
}

struct FutexHasher<'a>(&'a mut u64);

impl Hasher for FutexHasher<'_> {
    fn finish(&self) -> u64 {
        *self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            *self.0 ^= u64::from(*byte);
            *self.0 = (*self.0).wrapping_mul(HASH_MIX);
            *self.0 ^= *self.0 >> 32;
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.write(&value.to_ne_bytes());
    }

    fn write_usize(&mut self, value: usize) {
        self.write(&value.to_ne_bytes());
    }
}

klazy::lazy_static! {
    static ref FUTEX_TABLE: FutexTable = FutexTable::new();
}

/// Public handle to the process-global futex waiter table.
///
/// The concrete [`FutexTable`] type is crate-private. External callers use this
/// zero-sized handle (from [`global_table`]) so method chaining stays unchanged
/// without exporting the table type name.
#[derive(Clone, Copy, Debug)]
pub struct GlobalFutexTable;

impl GlobalFutexTable {
    /// Blocks while `uaddr` still equals `expected`.
    ///
    /// The caller must run in a context that may block (syscall context of a
    /// user task); the wait is interruptible by signals and honors `timeout`.
    ///
    /// # Returns
    ///
    /// `Ok(false)` when the value mismatched before enqueueing (the syscall
    /// layer maps this to `EAGAIN`), `Ok(true)` when a matching wake selected
    /// this waiter (including the case where wake won the race against a
    /// concurrent timeout/signal cancellation).
    ///
    /// # Errors
    ///
    /// Returns `EFAULT` when `uaddr` is not accessible, `ETIMEDOUT` when the
    /// timeout elapsed first, or `EINTR` when interrupted by a signal.
    pub fn wait(
        self,
        key: FutexKey,
        uaddr: usize,
        expected: u32,
        match_mask: u32,
        timeout: Option<TimeSpan>,
    ) -> KResult<bool> {
        FUTEX_TABLE.wait(key, uaddr, expected, match_mask, timeout)
    }

    /// Gated PI stall diagnostic: dump every PI lock's owner TID + waiter TIDs.
    /// No-op overhead beyond the bucket scan; called only by the gated tracer.
    pub fn dump_pi(self) {
        FUTEX_TABLE.dump_pi();
    }

    /// Gated regular-futex stall diagnostic: dump queued waiters' TID + uaddr.
    pub fn dump_waiters(self) {
        FUTEX_TABLE.dump_waiters();
    }

    /// Gated regular-futex stall diagnostic: collect queued waiters'
    /// (TID, uaddr, expected) for live-word comparison by the caller.
    pub fn queued_waiter_diag(self) -> alloc::vec::Vec<(u64, usize, u32)> {
        FUTEX_TABLE.queued_waiter_diag()
    }

    /// Wakes at most `count` waiters matching `key` and `mask`.
    ///
    /// # Returns
    ///
    /// The number of waiters transitioned to the woken state.
    pub fn wake(self, key: FutexKey, count: usize, mask: u32) -> usize {
        FUTEX_TABLE.wake(key, count, mask)
    }

    /// Wakes ordinary waiters, rejecting a key occupied by PI state.
    ///
    /// # Errors
    /// Returns `InvalidInput` for a PI key.
    pub fn wake_checked(self, key: FutexKey, count: usize, mask: u32) -> KResult<usize> {
        FUTEX_TABLE.wake_checked(key, count, mask)
    }

    /// Applies an atomic operation to `uaddr2`, wakes `source_count` waiters,
    /// and conditionally wakes `target_count` waiters when the operation's
    /// comparison holds on the old value.
    ///
    /// # Returns
    ///
    /// The total number of woken waiters.
    ///
    /// # Errors
    ///
    /// Returns `EFAULT` when the nofault store faults. The caller must drop
    /// any non-sleepable lock, fault the word in for write, and — for a
    /// non-private operation — resolve both keys again before retrying.
    /// Returns `EAGAIN` when the word changed before the store; retry without
    /// a write fault-in. A mapping that does not allow writes fails the
    /// fault-in and must not be retried.
    pub fn wake_op(
        self,
        source: FutexKey,
        target: FutexKey,
        uaddr2: usize,
        source_count: usize,
        target_count: usize,
        operation: FutexWakeOp,
    ) -> KResult<usize> {
        FUTEX_TABLE.wake_op(
            source,
            target,
            uaddr2,
            source_count,
            target_count,
            operation,
        )
    }

    /// Wakes up to `wake_count` waiters on `source` and requeues up to
    /// `requeue_count` further waiters onto `target`.
    ///
    /// When `compare` is present (`FUTEX_CMP_REQUEUE`), the comparison is
    /// serialized with the queue operation.
    ///
    /// # Returns
    ///
    /// The sum of woken and moved waiters.
    ///
    /// # Errors
    ///
    /// Returns `EAGAIN` (`WouldBlock`) when the compare value mismatches, or
    /// `EFAULT` when the compare word is not accessible.
    pub fn requeue(
        self,
        source: FutexKey,
        target: FutexKey,
        wake_count: usize,
        requeue_count: usize,
        compare: Option<(usize, u32)>,
    ) -> KResult<usize> {
        FUTEX_TABLE.requeue(source, target, wake_count, requeue_count, compare)
    }
}

/// Returns the system-wide futex waiter table handle.
pub fn global_table() -> GlobalFutexTable {
    GlobalFutexTable
}

unittest::path_mod_test!(tests, "../ut-tests/table.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Earliest Eligible Virtual Deadline First (EEVDF).
//!
//! Each task tracks virtual runtime (`vruntime`) and a virtual deadline
//! `vd = ve + r/w` for its current request. Heavier weight slows `vruntime`,
//! so the task gets more CPU. System virtual time **V** is the load-weighted
//! average `vruntime` of runnable tasks. A task is eligible when
//! `vruntime ≤ V` — it has not run ahead of its share. Among eligible tasks,
//! the earliest deadline runs.
//!
//! One owning intrusive red-black tree orders waiters by deadline and caches
//! subtree minimum vruntime. Eligible selection follows one O(log N) path;
//! the embedded link serves ordering, eligibility and task lifetime together.

use core::ptr::NonNull;

use intrusive_collections::{Adapter, DefaultLinkOps, KeyAdapter};

use crate::{
    class::{ClassOps, EnqueueKind, LeaveReason},
    clock::RqClock,
    config::wake_protect_ns,
    entity::{QueueSeat, RqLocked, SchedTask},
    fair_tree::{DeadlineKey, FairLink, FairTree, FairTreeAdapter},
    owner::{OwnerPointerOps, SharedOwner},
    pelt::{LoadState, Pelt, PeltAvg},
    policy::{NICE_0_WEIGHT, SchedAttr, SchedClass, SchedError},
};

/// Convert wall-clock nanoseconds into virtual time.
///
/// Truncation keeps a request from shrinking below time already spent.
fn vruntime_delta(elapsed_ns: u64, weight: i64) -> i64 {
    if elapsed_ns == 0 || weight <= 0 {
        return 0;
    }
    let delta = elapsed_ns as i128 * NICE_0_WEIGHT as i128 / weight as i128;
    delta.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Convert a vruntime gap back to wall-clock nanoseconds at `weight`.
///
/// Rounds up so a timer does not fire before the gap has actually closed.
fn vruntime_to_wall_ns(delta_vruntime: i64, weight: i64) -> u64 {
    if delta_vruntime <= 0 || weight <= 0 {
        return 0;
    }
    let ns = (delta_vruntime as i128 * weight as i128 + (NICE_0_WEIGHT as i128 - 1))
        / NICE_0_WEIGHT as i128;
    ns.min(u64::MAX as i128) as u64
}

#[inline]
fn request_deadline(vruntime: i64, request_ns: u64, weight: i64) -> i64 {
    vruntime + vruntime_delta(request_ns, weight)
}

#[inline]
fn is_eligible(vruntime: i64, avg_vruntime: i64) -> bool {
    vruntime <= avg_vruntime
}

/// Owner-preserving adapter for the deadline-ordered ready tree.
struct FairAdapter<T, Owner: SharedOwner<SchedTask<T>>> {
    link_ops: <FairLink as DefaultLinkOps>::Ops,
    pointer_ops: OwnerPointerOps<SchedTask<T>, Owner>,
}

impl<T, Owner: SharedOwner<SchedTask<T>>> FairAdapter<T, Owner> {
    const NEW: Self = Self {
        link_ops: <FairLink as DefaultLinkOps>::NEW,
        pointer_ops: OwnerPointerOps::new(),
    };
    const OFFSET: usize = core::mem::offset_of!(SchedTask<T>, fair.ready_link);
}

// SAFETY: each adapter projects one actual `FairLink` field of
// `SchedTask<T>`. `get_link` / `get_value` invert the same field offset
// inside the live entity allocation and do not change ownership.
// `OwnerPointerOps` holds each tree's independent owner.
unsafe impl<T, Owner: SharedOwner<SchedTask<T>>> Adapter for FairAdapter<T, Owner> {
    type LinkOps = <FairLink as DefaultLinkOps>::Ops;
    type PointerOps = OwnerPointerOps<SchedTask<T>, Owner>;

    /// # Safety
    ///
    /// `link` must have been produced by this adapter's `get_link` on a
    /// still-live `SchedTask<T>`.
    unsafe fn get_value(&self, link: NonNull<FairLink>) -> *const SchedTask<T> {
        // SAFETY: Adapter requires a link previously projected by this
        // adapter; subtracting the same field offset recovers the live
        // owning allocation.
        unsafe { link.as_ptr().cast::<u8>().sub(Self::OFFSET).cast() }
    }

    /// # Safety
    ///
    /// `value` must point to a live, initialized `SchedTask<T>`.
    unsafe fn get_link(&self, value: *const SchedTask<T>) -> NonNull<FairLink> {
        // SAFETY: Adapter supplies a live entity; OFFSET selects its
        // aligned, initialized link field without creating an exclusive
        // entity reference.
        let link = unsafe { value.cast::<u8>().add(Self::OFFSET).cast_mut().cast() };
        // SAFETY: A field within the caller's live SchedTask allocation cannot
        // have a null address.
        unsafe { NonNull::new_unchecked(link) }
    }

    fn link_ops(&self) -> &Self::LinkOps {
        &self.link_ops
    }

    fn link_ops_mut(&mut self) -> &mut Self::LinkOps {
        &mut self.link_ops
    }

    fn pointer_ops(&self) -> &Self::PointerOps {
        &self.pointer_ops
    }
}

impl<'a, T, Owner: SharedOwner<SchedTask<T>>> KeyAdapter<'a> for FairAdapter<T, Owner> {
    type Key = DeadlineKey;

    fn get_key(&self, task: &'a SchedTask<T>) -> Self::Key {
        // SAFETY: `KeyAdapter::get_key` is only invoked by
        // the owning FairTree's insert, find and eligibility
        // queries. Those run from `FairClass` methods that already hold
        // `RqLocked` from the Scheduler entry. Linked sort keys are
        // immutable until the entity is unlinked.
        //
        // Tree teardown reads only topology, releases links and recovers
        // retained PointerOps owners. It never reads keys or vruntime, so an
        // unlocked exclusive Scheduler drop does not access RqCell fields.
        let tok = unsafe { RqLocked::assume() };
        (task.fair().deadline.get(tok), task.fair().tree_id.get(tok))
    }
}

// SAFETY: the accessor is one non-panicking RqCell read under the owning RQ.
// FairClass removes a node before changing its key/vruntime and never reenters
// the tree from either scheduling-field accessor.
unsafe impl<T, Owner: SharedOwner<SchedTask<T>>> FairTreeAdapter for FairAdapter<T, Owner> {
    fn vruntime(&self, task: &SchedTask<T>) -> i64 {
        // SAFETY: augmentation is updated/queried only by FairClass while its
        // owning RQ is locked. Tree Drop never requests scheduling fields.
        task.fair().vruntime.get(unsafe { RqLocked::assume() })
    }
}

/// Per-CPU EEVDF ready queue.
///
/// Waiters live in one owning augmented tree. The runner stays off the tree;
/// pick and preemption take it as `curr` when **V** must include it. Putting the runner back before a preemption probe lets the
/// two swap on deadline repeatedly.
pub(crate) struct FairClass<T, Owner: SharedOwner<SchedTask<T>>> {
    pelt: Pelt,
    /// Last examined key; pinned prefixes must not starve later candidates.
    balance_cursor: Option<DeadlineKey>,
    ready: FairTree<FairAdapter<T, Owner>>,
    /// Cached minimum: finding the leftmost node itself takes O(log N).
    first_deadline: Option<Owner>,
    queued: usize,
    /// Placement floor. Includes the off-tree runner so an ahead waiter
    /// cannot freeze this above the real average.
    min_vruntime: i64,
    /// Running `Σ weight × vruntime` for an O(1) average. Widened to i128
    /// because the product of two i64 fields does not fit in i64.
    sum_wv: i128,
    total_weight: i64,
    /// Preferred successor at the next pick, if still eligible.
    next_buddy: Option<Owner>,
    /// The waker is about to sleep. An eligible buddy may take the CPU even
    /// with a later deadline. Cleared when that buddy is picked, or when the
    /// tree is empty; a failed preemption probe must not clear it.
    has_sync_wake: bool,
    next_enqueue_id: u64,
    /// RQ-wide request length, applied to `New` entities.
    request_ns: u64,
}

impl<T, Owner: SharedOwner<SchedTask<T>>> FairClass<T, Owner> {
    pub(crate) fn new(now_ns: u64) -> Self {
        Self {
            pelt: Pelt::new(now_ns),
            balance_cursor: None,
            ready: FairTree::new(FairAdapter::NEW),
            first_deadline: None,
            queued: 0,
            min_vruntime: 0,
            sum_wv: 0,
            total_weight: 0,
            next_buddy: None,
            has_sync_wake: false,
            next_enqueue_id: 0,
            request_ns: crate::DEFAULT_SLICE_NS,
        }
    }

    #[inline]
    fn weight(task: &SchedTask<T>, tok: RqLocked) -> i64 {
        i64::from(task.fair().weight.get(tok))
    }

    fn deadline_key(task: &SchedTask<T>, tok: RqLocked) -> DeadlineKey {
        (task.fair().deadline.get(tok), task.fair().tree_id.get(tok))
    }

    fn alloc_enqueue_id(&mut self) -> u64 {
        let id = self.next_enqueue_id;
        self.next_enqueue_id = self.next_enqueue_id.wrapping_add(1);
        id
    }

    /// Load-weighted mean vruntime **V**. `curr` is the off-tree runner.
    fn avg_vruntime(&self, curr: Option<&SchedTask<T>>, tok: RqLocked) -> i64 {
        let Some(curr) = curr else {
            return if self.total_weight <= 0 {
                self.min_vruntime
            } else {
                (self.sum_wv / self.total_weight as i128) as i64
            };
        };
        let weight = Self::weight(curr, tok);
        let total = self.total_weight as i128 + weight as i128;
        if total <= 0 {
            self.min_vruntime
        } else {
            let sum = self.sum_wv + curr.fair().vruntime.get(tok) as i128 * weight as i128;
            (sum / total) as i64
        }
    }

    fn load(&self, curr: Option<&SchedTask<T>>, tok: RqLocked) -> i64 {
        match curr {
            Some(curr) => self.total_weight + Self::weight(curr, tok),
            None => self.total_weight,
        }
    }

    pub(crate) fn pelt_avg(&self) -> PeltAvg {
        self.pelt.avg
    }

    /// Scan at most `scan_limit` waiters, refreshing each candidate's history.
    pub(crate) fn steal_for_balance(
        &mut self,
        scan_limit: usize,
        want: &mut dyn FnMut(&SchedTask<T>, PeltAvg) -> bool,
        curr: Option<&SchedTask<T>>,
        clk: &RqClock,
        tok: RqLocked,
    ) -> Option<Owner> {
        let mut last_key = None;
        let key = self
            .ready
            .iter_after(self.balance_cursor)
            .take(scan_limit)
            .find_map(|task| {
                let key = Self::deadline_key(task, tok);
                last_key = Some(key);
                if task.is_cgroup_parked() {
                    return None;
                }
                Self::sync_pelt(task, clk.now_ns(), false, tok);
                want(task, task.fair().load.get(tok).pelt.avg).then_some(key)
            });
        // An exhausted suffix wraps on the next pass. Failed partial scans
        // retain their last key so the work per lock hold stays bounded.
        self.balance_cursor = last_key;
        let removed = self.dequeue_key_with_lag(key?, curr, tok)?;
        self.detach_pelt(&removed, clk.now_ns(), tok);
        Some(removed)
    }

    pub(crate) fn update_pelt(&mut self, now_ns: u64, curr: Option<&SchedTask<T>>, tok: RqLocked) {
        let nr_running = self.queued + usize::from(curr.is_some());
        self.pelt.update(
            now_ns,
            self.load(curr, tok) as u64,
            nr_running as u64,
            curr.is_some(),
            1,
        );
        if let Some(curr) = curr {
            Self::sync_pelt(curr, now_ns, true, tok);
        }
    }

    fn sync_pelt(task: &SchedTask<T>, now_ns: u64, running: bool, tok: RqLocked) {
        task.fair().load.update(tok, |mut load| {
            load.update(now_ns, Self::weight(task, tok) as u64, running);
            load
        });
    }

    fn activate_pelt(&mut self, task: &SchedTask<T>, now_ns: u64, tok: RqLocked) {
        let weight = Self::weight(task, tok) as u64;
        let mut load = task.fair().load.get(tok);
        load.update(now_ns, weight, false);
        if !load.is_attached() {
            if load.state == LoadState::New {
                load.pelt.seed(&self.pelt, weight);
            }
            load.pelt.align(&self.pelt, weight);
            self.pelt.attach(&load.pelt, weight);
        }
        load.state = LoadState::Runnable;
        task.fair().load.set(load, tok);
    }

    pub(crate) fn detach_pelt(&mut self, task: &SchedTask<T>, now_ns: u64, tok: RqLocked) {
        let weight = Self::weight(task, tok) as u64;
        let mut load = task.fair().load.get(tok);
        load.update(now_ns, weight, false);
        if load.is_attached() {
            self.pelt.detach(&load.pelt, weight);
            load.state = LoadState::Detached;
        }
        task.fair().load.set(load, tok);
    }

    fn reweight_pelt(
        &mut self,
        task: &SchedTask<T>,
        old_weight: u64,
        now_ns: u64,
        is_curr: bool,
        tok: RqLocked,
    ) {
        let mut load = task.fair().load.get(tok);
        load.update(now_ns, old_weight, is_curr);
        if load.is_attached() {
            self.pelt.detach(&load.pelt, old_weight);
        }
        load.pelt.reweight(Self::weight(task, tok) as u64);
        if load.is_attached() {
            self.pelt.attach(&load.pelt, Self::weight(task, tok) as u64);
        }
        task.fair().load.set(load, tok);
    }

    /// Open a request of `request_ns` at `vruntime` (`vd = ve + r/w`).
    fn set_request(task: &SchedTask<T>, vruntime: i64, request_ns: u64, tok: RqLocked) {
        task.fair().vruntime.set(vruntime, tok);
        task.fair().slice_left_ns.set(request_ns, tok);
        task.fair().deadline.set(
            request_deadline(vruntime, request_ns, Self::weight(task, tok)),
            tok,
        );
    }

    fn clamp_vlag(lag: i64, weight: i64, request_ns: u64) -> i64 {
        let limit = vruntime_delta(request_ns.saturating_mul(2).max(1), weight);
        lag.clamp(-limit, limit)
    }

    fn place_new_entity(&self, task: &SchedTask<T>, curr: Option<&SchedTask<T>>, tok: RqLocked) {
        let vruntime = self.avg_vruntime(curr, tok);
        task.fair().request_ns.set(self.request_ns, tok);
        task.fair().vlag.set(0, tok);
        Self::set_request(task, vruntime, self.request_ns, tok);
    }

    /// PLACE_LAG: `vruntime = V − lag × (W+w)/W`.
    ///
    /// Lag is inflated by the joining weight so a task does not dump its
    /// whole credit the instant it lands on a loaded queue.
    fn place_entity(&self, task: &SchedTask<T>, avg: i64, load: i64, tok: RqLocked) -> i64 {
        if load <= 0 {
            return self.min_vruntime;
        }
        let weight = Self::weight(task, tok);
        let request_ns = task.fair().request_ns.get(tok);
        let lag = Self::clamp_vlag(task.fair().vlag.get(tok), weight, request_ns) as i128;
        let inflated = lag * (load as i128 + weight as i128) / load as i128;
        (avg as i128 - inflated) as i64
    }

    fn apply_lag(&self, task: &SchedTask<T>, curr: Option<&SchedTask<T>>, tok: RqLocked) {
        let vruntime = self.place_entity(
            task,
            self.avg_vruntime(curr, tok),
            self.load(curr, tok),
            tok,
        );
        Self::set_request(task, vruntime, task.fair().request_ns.get(tok), tok);
    }

    fn update_min_vruntime(&mut self, curr: Option<&SchedTask<T>>, tok: RqLocked) {
        let tree_min = self.ready.min_vruntime();
        let candidate = match (curr, tree_min) {
            (Some(curr), Some(tree_min)) => curr.fair().vruntime.get(tok).min(tree_min),
            (Some(curr), None) => curr.fair().vruntime.get(tok),
            (None, Some(tree_min)) => tree_min,
            (None, None) => self.min_vruntime,
        };
        self.min_vruntime = self.min_vruntime.max(candidate);
    }

    fn first_deadline_key(&self, tok: RqLocked) -> Option<DeadlineKey> {
        let first = self.first_deadline.as_ref()?;
        if !first.is_cgroup_parked() {
            return Some(Self::deadline_key(first, tok));
        }
        // The front entity is cgroup-throttled: pick the earliest deadline
        // among the remaining selectable entities without disturbing order.
        self.ready
            .iter()
            .filter(|task| !task.is_cgroup_parked())
            .map(|task| Self::deadline_key(task, tok))
            .min()
    }

    fn contains(&self, task: &SchedTask<T>, tok: RqLocked) -> bool {
        self.ready
            .find(Self::deadline_key(task, tok))
            .is_some_and(|found| core::ptr::eq(found, task))
    }

    fn enqueue_tree(&mut self, task: Owner, curr: Option<&SchedTask<T>>, tok: RqLocked) {
        let vruntime = task.fair().vruntime.get(tok);
        let id = self.alloc_enqueue_id();
        task.fair().tree_id.set(id, tok);
        let key = Self::deadline_key(&task, tok);
        let weight = Self::weight(&task, tok);
        task.set_seat(QueueSeat::from_sched_class(SchedClass::Fair), tok);
        debug_assert!(!task.fair().ready_link.is_linked());
        self.ready.insert(task.clone());
        if self
            .first_deadline
            .as_ref()
            .is_none_or(|first| key < Self::deadline_key(first, tok))
        {
            self.first_deadline = Some(task.clone());
        }
        self.queued += 1;
        self.sum_wv += vruntime as i128 * weight as i128;
        self.total_weight += weight;
        if curr.is_some() {
            self.update_min_vruntime(curr, tok);
        }
    }

    fn dequeue_entity(&mut self, key: DeadlineKey, tok: RqLocked) -> Option<Owner> {
        self.dequeue_entity_with_weight(key, None, tok)
    }

    fn dequeue_entity_with_weight(
        &mut self,
        key: DeadlineKey,
        queued_weight: Option<i64>,
        tok: RqLocked,
    ) -> Option<Owner> {
        let task = self.ready.remove(key)?;
        if self
            .first_deadline
            .as_ref()
            .is_some_and(|first| Owner::ptr_eq(first, &task))
        {
            self.first_deadline = self.ready.clone_first();
        }
        let weight = queued_weight.unwrap_or_else(|| Self::weight(&task, tok));
        let vruntime = task.fair().vruntime.get(tok);
        task.set_seat(QueueSeat::Detached, tok);
        self.queued = self.queued.saturating_sub(1);
        self.sum_wv -= vruntime as i128 * weight as i128;
        self.total_weight -= weight;
        Some(task)
    }

    fn earliest_eligible(&self, avg: i64, tok: RqLocked) -> Option<DeadlineKey> {
        let first = self.first_deadline.as_ref()?;
        if !first.is_cgroup_parked() && is_eligible(first.fair().vruntime.get(tok), avg) {
            return Some(Self::deadline_key(first, tok));
        }
        // Walk the deadline-ordered tree until the first eligible entity.
        // Parked entities are skipped; do not filter the whole tree, which
        // turns the common pick path into O(n).
        self.ready.iter().find_map(|task| {
            (!task.is_cgroup_parked() && is_eligible(task.fair().vruntime.get(tok), avg))
                .then(|| Self::deadline_key(task, tok))
        })
    }

    fn clear_buddy(&mut self) {
        self.next_buddy = None;
        self.has_sync_wake = false;
    }

    fn clear_buddy_if(&mut self, task: &SchedTask<T>) {
        if self
            .next_buddy
            .as_ref()
            .is_some_and(|buddy| core::ptr::eq(&**buddy, task))
        {
            self.clear_buddy();
        }
    }

    fn is_buddy_eligible(&self, avg: i64, tok: RqLocked) -> bool {
        self.next_buddy.as_ref().is_some_and(|buddy| {
            !buddy.is_cgroup_parked() && is_eligible(buddy.fair().vruntime.get(tok), avg)
        })
    }

    fn entity_before(a: &SchedTask<T>, b: &SchedTask<T>, tok: RqLocked) -> bool {
        // The deadline is EEVDF virtual time, not wall time; ties fall back to
        // enqueue order through the tree id.
        Self::deadline_key(a, tok) < Self::deadline_key(b, tok)
    }

    fn set_next_buddy(&mut self, wakee: Owner, tok: RqLocked) {
        if let Some(existing) = self.next_buddy.as_ref()
            && Self::entity_before(existing, &wakee, tok)
        {
            return;
        }
        self.next_buddy = Some(wakee);
    }

    /// Prefer the nominated wakee if it is eligible. `has_sync_wake` is a
    /// preemption hint only; async wakes still nominate and must win pick.
    fn pick_buddy(&mut self, tok: RqLocked) -> Option<Owner> {
        let avg = self.avg_vruntime(None, tok);
        if !self.is_buddy_eligible(avg, tok) {
            return None;
        }
        if self
            .next_buddy
            .as_ref()
            .is_some_and(|buddy| buddy.is_cgroup_parked())
        {
            // Keep the nomination; it becomes selectable again after the
            // throttle window closes.
            return None;
        }
        let buddy = self.next_buddy.take()?;
        self.has_sync_wake = false;
        Some({
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: A nominated eligible buddy \
                          remains in the ready tree under the runqueue lock"
            )]
            self.dequeue_entity(Self::deadline_key(&buddy, tok), tok)
                .expect("nominated buddy is in the ready tree")
        })
    }

    fn update_entity_lag(&self, curr: &SchedTask<T>, tok: RqLocked) {
        let lag = self.avg_vruntime(Some(curr), tok) - curr.fair().vruntime.get(tok);
        curr.fair().vlag.set(
            Self::clamp_vlag(
                lag,
                Self::weight(curr, tok),
                curr.fair().request_ns.get(tok),
            ),
            tok,
        );
    }

    fn rescale_vlag(task: &SchedTask<T>, old_weight: i64, tok: RqLocked) {
        let new_weight = Self::weight(task, tok);
        if new_weight != old_weight && new_weight != 0 {
            let scaled =
                task.fair().vlag.get(tok) as i128 * old_weight as i128 / new_weight as i128;
            task.fair().vlag.set(scaled as i64, tok);
        }
    }

    /// Renew the request when it is exhausted. Returns whether a waiter should run.
    fn update_deadline(&mut self, curr: &SchedTask<T>, tok: RqLocked) -> bool {
        let is_done = curr.fair().vruntime.get(tok) >= curr.fair().deadline.get(tok)
            || curr.fair().slice_left_ns.get(tok) == 0;
        if !is_done {
            return false;
        }
        Self::set_request(
            curr,
            curr.fair().vruntime.get(tok),
            curr.fair().request_ns.get(tok),
            tok,
        );
        !self.ready.is_empty()
    }

    fn dequeue_with_lag(
        &mut self,
        task: &SchedTask<T>,
        curr: Option<&SchedTask<T>>,
        tok: RqLocked,
    ) -> Option<Owner> {
        if !self.contains(task, tok) {
            return None;
        }
        self.dequeue_key_with_lag(Self::deadline_key(task, tok), curr, tok)
    }

    fn dequeue_key_with_lag(
        &mut self,
        key: DeadlineKey,
        curr: Option<&SchedTask<T>>,
        tok: RqLocked,
    ) -> Option<Owner> {
        let (lag, is_buddy) = {
            let task = self.ready.find(key)?;
            (
                self.avg_vruntime(curr, tok) - task.fair().vruntime.get(tok),
                self.next_buddy
                    .as_ref()
                    .is_some_and(|buddy| core::ptr::eq(&**buddy, task)),
            )
        };
        if is_buddy {
            self.clear_buddy();
        }
        let removed = self.dequeue_entity(key, tok)?;
        removed.fair().vlag.set(
            Self::clamp_vlag(
                lag,
                Self::weight(&removed, tok),
                removed.fair().request_ns.get(tok),
            ),
            tok,
        );
        self.update_min_vruntime(curr, tok);
        Some(removed)
    }

    fn enqueue_wake(
        &mut self,
        task: Owner,
        curr: Option<&SchedTask<T>>,
        sync: bool,
        tok: RqLocked,
    ) {
        self.apply_lag(&task, curr, tok);
        let wakee = task.clone();
        self.enqueue_tree(task, curr, tok);
        self.set_next_buddy(wakee, tok);
        if sync && self.next_buddy.is_some() {
            self.has_sync_wake = true;
        }
    }

    fn requeue_prev(&mut self, prev: Owner, tok: RqLocked) {
        // `prev` is inserted first, so `curr = None` still sees it in the tree
        // and an ahead waiter cannot raise `min_vruntime` past it.
        self.enqueue_tree(prev, None, tok);
    }

    fn peer_preempts(&mut self, curr: &SchedTask<T>, tok: RqLocked) -> bool {
        if self.ready.is_empty() {
            return false;
        }
        let avg = self.avg_vruntime(Some(curr), tok);
        if self.has_sync_wake && self.is_buddy_eligible(avg, tok) {
            return true;
        }
        let Some(key) = self.earliest_eligible(avg, tok) else {
            return false;
        };
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: earliest_eligible returns a key from \
                      this unchanged, locked ready tree"
        )]
        let peer = self.ready.find(key).expect("eligible key is in ready");
        !is_eligible(curr.fair().vruntime.get(tok), avg) || !Self::entity_before(curr, peer, tok)
    }

    /// Whether `curr` is inside its freshly-woken preemption-protection window
    /// (Linux `sched_wakeup_granularity` analogue). Lets a woken task finish a
    /// user-space critical section before a peer preempts it. No-op when the
    /// window is disabled (`wake_protect_ns() == 0`).
    fn wake_protected(&self, curr: &SchedTask<T>, clk: &RqClock, tok: RqLocked) -> bool {
        let until = curr.fair().wake_protect_until_ns.get(tok);
        until != 0 && clk.now_ns() < until
    }

    fn is_unplaced(task: &SchedTask<T>, tok: RqLocked) -> bool {
        let fair = task.fair();
        fair.vlag.get(tok) == 0 && fair.vruntime.get(tok) == 0 && fair.deadline.get(tok) == 0
    }

    fn rescale_deadline(task: &SchedTask<T>, old_weight: i64, tok: RqLocked) {
        Self::rescale_vlag(task, old_weight, tok);
        let remaining_ns = task.fair().slice_left_ns.get(tok).max(1);
        task.fair().deadline.set(
            request_deadline(
                task.fair().vruntime.get(tok),
                remaining_ns,
                Self::weight(task, tok),
            ),
            tok,
        );
    }
}

impl<T, Owner: SharedOwner<SchedTask<T>>> ClassOps<T, Owner> for FairClass<T, Owner> {
    fn class(&self) -> SchedClass {
        SchedClass::Fair
    }

    fn nr_queued(&self) -> usize {
        self.queued
    }

    fn has_runnable(&self) -> bool {
        !self.ready.is_empty()
    }

    fn advance(&mut self, _clk: &RqClock, _tok: RqLocked) {}

    fn enqueue(
        &mut self,
        task: Owner,
        kind: EnqueueKind,
        curr: Option<&SchedTask<T>>,
        clk: &RqClock,
        tok: RqLocked,
    ) {
        self.activate_pelt(&task, clk.now_ns(), tok);
        match kind {
            EnqueueKind::New => {
                self.place_new_entity(&task, curr, tok);
                self.enqueue_tree(task, curr, tok);
            }
            EnqueueKind::Wake { sync } => {
                let protect_ns = wake_protect_ns();
                if protect_ns > 0 {
                    task.fair()
                        .wake_protect_until_ns
                        .set(clk.now_ns().saturating_add(protect_ns), tok);
                }
                self.enqueue_wake(task, curr, sync, tok)
            }
            EnqueueKind::MigrateIn => self.enqueue_wake(task, curr, false, tok),
            EnqueueKind::ClassChange => {
                // Keep the lag saved by dequeue / switched_from. Do not
                // nominate a buddy on setattr.
                self.apply_lag(&task, curr, tok);
                self.enqueue_tree(task, curr, tok);
            }
        }
    }

    fn dequeue(
        &mut self,
        task: &Owner,
        curr: Option<&SchedTask<T>>,
        clk: &RqClock,
        tok: RqLocked,
    ) -> Option<Owner> {
        let removed = self.dequeue_with_lag(task, curr, tok)?;
        self.detach_pelt(&removed, clk.now_ns(), tok);
        Some(removed)
    }

    fn steal(
        &mut self,
        want: &mut dyn FnMut(&SchedTask<T>) -> bool,
        curr: Option<&SchedTask<T>>,
        clk: &RqClock,
        tok: RqLocked,
    ) -> Option<Owner> {
        let key = self
            .ready
            .iter()
            .find(|queued| want(queued))
            .map(|task| Self::deadline_key(task, tok))?;
        // Removal transfers the tree's owner directly; rejected candidates
        // never create a temporary owner or change a reference count.
        let removed = self.dequeue_key_with_lag(key, curr, tok)?;
        self.detach_pelt(&removed, clk.now_ns(), tok);
        Some(removed)
    }

    fn pick_next(&mut self, clk: &RqClock, tok: RqLocked) -> Option<Owner> {
        if self.ready.is_empty() {
            self.clear_buddy();
            return None;
        }
        if let Some(picked) = self.pick_buddy(tok) {
            self.activate_pelt(&picked, clk.now_ns(), tok);
            return Some(picked);
        }
        let avg = self.avg_vruntime(None, tok);
        let key = match self.earliest_eligible(avg, tok) {
            Some(key) => key,
            None => match self.first_deadline_key(tok) {
                Some(key) => key,
                None => {
                    // Every queued entity is cgroup-throttled; the class has
                    // no selectable runner and arbitration falls to a lower
                    // class (ultimately idle) until a window closes.
                    self.clear_buddy();
                    return None;
                }
            },
        };
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: The ready tree was checked nonempty \
                      and the selected key remains present under the runqueue lock"
        )]
        let picked = self
            .dequeue_entity(key, tok)
            .expect("pick key is in the ready tree");
        self.clear_buddy_if(&picked);
        self.activate_pelt(&picked, clk.now_ns(), tok);
        Some(picked)
    }

    fn set_curr(&mut self, task: &SchedTask<T>, clk: &RqClock, tok: RqLocked) {
        self.activate_pelt(task, clk.now_ns(), tok);
        // Constructor zeros mean the entity was never placed. A runner that
        // already has saved lag must not be re-placed as new.
        if Self::is_unplaced(task, tok) {
            self.place_new_entity(task, None, tok);
        }
        self.update_min_vruntime(Some(task), tok);
    }

    fn put_prev(&mut self, prev: Owner, reason: LeaveReason, clk: &RqClock, tok: RqLocked) -> bool {
        self.clear_buddy_if(&prev);
        self.update_min_vruntime(Some(&prev), tok);
        match reason {
            LeaveReason::Yield => {
                let vruntime = prev.fair().vruntime.get(tok).max(self.min_vruntime);
                Self::set_request(&prev, vruntime, prev.fair().request_ns.get(tok), tok);
                self.requeue_prev(prev, tok);
                true
            }
            LeaveReason::Preempt => {
                let vruntime = prev.fair().vruntime.get(tok).max(self.min_vruntime);
                prev.fair().vruntime.set(vruntime, tok);
                let slice_left_ns = prev.fair().slice_left_ns.get(tok);
                if slice_left_ns == 0 {
                    Self::set_request(&prev, vruntime, prev.fair().request_ns.get(tok), tok);
                } else if prev.fair().deadline.get(tok) <= vruntime {
                    prev.fair().deadline.set(
                        request_deadline(vruntime, slice_left_ns, Self::weight(&prev, tok)),
                        tok,
                    );
                }
                self.requeue_prev(prev, tok);
                true
            }
            LeaveReason::Block => {
                prev.fair().load.update(tok, |mut load| {
                    load.state = LoadState::Blocked;
                    load
                });
                self.update_entity_lag(&prev, tok);
                false
            }
            LeaveReason::Migrate => {
                self.detach_pelt(&prev, clk.now_ns(), tok);
                self.update_entity_lag(&prev, tok);
                false
            }
            LeaveReason::Exit => {
                self.detach_pelt(&prev, clk.now_ns(), tok);
                false
            }
        }
    }

    fn account(
        &mut self,
        curr: &SchedTask<T>,
        elapsed_ns: u64,
        _clk: &RqClock,
        tok: RqLocked,
    ) -> bool {
        if elapsed_ns > 0 {
            let delta = vruntime_delta(elapsed_ns, Self::weight(curr, tok));
            curr.fair()
                .vruntime
                .update(tok, |v| v.saturating_add(delta));
            let slice_left_ns = curr.fair().slice_left_ns.get(tok);
            curr.fair().slice_left_ns.set(
                slice_left_ns.saturating_sub(elapsed_ns.min(slice_left_ns)),
                tok,
            );
        }
        self.update_deadline(curr, tok)
    }

    fn tick_preempts(&mut self, curr: &SchedTask<T>, clk: &RqClock, tok: RqLocked) -> bool {
        if self.wake_protected(curr, clk, tok) {
            return false;
        }
        self.peer_preempts(curr, tok)
    }

    fn wakeup_preempts(&mut self, curr: &SchedTask<T>, clk: &RqClock, tok: RqLocked) -> bool {
        // Same body as `tick_preempts` today. Keep the mouth so a later wake
        // probe can refuse to clear `has_sync_wake` independently of tick.
        if self.wake_protected(curr, clk, tok) {
            return false;
        }
        self.peer_preempts(curr, tok)
    }

    fn curr_timer_ns(&self, curr: &SchedTask<T>, _clk: &RqClock, tok: RqLocked) -> Option<u64> {
        if self.ready.is_empty() {
            return None;
        }
        if curr.fair().deadline.get(tok) <= curr.fair().vruntime.get(tok) {
            return Some(0);
        }
        let mut until_ns = curr.fair().slice_left_ns.get(tok);
        let avg = self.avg_vruntime(Some(curr), tok);
        let load = self.load(Some(curr), tok);
        // Until the WF_SYNC buddy becomes eligible. Do not poll every
        // ineligible waiter at the hrtick floor — that livelocks busy CPUs
        // after NEXT_BUDDY. **V** advances at NICE_0_WEIGHT / W.
        if self.has_sync_wake
            && let Some(buddy) = self.next_buddy.as_ref()
            && !is_eligible(buddy.fair().vruntime.get(tok), avg)
            && load > 0
        {
            until_ns = until_ns.min(vruntime_to_wall_ns(
                buddy.fair().vruntime.get(tok) - avg,
                load,
            ));
        }
        Some(until_ns)
    }

    fn class_timer_ns(&self, _clk: &RqClock, _tok: RqLocked) -> Option<u64> {
        None
    }

    fn attr_changed(
        &mut self,
        task: &Owner,
        old: SchedAttr,
        is_curr: bool,
        clk: &RqClock,
        tok: RqLocked,
    ) {
        let old_weight = i64::from(old.nice.weight());
        self.reweight_pelt(task, old_weight as u64, clk.now_ns(), is_curr, tok);
        if is_curr {
            Self::rescale_deadline(task, old_weight, tok);
            return;
        }
        if task.seat(tok) != QueueSeat::Fair {
            Self::rescale_vlag(task, old_weight, tok);
            return;
        }
        // set_attr has already published the new weight; the tree still owns
        // the old contribution until this dequeue completes under the RQ lock.
        if let Some(removed) =
            self.dequeue_entity_with_weight(Self::deadline_key(task, tok), Some(old_weight), tok)
        {
            Self::rescale_deadline(&removed, old_weight, tok);
            self.enqueue_tree(removed, None, tok);
        }
    }

    fn can_admit(
        &self,
        _task: &SchedTask<T>,
        _new: SchedAttr,
        _tok: RqLocked,
    ) -> Result<(), SchedError> {
        Ok(())
    }

    fn switched_from(&mut self, task: &SchedTask<T>, is_curr: bool, clk: &RqClock, tok: RqLocked) {
        self.detach_pelt(task, clk.now_ns(), tok);
        if is_curr {
            self.update_entity_lag(task, tok);
            self.update_min_vruntime(None, tok);
        }
    }

    fn switched_to(&mut self, task: &SchedTask<T>, is_curr: bool, clk: &RqClock, tok: RqLocked) {
        if is_curr {
            // Restore the lag saved by switched_from; do not place as new.
            self.set_curr(task, clk, tok);
        }
    }
}

#[cfg(unittest)]
impl<T, Owner: SharedOwner<SchedTask<T>>> FairClass<T, Owner> {
    pub(crate) fn min_vruntime_for_test(&self) -> i64 {
        self.min_vruntime
    }

    pub(crate) fn avg_vruntime_for_test(&self, curr: Option<&SchedTask<T>>) -> i64 {
        // SAFETY: kernel unittests run on one thread and own this class.
        unsafe { self.avg_vruntime(curr, RqLocked::assume()) }
    }

    pub(crate) fn inject_ready_for_test(&mut self, task: Owner) {
        // SAFETY: kernel unittests run on one thread and own this class.
        let tok = unsafe { RqLocked::assume() };
        self.enqueue_tree(task, None, tok);
    }

    pub(crate) fn has_sync_wake_for_test(&self) -> bool {
        self.has_sync_wake
    }

    pub(crate) fn ready_indices_valid_for_test(&self) -> bool {
        // SAFETY: ksched unittests are single-threaded.
        let tok = unsafe { RqLocked::assume() };
        self.ready.valid_for_test()
            && self.ready.iter().count() == self.queued
            && self.ready.first().map(core::ptr::from_ref)
                == self.first_deadline.as_ref().map(Owner::as_ptr)
            && self
                .ready
                .iter()
                .map(|task| task.fair().vruntime.get(tok))
                .min()
                == self.ready.min_vruntime()
            && self.total_weight
                == self
                    .ready
                    .iter()
                    .map(|task| Self::weight(task, tok))
                    .sum::<i64>()
            && self.sum_wv
                == self
                    .ready
                    .iter()
                    .map(|task| {
                        task.fair().vruntime.get(tok) as i128 * Self::weight(task, tok) as i128
                    })
                    .sum::<i128>()
    }
}

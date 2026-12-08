// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pressure-stall sampling, pushed to a registered PSI consumer.
//!
//! `ktask` owns the only state that can classify a stall: the per-task state
//! transitions and the per-task stall marks. It cannot depend on `kpsi`
//! (`kpsi -> ksync -> ktask` would be a cycle), so the consumer registers a
//! sink instead — the same arrangement as `crate::tracing_hooks`.
//!
//! # What is sampled
//!
//! - **CPU `some`**: per-task runnable-but-not-running time. A task entering
//!   `TaskState::Ready` is timestamped; reaching `TaskState::Running`
//!   pushes the elapsed delta. Like Linux's per-CPU aggregation, this is a sum
//!   of task waits, so it can exceed wall time on SMP. System-level CPU `full`
//!   is not reported: a running task is never CPU-stalled, matching Linux's
//!   always-zero `/proc/pressure/cpu` `full` line.
//! - **Memory / I/O `some` and `full`**: exact union intervals over the whole
//!   machine. `some` accrues while at least one task is marked stalled on the
//!   resource; `full` accrues while *every* non-idle task is marked stalled on
//!   it. Marks are set by the resource owner (page-cache waits, reclaim) via
//!   `stall_guard`.
//!
//! # Cost when no consumer is registered
//!
//! Every entry point first reads the sink through `klazy::Once::get`, a
//! single `Acquire` load. With PSI disabled the sampler adds that one
//! predictable load per state transition and nothing else: no clock read, no
//! counter update, no lock.
//!
//! # Context and locking
//!
//! `note_task_state` runs on the scheduler's state-change path with IRQs
//! masked under the run-queue lock; it only touches per-task atomics and, when
//! a stall population changes, the `POPULATION` spinlock. The sink is
//! therefore called with IRQs masked and possibly under that spinlock: it must
//! be lock-free, non-blocking and allocation-free (see [`StallSink`]).
//!
//! Lock order: run-queue scheduler lock -> `POPULATION`. `POPULATION` is a
//! leaf; nothing is acquired under it except the sink's own atomics.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use klazy::Once;
use kspin::{SpinNoIrq, static_lock};

use crate::task::{TaskInner, TaskState};

/// A resource a task can stall on while it still wants to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StallResource {
    /// Reclaim, refault or memcg throttling.
    Memory,
    /// Runnable but not running.
    Cpu,
    /// Waiting on block I/O (read-in or writeback).
    Io,
}

impl StallResource {
    /// Number of resources tracked by the population state.
    const COUNT: usize = 3;

    /// Index into the per-resource population arrays.
    const fn index(self) -> usize {
        match self {
            Self::Memory => 0,
            Self::Cpu => 1,
            Self::Io => 2,
        }
    }

    /// Bit representing this resource in a task's stall mask.
    const fn bit(self) -> u8 {
        1 << self.index()
    }
}

/// Which stall population a sample refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StallPopulation {
    /// At least one task stalled while others could still run.
    Some,
    /// Every non-idle task stalled on the resource simultaneously.
    Full,
}

/// Receives one stall-time delta in nanoseconds.
///
/// # Contract
///
/// Called with IRQs masked, possibly under the `POPULATION` spinlock and
/// from the scheduler's state-change path. Implementations must be lock-free,
/// non-blocking and allocation-free, and must not schedule, unwind or reenter
/// the scheduler. A relaxed atomic accumulation is the intended shape.
pub type StallSink = fn(StallResource, StallPopulation, u64);

/// Installed once by the PSI consumer; until then every hook is a no-op.
static STALL_SINK: Once<StallSink> = Once::new();

/// Registers the PSI stall consumer. Later calls are ignored.
///
/// Call once from the consumer's init, before the workload it should observe.
pub fn register_stall_sink(sink: StallSink) {
    STALL_SINK.call_once(|| sink);
}

/// Returns the registered sink, or `None` while PSI is disabled.
///
/// One `Acquire` load; this is the gate every hook pays when PSI is off.
#[inline]
fn sink() -> Option<StallSink> {
    STALL_SINK.get().copied()
}

/// Per-task stall bookkeeping embedded in `TaskInner`.
pub(crate) struct TaskStall {
    /// [`StallResource::bit`] mask of the resources this task is stalled on.
    marked: AtomicU8,
    /// Whether this task is counted in `NR_NONIDLE`.
    ///
    /// Idempotent membership keeps the global counter drift-free even when a
    /// state note races a concurrent wake.
    is_nonidle: AtomicBool,
    /// Monotonic ns when this task became runnable-but-not-running; 0 = none.
    runnable_since_ns: AtomicU64,
}

impl TaskStall {
    /// Creates the bookkeeping for a task that is runnable from `since_ns`.
    pub(crate) const fn new(since_ns: u64) -> Self {
        Self {
            marked: AtomicU8::new(0),
            is_nonidle: AtomicBool::new(false),
            runnable_since_ns: AtomicU64::new(since_ns),
        }
    }
}

/// Whole-machine stall populations and the start of their current intervals.
struct Population {
    /// Tasks currently marked stalled, per [`StallResource::index`].
    nr_stalled: [usize; StallResource::COUNT],
    /// Start of the running `some` interval per resource; 0 = not stalled.
    some_since_ns: [u64; StallResource::COUNT],
    /// Start of the running `full` interval per resource; 0 = not full.
    full_since_ns: [u64; StallResource::COUNT],
}

static_lock! {
    static POPULATION: SpinNoIrq<Population> = SpinNoIrq::new(Population {
        nr_stalled: [0; StallResource::COUNT],
        some_since_ns: [0; StallResource::COUNT],
        full_since_ns: [0; StallResource::COUNT],
    });
}

/// Non-idle tasks: running or runnable, excluding idle and exited tasks.
///
/// This is the `full` denominator. Relaxed: it is only ever read together with
/// the stall counts to classify pressure, never to publish data.
static NR_NONIDLE: AtomicUsize = AtomicUsize::new(0);

/// Sum of [`Population::nr_stalled`], read without the lock as a cheap gate.
///
/// Relaxed: a stale zero only defers reclassification to the next transition,
/// which the periodic [`sample_stalls`] also performs.
static NR_STALLED_ANY: AtomicUsize = AtomicUsize::new(0);

/// Emits the elapsed time of every currently armed interval, keeping the arms.
///
/// Caller holds `POPULATION`. Between two calls the populations are
/// unchanged, so the whole elapsed span belongs to the armed classification.
///
/// Only Memory and I/O carry population intervals. CPU `some` is billed
/// per task by [`settle_runnable`], so a CPU mark must never be taken with
/// `stall_guard`; it would double-count the same wait.
fn settle_locked(pop: &Population, now_ns: u64, sink: StallSink) {
    for resource in [StallResource::Memory, StallResource::Io] {
        let index = resource.index();
        emit_since(
            sink,
            resource,
            StallPopulation::Some,
            pop.some_since_ns[index],
            now_ns,
        );
        emit_since(
            sink,
            resource,
            StallPopulation::Full,
            pop.full_since_ns[index],
            now_ns,
        );
    }
}

/// Pushes `now_ns - since_ns` when an interval is armed and has elapsed.
fn emit_since(
    sink: StallSink,
    resource: StallResource,
    population: StallPopulation,
    since_ns: u64,
    now_ns: u64,
) {
    if since_ns != 0 {
        sink(resource, population, now_ns.saturating_sub(since_ns));
    }
}

/// Re-arms the interval starts from the current populations at `now_ns`.
///
/// Caller holds `POPULATION`. An interval that stays armed keeps `now_ns` as
/// its new start because `settle_locked` already billed the elapsed span.
/// `nonidle` is the caller's snapshot of `NR_NONIDLE`, passed in so the
/// classification stays a pure function of its inputs.
fn arm_locked(pop: &mut Population, now_ns: u64, nonidle: usize) {
    for index in 0..StallResource::COUNT {
        let stalled = pop.nr_stalled[index];
        pop.some_since_ns[index] = if stalled > 0 { now_ns } else { 0 };
        pop.full_since_ns[index] = if stalled > 0 && stalled == nonidle {
            now_ns
        } else {
            0
        };
    }
}

/// Bills the elapsed intervals and re-arms them under one hold.
fn refresh(now_ns: u64, sink: StallSink) {
    let mut pop = POPULATION.lock();
    settle_locked(&pop, now_ns, sink);
    let nonidle = NR_NONIDLE.load(Ordering::Relaxed);
    arm_locked(&mut pop, now_ns, nonidle);
}

/// Bills elapsed stall intervals without changing any membership.
///
/// The PSI consumer calls this from its periodic worker so a long-running
/// stall is reported at the sampling period instead of only at its next
/// transition. Task/worker context: it takes a spinlock and calls the sink.
///
/// Reads the same monotonic clock the marks are timestamped with, so the
/// consumer's own averaging clock never has to match this one.
pub fn sample_stalls() {
    if let Some(sink) = sink() {
        refresh(khal::time::monotonic_time_nanos(), sink);
    }
}

/// Marks the current task stalled on `resource` until the guard is dropped.
///
/// Returns a guard whose [`Drop`] unmarks it, so an early return or an error
/// path cannot leak a stall mark. When PSI is disabled the guard is inert.
///
/// For [`StallResource::Memory`] and [`StallResource::Io`] only: CPU pressure is
/// sampled per task from the state transitions, so marking it here would
/// double-count the same runnable wait.
///
/// Task context only: it resolves the current task. Must not be called from
/// IRQ context or with preemption disabled across the guard's lifetime.
#[must_use = "dropping the guard immediately ends the stall"]
pub fn stall_guard(resource: StallResource) -> StallGuard {
    let entered = match sink() {
        Some(sink) => mark_stalled(&crate::current(), resource, true, sink),
        None => false,
    };
    StallGuard {
        resource,
        entered,
        // The mark lives on the creating task, so the guard must end on that
        // same task's stack; it must not be sent to another task or thread.
        _not_send: core::marker::PhantomData,
    }
}

/// RAII end of one `stall_guard` mark.
///
/// Neither `Send` nor `Sync`: the mark it releases belongs to the task that
/// took it, so the guard cannot be moved to another task's stack.
pub struct StallGuard {
    resource: StallResource,
    entered: bool,
    _not_send: core::marker::PhantomData<*const ()>,
}

impl Drop for StallGuard {
    fn drop(&mut self) {
        if self.entered
            && let Some(sink) = sink()
        {
            mark_stalled(&crate::current(), self.resource, false, sink);
        }
    }
}

/// Adds or removes one stall mark, returning whether the mask changed.
///
/// The mask RMW makes the mark idempotent, so nested guards for the same
/// resource on one task cannot double-count the population.
fn mark_stalled(task: &TaskInner, resource: StallResource, enter: bool, sink: StallSink) -> bool {
    let bit = resource.bit();
    let previous = if enter {
        task.stall.marked.fetch_or(bit, Ordering::AcqRel)
    } else {
        task.stall.marked.fetch_and(!bit, Ordering::AcqRel)
    };
    let changed = if enter {
        previous & bit == 0
    } else {
        previous & bit != 0
    };
    if !changed {
        return false;
    }

    let now_ns = khal::time::monotonic_time_nanos();
    let mut pop = POPULATION.lock();
    settle_locked(&pop, now_ns, sink);
    let index = resource.index();
    if enter {
        pop.nr_stalled[index] += 1;
        NR_STALLED_ANY.fetch_add(1, Ordering::Relaxed);
    } else {
        pop.nr_stalled[index] = pop.nr_stalled[index].saturating_sub(1);
        NR_STALLED_ANY.fetch_sub(1, Ordering::Relaxed);
    }
    let nonidle = NR_NONIDLE.load(Ordering::Relaxed);
    arm_locked(&mut pop, now_ns, nonidle);
    true
}

/// Records the task-state consequences of a committed transition to `state`.
///
/// Called from `TaskInner::set_state` and `TaskInner::transition_state`
/// with the run-queue lock held and IRQs masked. The gate is inlined into those
/// callers so a kernel without PSI pays one `Acquire` load and a branch, not a
/// call. Deriving membership from the new state alone (rather than a
/// read-modify-write of the old one) keeps the note idempotent under a
/// concurrent wake.
#[inline]
pub(crate) fn note_task_state(task: &TaskInner, state: TaskState) {
    if sink().is_some() && !task.is_idle() {
        note_active_task_state(task, state);
    }
}

/// The sampling body, reached only with a registered sink and a non-idle task.
fn note_active_task_state(task: &TaskInner, state: TaskState) {
    match state {
        TaskState::Running => {
            note_nonidle(task, true);
            settle_runnable(task);
        }
        TaskState::Ready => {
            note_nonidle(task, true);
            arm_runnable(task);
        }
        TaskState::Exited => {
            note_nonidle(task, false);
            task.stall.runnable_since_ns.store(0, Ordering::Relaxed);
            clear_stall_marks(task);
        }
        _ => {
            note_nonidle(task, false);
            // A blocked task is not waiting for a CPU; its resource stall (if
            // any) is carried by the mark, not by the runnable timestamp.
            task.stall.runnable_since_ns.store(0, Ordering::Relaxed);
        }
    }
}

/// Drops every stall mark of an exiting task so the population cannot leak.
///
/// Guards normally end before exit; this is the backstop for a mark whose
/// owner is torn down without unwinding its guard.
fn clear_stall_marks(task: &TaskInner) {
    let marked = task.stall.marked.swap(0, Ordering::AcqRel);
    if marked == 0 {
        return;
    }
    let Some(sink) = sink() else {
        return;
    };
    let now_ns = khal::time::monotonic_time_nanos();
    let mut pop = POPULATION.lock();
    // Bill the span under the old classification before the counts drop, then
    // re-arm once, so an exiting task cannot leave an interval armed forever.
    settle_locked(&pop, now_ns, sink);
    let mut remaining = marked;
    while remaining != 0 {
        let index = remaining.trailing_zeros() as usize;
        remaining &= !(1 << index);
        pop.nr_stalled[index] = pop.nr_stalled[index].saturating_sub(1);
        NR_STALLED_ANY.fetch_sub(1, Ordering::Relaxed);
    }
    let nonidle = NR_NONIDLE.load(Ordering::Relaxed);
    arm_locked(&mut pop, now_ns, nonidle);
}

/// Updates the non-idle population membership, adjusting the counter once.
fn note_nonidle(task: &TaskInner, nonidle: bool) {
    // Relaxed load first: the common transition (Ready -> Running) does not
    // change membership, so it must not pay an atomic RMW.
    if task.stall.is_nonidle.load(Ordering::Relaxed) == nonidle {
        return;
    }
    if task.stall.is_nonidle.swap(nonidle, Ordering::AcqRel) == nonidle {
        return;
    }
    if nonidle {
        NR_NONIDLE.fetch_add(1, Ordering::Relaxed);
    } else {
        NR_NONIDLE.fetch_sub(1, Ordering::Relaxed);
    }
    // Only a machine that already has stalled tasks can change its `full`
    // classification here; otherwise skip the lock and the clock read.
    if NR_STALLED_ANY.load(Ordering::Relaxed) != 0
        && let Some(sink) = sink()
    {
        refresh(khal::time::monotonic_time_nanos(), sink);
    }
}

/// Starts the runnable-wait interval if the task is not already waiting.
fn arm_runnable(task: &TaskInner) {
    if task.stall.runnable_since_ns.load(Ordering::Relaxed) == 0 {
        task.stall
            .runnable_since_ns
            .store(khal::time::monotonic_time_nanos(), Ordering::Relaxed);
    }
}

/// Bills the runnable wait of a task that just reached a CPU.
fn settle_runnable(task: &TaskInner) {
    if task.stall.runnable_since_ns.load(Ordering::Relaxed) == 0 {
        return;
    }
    let since_ns = task.stall.runnable_since_ns.swap(0, Ordering::Relaxed);
    if since_ns == 0 {
        return;
    }
    if let Some(sink) = sink() {
        let now_ns = khal::time::monotonic_time_nanos();
        sink(
            StallResource::Cpu,
            StallPopulation::Some,
            now_ns.saturating_sub(since_ns),
        );
    }
}

unittest::path_mod_test!(tests, "../ut-tests/psi.rs");

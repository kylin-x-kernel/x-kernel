// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process structure and lifecycle management.
mod exec_fs;
mod exec_gate;
pub(crate) mod exit;
mod runtime_access;
mod thread_membership;
mod tree;

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

pub use exec_fs::ExecFsGuard;
use exit::{AtomicProcessExitState, ProcessExitState};
pub use exit::{
    ProcessExitPublication, WaitChildKind, WaitChildScan, WaitChildSelector, WaitReapMode,
    WaitedChild,
};
use intrusive_collections::LinkedList;
use kidentity::{PidHandle, PidNamespace};
use ksignal::Signo;
use kspin::{SpinNoIrq, SpinNoPreempt};
use ksync::{Mutex, MutexGuard};
use lazyinit::LazyInit;
pub use runtime_access::{LiveAddressSpace, ProcessExecUpdate};
pub(crate) use thread_membership::ThreadMemberSlot;
use thread_membership::{ThreadGroupExitState, ThreadMembership};
use tree::{ChildSlotAdapter, GroupMembership, ParentRelation};

use crate::{
    AsThread, Pid, PrevCputime, ProcessGroup, ProcessRuntime, Session, TaskCputime,
    ThreadGroupCputimer, lifecycle::ProcessLifecycleState, process_domain,
    publication::PublishedProcessSlot,
};

/// Sentinel stored in [`Process::visible_parent`] when the parent has no PID
/// projection in the child's active namespace.
pub(crate) const NO_VISIBLE_PARENT: u32 = u32::MAX;

/// Number of CPU-clock bases a process CPU timer can target: PROF, VIRT, SCHED.
/// Matches Linux `CPUCLOCK_MAX` and the `posix_cputimers.bases[]` array.
pub(crate) const CPU_TIMER_BASES: usize = 3;
/// Base index for the PROF clock (`utime + stime`), like Linux `CPUCLOCK_PROF`.
pub(crate) const CPU_BASE_PROF: usize = 0;
/// Base index for the VIRT clock (`utime`), like Linux `CPUCLOCK_VIRT`.
pub(crate) const CPU_BASE_VIRT: usize = 1;
/// Base index for the SCHED clock (`sum_exec_runtime`), like Linux `CPUCLOCK_SCHED`.
pub(crate) const CPU_BASE_SCHED: usize = 2;
/// Stored in a `cpu_timer_nextevt` base when no timer is armed on that clock,
/// like Linux `expiry_cache_is_inactive` (all bases `U64_MAX`).
pub(crate) const CPU_NEXT_EVT_INACTIVE: u64 = u64::MAX;

/// Stable process identity with parent/group relations, exit state and runtime capabilities.
pub struct Process {
    /// Stable process-leader PID handle. Future PID namespace work should keep
    /// namespace-specific numbers behind this identity object.
    leader_task_number: Arc<PidHandle>,
    /// Fast exited-state observation for pidfd/live lookup.
    ///
    /// Reads are advisory unless the caller also holds the process-domain
    /// transaction lock and is updating parent/children/publication state.
    exit_state: AtomicProcessExitState,
    thread_membership: SpinNoIrq<ThreadMembership>,
    /// Monotonic adjustment history for the group's user/system split. Its
    /// lock is independent of the membership domain; `process_cpu_times`
    /// adjusts after the raw sample is released, so concurrent group queries
    /// never publish a backwards split.
    group_prev_cputime: PrevCputime,
    cgroup_target: Mutex<Option<Arc<kcgroup::Cgroup>>>,
    group_exit: SpinNoIrq<ThreadGroupExitState>,
    /// Process-wide `exec` serialization gate (Linux `cred_guard_mutex`).
    exec_gate: exec_gate::ExecGate,
    /// Readiness source for a user namespace whose ID maps a process may be
    /// waiting on before it first enters user space.
    lifecycle: ProcessLifecycleState,
    /// Signal delivered to the parent's `wait` when this process's parent dies
    /// first (`prctl(PR_SET_PDEATHSIG)`).
    pdeath_signal: AtomicU32,
    /// Exec-time auxiliary vector, flattened as `(type, value)` words with the
    /// trailing NULL entry last. Written once per exec, read by
    /// `prctl(PR_GET_AUXV)` and `/proc/<pid>/auxv` (Linux `mm->saved_aux`).
    saved_aux: SpinNoIrq<Arc<Vec<u64>>>,
    /// Fast-path gate for periodic CPU-timer checks.
    ///
    /// True while any CPU-time-driven timer (ITIMER_VIRTUAL, ITIMER_PROF,
    /// process-CPU POSIX timer) may be armed. Arm paths and each real poll
    /// re-derive it, so expiry clears it without an explicit disarm.
    ///
    /// Read without the timer-manager lock, like Linux `timers_active`: a
    /// concurrent arm may be delayed until the next tick. Living on `Process`
    /// lets the IRQ path skip the runtime weak upgrade.
    cpu_timers_armed: AtomicBool,

    /// Lock-free running group CPU-timer accumulator fed by every member's
    /// tick and scheduler commit while [`Process::cpu_timers_armed`] is set.
    /// The periodic tick samples it to filter CPU-timer expiry without a
    /// membership walk. See [`ThreadGroupCputimer`].
    cpu_timer_running: ThreadGroupCputimer,
    /// Earliest pending CPU-timer deadline per clock base, in clock units
    /// (ns), indexed [`CPU_BASE_PROF`]/[`CPU_BASE_VIRT`]/[`CPU_BASE_SCHED`];
    /// [`CPU_NEXT_EVT_INACTIVE`] when that base has no armed timer.
    ///
    /// Matches Linux `posix_cputimers.bases[].nextevt`. Re-derived from the
    /// timer manager on each arm/disarm/poll boundary; the tick fastpath reads
    /// it lock-free (it cannot take the manager's sleeping lock).
    cpu_timer_nextevt: [AtomicU64; CPU_TIMER_BASES],

    /// Whether this thread group is a child subreaper (`PR_SET_CHILD_SUBREAPER`).
    ///
    /// Orphaned descendants reparent to the nearest subreaper ancestor instead
    /// of the child reaper, so runtimes such as containerd shims can observe
    /// and reap reparented container processes.
    child_subreaper: AtomicBool,
    /// Current children linked under this process. Mutate only under
    /// `process_domain` write lock.
    children: SpinNoIrq<LinkedList<ChildSlotAdapter>>,
    /// Wait parent contract and preallocated child-list relation slots. Mutate
    /// only under `process_domain` write lock.
    parent_relation: ParentRelation,
    /// Cached `getppid(2)` value: the parent's PID in this process's active PID
    /// namespace, or [`NO_VISIBLE_PARENT`].
    ///
    /// Depends only on the parent relation and the parent's PID projections, so
    /// it is recomputed under the `process_domain` write lock whenever the
    /// relation is attached or reparented. Letting the syscall fast path read
    /// one atomic avoids the process-domain read lock and the parent relation
    /// lock on every `getppid`.
    visible_parent: AtomicU32,

    /// Current process group and published membership slot. Group moves are
    /// committed through `ProcessPublication` so group membership and PGID/SID
    /// lookup publish together under `process_domain`.
    group_membership: GroupMembership,
    /// Weak runtime handle. A process identity can outlive its live runtime.
    runtime_ref: SpinNoIrq<Option<Weak<ProcessRuntime>>>,
    /// Strong namespace owner retained through the zombie window.
    ///
    /// The live runtime keeps the same `Arc`; copying it here lets an
    /// unreaped zombie keep serving `/proc/<pid>/ns/*` after the last Thread
    /// (and thus `ProcessRuntime`) is destroyed. `exit_namespaces` clears it
    /// at reap.
    retained_nsproxy: SpinNoPreempt<Option<Arc<kns::NsProxy>>>,
    /// Published PID slot, retained so exit/reap can retire visibility without
    /// taking the publication table lock inside `process_domain`.
    pid_publication_slot: SpinNoIrq<Option<Weak<PublishedProcessSlot>>>,
    /// Count of kernel-mode sibling threads (e.g. `kasyncio` workers)
    /// attached to this process. Single-field independent state, so a bare
    /// atomic suffices; ordering documents the attach/detach contract on the
    /// accessor methods.
    in_process_workers: AtomicU32,
    /// Sequence counter advanced on every worker attach/detach, so
    /// [`Process::has_only_in_process_workers`] can reject a snapshot taken
    /// across a worker-count change.
    in_process_worker_epoch: AtomicU32,
    /// Tracees this process (as a ptrace tracer) has attached via
    /// `PTRACE_SEIZE`/`ATTACH`. Linux reparents a tracee to its tracer for wait
    /// purposes; `waitpid` scans this list for ptrace signal-stops alongside the
    /// real children. Guarded by its own spin lock (independent of the
    /// process-domain child relation).
    ptrace_children: SpinNoIrq<Vec<Arc<Process>>>,
    /// Fired when an attached tracee enters a ptrace signal-stop, waking the
    /// tracer's `waitpid`.
    ptrace_child_event: Arc<kpoll::PollSet>,
}

impl Process {
    /// The [`Process`] ID.
    ///
    /// Returns the root/global PID number from the leader task-number handle.
    /// This is the number used for kernel-internal lookup tables; the
    /// namespace-relative view that `getpid(2)` reports is
    /// [`Process::visible_pid`].
    pub fn pid(&self) -> Pid {
        self.leader_task_number.root_nr()
    }

    /// Registers `tracee` as a ptrace child of this tracer and wakes any wait.
    ///
    /// Idempotent: attaching an already-attached tracee is a no-op. Linux
    /// reparents the tracee to the tracer for wait purposes; here the tracee is
    /// added to a parallel ptrace-child list scanned by `waitpid`.
    pub fn attach_ptrace_child(&self, tracee: &Arc<Process>) {
        let mut children = self.ptrace_children.lock();
        if !children.iter().any(|c| Arc::ptr_eq(c, tracee)) {
            children.push(tracee.clone());
        }
        drop(children);
        self.ptrace_child_event.wake();
    }

    /// Removes `tracee` from this tracer's ptrace-child list (`PTRACE_DETACH`).
    pub fn detach_ptrace_child(&self, tracee: &Arc<Process>) {
        self.ptrace_children
            .lock()
            .retain(|c| !Arc::ptr_eq(c, tracee));
    }

    /// Releases every tracee this process attached, as Linux does when a tracer
    /// exits: each tracee is detached (tracer cleared) and woken from any ptrace
    /// signal-stop so it cannot remain parked forever waiting for a dead tracer.
    ///
    /// Called from the tracer's exit path. The tracee's resume path observes the
    /// cleared tracer and either terminates on its pending fatal signal or
    /// continues, matching Linux `ptrace_exit`/`__ptrace_detach`.
    pub fn release_ptrace_children(&self) {
        let children: Vec<Arc<Process>> = self.ptrace_children.lock().drain(..).collect();
        for tracee in children {
            for tid in tracee.threads() {
                if let Ok(task) = crate::task_by_tid(tid)
                    && let Some(thr) = task.try_as_thread()
                    && thr.ptrace_tracer() != 0
                {
                    thr.set_ptrace_tracer(0);
                    thr.clear_ptrace_stop();
                    thr.wake_ptrace_resume();
                }
            }
        }
    }

    /// Returns a snapshot of this tracer's attached ptrace children.
    pub fn ptrace_children(&self) -> Vec<Arc<Process>> {
        self.ptrace_children.lock().clone()
    }

    /// Returns the event fired when an attached tracee ptrace-stops.
    pub fn ptrace_child_event(&self) -> &Arc<kpoll::PollSet> {
        &self.ptrace_child_event
    }

    /// Wakes the tracer's `waitpid` (a tracee entered a ptrace signal-stop).
    pub fn wake_ptrace_child_event(&self) {
        self.ptrace_child_event.wake();
    }

    /// Returns the PID the leader reports through `getpid(2)`: its number in
    /// the PID namespace the process was created in (Linux
    /// `task_active_pid_ns`), so a `CLONE_NEWPID` child reads 1 there.
    /// `setns(CLONE_NEWPID)` retargets `pid_ns_for_children` and deliberately
    /// does not change this view.
    pub fn visible_pid(&self) -> Pid {
        self.leader_task_number.active_nr()
    }

    /// Returns the PID namespace the process lives in — its leader's deepest
    /// projection (Linux `task_active_pid_ns`). Every thread of the process
    /// reports this view through `getpid(2)`/`getppid(2)`, so the syscall
    /// boundary uses it as the observer namespace for PID arguments too.
    pub fn active_pid_namespace(&self) -> Arc<PidNamespace> {
        self.leader_task_number.active_ns().clone()
    }

    /// Returns the leader's exact number in `observer_ns`, or `None` when the
    /// identity carries no projection there — Linux `pid_nr_ns` semantics.
    /// This is the reporting-side inverse of allocation: the number a caller
    /// in `observer_ns` uses to name this process (wait results, clone
    /// return values).
    pub fn number_in_namespace(&self, observer_ns: &Arc<PidNamespace>) -> Option<Pid> {
        self.leader_task_number.number_in(observer_ns)
    }

    /// Iterates the leader handle's `(namespace id, number)` projections for
    /// the publication index.
    pub(crate) fn pid_projections(&self) -> impl Iterator<Item = (u64, Pid)> + '_ {
        self.leader_task_number.projections()
    }

    /// Returns the parent's PID as seen in this process's active PID
    /// namespace, or `None` when the parent has no number there — Linux
    /// `pid_nr_ns` semantics: a `CLONE_NEWPID` child's parent holds no
    /// projection in the child's namespace, so `getppid(2)` reads 0 there.
    /// Use [`Process::parent`] for the identity itself.
    ///
    /// Reads the relation-maintained cache, so it takes no lock and is safe on
    /// the `getppid(2)` fast path.
    pub fn visible_parent_pid(&self) -> Option<Pid> {
        let raw = self.visible_parent.load(Ordering::Acquire);
        (raw != NO_VISIBLE_PARENT).then_some(raw)
    }

    /// Translates a caller-visible PID into the root/global number the
    /// internal lookup tables are keyed on.
    ///
    /// Linux resolves `kill(2)`-style PID arguments in the caller's active PID
    /// namespace. The process table is root-keyed, so the syscall adapter
    /// translates first: a namespace number such as the `1` that
    /// `getpid(2)` reports inside a `CLONE_NEWPID` child maps back to the one
    /// process carrying that projection. Returns `None` when no published
    /// process matches — the caller turns that into `ESRCH`, matching Linux
    /// where a namespace-invisible PID simply does not exist.
    pub fn resolve_pid_in_namespace(nr: Pid, observer_ns: &Arc<PidNamespace>) -> Option<Pid> {
        Self::process_in_namespace(nr, observer_ns).map(|proc| proc.pid())
    }

    /// Returns the published process whose leader reports `nr` in
    /// `observer_ns`.
    ///
    /// This is the identity half of [`Self::resolve_pid_in_namespace`].
    /// Callers that must keep the process itself — for example to resolve its
    /// pid in a different namespace later (Linux `struct pid` retention) —
    /// use this instead of the root number.
    pub fn process_in_namespace(nr: Pid, observer_ns: &Arc<PidNamespace>) -> Option<Arc<Process>> {
        crate::lookup::published_processes()
            .into_iter()
            .find(|proc| proc.leader_task_number.number_in(observer_ns) == Some(nr))
    }

    /// Returns the task-number identity (`struct pid`) whose number in
    /// `observer_ns` is `nr`, covering process leaders and member threads.
    ///
    /// Linux `find_get_pid` resolves numbers from the namespace idr, which
    /// holds every task's `struct pid`, not only thread-group leaders; a
    /// privileged `SCM_CREDENTIALS` claim may name a thread's TID.
    pub fn pid_identity_in_namespace(
        nr: Pid,
        observer_ns: &Arc<PidNamespace>,
    ) -> Option<Arc<crate::PidIdentity>> {
        let processes = crate::lookup::published_processes();
        for process in &processes {
            if process.leader_task_number.number_in(observer_ns) == Some(nr) {
                return Some(process.leader_task_number.clone());
            }
            for task in crate::lookup::process_tasks(process) {
                let number = task.as_thread().task_number();
                if number.number_in(observer_ns) == Some(nr) {
                    return Some(number);
                }
            }
        }
        // Member-thread identities are allocated with a root projection only
        // (`allocate_thread_task_number`), and `gettid(2)` reports that root
        // number even inside a nested PID namespace. A caller therefore names
        // its own threads by the root number, which the exact-projection pass
        // above cannot see from a non-root observer. Restrict this fallback to
        // processes the observer can see (the leader has a projection there):
        // a root number of a task wholly outside the observer's hierarchy must
        // stay invisible, like Linux `find_get_pid` scoping.
        for process in &processes {
            if process.leader_task_number.number_in(observer_ns).is_none() {
                continue;
            }
            for task in crate::lookup::process_tasks(process) {
                let number = task.as_thread().task_number();
                if number.root_nr() == nr {
                    return Some(number);
                }
            }
        }
        None
    }

    /// Returns the leader's task-number identity, the `struct pid` Linux uses
    /// for `task_tgid` (automatic `SO_PASSCRED` credentials and
    /// `SCM_CREDENTIALS` claims naming the sender's own TGID).
    pub fn pid_identity(&self) -> Arc<crate::PidIdentity> {
        self.leader_task_number.clone()
    }

    /// Returns the exit signal configured for this process.
    pub fn exit_signal(&self) -> Option<Signo> {
        let _domain = process_domain::read_lock();
        self.parent_relation.exit_signal()
    }

    /// Replaces this process's parent-notification signal on the exec commit path.
    ///
    /// Linux establishes `SIGCHLD` in `de_thread()`, before the new image and
    /// file table are installed. Call this as soon as the old thread group has
    /// become un-resumable: after `de_thread()` for a takeover, or after the
    /// address-space exchange for a single-threaded exec. Failures after that
    /// point must terminate the process and must not restore the old contract.
    pub fn commit_exec_parent_contract(&self) {
        let _domain = process_domain::write_lock();
        self.parent_relation
            .set_exit_signal_locked(Some(ksignal::Signo::SIGCHLD));
    }

    /// Returns whether this thread group is a child subreaper.
    pub fn is_child_subreaper(&self) -> bool {
        self.child_subreaper.load(Ordering::Relaxed)
    }

    /// Turns this thread group into (`true`) or out of (`false`) a child
    /// subreaper: orphaned descendants reparent to it instead of the child
    /// reaper.
    pub fn set_child_subreaper(&self, enabled: bool) {
        self.child_subreaper.store(enabled, Ordering::Relaxed)
    }

    /// Returns whether a periodic tick must request CPU-timer work.
    ///
    /// Returns:
    /// - `true`: at least one CPU-time-driven timer may be armed, so the
    ///   interrupted thread requests a timer-manager poll on user return.
    /// - `false`: no CPU-time timer can produce a delivery, so the poll is
    ///   skipped.
    ///
    /// Locking: lock-free; pairs with [`Self::set_cpu_timers_armed`].
    pub(crate) fn cpu_timers_armed(&self) -> bool {
        self.cpu_timers_armed.load(Ordering::Acquire)
    }

    /// Publishes the CPU-timer polling gate.
    ///
    /// Parameters:
    /// - `armed`: new gate value; `true` while any CPU-time-driven timer may
    ///   be armed.
    ///
    /// Locking: lock-free primitive; every production writer reaches it through
    /// [`Self::publish_cpu_timer_gate`] under the manager lock, so the gate never
    /// lags or overwrites a concurrent arm/disarm.
    pub(crate) fn set_cpu_timers_armed(&self, armed: bool) {
        self.cpu_timers_armed.store(armed, Ordering::Release)
    }

    /// Publishes the tick CPU-timer fastpath gate atomically with a
    /// timer-manager mutation, seeding the running accumulator before arming.
    ///
    /// Callers invoke this while they hold the manager lock, immediately after
    /// deriving `armed` and `nextevt` from it. Because the gate is written only
    /// under that lock, the derivation and the store form one critical section
    /// (Linux publishes `timers_active`/`nextevt` under `siglock`): a concurrent
    /// arm/disarm cannot interleave a stale gate write, so the gate can never
    /// lag or overwrite a fresher one.
    ///
    /// On the `false -> true` edge the accumulator is seeded from `seed_sample`
    /// *before* `armed` is stored, exactly as Linux `thread_group_start_cputime`
    /// orders `update_gt_cputime` before `WRITE_ONCE(timers_active)`. This closes
    /// the window in which a concurrent sampler could observe `armed == true`
    /// while the accumulator still held its pre-arm (stale-low) value: such a
    /// read would make `CLOCK_PROCESS_CPUTIME_ID` non-monotonic and let a
    /// relative CPU timer arm against a stale clock and fire early.
    /// [`ThreadGroupCputimer::seed_from`] is compare-exchange-max and takes no
    /// lock, so it commutes with concurrent tick feeds and nests safely inside
    /// the manager lock.
    ///
    /// Parameters:
    /// - `armed`: whether any CPU timer remains armed, derived from the manager.
    /// - `nextevt`: earliest deadline per clock base derived from the manager.
    /// - `seed_sample`: authoritative group sample walked by the caller *before*
    ///   taking the manager lock (the membership lock must precede, never nest
    ///   inside, the manager mutex). Unused unless this call is a rising edge.
    ///
    /// Returns whether this call was the `false -> true` edge (and thus seeded).
    ///
    /// Residual window: the manager lock sleeps with IRQs enabled, so ticks
    /// landing between the caller's pre-lock walk and this publication are
    /// neither fed (`armed` still false) nor captured by the already-taken
    /// sample. The accumulator can therefore lag the true group total by that
    /// bounded gap — a *monotonic, conservative* under-count (clocks read low,
    /// timers fire late, never early), never the backwards jump or premature
    /// expiry a stale-low armed read would cause. Linux admits no such gap only
    /// because `siglock` is irqsave and runs the walk inside the same critical
    /// section; the sleeping manager lock trades that zero-gap for this bounded
    /// lag, within the tick granularity CPU accounting already tolerates.
    pub(crate) fn publish_cpu_timer_gate(
        &self,
        armed: bool,
        nextevt: [u64; CPU_TIMER_BASES],
        seed_sample: TaskCputime,
    ) -> bool {
        let rising = armed && !self.cpu_timers_armed();
        if rising {
            self.cpu_timer_running.seed_from(seed_sample);
        }
        for (base, event) in self.cpu_timer_nextevt.iter().zip(nextevt) {
            base.store(event, Ordering::Relaxed);
        }
        self.set_cpu_timers_armed(armed);
        rising
    }

    /// Lock-free running-group CPU-time sample for the periodic-tick fastpath.
    pub(crate) fn cpu_timer_sample(&self) -> TaskCputime {
        self.cpu_timer_running.sample()
    }

    /// Samples the group's raw CPU clocks for a task-context CPU-timer pass.
    ///
    /// Mirrors Linux `cpu_clock_sample_group`: while the running accumulator is
    /// active (armed) read it lock-free, exactly as the tick fastpath does; only
    /// an inactive group falls back to the authoritative membership walk. The
    /// accumulator is fed by every tick and scheduler runtime commit while armed
    /// and seeded once on the `false -> true` edge, so it is the group's live
    /// time source — a timer pass neither walks membership nor re-syncs it
    /// (Linux `check_process_timers` samples it directly). The arm-edge seed is
    /// applied by [`Self::publish_cpu_timer_gate`] before it stores `armed`, so
    /// an armed read never observes an unseeded accumulator.
    pub(crate) fn cpu_timer_group_sample(&self) -> TaskCputime {
        if self.cpu_timers_armed() {
            self.cpu_timer_sample()
        } else {
            self.thread_group_cputime()
        }
    }

    /// Returns base `base`'s earliest armed CPU-timer deadline, or
    /// [`CPU_NEXT_EVT_INACTIVE`] when no timer is armed on that clock.
    pub(crate) fn cpu_nextevt(&self, base: usize) -> u64 {
        self.cpu_timer_nextevt[base].load(Ordering::Relaxed)
    }

    /// Charges one user tick to the running group accumulator.
    ///
    /// Caller gates on [`Process::cpu_timers_armed`], mirroring Linux
    /// `get_running_cputimer()` returning `NULL` while timers are inactive.
    pub(crate) fn add_group_user_time(&self, delta_ns: u64) {
        self.cpu_timer_running.add_user_time(delta_ns);
    }

    /// Charges one system tick to the running group accumulator.
    ///
    /// Gated like [`Process::add_group_user_time`].
    pub(crate) fn add_group_system_time(&self, delta_ns: u64) {
        self.cpu_timer_running.add_system_time(delta_ns);
    }

    /// Charges committed scheduler runtime to the running group accumulator.
    ///
    /// Gated like [`Process::add_group_user_time`]; like Linux
    /// `account_group_exec_runtime`, the delta is real scheduler runtime, not
    /// a nominal tick.
    pub(crate) fn add_group_exec_runtime(&self, delta_ns: u64) {
        self.cpu_timer_running.add_exec_runtime(delta_ns);
    }

    /// Returns `true` if the [`Process`] is the init process.
    ///
    /// This is a convenience method for checking if the [`Process`]
    /// [`Arc::ptr_eq`]s with the init process, which is cheaper than
    /// calling [`init_proc`] or testing if [`Process::parent`] is `None`.
    pub fn is_init(self: &Arc<Self>) -> bool {
        INIT_PROC.get().is_some_and(|init| Arc::ptr_eq(self, init))
    }

    pub(crate) fn install_pid_publication_slot_locked(
        &self,
        _domain: &process_domain::ProcessDomainWriteGuard<'_>,
        slot: &Arc<PublishedProcessSlot>,
    ) {
        *self.pid_publication_slot.lock() = Some(Arc::downgrade(slot));
    }

    /// Returns the process-owned PID publication slot, if it is still allocated.
    ///
    /// Used by directory reap paths to delete a retired slot after wait/autoreap
    /// already cleared the published value, without racing a reused PID that
    /// installed a different slot.
    pub(crate) fn published_pid_slot(&self) -> Option<Arc<PublishedProcessSlot>> {
        self.pid_publication_slot
            .lock()
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub(crate) fn clear_published_identity_locked(
        &self,
        domain: &process_domain::ProcessDomainWriteGuard<'_>,
    ) {
        if let Some(slot) = self.published_pid_slot() {
            slot.retire();
        }
        self.retire_group_membership_locked(domain);
        if self.is_exited_locked(domain) {
            self.release_exited_thread_members_locked(domain);
        }
    }

    pub(crate) fn publish_group_membership_locked(
        self: &Arc<Self>,
        _domain: &process_domain::ProcessDomainWriteGuard<'_>,
    ) {
        self.group_membership.publish(self);
    }

    fn retire_group_membership_locked(
        &self,
        _domain: &process_domain::ProcessDomainWriteGuard<'_>,
    ) {
        self.group_membership.retire();
    }
}

impl fmt::Debug for Process {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pid = self.pid();
        let is_exited = self.is_exited();
        let (group_exited, exit_code) = {
            let group_exit = self.group_exit.lock();
            (group_exit.group_exited, group_exit.exit_code)
        };
        let parent_pid = self.parent().map(|parent| parent.pid());
        let group = self.group();

        let mut builder = f.debug_struct("Process");
        builder.field("pid", &pid);

        if group_exited {
            builder.field("group_exited", &group_exited);
        }
        if is_exited {
            builder.field("exit_code", &exit_code);
        }

        if let Some(parent_pid) = parent_pid {
            builder.field("parent", &parent_pid);
        }
        builder.field("group", &group);
        builder.finish()
    }
}

/// Builder
impl Process {
    fn new_with_task_number(
        leader_task_number: Arc<PidHandle>,
        parent: Option<Arc<Process>>,
        exit_signal: Option<Signo>,
    ) -> Arc<Process> {
        let process = Self::prepare_with_task_number(leader_task_number, parent, exit_signal);
        let domain = process_domain::write_lock();
        process.attach_prepared_locked(&domain);
        process.publish_group_membership_locked(&domain);
        process
    }

    fn prepare_with_task_number(
        leader_task_number: Arc<PidHandle>,
        parent: Option<Arc<Process>>,
        exit_signal: Option<Signo>,
    ) -> Arc<Process> {
        let pid = leader_task_number.root_nr();
        let group = parent.as_ref().map_or_else(
            || {
                let session = Session::new(pid, leader_task_number.clone());
                ProcessGroup::new(pid, &session, leader_task_number.clone())
            },
            |p| p.group(),
        );
        let parent_relation = ParentRelation::prepare(pid, parent.as_ref(), exit_signal);
        let group_membership = GroupMembership::prepare(group.clone(), pid);
        let visible_parent = parent
            .as_ref()
            .and_then(|parent| {
                parent
                    .leader_task_number
                    .number_in(leader_task_number.active_ns())
            })
            .unwrap_or(NO_VISIBLE_PARENT);

        Arc::new(Process {
            leader_task_number,
            exit_state: AtomicProcessExitState::new(ProcessExitState::Running),
            thread_membership: SpinNoIrq::new(ThreadMembership::default()),
            group_prev_cputime: PrevCputime::new(),
            cgroup_target: Mutex::new(None),
            group_exit: SpinNoIrq::new(ThreadGroupExitState::default()),
            exec_gate: exec_gate::ExecGate::new(),
            pdeath_signal: AtomicU32::new(0),
            saved_aux: SpinNoIrq::new(
                parent
                    .as_ref()
                    .map_or_else(|| Arc::new(Vec::new()), |parent| parent.saved_aux()),
            ),
            cpu_timers_armed: AtomicBool::new(false),
            cpu_timer_running: ThreadGroupCputimer::new(),
            cpu_timer_nextevt: [const { AtomicU64::new(CPU_NEXT_EVT_INACTIVE) }; CPU_TIMER_BASES],
            lifecycle: ProcessLifecycleState::new(),
            child_subreaper: AtomicBool::new(false),
            children: SpinNoIrq::new(LinkedList::new(ChildSlotAdapter::NEW)),
            parent_relation,
            visible_parent: AtomicU32::new(visible_parent),
            group_membership,
            runtime_ref: SpinNoIrq::new(None),
            retained_nsproxy: SpinNoPreempt::new(None),
            pid_publication_slot: SpinNoIrq::new(None),
            in_process_workers: AtomicU32::new(0),
            in_process_worker_epoch: AtomicU32::new(0),
            ptrace_children: SpinNoIrq::new(Vec::new()),
            ptrace_child_event: Arc::new(kpoll::PollSet::new()),
        })
    }

    /// Serializes thread publication and whole-process cgroup migration.
    pub(crate) fn cgroup_transaction(&self) -> MutexGuard<'_, Option<Arc<kcgroup::Cgroup>>> {
        self.cgroup_target.lock()
    }

    /// Accounts an in-process kernel worker attaching to this process.
    ///
    /// Callers must invoke this after the worker's thread is published, so
    /// [`Process::has_only_in_process_workers`] never observes a counted
    /// worker whose membership has not landed yet (that direction is
    /// conservative: an over-counted membership blocks retirement).
    ///
    /// Returns the worker count after the attach.
    pub fn attach_in_process_worker(&self) -> u32 {
        let count = self.in_process_workers.fetch_add(1, Ordering::AcqRel) + 1;
        self.in_process_worker_epoch.fetch_add(1, Ordering::AcqRel);
        count
    }

    /// Accounts an in-process kernel worker detaching from this process.
    ///
    /// Callers must invoke this before the worker's thread exits, so a
    /// still-published exiting worker never lets the counts coincide
    /// prematurely. Returns the worker count after the detach.
    ///
    /// A detach without a matching attach is a caller bug, but it must not
    /// panic the kernel: the count saturates at zero.
    pub fn detach_in_process_worker(&self) -> u32 {
        let mut prior = self.in_process_workers.load(Ordering::Acquire);
        loop {
            // Saturate instead of wrapping when a detach has no matching
            // attach; a mismatched caller must not corrupt the count.
            let next = prior.saturating_sub(1);
            match self.in_process_workers.compare_exchange_weak(
                prior,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => prior = actual,
            }
        }
        self.in_process_worker_epoch.fetch_add(1, Ordering::AcqRel);
        prior.saturating_sub(1)
    }

    /// Returns the number of in-process kernel workers currently attached.
    pub(crate) fn in_process_worker_count(&self) -> u32 {
        self.in_process_workers.load(Ordering::Acquire)
    }

    /// Returns whether every published thread of this process is an
    /// in-process kernel worker (and at least one exists).
    ///
    /// This is the "last ordinary thread is gone" condition: subsystems that
    /// keep kernel-mode sibling threads (such as `kasyncio` workers) use it
    /// to retire them when no ordinary thread can submit, exit, or service
    /// them anymore. A stale `false` is harmless (workers stay and re-check);
    /// a stale `true` would retire a worker while an ordinary thread is still
    /// live, so the worker count and published-thread count must come from
    /// one stable snapshot. The epoch rejects any snapshot taken across a
    /// worker attach/detach, and the loop retries.
    pub fn has_only_in_process_workers(&self) -> bool {
        loop {
            let epoch = self.in_process_worker_epoch.load(Ordering::Acquire);
            let workers = self.in_process_worker_count();
            let threads = self.thread_count();
            if self.in_process_worker_epoch.load(Ordering::Acquire) == epoch {
                return workers > 0 && workers as usize == threads;
            }
        }
    }

    fn attach_prepared_locked(
        self: &Arc<Self>,
        domain: &process_domain::ProcessDomainWriteGuard<'_>,
    ) {
        let (parent, exit_signal) = self.parent_relation.snapshot();

        if let Some(parent) = parent {
            self.attach_to_parent_slot_locked(domain, &parent, exit_signal);
        } else if INIT_PROC.get().is_none() {
            INIT_PROC.init_once(self.clone());
        }
    }

    /// Creates a init [`Process`].
    ///
    /// The first process created without a parent becomes the global init
    /// process returned by [`init_proc`].
    #[cfg(any(test, unittest))]
    pub fn new_init(pid: Pid) -> Arc<Process> {
        Self::new_init_with_task_number(PidHandle::fixed_root(pid))
    }

    /// Creates a child [`Process`].
    #[cfg(any(test, unittest))]
    pub fn fork(self: &Arc<Process>, pid: Pid) -> Arc<Process> {
        self.fork_with_exit_signal(pid, Some(Signo::SIGCHLD))
    }

    /// Creates a child [`Process`] with an explicit exit signal.
    #[cfg(any(test, unittest))]
    pub fn fork_with_exit_signal(
        self: &Arc<Process>,
        pid: Pid,
        exit_signal: Option<Signo>,
    ) -> Arc<Process> {
        self.fork_with_task_number(PidHandle::fixed_root(pid), exit_signal)
    }

    /// Constructs a parentless identity using an already allocated leader handle.
    ///
    /// The first such process becomes global init. This does not construct a Thread
    /// or publish a runnable task; boot code must complete runtime setup first.
    #[doc(hidden)]
    pub fn new_init_with_task_number(leader_task_number: Arc<PidHandle>) -> Arc<Process> {
        let proc = Self::new_with_task_number(leader_task_number, None, None);
        crate::selinux_hooks::init_process(proc.pid());
        proc
    }

    /// Constructs and attaches a child identity with its allocated leader handle.
    ///
    /// This low-level helper does not copy a runtime or activate a task. Prefer
    /// `Thread::prepare_process_fork` for complete fallible clone preparation.
    #[doc(hidden)]
    pub fn fork_with_task_number(
        self: &Arc<Process>,
        leader_task_number: Arc<PidHandle>,
        exit_signal: Option<Signo>,
    ) -> Arc<Process> {
        let child = Self::new_with_task_number(leader_task_number, Some(self.clone()), exit_signal);
        crate::selinux_hooks::fork_process(self.pid(), child.pid());
        child
    }
}

pub(crate) static INIT_PROC: LazyInit<Arc<Process>> = LazyInit::new();

/// Gets the init process.
///
/// This function panics if the init process has not been initialized yet.
///
/// # Panics
///
/// Panics when no initial process has been constructed.
pub fn init_proc() -> Arc<Process> {
    kcgroup::refresh_root_cpuset_universe();
    kcgroup::install_bandwidth_release_hook(ktask::release_bandwidth_tracker);
    let _ = memacct::install_current_memcg_provider(crate::current_memcg);
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: init_proc requires the initial process to \
                  have been constructed, as documented in its contract"
    )]
    INIT_PROC.get().unwrap().clone()
}

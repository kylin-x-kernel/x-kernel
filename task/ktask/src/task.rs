// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Core task data structures and lifecycle helpers.

use alloc::{boxed::Box, string::String, sync::Arc};
#[cfg(feature = "snapshot")]
use core::sync::atomic::AtomicU64;
use core::{
    alloc::Layout,
    any::Any,
    cell::{Cell, UnsafeCell},
    fmt,
    mem::ManuallyDrop,
    ops::Deref,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering},
    task::Poll,
};

use kalloc_types::{AllocFlags, KBox};
use kcompletion::Completion;
#[cfg(feature = "smp")]
use kcpu_id_map::KCpuMaskExt;
use kcpu_id_map::LogicalCpuId;
use kerrno::KResult;
use khal::context::TaskContext;
use kpoll::PollSet;
use kspin::SpinNoIrq;
use memaddr::{VirtAddr, align_up_4k};

use crate::{KCpuMask, KTask, KtaskRef, completion::CompletionWait};

enum PreemptCheckOrigin {
    Task,
    IrqExit,
}

enum TaskIdentity {
    Idle,
    Internal,
    KernelThread {
        task_number: Arc<kidentity::PidHandle>,
    },
    User {
        user_runtime: UserRuntimeSlot,
    },
}

impl TaskIdentity {
    fn thread_pid(&self) -> Option<Arc<kidentity::PidHandle>> {
        match self {
            Self::KernelThread { task_number, .. } => Some(task_number.clone()),
            Self::User { user_runtime } => user_runtime.get().map(UserTaskRuntime::task_number),
            Self::Idle | Self::Internal => None,
        }
    }

    fn trace_id(&self) -> u64 {
        match self {
            Self::Idle | Self::Internal => 0,
            Self::KernelThread { task_number, .. } => task_number.root_nr() as u64,
            Self::User { user_runtime } => {
                user_runtime.get().map_or(0, |runtime| runtime.tid() as u64)
            }
        }
    }

    fn identity_token(&self) -> Option<kidentity::TaskIdentityToken> {
        match self {
            Self::User { user_runtime } => user_runtime.get().map(UserTaskRuntime::identity_token),
            Self::Idle | Self::Internal | Self::KernelThread { .. } => None,
        }
    }

    fn user_runtime(&self) -> Option<&dyn UserTaskRuntime> {
        match self {
            Self::User { user_runtime } => user_runtime.get(),
            Self::Idle | Self::Internal | Self::KernelThread { .. } => None,
        }
    }
}

/// The possible states of a task.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskState {
    /// Task is running on some CPU.
    Running              = 1,
    /// Task is ready to run on some scheduler's ready queue.
    Ready                = 2,
    /// Task waits for an event-source wake, with no direct signal wake.
    Blocked              = 3,
    /// Task is exited and waiting for being dropped.
    Exited               = 4,
    /// Task waits for an event or an unblocked signal.
    BlockedInterruptible = 5,
    /// Task waits for an event or an uncatchable termination request.
    BlockedKillable      = 6,
    /// Held at a cooperative freezer checkpoint; only its owner may release it.
    Frozen               = 7,
}

impl TaskState {
    /// Returns whether the task is sleeping, regardless of its signal policy.
    pub const fn is_blocked(self) -> bool {
        matches!(
            self,
            Self::Blocked | Self::BlockedInterruptible | Self::BlockedKillable | Self::Frozen
        )
    }
}

/// Scheduler callbacks and type-erased access for a user-task runtime.
///
/// The scheduler invokes these callbacks with preemption disabled while
/// switching tasks. Implementations must not sleep, block, recursively schedule,
/// or depend on ordinary current-process state. Shared state accessed by
/// callbacks must be synchronized for concurrent scheduler activity.
pub trait UserTaskRuntime: Send + Sync + Any {
    /// Reports an unblockable termination request without consuming it.
    /// Called under scheduler exclusion: must not sleep, allocate or acquire
    /// scheduler locks. Signal-state locks must be released before task wakeup.
    fn fatal_signal_pending(&self) -> bool {
        false
    }

    /// Called on the incoming task after switching stacks, including first entry.
    fn on_enter(&self) {}
    /// Called on the outgoing task before saving its context.
    fn on_leave(&self) {}
    /// Accounts one periodic accounting tick for the interrupted task.
    ///
    /// `user_tick` classifies the interrupted context; `tick_ns` is `TICK_NSEC`.
    /// Runs in interrupt context for the interrupted task with IRQs masked;
    /// implementations must be lock-free and non-blocking, and must not settle
    /// a remote task.
    fn on_periodic_tick(&self, _user_tick: bool, _tick_ns: u64) {}
    /// Charges committed scheduler runtime to per-group CPU-timer accounting.
    ///
    /// Called on the current task from the run-queue account path with
    /// `delta_ns`, the runtime advanced since its previous account point. Runs
    /// with IRQs masked under the run-queue lock: implementations must be
    /// lock-free and non-blocking. Matches Linux `account_group_exec_runtime`,
    /// whose delta is real scheduler runtime, not a nominal tick. It never
    /// changes fair-scheduling state — it is an observation fed to the armed
    /// CPU-timer running accumulator.
    fn account_group_runtime(&self, _delta_ns: u64) {}
    /// Marks that the current CPU may retain TLB state for this task's user
    /// address space.
    fn set_user_mm_resident_cpu(&self, _cpu_id: LogicalCpuId) {}
    /// Returns the latest valid hardware user page-table root for switch-in.
    fn switch_page_table_root(&self) -> Option<karch::HwPageTableRoot> {
        None
    }

    /// Returns the task's current number binding.
    ///
    /// The binding is stable for the life of the task except for an `exec`
    /// leader takeover, which moves the thread-group number onto the surviving
    /// thread. Registries key on the task object, not on this number. The
    /// default is for runtimes that never carry a user-visible number.
    fn task_number(&self) -> Arc<kidentity::PidHandle> {
        kidentity::PidHandle::fixed_root(0)
    }

    /// Returns the current numeric TID as a lock-free snapshot.
    fn tid(&self) -> u32 {
        0
    }

    /// Returns the task's stable identity token.
    fn identity_token(&self) -> kidentity::TaskIdentityToken {
        kidentity::TaskIdentityToken::unknown()
    }

    /// Returns the cgroup `cpu.weight` for this task.
    ///
    /// Sampled at activation so tasks forked or moved into a cgroup inherit
    /// its current weight instead of the scheduler default.
    fn cpu_weight(&self) -> u32 {
        100
    }

    /// Returns the cgroup `cpuset` CPU bound for this task, if any.
    ///
    /// The bound is applied when the task is constructed so a child does not
    /// inherit a stale boot-CPU affinity from its parent.
    fn cgroup_cpus(&self) -> Option<KCpuMask> {
        None
    }

    /// Returns the cgroup CPU bandwidth tracker charged for this task's
    /// runtime ticks, sampled once at task construction. `None` leaves the
    /// task outside `cpu.max` accounting.
    fn cpu_bandwidth(&self) -> Option<alloc::sync::Arc<kbandwidth::Bandwidth>> {
        None
    }

    /// Returns this runtime as [`Any`] for process-domain type recovery.
    fn as_any(&self) -> &dyn Any;
}

/// Holds the user runtime attached to a `User`-identity task.
///
/// A user task always carries its runtime from construction (see
/// [`TaskInner::new_user`]); there is no longer an empty state that gets filled
/// in later, so this is effectively an immutable, single-shot container.
struct UserRuntimeSlot {
    value: UnsafeCell<Option<KBox<dyn UserTaskRuntime>>>,
}

impl UserRuntimeSlot {
    fn ready(user_runtime: KBox<dyn UserTaskRuntime>) -> Self {
        Self {
            value: UnsafeCell::new(Some(user_runtime)),
        }
    }

    fn get(&self) -> Option<&dyn UserTaskRuntime> {
        // SAFETY: this type does not establish synchronization on its own. Its
        // soundness relies on the surrounding invariant that a `UserRuntimeSlot`
        // is populated by `ready()` before the owning `TaskInner` is shared, and
        // that the owning KtaskRef is published through synchronized scheduler
        // queues or subsystem registries before other tasks can access it. Once
        // published the runtime is never replaced, so the returned shared
        // reference remains valid for the task's lifetime.
        unsafe { (&*self.value.get()).as_deref() }
    }
}

// SAFETY: the runtime is set once before the task is shared and is never
// mutated afterwards; readers only observe it through shared references.
unsafe impl Send for UserRuntimeSlot {}
// SAFETY: see `Send` above — the runtime is immutable after construction and
// only shared references are exposed, so concurrent access is sound.
unsafe impl Sync for UserRuntimeSlot {}

// How many held locks we track per task (debug only).
#[cfg(feature = "snapshot")]
const HELD_LOCK_SLOTS: usize = 4;
#[cfg(feature = "snapshot")]
type HeldLocks = [AtomicUsize; HELD_LOCK_SLOTS];

#[cfg(feature = "snapshot")]
struct PerTaskRecording {
    /// 0 = not waiting, otherwise lock address.
    waiting_lock: AtomicUsize,
    /// Timer counter sample captured when waiting on `waiting_lock` began.
    waiting_since: AtomicU64,
    held_locks: HeldLocks,
}

#[cfg(feature = "snapshot")]
impl PerTaskRecording {
    fn new() -> Self {
        Self {
            waiting_lock: AtomicUsize::new(0),
            waiting_since: AtomicU64::new(0),
            held_locks: [const { AtomicUsize::new(0) }; HELD_LOCK_SLOTS],
        }
    }
}

struct TaskContextCell(UnsafeCell<TaskContext>);

impl TaskContextCell {
    fn new() -> Self {
        Self(UnsafeCell::new(TaskContext::new_kernel(
            *crate::api::KERNEL_PAGE_TABLE_ROOT,
        )))
    }

    fn get_mut(&mut self) -> &mut TaskContext {
        self.0.get_mut()
    }

    fn get(&self) -> &TaskContext {
        // SAFETY: mutable access to the stored task context is restricted to
        // `&mut self` construction paths and scheduler-controlled context
        // switch paths. Ordinary callers only observe it through a shared
        // reference.
        unsafe { &*self.0.get() }
    }

    fn as_mut_ptr(&self) -> *mut TaskContext {
        self.0.get()
    }
}

// SAFETY: `TaskContextCell` only exposes shared references for inspection and
// raw pointers for scheduler-controlled context switching. The scheduler is
// responsible for ensuring exclusive mutable access when using `as_mut_ptr`.
unsafe impl Send for TaskContextCell {}
// SAFETY: sharing `TaskContextCell` is sound because interior mutation is not
// exposed directly; callers need scheduler-controlled raw-pointer access to
// mutate the stored `TaskContext`.
unsafe impl Sync for TaskContextCell {}

trait OwnedTaskEntry: Send {
    fn run(self: KBox<Self>);
}

impl<F: FnOnce() + Send> OwnedTaskEntry for F {
    fn run(self: KBox<Self>) {
        KBox::into_inner(self)();
    }
}

/// A fallibly prepared, consuming task entry, independent of task publication.
///
/// Prepare this owner before irreversible process/thread creation. Taking it
/// into a task does not allocate callback storage. Cancellation drops captures
/// in the caller's context; invocation runs in the new task after switch cleanup
/// and IRQ enablement. Allocation flags do not constrain either operation.
pub struct PreparedTaskEntry(KBox<dyn OwnedTaskEntry>);

impl PreparedTaskEntry {
    /// Prepares an entry with KERNEL permissions in sleepable task context.
    /// No user process is required. Callers must hold no locks required by
    /// reclaim, I/O or filesystem callbacks. NoMemory drops the unused captures.
    pub fn new<F: FnOnce() + Send + 'static>(entry: F) -> KResult<Self> {
        Self::new_with_flags(entry, AllocFlags::KERNEL)
    }

    /// Prepares an entry without sleeping reclaim. NoMemory drops the captures;
    /// their destructors and allocator lock order must be safe in this context.
    /// This does not make task construction IRQ-safe or promise NMI safety.
    pub fn new_nowait<F: FnOnce() + Send + 'static>(entry: F) -> KResult<Self> {
        Self::new_with_flags(entry, AllocFlags::NOWAIT)
    }

    /// Prepares an entry with explicit allocation permissions.
    ///
    /// Reclaim-capable flags require the context of [`Self::new`]; otherwise the
    /// constraints of [`Self::new_nowait`] apply. Flags affect only this owner.
    /// Unknown bits return InvalidInput; allocation failure returns NoMemory.
    /// Both errors drop the captures without invoking the entry.
    pub fn new_with_flags<F: FnOnce() + Send + 'static>(
        entry: F,
        flags: AllocFlags,
    ) -> KResult<Self> {
        Self::new_with_factory(entry, flags, KBox::new_with_flags)
    }

    fn new_with_factory<F: FnOnce() + Send + 'static>(
        entry: F,
        flags: AllocFlags,
        allocate: impl FnOnce(F, AllocFlags) -> KResult<KBox<F>>,
    ) -> KResult<Self> {
        Ok(Self(allocate(entry, flags)?))
    }

    fn run(self) {
        self.0.run();
    }
}

enum TaskEntry {
    Closure(Box<dyn FnOnce()>),
    Prepared(PreparedTaskEntry),
    Function(fn()),
    #[cfg(feature = "smp")]
    TaskArgument(fn(KtaskRef), KtaskRef),
}

impl TaskEntry {
    fn run(self) {
        match self {
            Self::Closure(entry) => entry(),
            Self::Prepared(entry) => entry.run(),
            Self::Function(entry) => entry(),
            #[cfg(feature = "smp")]
            Self::TaskArgument(entry, task) => entry(task),
        }
    }
}

/// CPU affinity split between the mask userspace requested and the mask the
/// task may actually run on after cgroup `cpuset` constraints.
///
/// `requested` is only written by `sched_setaffinity`; `bound` is only written
/// by the cgroup `cpuset` layer. `effective` is their intersection and is the
/// value consumed by run-queue placement, idle pull, and migration. Keeping the
/// two inputs separate lets either layer change without losing the other one.
#[derive(Clone, Copy)]
pub(crate) struct TaskAffinity {
    requested: KCpuMask,
    bound: KCpuMask,
    effective: KCpuMask,
}

impl TaskAffinity {
    fn new(cpus: KCpuMask) -> Self {
        Self {
            requested: cpus,
            bound: cpus,
            effective: cpus,
        }
    }

    fn with_requested(self, requested: KCpuMask) -> Option<Self> {
        let effective = requested & self.bound;
        (!effective.is_empty()).then_some(Self {
            requested,
            bound: self.bound,
            effective,
        })
    }

    fn with_bound(self, bound: KCpuMask) -> Option<Self> {
        let effective = self.requested & bound;
        (!effective.is_empty()).then_some(Self {
            requested: self.requested,
            bound,
            effective,
        })
    }
}

/// The inner task structure.
pub struct TaskInner {
    identity: TaskIdentity,
    // Immutable after publication; callbacks need no task lock or Arc clone.
    schedule_observer: Option<Arc<dyn kiface_task_api::TaskScheduleObserver>>,
    name: SpinNoIrq<String>,
    is_init: bool,

    /// Monotonic timestamp (nanoseconds since boot) taken when the task was
    /// created. Immutable after construction; reported by procfs as the
    /// `/proc/[pid]/stat` `starttime` field (converted to clock ticks).
    start_time_ns: u64,

    entry: Cell<Option<TaskEntry>>,
    state: AtomicU8,
    /// Pressure-stall bookkeeping consumed by [`crate::psi`].
    pub(crate) stall: crate::psi::TaskStall,
    // Shared by task-context request publication and the IRQ-off switch tail.
    pub(crate) freeze_request: kspin::SpinNoIrq<Option<Arc<crate::freezer::Request>>>,
    // Only explicit freezer-aware parking opts into request-driven task wakeup.
    pub(crate) is_freezer_wait: AtomicBool,
    /// Published on the incoming stack after terminal switch cleanup.
    pub(crate) is_exit_complete: AtomicBool,
    pub(crate) is_pm_infrastructure: bool,
    pub(crate) suspend_registration: klazy::Once<Arc<crate::freezer::system::Registration>>,

    /// Requested, cgroup-bounded, and effective CPU affinity.
    affinity: SpinNoIrq<TaskAffinity>,

    /// NUMA memory-node mask inherited from the cgroup `cpuset` controller.
    mems: SpinNoIrq<KCpuMask>,

    /// Used to indicate the CPU ID where the task is running or will run.
    cpu_id: AtomicU32,
    /// Used to indicate whether the task is running on a CPU.
    #[cfg(feature = "smp")]
    on_cpu: AtomicBool,
    /// Whether this task currently contributes to its owner RQ `nr_home`.
    ///
    /// Counts sticky-home occupancy (running, ready, or blocked on this CPU).
    /// Cleared on exit or when ownership moves to another RQ; **not** on block.
    #[cfg(feature = "smp")]
    home_charged: AtomicBool,
    /// Wakeup metadata handed from the waker to the CPU completing switch-out.
    ///
    /// Bit 0 means the task still needs to be enqueued, bit 1 carries
    /// `WF_SYNC`, and bit 2 carries the reschedule request.
    /// SeqCst with [`Self::on_cpu`]: see [`Self::arm_wake_enqueue`].
    #[cfg(feature = "smp")]
    wake_enqueue_flags: AtomicU8,
    /// CPU a deferred wake should enqueue onto. `u32::MAX` means none.
    ///
    /// Kept separate from `cpu_id` so the running CPU's scheduler lock remains
    /// the one that protects the entity until the destination enqueue.
    #[cfg(feature = "smp")]
    wake_cpu: AtomicU32,
    /// Serializes entity updates that can otherwise run under two run-queue locks.
    ///
    /// Lock order is the run-queue scheduler lock, then this lock.
    sched_entity_lock: kspin::SpinRaw<()>,

    /// Bitmask of CPUs this task has been scheduled on since the last TLB
    /// shootdown. Used to limit the scope of cross-CPU TLB invalidation.
    #[cfg(feature = "smp")]
    on_cpu_mask: SpinNoIrq<KCpuMask>,

    need_resched: AtomicBool,
    preempt_disable_count: AtomicUsize,
    pub(crate) rcu_reader: krcu_core::TaskReader,
    pub(crate) pi_node: krtmutex::PiTaskNode<crate::pi::TaskPiHost>,
    #[cfg(unittest)]
    preempt_check_probe: tests_preempt_check::Probe,

    /// Nesting depth for Linux-style `WF_SYNC` wake scopes ([`crate::with_wake_sync`]).
    /// When non-zero, wakees may sync-preempt an eligible next-buddy on the
    /// target run queue (waker expects to sleep soon).
    wake_sync_depth: AtomicUsize,

    interrupted: AtomicBool,
    interrupt_waker: PollSet,

    exit_code: AtomicI32,
    wait_for_exit: Completion,

    kstack: Option<TaskStack>,
    ctx: TaskContextCell,

    /// Current-syscall entry record sampled by procfs `/proc/<tid>/syscall`.
    syscall_site: crate::syscall_site::SyscallSite,

    /// Per-task watchdog recording (lock-free/NMI-safe).
    #[cfg(feature = "snapshot")]
    record_lock: PerTaskRecording,
    #[cfg(feature = "snapshot")]
    pub(crate) diagnostic_registration: crate::task_registry::Registration,
}

impl From<u8> for TaskState {
    #[inline]
    fn from(state: u8) -> Self {
        match state {
            1 => Self::Running,
            2 => Self::Ready,
            3 => Self::Blocked,
            4 => Self::Exited,
            5 => Self::BlockedInterruptible,
            6 => Self::BlockedKillable,
            7 => Self::Frozen,
            _ => unreachable!(),
        }
    }
}

// SAFETY: `TaskInner` is only shared through synchronization primitives for
// its interior mutable fields; raw context access is gated by scheduler/task
// invariants in this module.
unsafe impl Send for TaskInner {}
// SAFETY: shared references do not permit unsynchronized mutation beyond the
// interior-mutability primitives that already enforce the task invariants.
unsafe impl Sync for TaskInner {}

// The owner-key address fallback is only valid because `TaskInner` keeps the
// low flag bits clear; fail the build if a future layout shrinks that
// alignment.
const _: () = assert!(
    core::mem::align_of::<TaskInner>() as u64 >= ktask_types::OwnerKey::ALIGN,
    "the owner-key flag bits require TaskInner to keep its low address bits clear"
);

impl TaskInner {
    /// Marks pre-publication kernel infrastructure governed by CPU parking.
    ///
    /// # Safety
    /// PM must keep this task's resources available until its CPU acknowledges
    /// parking, and restore them before release. Recovery must not need any
    /// lock the task could retain while parked. Never use this for user tasks
    /// or ordinary business work; it bypasses cooperative task acknowledgment.
    /// The task cannot check when the platform restores resources or which
    /// locks recovery will acquire. The caller must establish both conditions.
    pub unsafe fn with_pm_infrastructure(mut self) -> Self {
        self.is_pm_infrastructure = true;
        self
    }

    fn new_with_identity<F>(
        entry: F,
        name: String,
        stack_size: usize,
        identity: TaskIdentity,
    ) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        Self::new_with_entry(
            TaskEntry::Closure(Box::new(entry)),
            name,
            stack_size,
            identity,
        )
    }

    fn new_with_entry(
        entry: TaskEntry,
        name: String,
        stack_size: usize,
        identity: TaskIdentity,
    ) -> Self {
        let mut t = Self::new_common(identity, name);
        debug!("new task: {}", t.id_name());
        let kstack = TaskStack::alloc(align_up_4k(stack_size));

        t.entry = Cell::new(Some(entry));
        t.ctx_mut()
            .init(task_entry as *const () as usize, kstack.top());
        t.kstack = Some(kstack);
        t
    }

    /// Creates an internal helper with an inline task argument, without allocating
    /// a closure owner. Intended for IRQ-disabled affinity migration preparation.
    /// Requires scheduler task context, not hardirq, serving softirq or NMI;
    /// no current user process is required. IRQs may remain disabled.
    ///
    /// Stack, task bookkeeping and later scheduler-owner allocations retain
    /// their existing infallible contracts. This is not an allocation-free task
    /// constructor or a NOFAIL policy. The argument is retained until entry runs
    /// or the unpublished helper is dropped; neither path duplicates ownership.
    #[cfg(feature = "smp")]
    pub(crate) fn new_internal_with_task(
        entry: fn(KtaskRef),
        task: KtaskRef,
        name: String,
        stack_size: usize,
    ) -> Self {
        Self::new_with_entry(
            TaskEntry::TaskArgument(entry, task),
            name,
            stack_size,
            TaskIdentity::Internal,
        )
    }

    /// Creates a scheduler-internal helper task.
    pub(crate) fn new_internal<F>(entry: F, name: String, stack_size: usize) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        Self::new_with_identity(entry, name, stack_size, TaskIdentity::Internal)
    }

    /// Creates a PID-less kernel thread.
    ///
    /// Unlike [`Self::new_kthread`], this task carries an `Internal` identity and
    /// therefore does **not** allocate a root PID handle — it mirrors FreeBSD's
    /// `kthread_add`, which attaches a kernel worker to the kernel's PID-0
    /// process rather than giving it its own PID. This keeps the ordinary PID
    /// number space reserved for user processes and explicitly visible kernel
    /// threads.
    ///
    /// Use this for ordinary kernel worker threads (RX/TX pollers, deferred
    /// handlers, lazy initializers) and for the single boot-time thread that
    /// runs late subsystem initialization. The thread is otherwise a normal
    /// runnable kernel-context task: it gets time-sliced, may block, and exits
    /// normally when its work is done.
    pub fn new_pidless_kthread<F>(entry: F, name: String, stack_size: usize) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        Self::new_internal(entry, name, stack_size)
    }

    /// Creates an unpublished PID-less kernel thread from a prepared entry.
    ///
    /// Prepare the entry before committing caller-owned startup state. This
    /// constructor transfers it without another callback allocation or root PID.
    /// Requires scheduler task context; no current user process is needed.
    /// Capture destruction on cancellation must be valid in the caller's context.
    /// Stack, name and scheduler bookkeeping retain their infallible contracts;
    /// entry allocation permissions do not apply to those allocations.
    pub fn new_pidless_kthread_with_entry(
        entry: PreparedTaskEntry,
        name: String,
        stack_size: usize,
    ) -> Self {
        Self::new_with_entry(
            TaskEntry::Prepared(entry),
            name,
            stack_size,
            TaskIdentity::Internal,
        )
    }

    /// Creates a Linux-visible kernel thread in the root/default PID namespace.
    ///
    /// This constructor is for `ktask`-owned kernel-thread creation paths.
    /// User-thread identity allocation must stay in the process domain and use
    /// [`Self::new_user`] with a preallocated [`kidentity::PidHandle`].
    pub fn new_kthread<F>(entry: F, name: String, stack_size: usize) -> KResult<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        Ok(Self::new_with_identity(
            entry,
            name,
            stack_size,
            TaskIdentity::KernelThread {
                task_number: kidentity::allocate_root_pid_handle()?,
            },
        ))
    }

    /// Creates an unpublished Linux-visible kernel thread from a prepared entry.
    ///
    /// Allocates a root PID handle, preserving [`Self::new_kthread`] identity
    /// semantics without allocating another callback owner. PID allocation
    /// failure drops the entry and its captures in the caller's context.
    /// Requires sleepable task context suitable for PID allocation; entry
    /// allocation flags do not change PID, stack or bookkeeping allocation
    /// contracts. No task is published or activated by this constructor.
    pub fn new_kthread_with_entry(
        entry: PreparedTaskEntry,
        name: String,
        stack_size: usize,
    ) -> KResult<Self> {
        let task_number = kidentity::allocate_root_pid_handle()?;
        Ok(Self::new_with_entry(
            TaskEntry::Prepared(entry),
            name,
            stack_size,
            TaskIdentity::KernelThread { task_number },
        ))
    }

    /// Creates a user thread with a preallocated thread identity and runtime.
    ///
    /// Callers must allocate the thread identity in the correct PID namespace
    /// before constructing the task, so process/thread-group/publication state
    /// can be built around the same handle before the task becomes runnable.
    /// User tasks always receive the kernel-configured kernel stack size;
    /// callers cannot weaken that execution invariant.
    /// The runtime is installed during construction;
    /// a user task can therefore never be observed without its runtime.
    /// Before making the task runnable, callers must set its saved page-table
    /// root through [`Self::ctx_mut`] to the address space retained by its runtime.
    /// The runtime owner is already allocated: accepting it and coercing a
    /// concrete `KBox` to the runtime trait object do not allocate. After task
    /// preparation, runtime destruction follows deferred task finalization;
    /// dropping an unprepared `TaskInner` destroys it in the caller's context.
    /// Entry ownership must be prepared before committing process/thread state;
    /// this constructor performs no callback allocation. Stack and task
    /// bookkeeping allocations retain their existing infallible contracts.
    /// Requires task context, with no current user process required; runtime
    /// destruction on cancellation must be valid in the caller's context.
    pub fn new_user(
        entry: PreparedTaskEntry,
        name: String,
        task_number: Arc<kidentity::PidHandle>,
        user_runtime: KBox<dyn UserTaskRuntime>,
    ) -> Self {
        if user_runtime.identity_token() != kidentity::TaskIdentityToken::unknown() {
            assert!(
                Arc::ptr_eq(&task_number, &user_runtime.task_number()),
                "a user task's identity must match its runtime number"
            );
        }
        let task = Self::new_with_entry(
            TaskEntry::Prepared(entry),
            name,
            kbuild_config::KERNEL_STACK_SIZE,
            TaskIdentity::User {
                user_runtime: UserRuntimeSlot::ready(user_runtime),
            },
        );
        if let Some(cpus) = task
            .user_runtime()
            .and_then(|runtime| runtime.cgroup_cpus())
        {
            let _ = task.set_cgroup_cpus(cpus);
        }
        task
    }

    /// Returns the live cgroup bandwidth tracker from this task's runtime.
    ///
    /// Reading through `UserTaskRuntime` observes a controller enabled after
    /// task construction, so enabling `+cpu` does not require rebinding every
    /// existing task.
    pub fn cpu_bandwidth(&self) -> Option<alloc::sync::Arc<kbandwidth::Bandwidth>> {
        self.user_runtime()?.cpu_bandwidth()
    }

    /// Returns the cgroup CPU weight sampled from the task runtime.
    pub fn cpu_weight(&self) -> u32 {
        self.user_runtime()
            .map_or(100, |runtime| runtime.cpu_weight())
    }

    /// Returns the current task-number handle, if the task has one.
    pub fn task_number(&self) -> Option<Arc<kidentity::PidHandle>> {
        self.identity.thread_pid()
    }

    /// Returns the Linux-style root/global trace identifier.
    pub fn trace_id(&self) -> u64 {
        self.identity.trace_id()
    }

    /// Returns the dense owner identity token.
    ///
    /// This is the raw identity, not the flag-aligned key stored in lock
    /// owner words. The token is never-reused, so it survives an `exec`
    /// number takeover and cannot alias a later task at a reused address;
    /// kernel, idle, and internal tasks fall back to their address, and a user
    /// runtime whose identity token is unknown reads `0`. Locking and scheduler
    /// running-task slots use the flag-reserved [`ktask_types::OwnerKey`]
    /// projection instead, and the two domains are never compared.
    pub fn owner_key(&self) -> u64 {
        self.identity
            .identity_token()
            .map_or(self as *const _ as usize as u64, |token| token.as_u64())
    }

    /// Returns the flag-reserved owner key for scheduling and locks.
    ///
    /// Projects the dense token through [`ktask_types::OwnerKey::from_token`];
    /// kernel, idle, and internal tasks use their 8-aligned `TaskInner`
    /// address, whose low flag bits are already clear. Returns `None` for a
    /// user runtime whose identity token is unknown; callers fall back to the
    /// task address.
    pub(crate) fn owner_key_aligned(&self) -> Option<ktask_types::OwnerKey> {
        self.identity.identity_token().map_or(
            ktask_types::OwnerKey::from_aligned(self as *const _ as usize as u64),
            |token| ktask_types::OwnerKey::from_token(token.as_u64()),
        )
    }

    /// Gets the name of the task.
    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    /// Copies the longest UTF-8 prefix of the task name that fits in `buffer`.
    ///
    /// Returns the number of bytes written, leaving the remaining buffer intact.
    /// Takes the task-name spinlock without allocating; valid with IRQs disabled.
    pub fn copy_name(&self, buffer: &mut [u8]) -> usize {
        let name = self.name.lock();
        let mut length = name.len().min(buffer.len());
        while !name.is_char_boundary(length) {
            length -= 1;
        }
        buffer[..length].copy_from_slice(&name.as_bytes()[..length]);
        length
    }

    /// Set the name of the task.
    pub fn set_name(&self, name: &str) {
        *self.name.lock() = String::from(name);
    }

    /// Get a combined string of the task ID and name.
    pub fn id_name(&self) -> alloc::string::String {
        alloc::format!("Task({}, {:?})", self.trace_id(), self.name())
    }

    /// Wait for the task to exit, and return the exit code.
    ///
    /// It will return immediately if the task has already exited (but not dropped).
    /// Otherwise the caller must be in sleepable task context.
    /// Use [`Self::try_join`] to handle an invalid context without panicking.
    ///
    /// # Panics
    /// Panics if waiting is necessary but the caller cannot sleep.
    pub fn join(&self) -> i32 {
        match self.try_join() {
            Ok(code) => code,
            #[expect(
                clippy::panic,
                reason = "CG-021-no-panic-on-reachable-failure: TODO(cg): migrate infallible join \
                          callers to try_join with teardown ownership retained on error; \
                          returning an exit code here would falsely report task termination"
            )]
            Err(error) => panic!("join requires sleepable task context: {error:?}"),
        }
    }

    /// Waits for task exit, returning its exit code only after exit is observed.
    ///
    /// # Errors
    /// Returns `KError::InvalidInput` when waiting is needed but the caller
    /// cannot sleep. The task remains live; callers must retain resources it
    /// may access. An already-exited task can be joined in any context.
    pub fn try_join(&self) -> KResult<i32> {
        if self.state() != TaskState::Exited {
            let wait = CompletionWait::prepare()?;
            wait.wait(&self.wait_for_exit);
        }
        Ok(self.exit_code.load(Ordering::Acquire))
    }

    /// Returns the runtime attached to this task, if any.
    pub fn user_runtime(&self) -> Option<&dyn UserTaskRuntime> {
        self.identity.user_runtime()
    }

    /// Attaches CPU-local resource notifications before publishing this task.
    ///
    /// The observer is retained for the task's entire lifetime, including a
    /// nonreturning `exit`. It is not invoked if the task is never activated.
    /// Consumers with a shorter resource lifetime keep an inactive state in
    /// their observer after explicitly stopping their resources. This is not
    /// a user-address-space hook and does not alter task identity.
    pub fn with_schedule_observer(
        mut self,
        observer: Arc<dyn kiface_task_api::TaskScheduleObserver>,
    ) -> Self {
        self.schedule_observer = Some(observer);
        self
    }

    pub(crate) fn notify_schedule_in(&self) {
        if let Some(observer) = &self.schedule_observer {
            debug_assert!(!karch::local_irq_enabled());
            debug_assert!(core::ptr::eq(self, &***crate::current()));
            // SAFETY: only first task entry and the resumed scheduler stack
            // call here, after current installation and handoff cleanup, with
            // IRQs masked. Scheduler ownership serializes this task's callbacks.
            unsafe { observer.schedule_in(khal::percpu::this_cpu_id()) };
        }
    }

    pub(crate) fn notify_schedule_out(&self, state: TaskState) {
        use kiface_task_api::ScheduleOutReason;

        if let Some(observer) = &self.schedule_observer {
            debug_assert!(!karch::local_irq_enabled());
            debug_assert!(core::ptr::eq(self, &***crate::current()));
            let reason = match state {
                TaskState::Running | TaskState::Ready => ScheduleOutReason::Runnable,
                TaskState::Blocked
                | TaskState::BlockedInterruptible
                | TaskState::BlockedKillable
                | TaskState::Frozen => ScheduleOutReason::Blocked,
                TaskState::Exited => ScheduleOutReason::Exited,
            };
            // SAFETY: switch_to calls here only for an actual switch, while
            // self is current with IRQs masked and before transferring its
            // CPU ownership. state is the committed outgoing decision.
            unsafe { observer.schedule_out(khal::percpu::this_cpu_id(), reason) };
        }
    }

    /// Returns a mutable reference to the task context.
    #[inline]
    pub fn ctx_mut(&mut self) -> &mut TaskContext {
        self.ctx.get_mut()
    }

    /// Returns a shared reference to the task context.
    #[inline]
    pub fn ctx(&self) -> &TaskContext {
        self.ctx.get()
    }

    /// Returns the top address of the kernel stack.
    #[inline]
    pub fn kernel_stack_top(&self) -> Option<VirtAddr> {
        self.kstack.as_ref().map(|s| s.top())
    }

    /// Returns the owner CPU of this task's run queue.
    ///
    /// While the task is runnable or running, this is the CPU whose run queue
    /// currently owns the task. While blocked, it retains the last owner CPU
    /// and is used as the wake-affinity preference by
    /// [`crate::select_wake_run_queue`].
    #[inline]
    pub fn cpu_id(&self) -> LogicalCpuId {
        LogicalCpuId::new(self.cpu_id.load(Ordering::Acquire) as usize)
    }

    /// Gets the effective CPU affinity mask of the task.
    ///
    /// This is `requested ∩ cgroup bound` and is the only mask that placement
    /// and migration decisions may consult.
    #[inline]
    pub fn cpumask(&self) -> KCpuMask {
        self.affinity.lock().effective
    }

    /// Gets the CPU affinity mask last requested by userspace.
    ///
    /// Unlike [`Self::cpumask`], this is not restricted by `cpuset`.
    #[inline]
    pub fn requested_cpus(&self) -> KCpuMask {
        self.affinity.lock().requested
    }

    /// Gets the CPU mask imposed by the task's cgroup `cpuset` ancestors.
    #[inline]
    pub fn cgroup_cpus(&self) -> KCpuMask {
        self.affinity.lock().bound
    }

    /// Gets the NUMA memory-node mask imposed by cgroup `cpuset`.
    #[inline]
    pub fn mems(&self) -> KCpuMask {
        *self.mems.lock()
    }

    /// Replaces the requested CPU mask and recomputes the effective mask.
    ///
    /// Returns `false` without modifying any mask when the request does not
    /// intersect the cgroup bound.
    #[inline]
    pub fn set_requested_cpus(&self, requested: KCpuMask) -> bool {
        let mut affinity = self.affinity.lock();
        let Some(next) = affinity.with_requested(requested) else {
            return false;
        };
        *affinity = next;
        true
    }

    /// Replaces the cgroup CPU bound and recomputes the effective mask.
    ///
    /// Returns `false` without modifying any mask when the bound does not
    /// intersect the requested mask.
    #[inline]
    pub fn set_cgroup_cpus(&self, bound: KCpuMask) -> bool {
        let mut affinity = self.affinity.lock();
        let Some(next) = affinity.with_bound(bound) else {
            return false;
        };
        *affinity = next;
        true
    }

    /// Sets the NUMA memory-node mask imposed by cgroup `cpuset`.
    #[inline]
    pub fn set_mems(&self, mems: KCpuMask) {
        *self.mems.lock() = mems
    }

    /// Sets all three affinity masks at once.
    ///
    /// Kernel-internal pinning uses this when no cgroup constraint applies.
    #[inline]
    pub fn set_cpumask(&self, cpumask: KCpuMask) {
        *self.affinity.lock() = TaskAffinity::new(cpumask)
    }

    /// Restores only the effective mask after a failed migration.
    ///
    /// The requested mask belongs to userspace and the bound to cpuset; a
    /// transient stop failure must not overwrite either of them. Only the
    /// SMP migration path (`run_queue::migrate`) calls this, so it shares
    /// that module's `smp` gate.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn restore_effective_cpus(&self, cpumask: KCpuMask) {
        self.affinity.lock().effective = cpumask;
    }

    /// Copies the placement inherited by a forked or cloned task.
    ///
    /// The child starts with the parent's split affinity and memory-node bound;
    /// a later cgroup move or `sched_setaffinity` updates it independently.
    #[inline]
    pub fn inherit_placement(&self, parent: &Self) {
        let affinity = *parent.affinity.lock();
        let mems = *parent.mems.lock();
        *self.affinity.lock() = affinity;
        *self.mems.lock() = mems;
    }

    /// Polls whether the task has been interrupted.
    #[inline]
    pub fn poll_interrupt(
        &self,
        context: &mut kpoll::PollContext<'_>,
    ) -> Result<Poll<()>, kpoll::PollRegisterError> {
        if self.interrupted.swap(false, Ordering::AcqRel) {
            Ok(Poll::Ready(()))
        } else {
            context.register(&self.interrupt_waker)?;
            if self.interrupted.swap(false, Ordering::AcqRel) {
                Ok(Poll::Ready(()))
            } else {
                Ok(Poll::Pending)
            }
        }
    }

    /// Clears the interrupt state of the task.
    #[inline]
    pub fn clear_interrupt(&self) {
        self.interrupted.store(false, Ordering::Release);
    }

    /// Returns whether [`Self::interrupt`] has been called since the last clear.
    #[inline]
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    /// Interrupts the task.
    ///
    /// Sets the interrupt flag and wakes any [`Self::poll_interrupt`] waiter.
    /// If the task is currently running, this also kicks its CPU so a user-mode
    /// busy loop can return to the kernel and observe pending work: a local
    /// target gets `need_resched`, a remote target gets a reschedule IPI.
    /// Without that kick, oneshot/NOHZ may have disarmed the schedule timer, so
    /// a lone user runner would never trap again.
    ///
    /// The wake uses [`crate::with_wake_sync`] when a current task exists:
    /// signal senders typically block soon after, matching Linux `WF_SYNC`.
    #[inline]
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::Release);
        if crate::current_may_uninit().is_some() {
            crate::with_wake_sync(|| {
                self.interrupt_waker.wake();
            });
        } else {
            self.interrupt_waker.wake();
        }
        crate::run_queue::kick_running_task(self);
    }

    #[cfg(feature = "snapshot")]
    #[inline(always)]
    pub fn set_waiting_lock(&self, lock: usize, now: khal::time::TimerTicks) {
        // Publish `since` first, then `lock` with Release so readers that see
        // a non-zero lock also see the matching `since`.
        self.record_lock
            .waiting_since
            .store(now.as_raw(), Ordering::Relaxed);
        self.record_lock.waiting_lock.store(lock, Ordering::Release);
    }

    #[cfg(feature = "snapshot")]
    #[inline(always)]
    pub fn clear_waiting_lock(&self) {
        // Clear `lock` first (Release) so readers won't observe a stale lock
        // paired with a reset `since`.
        self.record_lock.waiting_lock.store(0, Ordering::Release);
        self.record_lock.waiting_since.store(0, Ordering::Relaxed);
    }

    /// A lock-free snapshot of the lock-wait state, safe for NMI/watchdog paths.
    #[cfg(feature = "snapshot")]
    #[inline(always)]
    pub fn waiting_snapshot(&self) -> Option<(usize, khal::time::TimerTicks)> {
        let lock = self.record_lock.waiting_lock.load(Ordering::Acquire);
        if lock == 0 {
            return None;
        }
        // Since lock is observed with Acquire and stored with Release, this
        // relaxed load is ordered after the lock read and should see the
        // corresponding `since` in practice.
        let since = self.record_lock.waiting_since.load(Ordering::Relaxed);
        Some((lock, khal::time::TimerTicks::from_raw(since)))
    }

    /// Getter: current waiting lock address (0 means none).
    #[cfg(feature = "snapshot")]
    #[inline(always)]
    pub fn waiting_lock(&self) -> usize {
        self.record_lock.waiting_lock.load(Ordering::Acquire)
    }

    /// Returns the timer counter sample captured when lock waiting began.
    #[cfg(feature = "snapshot")]
    #[inline(always)]
    pub fn waiting_since(&self) -> khal::time::TimerTicks {
        khal::time::TimerTicks::from_raw(self.record_lock.waiting_since.load(Ordering::Relaxed))
    }

    /// Record that this task now holds `addr`.
    #[cfg(feature = "snapshot")]
    pub fn push_held_lock(&self, addr: usize) {
        // Find a free slot.
        for slot in &self.record_lock.held_locks {
            if slot
                .compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
        debug!("held locks on task {} are full!", self.id_name());
    }

    /// Record that this task released `addr`.
    #[cfg(feature = "snapshot")]
    pub fn pop_held_lock(&self, addr: usize) {
        for slot in &self.record_lock.held_locks {
            if slot.load(Ordering::Acquire) == addr {
                slot.store(0, Ordering::Release);
                return;
            }
        }
    }

    /// Lock-free snapshot of held locks (0 entries are filtered out).
    #[cfg(feature = "snapshot")]
    pub fn held_locks_snapshot(&self) -> [usize; HELD_LOCK_SLOTS] {
        let mut out = [0usize; HELD_LOCK_SLOTS];
        for (i, slot) in self.record_lock.held_locks.iter().enumerate() {
            out[i] = slot.load(Ordering::Acquire);
        }
        out
    }
}

// private methods
impl TaskInner {
    fn new_common(identity: TaskIdentity, name: String) -> Self {
        let mut cpumask = KCpuMask::new();
        for cpu_id in 0..crate::api::active_cpu_num() {
            cpumask.set(cpu_id, true);
        }
        // One clock read serves both the creation timestamp and the initial
        // runnable-wait interval: a task is runnable from construction until
        // its first dispatch.
        let created_ns = khal::time::monotonic_time_nanos();

        Self {
            identity,
            schedule_observer: None,
            name: SpinNoIrq::new(name),
            is_init: false,
            start_time_ns: created_ns,
            entry: Cell::new(None),
            state: AtomicU8::new(TaskState::Ready as u8),
            stall: crate::psi::TaskStall::new(created_ns),
            freeze_request: kspin::SpinNoIrq::new(None),
            is_freezer_wait: AtomicBool::new(false),
            is_exit_complete: AtomicBool::new(false),
            is_pm_infrastructure: false,
            suspend_registration: klazy::Once::new(),
            // By default, the task is allowed to run on all CPUs.
            affinity: SpinNoIrq::new(TaskAffinity::new(cpumask)),
            mems: SpinNoIrq::new(KCpuMask::one_shot(0)),
            cpu_id: AtomicU32::new(0),
            #[cfg(feature = "smp")]
            on_cpu: AtomicBool::new(false),
            #[cfg(feature = "smp")]
            home_charged: AtomicBool::new(false),
            #[cfg(feature = "smp")]
            wake_enqueue_flags: AtomicU8::new(0),
            #[cfg(feature = "smp")]
            wake_cpu: AtomicU32::new(u32::MAX),
            sched_entity_lock: kspin::SpinRaw::new(()),
            #[cfg(feature = "smp")]
            on_cpu_mask: SpinNoIrq::new(KCpuMask::new()),
            need_resched: AtomicBool::new(false),
            preempt_disable_count: AtomicUsize::new(0),
            rcu_reader: krcu_core::TaskReader::new(),
            pi_node: krtmutex::PiTaskNode::new(),
            #[cfg(unittest)]
            preempt_check_probe: tests_preempt_check::Probe::new(),
            wake_sync_depth: AtomicUsize::new(0),
            interrupted: AtomicBool::new(false),
            interrupt_waker: PollSet::new(),
            exit_code: AtomicI32::new(0),
            wait_for_exit: Completion::new(),
            kstack: None,
            ctx: TaskContextCell::new(),
            syscall_site: crate::syscall_site::SyscallSite::new(),
            #[cfg(feature = "snapshot")]
            record_lock: PerTaskRecording::new(),
            #[cfg(feature = "snapshot")]
            diagnostic_registration: crate::task_registry::Registration::new(),
        }
    }

    /// Creates an "init task" using the current CPU states, to use as the
    /// current task.
    ///
    /// As it is the current task, no other task can switch to it until it
    /// switches out.
    ///
    /// The task already runs on the CPU's boot stack, so it needs no entry
    /// closure or owned stack. Its context is saved on the first switch out.
    pub(crate) fn new_boot(name: String) -> Self {
        let mut t = Self::new_common(TaskIdentity::Internal, name);
        t.is_init = true;
        #[cfg(feature = "smp")]
        t.set_on_cpu(true);
        t
    }

    /// Prepares an idle task with an inline function pointer and no closure owner.
    /// Boot callers may have IRQs disabled; stack allocation remains infallible.
    pub(crate) fn new_idle(entry: fn(), name: String, stack_size: usize) -> Self {
        Self::new_with_entry(
            TaskEntry::Function(entry),
            name,
            stack_size,
            TaskIdentity::Idle,
        )
    }

    pub(crate) fn new_current_idle(name: String) -> Self {
        let mut t = Self::new_common(TaskIdentity::Idle, name);
        t.is_init = true;
        #[cfg(feature = "smp")]
        t.set_on_cpu(true);
        t
    }

    pub(crate) fn into_arc(self) -> KtaskRef {
        Self::prepare_owner(KTask::new(self))
    }

    /// Wrap as the per-CPU Idle class task. Fair tasks use [`Self::into_arc`].
    pub(crate) fn into_arc_kernel(self, class: ksched::KernelClass) -> KtaskRef {
        Self::prepare_owner(KTask::new_kernel(self, class))
    }

    fn prepare_owner(task: KTask) -> KtaskRef {
        assert!(
            !kirq::context::is_in_nmi()
                && !kirq::context::is_in_hardirq()
                && !kirq::context::is_serving_softirq(),
            "task preparation requires boot/task context"
        );
        // SAFETY: runtime installs the provider after allocator, per-CPU and
        // trap setup, before constructing any Task. These preparation paths
        // already allocate stacks and permit IRQ-safe allocator locking; the
        // check above excludes hardirq, serving softirq and NMI callers.
        match unsafe { kfinalize::service::new_integration(task) } {
            Ok(owner) => {
                if !owner.is_idle() {
                    owner
                        .suspend_registration
                        .call_once(|| Arc::new(crate::freezer::system::Registration::new(&owner)));
                }
                owner
            }
            #[expect(
                clippy::panic,
                reason = "CG-021-no-panic-on-reachable-failure: TODO(cg): task owner preparation \
                          has no error channel; propagate finalizer NoMemory through task \
                          constructors and add admission rollback before making it recoverable"
            )]
            Err((error, _task)) => panic!("task finalization preparation failed: {error:?}"),
        }
    }

    /// Returns the current state of the task.
    #[inline]
    pub fn state(&self) -> TaskState {
        self.state.load(Ordering::Acquire).into()
    }

    /// Records a syscall entry site for `/proc/<tid>/syscall`.
    ///
    /// Call only from the owning task's syscall path; pair with
    /// [`Self::clear_syscall_site`] on return. See [`crate::syscall_site`]
    /// for the publication and best-effort sampling contract.
    pub fn record_syscall_site(&self, sysno: u32, args: [u64; 6], sp: u64, pc: u64) {
        self.syscall_site.record(sysno, args, sp, pc);
    }

    /// Clears the current-syscall record. Call only from the owning task.
    pub fn clear_syscall_site(&self) {
        self.syscall_site.clear();
    }

    /// Samples the current syscall entry site; `None` when the task is not
    /// inside a syscall.
    pub fn syscall_site(&self) -> Option<crate::syscall_site::SyscallSiteSnapshot> {
        self.syscall_site.snapshot()
    }

    /// Returns the monotonic timestamp (nanoseconds since boot) at which the
    /// task was created.
    #[inline]
    pub fn start_time_ns(&self) -> u64 {
        self.start_time_ns
    }

    #[inline]
    pub(crate) fn set_state(&self, state: TaskState) {
        self.state.store(state as u8, Ordering::Release);
        crate::psi::note_task_state(self, state);
    }

    /// Transition the task state from `current_state` to `new_state`,
    /// Returns `true` if the current state is `current_state` and the state is successfully set to `new_state`,
    /// otherwise returns `false`.
    #[inline]
    pub(crate) fn transition_state(&self, current_state: TaskState, new_state: TaskState) -> bool {
        let transitioned = self
            .state
            .compare_exchange(
                current_state as u8,
                new_state as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if transitioned {
            crate::psi::note_task_state(self, new_state);
        }
        transitioned
    }

    #[inline]
    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state(), TaskState::Running)
    }

    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        matches!(self.state(), TaskState::Ready)
    }

    #[inline]
    pub(crate) const fn is_init(&self) -> bool {
        self.is_init
    }

    #[inline]
    pub(crate) const fn is_idle(&self) -> bool {
        matches!(self.identity, TaskIdentity::Idle)
    }

    /// Borrows this task's reader state for audited RCU host integration.
    ///
    /// This is not public consumer admission to RCU-protected objects.
    ///
    /// # Safety
    /// Observer snapshots may inspect retained tasks, including non-current
    /// tasks; snapshots alone do not authorize mutation or protected access.
    /// Scope entry and exit must use only the current task, including strictly
    /// nested handlers permitted by the host's context and watching contracts.
    /// Enrollment and cleanup must obey the core reader contracts, including
    /// exclusion, original-node lifetime, and exclusive stopped-task ownership
    /// where required. The caller must retain the task for every use and must
    /// not let this reference grant unrelated consumers read-side admission.
    pub unsafe fn rcu_reader_for_integration(&self) -> &krcu_core::TaskReader {
        &self.rcu_reader
    }

    #[inline]
    pub(crate) fn set_preempt_pending(&self, pending: bool) {
        self.need_resched.store(pending, Ordering::Release)
    }

    #[inline]
    pub(crate) fn is_preempt_pending(&self) -> bool {
        self.need_resched.load(Ordering::Acquire)
    }

    /// Enter a nested Linux-style `WF_SYNC` wake scope.
    #[inline]
    pub(crate) fn begin_wake_sync(&self) {
        self.wake_sync_depth.fetch_add(1, Ordering::Relaxed);
    }

    /// Leave a nested `WF_SYNC` wake scope.
    #[inline]
    pub(crate) fn end_wake_sync(&self) {
        let prev = self.wake_sync_depth.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(prev > 0, "wake_sync_depth underflow");
    }

    /// Whether the current task is inside [`crate::with_wake_sync`].
    #[inline]
    pub(crate) fn is_wake_sync(&self) -> bool {
        self.wake_sync_depth.load(Ordering::Relaxed) > 0
    }

    #[inline]
    pub(crate) fn can_preempt(&self, current_disable_count: usize) -> bool {
        self.preempt_disable_count.load(Ordering::Acquire) == current_disable_count
    }

    /// Returns whether the task currently holds a no-preempt section.
    #[inline]
    pub(crate) fn preempt_section_held(&self) -> bool {
        self.preempt_disable_count.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub(crate) fn disable_preempt(&self) {
        self.preempt_disable_count.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub(crate) fn enable_preempt(&self, resched: bool) {
        if self.preempt_disable_count.fetch_sub(1, Ordering::Release) == 1 && resched {
            // If current task is pending to be preempted, do rescheduling.
            Self::current_check_preempt_pending();
        }
    }

    pub(crate) fn current_check_preempt_pending() {
        Self::check_preempt_pending_from(PreemptCheckOrigin::Task);
    }

    /// Checks the completed normal IRQ tail, with IRQs still masked and the
    /// architecture exception marker suspended. Outer guards still exclude
    /// scheduling; this entry only exempts the tail's own IRQ mask.
    pub(crate) fn current_check_preempt_pending_at_irq_exit() {
        Self::check_preempt_pending_from(PreemptCheckOrigin::IrqExit);
    }

    fn check_preempt_pending_from(origin: PreemptCheckOrigin) {
        use kspin::NoPreemptIrqSave;
        // Effective NMI scopes cannot enter the scheduler, even when the
        // controller classified an IRQ-on entry rather than a dedicated trap.
        if kirq::context::is_in_nmi() {
            return;
        }
        #[cfg(unittest)]
        crate::current().preempt_check_probe.record_check();
        loop {
            let curr = crate::current();
            krcu_core::RcuContextIf::check_reader_cleanup();
            let need_resched = curr.need_resched.load(Ordering::Acquire);
            crate::run_queue::record_preempt_pending_check(need_resched);
            if !need_resched {
                return;
            }

            let can_preempt = curr.can_preempt(0);
            let in_exception = khal::context::in_exception_context();
            crate::run_queue::record_preempt_pending_blocked(can_preempt, in_exception);
            if !can_preempt || in_exception {
                return;
            }
            // A plain IRQ-off region is an implicit RCU read-side region and
            // must not be split by releasing an inner preemption guard. Only
            // the completed IRQ tail may schedule under its entry IRQ mask.
            if matches!(origin, PreemptCheckOrigin::Task) && !karch::local_irq_enabled() {
                return;
            }

            let mut rq = crate::current_run_queue::<NoPreemptIrqSave>();
            if curr.need_resched.load(Ordering::Acquire)
                // SAFETY: the run-queue guard retains IRQ exclusion through the query.
                && !unsafe { khal::context::in_exception_context_irqoff() }
            {
                rq.preempt_resched()
            }
            #[cfg(unittest)]
            curr.preempt_check_probe.rearm(&curr);

            // IRQ restore can publish a new request before this frame returns.
            // Keep the count above zero through guard release (1 -> 2 -> 1),
            // then restore it without rescheduling; the loop handles the request.
            curr.disable_preempt();
            drop(rq);
            curr.enable_preempt(false);
        }
    }

    /// Notify all tasks that join on this task.
    pub(crate) fn notify_exit(&self, exit_code: i32) {
        self.exit_code.store(exit_code, Ordering::Release);
        self.set_state(TaskState::Exited);
        // Registry retirement and freezer notification follow actual switch-out.
        self.wait_for_exit.complete_all();
    }

    #[inline]
    pub(crate) fn ctx_mut_ptr(&self) -> *mut TaskContext {
        self.ctx.as_mut_ptr()
    }

    /// Set the run-queue owner CPU.
    ///
    /// Do not call from new ktask paths. Ownership updates go through
    /// `RunQueue::{publish_task,enqueue_task,switch_to_local,set_owner_cpu}`.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn set_cpu_id(&self, cpu_id: LogicalCpuId) {
        self.cpu_id
            .store(cpu_id.as_usize() as u32, Ordering::Release);
    }

    /// Lock the scheduler entity.
    ///
    /// [`kspin::SpinRaw`] does not disable IRQs or preemption. The caller
    /// must already have both disabled, and must already hold this task's
    /// run-queue scheduler lock, or be `task_rq_lock`, which takes that lock
    /// first. Lock order is the scheduler lock, then this lock. Boot reaches
    /// this lock from `publish_task` / `install_running` only after
    /// `run_queue::init` or `init_secondary` has disabled local IRQs.
    #[inline]
    pub(crate) fn lock_sched_entity(&self) -> kspin::SpinRawGuard<'_, ()> {
        self.sched_entity_lock.lock()
    }

    /// Remember the CPU a deferred wake should enqueue onto.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn set_wake_cpu(&self, cpu_id: LogicalCpuId) {
        self.wake_cpu
            .store(cpu_id.as_usize() as u32, Ordering::Release);
    }

    /// Take the deferred wake CPU, if a waker stored one.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn take_wake_cpu(&self) -> Option<LogicalCpuId> {
        let raw = self.wake_cpu.swap(u32::MAX, Ordering::Acquire);
        if raw == u32::MAX {
            None
        } else {
            Some(LogicalCpuId::new(raw as usize))
        }
    }

    /// Returns whether the task is running on a CPU.
    ///
    /// It is used to protect the task from being moved to a different run queue
    /// while it has not finished its scheduling process.
    /// The `on_cpu` field is set to `true` when the task is preparing to run on a CPU,
    /// and it is set to `false` when the task has finished its scheduling process in `clear_prev_task_on_cpu()`.
    ///
    /// SeqCst: this load and [`Self::set_on_cpu`] form one side of the wake
    /// handoff Dekker protocol with [`Self::arm_wake_enqueue`] /
    /// [`Self::take_wake_enqueue`]. A SeqCst store then a SeqCst load of a
    /// different location is not a store→load barrier; the fence lives in
    /// [`Self::arm_wake_enqueue`] / `clear_prev_task_on_cpu`.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn on_cpu(&self) -> bool {
        self.on_cpu.load(Ordering::SeqCst)
    }

    /// Marks this task as counted in its owner RQ home-occupancy snapshot.
    ///
    /// Returns `true` if this call made the charged→true transition.
    #[cfg(feature = "smp")]
    pub(crate) fn mark_home_charged(&self) -> bool {
        !self.home_charged.swap(true, Ordering::Relaxed)
    }

    /// Clears the RQ home-occupancy charge.
    ///
    /// Returns `true` if this call made the charged→false transition.
    #[cfg(feature = "smp")]
    pub(crate) fn clear_home_charged(&self) -> bool {
        self.home_charged.swap(false, Ordering::Relaxed)
    }

    /// Sets whether the task is running on a CPU.
    ///
    /// SeqCst: clearing this bit is the switch-out store in the wake handoff
    /// Dekker protocol; see [`Self::on_cpu`].
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn set_on_cpu(&self, on_cpu: bool) {
        self.on_cpu.store(on_cpu, Ordering::SeqCst)
    }

    /// Publishes an enqueue operation that may be completed by either the
    /// waker or the CPU finishing this task's switch-out.
    ///
    /// SeqCst so a later [`Self::on_cpu`] load participates in the same total
    /// order as the switch-out `on_cpu=false` store and
    /// [`Self::take_wake_enqueue`] swap.
    ///
    /// The trailing `SeqCst` fence is a memory-model requirement for this
    /// two-variable Dekker, not an emulator workaround. A SeqCst store
    /// followed by a SeqCst load of a *different* location does not order
    /// store→load (C++20 P0668, which Rust follows). LLVM may lower those
    /// ops to plain stores/loads (x86 `MOV`); TSO store buffering then
    /// lets both sides miss, leaving a `Ready` task on no queue. Only a
    /// `SeqCst` fence is a real barrier here (`MFENCE` on x86, `DMB ISH`
    /// on AArch64); do not weaken it to acquire/release. QEMU TCG (IK9KW6)
    /// was the first place this showed up.
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn arm_wake_enqueue(&self, is_wake_sync: bool, resched: bool) {
        const PENDING: u8 = 1;
        const WAKE_SYNC: u8 = 1 << 1;
        const RESCHED: u8 = 1 << 2;

        let mut flags = PENDING;
        if is_wake_sync {
            flags |= WAKE_SYNC;
        }
        if resched {
            flags |= RESCHED;
        }
        self.wake_enqueue_flags.store(flags, Ordering::SeqCst);
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Claims a pending wake enqueue exactly once.
    ///
    /// SeqCst swap: see [`Self::arm_wake_enqueue`].
    #[cfg(feature = "smp")]
    #[inline]
    pub(crate) fn take_wake_enqueue(&self) -> Option<(bool, bool)> {
        const PENDING: u8 = 1;
        const WAKE_SYNC: u8 = 1 << 1;
        const RESCHED: u8 = 1 << 2;

        let flags = self.wake_enqueue_flags.swap(0, Ordering::SeqCst);
        (flags & PENDING != 0).then_some((flags & WAKE_SYNC != 0, flags & RESCHED != 0))
    }

    /// Returns the task-local scheduler residency snapshot for this task.
    ///
    /// This state is owned by `ktask` and tracks where this task has run from
    /// the scheduler's perspective. User address-space TLB shootdown targeting
    /// is tracked separately by `memspace::MmCpuResidency`.
    #[cfg(feature = "smp")]
    #[inline]
    pub fn on_cpu_mask(&self) -> KCpuMask {
        *self.on_cpu_mask.lock()
    }

    /// Marks the given CPU in this task-local scheduler residency snapshot.
    #[cfg(feature = "smp")]
    #[inline]
    pub fn set_on_cpu_mask_bit(&self, cpu_id: LogicalCpuId) {
        self.on_cpu_mask.lock().set_logical(cpu_id, true);
    }

    /// Replaces this task-local scheduler residency snapshot with one CPU.
    #[cfg(feature = "smp")]
    #[inline]
    pub fn reset_on_cpu_mask(&self, cpu_id: LogicalCpuId) {
        let mut mask = KCpuMask::new();
        mask.set_logical(cpu_id, true);
        *self.on_cpu_mask.lock() = mask;
    }
}

impl fmt::Debug for TaskInner {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut ds = f.debug_struct("TaskInner");
        ds.field("task_number", &self.task_number())
            .field("has_user_runtime", &self.user_runtime().is_some())
            .field("name", &self.name)
            .field("state", &self.state());

        #[cfg(feature = "snapshot")]
        {
            let waiting = self.waiting_lock();
            let held = self.held_locks_snapshot();
            ds.field("waiting_lock", &waiting)
                .field("held_locks", &held);
        }

        ds.finish_non_exhaustive()
    }
}

impl Drop for TaskInner {
    fn drop(&mut self) {
        crate::freezer::system::retire(self);
        debug!("task drop: {}", self.id_name());
    }
}

struct TaskStack {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl TaskStack {
    pub(crate) fn alloc(size: usize) -> Self {
        #[expect(
            clippy::unwrap_used,
            reason = "CG-021-no-panic-on-reachable-failure: kernel task constructors supply \
                      page-aligned stack sizes within the kernel address space; alignment 16 is \
                      valid"
        )]
        let layout = Layout::from_size_align(size, 16).unwrap();
        #[expect(
            clippy::unwrap_used,
            reason = "CG-021-no-panic-on-reachable-failure: the kernel GlobalAllocator calls \
                      handle_alloc_error on allocation failure and never returns null"
        )]
        // SAFETY: `layout` is validated above and the returned allocation
        // is owned exclusively by this `TaskStack`.
        let ptr = NonNull::new(unsafe { alloc::alloc::alloc(layout) }).unwrap();
        Self { ptr, layout }
    }

    pub(crate) fn top(&self) -> VirtAddr {
        // SAFETY: adding `layout.size()` to the base allocation pointer yields
        // the one-past-the-end stack-top address represented as `VirtAddr`.
        VirtAddr::from(self.ptr.as_ptr().wrapping_add(self.layout.size()) as usize)
    }
}

impl Drop for TaskStack {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `layout` are the exact allocation pair created in
        // `TaskStack::alloc`, and `drop` runs exactly once for this stack.
        unsafe { alloc::alloc::dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

/// A wrapper of [`KtaskRef`] as the current task.
///
/// It won't change the reference count of the task when created or dropped.
pub struct CurrentTask(ManuallyDrop<KtaskRef>);

impl CurrentTask {
    pub(crate) fn try_get() -> Option<Self> {
        let ptr: *const super::KTask = khal::context::current_task_ptr().cast();
        if !ptr.is_null() {
            // SAFETY: the architecture current-task pointer is installed from
            // `KtaskRef::into_raw` in `init_current`/`prepare_switch` and stays valid
            // while it is the current task pointer for this CPU.
            Some(Self(unsafe { KtaskRef::borrow_raw(ptr) }))
        } else {
            None
        }
    }

    pub(crate) fn get() -> Self {
        Self::try_get().expect("current task is uninitialized")
    }

    /// Clone the inner `KtaskRef`.
    #[expect(
        clippy::should_implement_trait,
        reason = "CG-024-lint-exceptions: clippy::should_implement_trait: This clone returns a \
                  KtaskRef rather than duplicating the current-task wrapper"
    )]
    pub fn clone(&self) -> KtaskRef {
        self.0.deref().clone()
    }

    /// Returns `true` if the current task is the same as `other`.
    pub fn ptr_eq(&self, other: &KtaskRef) -> bool {
        KtaskRef::ptr_eq(&self.0, other)
    }

    /// # Safety
    ///
    /// Call once during this CPU's scheduler initialization, with its per-CPU
    /// area installed and no current task yet. Exclude interrupts and migration
    /// until publication completes; `init_task` must be this CPU's initial task.
    pub(crate) unsafe fn init_current(init_task: KtaskRef) {
        assert!(init_task.is_init());
        #[cfg(feature = "smp")]
        crate::lock_owner::note_cpu_running_task(
            khal::percpu::this_cpu_id(),
            crate::lock_owner::holder_key(&init_task),
        );
        let ptr = KtaskRef::into_raw(init_task);
        // SAFETY: `ptr` originates from `KtaskRef::into_raw` and becomes the owning
        // architecture current-task pointer for this CPU.
        unsafe {
            khal::context::set_current_task_ptr(ptr.cast());
        }
    }

    /// Transfers task ownership for a switch without publishing current.
    ///
    /// Returns the outgoing owner and the incoming owning raw pointer.
    ///
    /// # Safety
    ///
    /// `self` must represent this CPU's current owner, consumed exactly once.
    /// Exclude normal IRQs and migration until the architecture switch publishes
    /// the incoming pointer. Retain the returned outgoing owner until its stack
    /// is inactive, and transfer the incoming pointer to current exactly once.
    /// For same-task republication, the replacement owner may retain the stack.
    #[must_use = "transfer both owners to the switch and its cleanup"]
    pub(crate) unsafe fn prepare_switch(self, next: KtaskRef) -> (KtaskRef, *const ()) {
        let previous = KtaskRef::as_ptr(&self.0);
        // SAFETY: the caller transfers this CPU's single raw current owner
        // exactly once. The borrowed self view does not consume that count.
        let prev = unsafe { KtaskRef::from_raw(previous) };
        let ptr = KtaskRef::into_raw(next);
        (prev, ptr.cast())
    }
}

impl Deref for CurrentTask {
    type Target = KtaskRef;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

extern "C" fn task_entry() -> ! {
    if let Some(runtime) = crate::current().user_runtime() {
        runtime.on_enter();
    }
    // SAFETY: this runs as the first code on a scheduled task after the
    // context switch, with IRQs disabled and the outgoing stack inactive.
    unsafe {
        crate::run_queue::finish_task_switch();
    }
    crate::current().notify_schedule_in();
    // Enable irq (if feature "irq" is enabled) before running the task entry function.
    karch::enable_local_irq();
    // Fresh task entry owns no ordinary-task resources.
    let _ = crate::freezer::checkpoint();
    let task = crate::current();
    if let Some(entry) = task.entry.take() {
        entry.run()
    }
    crate::exit(0);
}

#[cfg(unittest)]
unittest::path_mod_test!(tests_preempt_check, "../ut-tests/tests/preempt_check.rs");

#[cfg(unittest)]
unittest::path_mod_test!(tests_current_task, "../ut-tests/tests/current_task.rs");

#[cfg(unittest)]
unittest::path_mod_test!(tests_rcu_reader, "../ut-tests/tests/rcu_reader.rs");

#[cfg(all(feature = "smp", unittest))]
unittest::path_mod_test!(tests_on_cpu_mask, "../ut-tests/task/tests_on_cpu_mask.rs");

#[cfg(unittest)]
unittest::path_mod_test!(tests_owner_key, "../ut-tests/owner_key.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

mod posix_state;
mod runtime_state;

use alloc::{string::String, sync::Arc, vec::Vec};
#[cfg(feature = "tee")]
use core::any::Any;

use fs_context::{FsStruct, ProcessUserGuard};
use kerrno::{KError, KResult};
use kns::{NamespaceFsContext, NsProxy};
use kresources::ProcessResources;
use ksignal::{
    Signo,
    api::{ProcessSignalManager, SignalActions},
};
use ksync::{Mutex, RwLock};
use memspace::process_lifetime::MmUserHandle;
pub(crate) use runtime_state::ExitAddressSpace;
pub use runtime_state::replace_current_address_space;
#[cfg(feature = "tee")]
use tee_task_iface::TeeTaCtx;
#[cfg(feature = "tipc")]
use tipc_handle::HandleTable as TipcHandleTable;

use self::{
    posix_state::{ExecMetadata, ProcessPosixState},
    runtime_state::ProcessRuntimeState,
};
use crate::{AsThread, LiveAddressSpace, Process, process_domain};

/// Static configuration used to initialize a [`ProcessRuntime`].
#[derive(Clone, Copy)]
pub(crate) struct ProcessRuntimeConfig {
    /// Initial user heap base address.
    pub user_heap_base: usize,
    /// Default user stack size limit.
    pub user_stack_size: usize,
    /// Signal trampoline entry address.
    pub signal_trampoline: usize,
}

impl Default for ProcessRuntimeConfig {
    fn default() -> Self {
        use kaddr_layout::{SIGNAL_TRAMPOLINE, USER_HEAP_BASE, USER_STACK_SIZE};
        Self {
            user_heap_base: USER_HEAP_BASE,
            user_stack_size: USER_STACK_SIZE,
            signal_trampoline: SIGNAL_TRAMPOLINE,
        }
    }
}

/// Fork-time options for constructing a child process.
#[derive(Clone)]
pub struct ProcessForkConfig {
    /// Wait-parent selection for the new process.
    pub parent: ForkParent,
    /// Address-space clone mode.
    pub address_space: ForkAddressSpace,
    /// Filesystem-context clone mode.
    pub fs: ForkFs,
    /// Signal-action clone mode.
    pub signal_actions: ForkSignalActions,
    /// File-descriptor table clone mode.
    pub fd_table: ForkFdTable,
    /// Namespace flags requested by the clone/fork caller.
    pub namespace_flags: kns::NamespaceFlags,
    /// Exit signal configured for the new process.
    pub exit_signal: Option<Signo>,
    /// Target cgroup for `clone3(CLONE_INTO_CGROUP)`.
    ///
    /// `Some` charges the child's membership reservation against this node
    /// instead of the caller's cgroup; the adapter must already have
    /// resolved and authorized the target. `None` inherits the caller's
    /// cgroup like a plain fork.
    pub cgroup_target: Option<Arc<kcgroup::Cgroup>>,
}

/// Wait-parent selection for a forked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkParent {
    /// Parent the child under the caller.
    Caller,
    /// Parent the child under the caller's current wait parent.
    CallerParent,
}

/// Address-space clone mode for a forked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkAddressSpace {
    /// Clone the caller's address space.
    Private,
    /// Share the caller's address space.
    Shared,
}

/// Filesystem-context clone mode for a forked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkFs {
    /// Clone the caller's filesystem context.
    Private,
    /// Share the caller's filesystem context.
    Shared,
}

/// Signal-action clone mode for a forked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkSignalActions {
    /// Clone the caller's signal actions.
    Private,
    /// Share the caller's signal actions.
    Shared,
    /// Clone the caller's signal actions, then reset every non-ignored
    /// handler to its default disposition (`clone3(CLONE_CLEAR_SIGHAND)`).
    Cleared,
}

/// File-descriptor table clone mode for a forked process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkFdTable {
    /// Clone the caller's file-descriptor table.
    Private,
    /// Share the caller's file-descriptor table.
    Shared,
}

/// Runtime state shared by all threads in a process.
pub(crate) struct ProcessRuntime {
    process: Arc<Process>,
    resources: Arc<ProcessResources>,
    fs_context: RwLock<Option<FsBinding>>,
    posix_state: ProcessPosixState,
    runtime_state: ProcessRuntimeState,
    nsproxy: RwLock<Option<Arc<NsProxy>>>,
    signal_manager: Arc<ProcessSignalManager>,
    #[cfg(feature = "tee")]
    tee_ta_ctx: RwLock<TeeTaCtx>,
    #[cfg(feature = "tee")]
    tee_runtime_private: RwLock<Option<Arc<dyn Any + Send + Sync>>>,
    #[cfg(feature = "tipc")]
    tipc_handles: RwLock<TipcHandleTable>,
}

/// RAII rollback guard for a child process attached during fork preparation.
///
/// If fork fails before publication commits, dropping this guard removes the
/// unpublished child relation so no hidden process object remains linked.
struct AttachedForkProcess {
    process: Option<Arc<Process>>,
}

/// A filesystem context and this process's ownership of it.
///
/// The guard is kept in the same slot as the context so replacing or exiting
/// the filesystem updates both atomically. Releasing the guard only touches an
/// atomic counter; in particular, deferred runtime destruction can release the
/// owner without taking the sleepable `FsStruct` mutex.
struct FsBinding {
    // Release the process owner before dropping the context it refers to.
    _owner: ProcessUserGuard,
    context: Arc<Mutex<FsStruct>>,
}

impl FsBinding {
    fn new(context: Arc<Mutex<FsStruct>>) -> KResult<Self> {
        let owner = context
            .lock()
            .try_add_process_user()
            .ok_or(KError::WouldBlock)?;
        Ok(Self {
            _owner: owner,
            context,
        })
    }
}

#[derive(Clone)]
struct ForkFsNamespaces {
    fs_context: Arc<Mutex<FsStruct>>,
    nsproxy: Arc<NsProxy>,
    user_ns: Option<Arc<kcred::UserNamespace>>,
}

struct ForkAddressSpaceState {
    mm_user: MmUserHandle,
}

impl AttachedForkProcess {
    fn new(process: Arc<Process>) -> Self {
        Self {
            process: Some(process),
        }
    }

    fn commit(mut self) {
        drop(
            self.process
                .take()
                .expect("attached fork process must be present"),
        );
    }

    fn process(&self) -> &Arc<Process> {
        self.process
            .as_ref()
            .expect("attached fork process must be present")
    }
}

impl Drop for AttachedForkProcess {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let domain = process_domain::write_lock();
            process.discard_unpublished_locked(&domain);
        }
    }
}

impl ProcessRuntime {
    /// Creates a new [`ProcessRuntime`].
    ///
    /// # Errors
    ///
    /// Returns [`KError::NoSuchProcess`] when the address space has no live user
    /// owner, or [`KError::WouldBlock`] when a shared filesystem context is
    /// currently in an exclusive exec transition.
    pub(crate) fn new(
        process: Arc<Process>,
        exe_path: String,
        cmdline: Arc<Vec<String>>,
        address_space: Arc<Mutex<memspace::MmSpace>>,
        fs_context: Arc<Mutex<FsStruct>>,
        signal_actions: SignalActions,
        config: ProcessRuntimeConfig,
    ) -> KResult<Arc<Self>> {
        let nsproxy = NsProxy::new_initial();
        Self::new_with_nsproxy(
            process,
            exe_path,
            cmdline,
            address_space,
            fs_context,
            signal_actions,
            config,
            nsproxy,
        )
    }

    /// Creates a new [`ProcessRuntime`] with an explicit [`NsProxy`].
    #[expect(
        clippy::too_many_arguments,
        reason = "CG-024-lint-exceptions: clippy::too_many_arguments: Construct one process \
                  runtime from its executable, address space, descriptor table and namespace \
                  owners"
    )]
    pub(crate) fn new_with_nsproxy(
        process: Arc<Process>,
        exe_path: String,
        cmdline: Arc<Vec<String>>,
        address_space: Arc<Mutex<memspace::MmSpace>>,
        fs_context: Arc<Mutex<FsStruct>>,
        signal_actions: SignalActions,
        config: ProcessRuntimeConfig,
        nsproxy: Arc<NsProxy>,
    ) -> KResult<Arc<Self>> {
        let mm_user =
            memspace::MmSpace::acquire_user(address_space).ok_or(KError::NoSuchProcess)?;
        Self::new_with_nsproxy_and_mm_user(
            process,
            exe_path,
            cmdline,
            mm_user,
            fs_context,
            ProcessSignalManager::new(signal_actions, config.signal_trampoline),
            config,
            nsproxy,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "CG-024-lint-exceptions: clippy::too_many_arguments: Construct one process \
                  runtime from its executable, address space, descriptor table and namespace \
                  owners"
    )]
    fn new_with_nsproxy_and_mm_user(
        process: Arc<Process>,
        exe_path: String,
        cmdline: Arc<Vec<String>>,
        mm_user: MmUserHandle,
        fs_context: Arc<Mutex<FsStruct>>,
        signal_manager: ProcessSignalManager,
        config: ProcessRuntimeConfig,
        nsproxy: Arc<NsProxy>,
    ) -> KResult<Arc<Self>> {
        #[cfg(feature = "tee")]
        let tee_ta_ctx = RwLock::new(TeeTaCtx::new(&exe_path));
        let posix_state = ProcessPosixState::new(exe_path, cmdline);
        let runtime_state = ProcessRuntimeState::new(process.pid(), mm_user, config.user_heap_base);
        let fs_binding = FsBinding::new(fs_context)?;
        let runtime = Arc::new(Self {
            process,
            #[cfg(feature = "tee")]
            tee_ta_ctx,
            #[cfg(feature = "tee")]
            tee_runtime_private: RwLock::new(None),
            #[cfg(feature = "tipc")]
            tipc_handles: RwLock::new(TipcHandleTable::new()),
            resources: ProcessResources::new(config.user_stack_size),
            fs_context: RwLock::new(Some(fs_binding)),
            posix_state,
            runtime_state,
            nsproxy: RwLock::new(Some(nsproxy)),
            signal_manager: Arc::new(signal_manager),
        });
        runtime.process.set_runtime_ref(&runtime);
        Ok(runtime)
    }

    /// Returns the stable process identity that owns this runtime.
    pub(crate) fn process(&self) -> &Arc<Process> {
        &self.process
    }

    /// Returns the process-owned resource state.
    pub(crate) fn resources(&self) -> &Arc<ProcessResources> {
        &self.resources
    }

    /// Returns the live process signal manager.
    pub(crate) fn signal_manager(&self) -> &Arc<ProcessSignalManager> {
        &self.signal_manager
    }

    /// Runs a closure with mutable access to the process-shared TEE TA context.
    #[cfg(feature = "tee")]
    pub(crate) fn with_tee_ta_ctx_mut<R>(&self, f: impl FnOnce(&mut TeeTaCtx) -> R) -> R {
        let mut tee_ta_ctx = self.tee_ta_ctx.write();
        f(&mut tee_ta_ctx)
    }

    /// Runs a closure with immutable access to the process-shared TEE TA context.
    #[cfg(feature = "tee")]
    pub(crate) fn with_tee_ta_ctx<R>(&self, f: impl FnOnce(&TeeTaCtx) -> R) -> R {
        let tee_ta_ctx = self.tee_ta_ctx.read();
        f(&tee_ta_ctx)
    }

    /// Runs a closure with access to the process-local Trusty IPC handle table.
    #[cfg(feature = "tipc")]
    pub(crate) fn with_tipc_handles<R>(&self, f: impl FnOnce(&RwLock<TipcHandleTable>) -> R) -> R {
        f(&self.tipc_handles)
    }

    /// Returns the executable metadata snapshot.
    fn exec_metadata(&self) -> ExecMetadata {
        self.posix_state.exec_metadata()
    }

    /// Returns the executable path.
    pub(crate) fn exe_path(&self) -> String {
        String::from(self.exec_metadata().exe_path())
    }

    /// Returns the opened backing executable file, if any.
    pub(crate) fn exe_file(&self) -> Option<Arc<kvfs::VfsFile>> {
        self.exec_metadata().exe_file()
    }

    /// Returns the command-line arguments.
    pub(crate) fn cmdline(&self) -> Arc<Vec<String>> {
        self.exec_metadata().cmdline().clone()
    }

    /// Returns the auxiliary vector saved at exec.
    pub(crate) fn auxv(&self) -> Arc<Vec<u8>> {
        self.exec_metadata().auxv()
    }

    /// Returns the process OOM score adjustment.
    pub(crate) fn oom_score_adj(&self) -> i32 {
        self.posix_state.oom_score_adj()
    }

    /// Sets the process OOM score adjustment.
    pub(crate) fn set_oom_score_adj(&self, value: i32) {
        self.posix_state.set_oom_score_adj(value);
    }

    /// Returns the process dumpable flag.
    pub(crate) fn dumpable(&self) -> i32 {
        self.posix_state.dumpable()
    }

    /// Sets the process dumpable flag.
    pub(crate) fn set_dumpable(&self, value: i32) {
        self.posix_state.set_dumpable(value);
    }

    /// Updates the executable metadata snapshot after a successful exec.
    pub(crate) fn set_exec_metadata(
        &self,
        exe_path: String,
        cmdline: Arc<Vec<String>>,
        exe_file: Option<Arc<kvfs::VfsFile>>,
        auxv: Vec<u8>,
    ) {
        self.posix_state
            .set_exec_metadata(exe_path, cmdline, exe_file, auxv);
    }

    /// Returns a live address-space capability if user mappings are still active.
    pub(crate) fn address_space(&self) -> Option<LiveAddressSpace> {
        self.runtime_state.address_space()
    }

    /// Returns the pinned address-space object for teardown-state observation.
    #[cfg(unittest)]
    pub(crate) fn pinned_address_space_for_teardown_observation(
        &self,
    ) -> Arc<Mutex<memspace::MmSpace>> {
        self.runtime_state.pinned_address_space()
    }

    /// Returns the bound address-space identity used by private futex keys.
    pub(crate) fn mm_id(&self) -> u64 {
        self.runtime_state.mm_id()
    }

    pub(crate) fn exit_mm(&self) -> bool {
        self.runtime_state.exit_mm()
    }

    /// Returns the process-owned filesystem context while it remains attached.
    pub(crate) fn fs_context(&self) -> Option<Arc<Mutex<FsStruct>>> {
        self.fs_context
            .read()
            .as_ref()
            .map(|binding| Arc::clone(&binding.context))
    }

    /// Returns the namespace proxy while it remains attached.
    pub(crate) fn nsproxy(&self) -> Option<Arc<NsProxy>> {
        self.nsproxy.read().clone()
    }

    /// Replaces the process namespace bundle installed in this runtime.
    ///
    /// The previous bundle is released after the write guard is dropped:
    /// dropping it releases the strong reference to the old namespaces, and a
    /// namespace owner (the net namespace's drop hook tears down its protocol
    /// stack) must not run under the process namespace lock — every other
    /// thread resolving `nsproxy()` would block behind it. `exit_namespaces`
    /// releases its bundle the same way.
    pub(crate) fn set_nsproxy(&self, nsproxy: Arc<NsProxy>) {
        self.process.set_retained_nsproxy(Some(nsproxy.clone()));
        let previous = self.nsproxy.write().replace(nsproxy);
        drop(previous);
    }

    /// Replaces the process filesystem context installed in this runtime.
    ///
    /// The previous binding is released after the write guard is dropped. Its
    /// owner guard decrements the old context's atomic user count, so no
    /// sleepable filesystem lock is taken while the runtime lock is held.
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: callers install a private filesystem \
                  context produced by clone_for_process, which clears in_exec, so exclusive exec \
                  admission cannot reject the replacement"
    )]
    pub(crate) fn set_fs_context(&self, fs_context: Arc<Mutex<FsStruct>>) {
        let binding = FsBinding::new(fs_context)
            .expect("replacing the filesystem context must accept its new owner");
        let previous = self.fs_context.write().replace(binding);
        drop(previous);
    }

    pub(crate) fn exit_fs(&self) {
        let binding = self.fs_context.write().take();
        drop(binding);
    }

    pub(crate) fn exit_namespaces(&self) {
        let nsproxy = self.nsproxy.write().take();
        drop(nsproxy);
    }

    /// Returns the top address of the user heap.
    pub(crate) fn heap_top(&self) -> usize {
        self.runtime_state.heap_top()
    }

    /// Sets the top address of the user heap.
    pub(crate) fn set_heap_top(&self, top: usize) {
        self.runtime_state.set_heap_top(top);
    }

    /// Returns the process-owned timer manager.
    pub(crate) fn timer_manager(&self) -> &Arc<Mutex<ktimer::ProcessTimerManager>> {
        self.runtime_state.timer_manager()
    }

    /// Captures structural ownership and matching metadata for an exiting thread.
    pub(crate) fn capture_exit_address_space(&self) -> ExitAddressSpace {
        self.runtime_state.capture_exit_address_space()
    }

    /// Records the CPU that currently owns this process mm residency.
    pub(crate) fn set_mm_resident_cpu(&self, cpu_id: kcpu_id_map::LogicalCpuId) {
        self.runtime_state.set_mm_resident_cpu(cpu_id);
    }

    /// Returns the hardware page-table root for this process.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn page_table_hw_root(&self) -> karch::HwPageTableRoot {
        self.runtime_state.page_table_hw_root()
    }

    /// Clears the process-local TEE private state.
    #[cfg(feature = "tee")]
    pub(crate) fn clear_tee_runtime_private(&self) {
        *self.tee_runtime_private.write() = None;
    }

    /// Resets process-wide signal actions after exec.
    ///
    /// Detaches shared configuration before resetting it. Linux preserves
    /// `SIG_IGN` dispositions, resets caught handlers to `SIG_DFL`, and clears
    /// flags/masks/restorers for every action, including ignored ones.
    /// Returns `NoSuchProcess` after last-thread signal ownership cleanup.
    pub(crate) fn reset_signal_actions(&self) -> KResult<()> {
        self.signal_manager.reset_actions_for_exec()
    }

    /// Clears all process POSIX timers.
    pub(crate) fn clear_posix_timers(&self) {
        let retired = {
            let mut manager = self.timer_manager().lock();
            let retired = manager.clear_posix_timers();
            // Clearing only disarms: no rising edge, zero seed sample. Publish
            // the gate under the lock, atomic with the clear.
            self.process.publish_cpu_timer_gate(
                manager.any_cpu_timer_armed(),
                manager.cpu_timer_nextevt(),
                ktime_types::TaskCputime::default(),
            );
            retired
        };
        drop(retired);
    }
}

impl ksignal::TimerSignalOrigin for ProcessRuntime {
    fn record_requeued(&self, timer_id: i32, record: &ksignal::PreparedTimerRecord) {
        let target = self
            .timer_manager()
            .lock()
            .posix_timer_record_wake_target(timer_id, record);
        if let Some((target, signo)) = target {
            crate::timer_delivery::wake_requeued_timer(&target, signo);
        }
    }

    fn record_available(&self, timer_id: i32, record: &ksignal::PreparedTimerRecord) {
        let needs_cpu_times = self
            .timer_manager()
            .lock()
            .posix_timer_record_needs_cpu_times(timer_id, record);
        // Only the record's own timer can raise the gate, and it does so iff it
        // is a process-CPU timer (`needs_cpu_times`): `any_cpu_timer_armed` counts
        // process-CPU timers alone, so a wall-clock record neither arms the gate
        // nor needs the group clock for its deadline. Sample the group before the
        // manager lock only in that case (armed reads the accumulator, inactive
        // walks); the sample doubles as the rising-edge seed. A wall-clock record
        // takes no sample, as before the accumulator existed.
        let sample = if needs_cpu_times {
            self.process.cpu_timer_group_sample()
        } else {
            ktime_types::TaskCputime::default()
        };
        let process_sched_runtime = ktime_types::TimeSpan::from_nanos(sample.sum_exec_runtime);
        let delivery = {
            let mut manager = self.timer_manager().lock();
            let delivery =
                manager.progress_posix_timer_record(timer_id, record, process_sched_runtime);
            self.process.publish_cpu_timer_gate(
                manager.any_cpu_timer_armed(),
                manager.cpu_timer_nextevt(),
                sample,
            );
            delivery
        };
        if let Some(delivery) = delivery {
            crate::dispatch_timer_delivery(self.process.pid(), delivery);
        }
    }

    fn complete(&self, timer_id: i32, signal_seq: u64) -> ksignal::SignalDequeueAction {
        let needs_cpu_times = self
            .timer_manager()
            .lock()
            .posix_timer_dequeue_needs_cpu_times(timer_id, signal_seq);
        // As in record_available: only a process-CPU dequeue (`needs_cpu_times`)
        // can raise the gate or needs the group clock for its deadline, so only
        // it samples the group; a wall-clock dequeue takes no sample.
        let sample = if needs_cpu_times {
            self.process.cpu_timer_group_sample()
        } else {
            ktime_types::TaskCputime::default()
        };
        let process_sched_runtime = ktime_types::TimeSpan::from_nanos(sample.sum_exec_runtime);
        let should_deliver = {
            let mut manager = self.timer_manager().lock();
            let should_deliver =
                manager.on_timer_signal_dequeued(timer_id, signal_seq, process_sched_runtime);
            self.process.publish_cpu_timer_gate(
                manager.any_cpu_timer_armed(),
                manager.cpu_timer_nextevt(),
                sample,
            );
            should_deliver
        };
        if should_deliver {
            ksignal::SignalDequeueAction::Deliver
        } else {
            ksignal::SignalDequeueAction::Drop
        }
    }
}

impl Drop for ProcessRuntime {
    fn drop(&mut self) {
        // Deferred finalization can run where sleeping is forbidden, so release
        // the filesystem owner through its atomic count instead of `exit_fs`,
        // which takes the runtime and filesystem locks.
        let binding = self.fs_context.get_mut().take();
        drop(binding);
        self.signal_manager.release_handlers();
    }
}

/// Creates a child process runtime for fork/clone process creation paths.
/// Runs the final thread-preparation stage before committing the attached child
/// relation, so any error from that stage still rolls back the process tree.
#[doc(hidden)]
pub(crate) fn fork_process_runtime<R>(
    parent: &Arc<ProcessRuntime>,
    config: ProcessForkConfig,
    parent_cred: Arc<kcred::Cred>,
    finish_thread: impl FnOnce(
        Arc<ProcessRuntime>,
        Arc<kidentity::PidHandle>,
        Option<Arc<kcred::UserNamespace>>,
    ) -> KResult<R>,
) -> KResult<R> {
    let fs_namespaces = prepare_fork_fs_and_namespaces(parent, &config, &parent_cred)?;
    // Children take their numbers in the parent's `pid_ns_for_children` —
    // the namespace `setns(CLONE_NEWPID)` retargets and a plain fork
    // inherits, matching the setns(2) contract that only future children
    // move. With CLONE_NEWPID that slot IS the fresh child namespace
    // clone_for_child just created, so the leader reads 1 there plus a full
    // ancestor chain; the root allocator serves forks whose slot is still
    // the root namespace.
    let alloc_ns = fs_namespaces.nsproxy.pid_ns_for_children();
    let leader_task_number = if config.namespace_flags.contains(kns::NamespaceFlags::NEWPID) {
        kidentity::PidHandle::allocate_in(alloc_ns)?
    } else if alloc_ns.is_root() {
        kidentity::allocate_root_pid_handle()?
    } else {
        kidentity::PidHandle::allocate_in(alloc_ns)?
    };
    let process = parent.process().fork_with_tree_parent(
        leader_task_number.clone(),
        config.parent,
        config.exit_signal,
    )?;
    // CLONE_PARENT changes the tree parent, but the new mm (and therefore the
    // exec-time auxv) comes from the caller. Overwrite the tree-parent copy
    // with the actual runtime donor.
    process.set_saved_aux(parent.process().saved_aux().as_ref().clone());
    // Linux `copy_process()`: the process that receives number 1 in its
    // namespace becomes that namespace's child reaper (`is_child_reaper()` in
    // `kernel/fork.c`) — the fallback adoption target of `find_child_reaper`.
    // (No line number: it moves between kernel versions.)
    if leader_task_number.number_in(alloc_ns) == Some(1) {
        crate::process::exit::register_child_reaper(alloc_ns, &process);
    }
    let attached_process = AttachedForkProcess::new(process);

    let address_space = prepare_fork_address_space(parent, config.address_space)?;
    let signal_manager = match config.signal_actions {
        ForkSignalActions::Shared => parent.signal_manager().fork_shared()?,
        ForkSignalActions::Private => parent.signal_manager().fork_private()?,
        ForkSignalActions::Cleared => parent.signal_manager().fork_cleared()?,
    };
    let process_runtime = finish_fork_runtime(
        parent,
        attached_process.process().clone(),
        fs_namespaces.clone(),
        address_space,
        signal_manager,
    )?;
    let prepared = finish_thread(process_runtime, leader_task_number, fs_namespaces.user_ns)?;
    // Linux `timens_on_fork()`: the first task to enter a time namespace makes
    // its offsets permanent (`timens_commit()` freezes them). Freeze after the
    // child is fully prepared but before it can run, so every successful fork
    // leaves the active time namespace closed to further writes.
    fs_namespaces.nsproxy.time_ns().freeze_offsets();
    attached_process.commit();
    Ok(prepared)
}

fn prepare_fork_fs_and_namespaces(
    parent: &Arc<ProcessRuntime>,
    config: &ProcessForkConfig,
    parent_cred: &Arc<kcred::Cred>,
) -> KResult<ForkFsNamespaces> {
    let parent_fs_context = parent.fs_context().ok_or(KError::NoSuchProcess)?;
    let fs_context = if matches!(config.fs, ForkFs::Shared) {
        parent_fs_context
    } else {
        Arc::new(Mutex::new(parent_fs_context.lock().clone_for_process()))
    };

    let parent_nsproxy = parent.nsproxy().ok_or(KError::NoSuchProcess)?;
    // `CLONE_NEWCGROUP` roots the child's view at the cgroup the parent is
    // leaving, not at `config.target_cgroup` (the `CLONE_INTO_CGROUP`
    // destination the child is migrated to during publication).
    let current_cgroup = if config
        .namespace_flags
        .contains(kns::NamespaceFlags::NEWCGROUP)
    {
        let task = crate::scheduler::representative_task(&parent.process)?;
        Some(task.as_thread().cgroup().ok_or(KError::InvalidInput)?)
    } else {
        None
    };
    let nsproxy_result = if matches!(config.fs, ForkFs::Shared) {
        let fs = fs_context.lock();
        // Linux `current_chrooted()`: a chrooted creator cannot obtain a new
        // user namespace (and the capability reset that comes with it). Keep
        // the fs guard across namespace construction so a concurrent chroot
        // cannot invalidate the check.
        if config
            .namespace_flags
            .contains(kns::NamespaceFlags::NEWUSER)
            && !fs
                .root()
                .ptr_eq(&parent_nsproxy.mnt_ns().visible_root_path())
        {
            return Err(KError::OperationNotPermitted);
        }
        parent_nsproxy.clone_for_child(
            config.namespace_flags,
            NamespaceFsContext::Shared,
            parent_cred,
            current_cgroup.as_ref(),
        )
    } else {
        let mut fs = fs_context.lock();
        if config
            .namespace_flags
            .contains(kns::NamespaceFlags::NEWUSER)
            && !fs
                .root()
                .ptr_eq(&parent_nsproxy.mnt_ns().visible_root_path())
        {
            return Err(KError::OperationNotPermitted);
        }
        parent_nsproxy.clone_for_child(
            config.namespace_flags,
            NamespaceFsContext::Private(&mut fs),
            parent_cred,
            current_cgroup.as_ref(),
        )
    };
    let (nsproxy, user_ns) = nsproxy_result.map_err(|err| match err {
        kns::CloneNsError::InvalidFlagCombination => KError::InvalidInput,
        kns::CloneNsError::NotPermitted => KError::OperationNotPermitted,
        kns::CloneNsError::Mount(err) => err,
        kns::CloneNsError::NoSpace => KError::from(kerrno::LinuxError::ENOSPC),
    })?;

    Ok(ForkFsNamespaces {
        fs_context,
        nsproxy,
        user_ns,
    })
}

fn prepare_fork_address_space(
    parent: &Arc<ProcessRuntime>,
    mode: ForkAddressSpace,
) -> KResult<ForkAddressSpaceState> {
    let parent_mm_user = parent
        .runtime_state
        .clone_mm_user()
        .ok_or(KError::NoSuchProcess)?;
    let mm_user = if matches!(mode, ForkAddressSpace::Shared) {
        parent_mm_user
    } else {
        let mut aspace = parent_mm_user.address_space().lock();
        let address_space = aspace.try_clone()?;
        memspace::MmSpace::acquire_user(address_space).ok_or(KError::NoSuchProcess)?
    };

    Ok(ForkAddressSpaceState { mm_user })
}

fn finish_fork_runtime(
    parent: &Arc<ProcessRuntime>,
    process: Arc<Process>,
    fs_namespaces: ForkFsNamespaces,
    address_space: ForkAddressSpaceState,
    signal_manager: ProcessSignalManager,
) -> KResult<Arc<ProcessRuntime>> {
    let exec_metadata = parent.exec_metadata();
    let process_runtime = ProcessRuntime::new_with_nsproxy_and_mm_user(
        process,
        String::from(exec_metadata.exe_path()),
        exec_metadata.cmdline().clone(),
        address_space.mm_user,
        fs_namespaces.fs_context,
        signal_manager,
        ProcessRuntimeConfig::default(),
        fs_namespaces.nsproxy,
    )?;
    process_runtime
        .resources()
        .inherit_rlimits_from(parent.resources());
    process_runtime.set_oom_score_adj(parent.oom_score_adj());
    process_runtime.set_dumpable(parent.dumpable());
    process_runtime.set_heap_top(parent.heap_top());
    // Inherit the opened backing executable so `/proc/<pid>/exe` resolves in
    // forked children — runc/crun create their init via `fork` +
    // `execve("/proc/self/exe")`, which follows the magic link to this file.
    process_runtime.set_exec_metadata(
        String::from(exec_metadata.exe_path()),
        exec_metadata.cmdline().clone(),
        exec_metadata.exe_file(),
        (*exec_metadata.auxv()).clone(),
    );

    Ok(process_runtime)
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process identities, runtime capabilities and lifecycle publication.
//!
//! [`Process`] owns stable identity and parent/group/exit state; [`Thread`]
//! connects it to a task and process runtime. Clone owners start with
//! [`Thread::prepare_process_fork`] or [`Thread::prepare_thread_clone`], construct
//! the matching task, then [`publish_user_task`] and commit parent-side setup
//! before activation. [`process_exit`] and [`wait_reap`] coordinate teardown.
//! Scheduler/procfs callers use the corresponding semantic query modules.
//!
//! ## Staged publication example
//!
//! The caller supplies a current thread, validated fork policy and a user-entry
//! closure that runs the prepared image. After allocator/scheduler/MM setup:
//!
//! ```no_run
//! # fn prepare_child(
//! #     current: &kprocess::Thread,
//! #     config: kprocess::ProcessForkConfig,
//! #     entry: impl FnOnce() + Send + 'static,
//! # ) -> kerrno::KResult<ktask::KtaskRef> {
//! let entry = ktask::PreparedTaskEntry::new(entry)?;
//! let prepared = current.prepare_process_fork(config)?;
//! let page_table_root = prepared.page_table_root();
//! let (thread, identity) = prepared.into_parts();
//! let mut task = ktask::TaskInner::new_user(entry, "child".into(), identity, thread);
//! task.ctx_mut().set_page_table_root(page_table_root);
//! let published = kprocess::publish_user_task(task)?;
//! // Perform fallible parent-side writeback in this closure before activation.
//! let runnable = published.commit(|_task| Ok(()))?;
//! # Ok(runnable)
//! # }
//! ```
//!
//! ## Scheduler values
//!
//! A pure value example needs no initialized process runtime:
//!
//! ```
//! use kprocess::NiceValue;
//! let nice = NiceValue::new_clamped(-50);
//! assert_eq!(nice.as_i32(), -20);
//! assert_eq!(nice.proc_stat_priority(), 0);
//! ```

#![allow(
    clippy::expect_used,
    reason = "CG-021-no-panic-on-reachable-failure: case (b): legacy kprocess has 31 diagnostic \
              sites, too many to judge individually in this migration; new code remains reviewed"
)]
#![no_std]
#![warn(missing_docs)]

extern crate alloc;

unittest::path_mod_test!(
    /// Unit tests for kprocess
    mod tests, "../ut-tests/lib.rs"
);

/// Capability-target validation helpers.
pub mod capability;
mod cgroup;
mod credentials;
mod exit_hook;
/// Job-control query and mutation targets.
pub mod job_control;
mod lifecycle;
mod lookup;
/// PID-file-descriptor type and pidfd-related target resolution.
pub mod pidfd;
mod process;
mod process_domain;
/// Process and thread exit lifecycle owner operations.
pub mod process_exit;
mod process_files;
mod process_group;
mod process_runtime;
/// Process-directed signal delivery and target resolution.
pub mod process_signals;
/// `/proc` visibility and task lookup helpers.
pub mod procfs;
/// Ptrace-style cross-task access checks.
pub mod ptrace;
mod publication;
/// Resource-limit target resolution.
pub mod resource_limits;
/// Scheduler-facing task, process, and group resolution.
pub mod scheduler;
/// SELinux personality lifecycle hooks (permissive, feature-gated).
pub mod selinux_hooks;
mod session;
mod stat;
/// System-wide observable process/task views.
pub mod system_view;
mod thread;
mod timer_delivery;
/// Wait/reap helpers for process identity removal.
pub mod wait_reap;

#[macro_use]
extern crate klogger;

pub use cgroup::{
    cgroup_member_process_ids, current_cgroup, current_memcg, migrate_cgroup_process,
};
pub use credentials::{current_cred, current_real_cred};
pub use exit_hook::{ExitHook, notify_process_exit, register_exit_hook, unregister_exit_hook};
pub use kidentity::{PidHandle as PidIdentity, PidNamespace};
pub use pidfd::PidFd;
pub use posix_types::{Pid, Tid};
pub use process::{
    ExecFsGuard, LiveAddressSpace, Process, ProcessExecUpdate, ProcessExitPublication, init_proc,
};
pub use process_files::{close_fd_in_process, install_fd_in_process, lookup_fd_in_process};

/// Looks up a published task by its initial-namespace TID.
///
/// Subsystems that lend scheduling priority across threads (for example the
/// Android Binder driver's priority inheritance) use this to reach the target
/// task's nice value and run queue. Returns `NoSuchProcess` if the TID is not
/// live.
pub fn task_by_tid(tid: Tid) -> kerrno::KResult<ktask::KtaskRef> {
    lookup::task(tid)
}
pub use process_group::ProcessGroup;
pub(crate) use process_group::ProcessGroupMemberSlot;
pub use process_runtime::{
    ForkAddressSpace, ForkFdTable, ForkFs, ForkParent, ForkSignalActions, ProcessForkConfig,
    replace_current_address_space,
};
pub(crate) use process_runtime::{ProcessRuntime, fork_process_runtime};
pub use publication::PublishedUserTask;
pub use session::{ControllingTerminal, Session, SetTerminalResult};
pub use stat::TaskStat;
#[cfg(feature = "tee")]
pub use tee_task_iface::{TeeSessionCtxTrait, TeeTaCtx};
pub use thread::{
    AsThread, CurrentFiles, CurrentThread, NiceValue, PagefaultGuard, PreparedUserClone,
    REG_ORIG_RAX, REG_RIP, REG_RSP, SIGINFO_SLOTS, SchedulerParameters, SeccompContext, Thread,
    USER_REGS_SLOTS, current_files, current_fs_context, current_thread_cpu_clock,
    current_user_mm_id, current_user_pid, current_user_ppid, current_user_process,
    current_user_process_address_space, current_user_process_fs_context, current_user_thread,
    current_user_tid, try_current_user_ids, try_current_user_process, with_current_user_thread,
};
pub(crate) use thread::{PrevCputime, TaskCputime, ThreadGroupCputimer};
pub use timer_delivery::{
    dispatch_timer_delivery, init_timer_runtime, poll_cpu_timers_for, spawn_alarm_task,
};

/// Process dumpable value that denies unprivileged same-identity ptrace-style
/// access (Linux `SUID_DUMP_DISABLE`).
pub const DUMPABLE_DISABLED: i32 = 0;
/// Process dumpable value that permits it (Linux `SUID_DUMP_USER`).
pub const DUMPABLE_USER: i32 = 1;

pub(crate) fn allocate_thread_task_number(
    active_ns: &alloc::sync::Arc<kidentity::PidNamespace>,
) -> kerrno::KResult<alloc::sync::Arc<kidentity::PidHandle>> {
    kidentity::PidHandle::allocate_in(active_ns)
}

/// Runtime action requested by a syscall after handling a user trap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UserThreadRuntimeAction {
    /// Continue with the normal post-syscall signal check and syscall restart.
    #[default]
    Continue,
    /// Signal return already decided whether the interrupted syscall restarts.
    ///
    /// The caller still delivers signals that became pending while the handler
    /// ran. It must not apply `restart_syscall` to the restored context.
    SkipSyscallRestart,
}

/// Returns the current process umask.
///
/// # Panics
///
/// Panics outside a current user-thread runtime or after its filesystem
/// context/runtime has been detached.
pub fn current_umask() -> u32 {
    current_user_process()
        .umask()
        .expect("current user thread must still expose process umask")
}

/// Publishes and activates a fully constructed user task.
///
/// Publication completes before the task becomes runnable.
///
/// # Panics
///
/// Panics if publication fails or its task identity/runtime invariants do
/// not hold. Use `publish_user_task` to handle fallible publication.
pub fn start_user_task(task: ktask::TaskInner) -> ktask::KtaskRef {
    publish_user_task(task)
        .expect("user task publication must succeed")
        .activate()
}

/// Publishes a fully constructed user task without making it runnable yet.
///
/// The returned handle is visible to process/task lookups but must be
/// explicitly committed via [`PublishedUserTask::commit`], activated directly,
/// or aborted. Dropping the handle before activation rolls back publication.
///
/// # Errors
///
/// Returns an error when a prepared thread cannot be reconciled with its
/// process's current cgroup before publication.
///
/// # Panics
///
/// Panics if the task lacks a matching Thread/PidHandle identity or violates
/// publication-slot or unpublished-cgroup membership invariants.
pub fn publish_user_task(task: ktask::TaskInner) -> kerrno::KResult<PublishedUserTask> {
    publication::prepare_user_task(task).publish()
}

/// Publishes `task` after `init` runs on the still-private task.
///
/// `init` runs once the task is a [`ktask::KtaskRef`] and before it is
/// inserted into the TID table. The caller still exclusively owns it, so
/// `ktask::init_task_sched_attr` is valid. An `init` error does not publish
/// the task.
///
/// # Errors
///
/// Returns the error from `init`, or the [`publish_user_task`] cgroup error
/// when publication itself fails.
///
/// # Panics
///
/// Panics on the same identity and publication-slot invariants as
/// [`publish_user_task`].
pub fn publish_user_task_with(
    task: ktask::TaskInner,
    init: impl FnOnce(&ktask::KtaskRef) -> kerrno::KResult<()>,
) -> kerrno::KResult<PublishedUserTask> {
    let prepared = publication::prepare_user_task(task);
    init(prepared.task())?;
    prepared.publish()
}

/// Creates a published user process that has exited but is not yet reaped.
///
/// The returned process keeps its published identity and retained leader
/// credential, while its signal runtime is gone. Syscall layers that must
/// distinguish a waitable zombie from a reaped process use this fixture to
/// exercise their own entry point instead of the shared delivery helpers.
///
/// # Errors
///
/// Returns the same identity/page-table/thread preparation errors as a real
/// user fork.
///
/// # Panics
///
/// Panics if the synthetic single thread does not remove the last published
/// task, which would mean the fixture no longer models a zombie.
#[cfg(unittest)]
pub fn publish_test_zombie(pid: Pid) -> kerrno::KResult<alloc::sync::Arc<Process>> {
    // The synthetic thread must carry the group identity itself: `exit_thread`
    // retains the leader credential only for a task whose tid is the process
    // pid, and that credential is what authorizes a zombie.
    let task_number = kidentity::PidHandle::fixed_root(pid);
    let process =
        init_proc().fork_with_task_number(task_number.clone(), Some(ksignal::Signo::SIGCHLD));
    let mut aspace = memspace::MmSpace::new_user_empty()?;
    ksignal::map_signal_trampoline(&mut aspace)?;
    let thread = build_process_thread(
        process.clone(),
        task_number.clone(),
        alloc::string::String::from("[test-zombie]"),
        alloc::sync::Arc::new(alloc::vec::Vec::new()),
        alloc::sync::Arc::new(ksync::Mutex::new(aspace)),
        fs_context::copy_init_fs_struct(),
        ksignal::api::SignalActions::default(),
        kcred::initial_cred(),
    )?;
    let task = ktask::TaskInner::new_user(
        ktask::PreparedTaskEntry::new_nowait(|| {}).expect("test entry preparation"),
        alloc::string::String::from("test-zombie"),
        task_number,
        thread,
    );
    let task = publish_user_task(task)?.activate();
    let last = process.exit_thread(&task, 0, true);
    process.exit_with_publication(ProcessExitPublication::WaitableZombie);
    assert!(
        last,
        "the synthetic single thread must remove the last task"
    );
    Ok(process)
}

/// Builds a user thread bound to a freshly initialized process runtime.
///
/// Pass the returned thread to [`ktask::TaskInner::new_user`] so the task and
/// its runtime are constructed as one object.
/// `signal_actions` is an owned initial configuration; use the thread clone
/// preparation APIs to share an existing process's signal configuration.
///
/// # Execution context
/// Thread and signal-slot owners use KERNEL. Requires sleepable task context,
/// enabled IRQs/preemption, no non-sleepable RCU section, and no locks needed
/// by reclaim, IO or filesystem callbacks. Nested Arc/Vec allocations retain
/// their existing infallible behavior.
///
/// # Errors
/// Returns cgroup reservation/commit errors or NoMemory for either owner.
/// Failed preparation drops owned resources without publishing a runnable task.
#[expect(
    clippy::too_many_arguments,
    reason = "CG-024-lint-exceptions: clippy::too_many_arguments: Thread construction binds \
              process ownership, identity, kernel entry and user runtime state together"
)]
pub fn build_process_thread(
    process: alloc::sync::Arc<Process>,
    task_number: alloc::sync::Arc<kidentity::PidHandle>,
    exe_path: alloc::string::String,
    cmdline: alloc::sync::Arc<alloc::vec::Vec<alloc::string::String>>,
    address_space: alloc::sync::Arc<ksync::Mutex<memspace::MmSpace>>,
    fs_context: alloc::sync::Arc<ksync::Mutex<fs_context::FsStruct>>,
    signal_actions: ksignal::api::SignalActions,
    credentials: alloc::sync::Arc<kcred::Cred>,
) -> kerrno::KResult<kalloc_types::KBox<Thread>> {
    build_process_thread_with_config(
        process,
        task_number,
        exe_path,
        cmdline,
        address_space,
        fs_context,
        signal_actions,
        credentials,
        process_runtime::ProcessRuntimeConfig::default(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "CG-024-lint-exceptions: clippy::too_many_arguments: Thread construction binds \
              process ownership, identity, kernel entry and user runtime state together"
)]
pub(crate) fn build_process_thread_with_config(
    process: alloc::sync::Arc<Process>,
    task_number: alloc::sync::Arc<kidentity::PidHandle>,
    exe_path: alloc::string::String,
    cmdline: alloc::sync::Arc<alloc::vec::Vec<alloc::string::String>>,
    address_space: alloc::sync::Arc<ksync::Mutex<memspace::MmSpace>>,
    fs_context: alloc::sync::Arc<ksync::Mutex<fs_context::FsStruct>>,
    signal_actions: ksignal::api::SignalActions,
    credentials: alloc::sync::Arc<kcred::Cred>,
    config: process_runtime::ProcessRuntimeConfig,
) -> kerrno::KResult<kalloc_types::KBox<Thread>> {
    kcgroup::refresh_root_cpuset_universe();
    let runtime = ProcessRuntime::new(
        process.clone(),
        exe_path,
        cmdline,
        address_space,
        fs_context,
        signal_actions,
        config,
    )?;
    Thread::new(process, runtime, task_number, credentials)
}

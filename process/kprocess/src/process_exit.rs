// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::sync::Arc;

use ksignal::{ChildExitInfo, ChildExitSignalInfo, SigchldChildExitSignalInfo, Signo};
use ktask::KtaskRef;

use crate::{
    Process, ProcessExitPublication, process::exit::ReparentedZombie, process_signals, wait_reap,
};

/// Removes an exiting thread and reserves process cleanup for the last member.
///
/// Returns `true` only when this call removes the last published task. Membership
/// removal and the last-thread reservation are atomic under the membership lock;
/// the reservation rejects all later task publication into this process. Repeated
/// exit calls for an already removed task return `false`.
///
/// `task` must be the exiting current task, or a detached non-running task,
/// so its committed runtime cannot continue changing after the group handoff.
/// TID directory unpublish identity-checks its live publication slot. Its
/// global TID publication is retired before this function returns, while the
/// process identity remains available until later process completion and reap.
/// The caller that receives `true` performs explicit process cleanup stages and
/// calls [`complete_process_exit`] only after those stages have finished.
///
/// The thread captures its structural MM pin and scheduling metadata before
/// retirement. Finish all user-memory cleanup before this call; after it returns,
/// the exiting continuation must not access user memory or return to user mode.
/// The pin preserves the root until task destruction, not live user mappings.
/// Requires schedulable task context without spinlock, IRQ-disable or
/// preemption-disable guards. No caller-supplied callback runs during retirement.
pub fn finish_thread_exit(
    process: &Arc<Process>,
    task: &KtaskRef,
    exit_code: i32,
    record_status: bool,
) -> bool {
    crate::selinux_hooks::exit_thread(task.task_number().map_or(0, |h| h.root_nr()));
    process.exit_thread(task, exit_code, record_status)
}

/// Marks the process thread group as group-exited.
pub fn mark_group_exited(process: &Process) {
    process.group_exit();
}

/// Transitions the process into waitable zombie state and reparents surviving children.
pub fn finalize_process_exit(process: &Arc<Process>) {
    finalize_process_exit_with_publication(process, ProcessExitPublication::WaitableZombie);
}

/// Transitions the process into an exited state and reparents surviving children.
pub fn finalize_process_exit_with_publication(
    process: &Arc<Process>,
    publication: ProcessExitPublication,
) {
    // Subsystem per-process teardown (e.g. Binder) runs before mm/files retire,
    // while peers' address spaces are still observable. Hooks run without the
    // registry lock held; see exit_hook.rs.
    crate::exit_hook::notify_process_exit(process.pid());
    crate::selinux_hooks::exit_process(process.pid());
    process.exit_with_publication(publication);
}

/// Completes process exit after the last thread has finished runtime cleanup.
///
/// The caller must release process-owned mm, files, filesystem context, and
/// namespace capabilities before calling this function.
///
/// The parent wait event is the tail publication step: a parent woken by
/// `wait*()` should only observe a fully resolved child-exit state, either a
/// waitable zombie or an already-detached autoreaped child.
pub fn complete_process_exit(process: &Arc<Process>) -> bool {
    let transition =
        process.finish_exit_in_process_domain(ProcessExitPublication::WaitableZombie, |parent| {
            let siginfo = sigchld_child_exit_signal_info(process, parent);
            process_signals::prepare_child_exit_to_process_ref(parent, siginfo)
                .map(|delivery| {
                    let autoreap = delivery.should_autoreap();
                    (delivery, autoreap)
                })
                .inspect_err(|err| {
                    warn!(
                        "failed to prepare child-exit SIGCHLD for child {} parent {}: {err:?}",
                        process.pid(),
                        parent.pid()
                    );
                })
                .ok()
        });

    notify_reparented_zombies(&transition.reparented_zombies);
    if transition.autoreaped {
        wait_reap::reap_detached_process_identity(process);
    }

    let Some(parent) = transition.parent else {
        return false;
    };

    if let Some(delivery) = transition.prepared_sigchld {
        delivery.commit_and_interrupt();
    } else if let Some(signo) = transition.exit_signal
        && signo != Signo::SIGCHLD
        && let Err(err) = process_signals::send_to_process_ref(
            &parent,
            Some(child_exit_signal_info(process, &parent, signo).into_signal_info()),
        )
    {
        warn!(
            "failed to send child-exit signal {signo:?} for child {} parent {}: {err:?}",
            process.pid(),
            parent.pid()
        );
    }

    notify_child_exit(&parent);

    transition.autoreaped
}

/// Reports reparented zombie children to the parent that now owns them.
///
/// Linux `reparent_leader()` sets `p->exit_signal = SIGCHLD` and calls
/// `do_notify_parent()` for a zombie whose parent just changed, so the new
/// parent is told about the death it inherited; the wait-event wake alone
/// (`notify_child_exit`) does not reach a supervisor that only watches
/// `SIGCHLD`/`signalfd`. The immediate-reap half of `do_notify_parent` — a
/// parent ignoring `SIGCHLD` makes the zombie reap on the spot — is not
/// replicated: the zombie stays until it is waited for.
pub(crate) fn notify_reparented_zombies(zombies: &[ReparentedZombie]) {
    for ReparentedZombie { child, parent } in zombies {
        let siginfo = sigchld_child_exit_signal_info(child, parent);
        match process_signals::prepare_child_exit_to_process_ref(parent, siginfo) {
            Ok(delivery) => delivery.commit_and_interrupt(),
            Err(err) => warn!(
                "failed to notify new parent {} about reparented zombie {}: {err:?}",
                parent.pid(),
                child.pid()
            ),
        }
        notify_child_exit(parent);
    }
}

/// Wakes parent waiters after child-exit signal/autoreap handling is complete.
pub fn notify_child_exit(parent: &Process) {
    parent.notify_child_exit();
}

pub(crate) fn child_exit_signal_info(
    process: &Process,
    parent: &Process,
    signo: Signo,
) -> ChildExitSignalInfo {
    ChildExitSignalInfo::new(signo, child_exit_info(process, parent))
}

pub(crate) fn sigchld_child_exit_signal_info(
    process: &Process,
    parent: &Process,
) -> SigchldChildExitSignalInfo {
    ChildExitSignalInfo::new_sigchld(child_exit_info(process, parent))
}

fn child_exit_info(process: &Process, parent: &Process) -> ChildExitInfo {
    let (utime, stime) = process.process_cpu_times();
    let uid = process
        .credentials_snapshot()
        .map(|credentials| credentials.ruid())
        .unwrap_or(0);
    // si_pid is filled per the waiting parent's active PID namespace
    // (pid_nr_ns), keeping the SIGCHLD / signalfd -> wait -> kill round trip
    // in one number space; the child keeps its root number internally.
    let observer = parent.active_pid_namespace();
    let pid = process
        .number_in_namespace(&observer)
        .unwrap_or_else(|| process.pid());
    ChildExitInfo::from_wait_status(pid, uid, process.exit_code(), utime, stime)
}

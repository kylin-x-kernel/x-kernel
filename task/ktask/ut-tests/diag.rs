// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Wait-point and kernel-stack diagnostic queries (`ktask::diag`).

use alloc::sync::Arc;

use kcpu_id_map::KCpuMaskExt;
use unittest::{assert, assert_eq, def_test};

use crate::{KtaskRef, TaskInner, TaskState};

/// Prepares a worker pinned to the current CPU, so "blocked" observed from
/// this task also means "fully switched out on this CPU" (a stable stack).
fn prepare_pinned_worker(body: impl FnOnce() + Send + 'static) -> KtaskRef {
    let task = crate::prepare_task(TaskInner::new_pidless_kthread_with_entry(
        crate::PreparedTaskEntry::new_nowait(body).expect("test entry preparation"),
        "diag-test".into(),
        kbuild_config::TASK_STACK_SIZE,
    ));
    task.set_cpumask(crate::KCpuMask::one_shot_logical(
        khal::percpu::this_cpu_id(),
    ));
    task
}

fn wait_until_blocked(task: &KtaskRef) {
    // Bound the wait so a regression fails the test instead of hanging QEMU.
    for _ in 0..1_000_000 {
        let state = task.state();
        if state.is_blocked() {
            return;
        }
        core::assert!(state != TaskState::Exited, "diag worker exited early");
        crate::yield_now();
    }
    core::panic!("diag worker never reached a blocked state");
}

#[def_test]
fn kernel_backtrace_captures_the_current_task() {
    let current = crate::current().clone();
    let backtrace = crate::diag::kernel_backtrace(&current).expect("live stack capture");
    assert!(backtrace.frame_count() > 0);
}

#[def_test]
fn wchan_of_a_running_task_is_none() {
    let current = crate::current().clone();
    assert!(crate::diag::wchan(&current).is_none());
}

#[def_test]
fn blocked_task_reports_a_kernel_stack_and_wait_point() {
    let entered = Arc::new(kcompletion::Completion::new());
    let release = Arc::new(kcompletion::Completion::new());
    let worker = prepare_pinned_worker({
        let entered = entered.clone();
        let release = release.clone();
        move || {
            entered.complete_all();
            crate::completion::wait_for_completion(&release).expect("test completion wait");
        }
    });
    crate::activate_task(&worker);
    crate::completion::wait_for_completion(&entered).expect("worker startup handshake");
    wait_until_blocked(&worker);

    let backtrace = crate::diag::kernel_backtrace(&worker).expect("saved-stack capture");
    assert!(backtrace.frame_count() > 0);

    // With the compact symbol table present the wait point resolves to the
    // completion wait, never to the scheduler machinery below it. Without
    // the table the query degrades to None (procfs renders "0").
    if let Some(name) = crate::diag::wchan(&worker) {
        assert!(!name.contains("park_task"), "wchan leaked park frame: {name}");
        assert!(
            !name.contains("blocked_resched"),
            "wchan leaked scheduler frame: {name}"
        );
        assert!(!name.contains("switch_to"), "wchan leaked switch frame: {name}");
    }

    release.complete_all();
    assert_eq!(worker.join(), 0);
}

#[def_test]
fn syscall_site_records_and_clears_an_entry() {
    let site = crate::syscall_site::SyscallSite::new();
    assert!(site.snapshot().is_none());

    site.record(98, [1, 2, 3, 4, 5, 6], 0x7fff_ff00_0000, 0x4000_1000);
    let snapshot = site.snapshot().expect("active syscall record");
    assert_eq!(snapshot.sysno, 98);
    assert_eq!(snapshot.args, [1, 2, 3, 4, 5, 6]);
    assert_eq!(snapshot.sp, 0x7fff_ff00_0000);
    assert_eq!(snapshot.pc, 0x4000_1000);

    site.clear();
    assert!(site.snapshot().is_none());
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-task wait-point and kernel-stack diagnostics (procfs `wchan`/`stack`).
//!
//! Linux exposes the kernel wait point of a sleeping task through
//! `/proc/<pid>/task/<tid>/wchan` and its kernel stack through
//! `/proc/<pid>/stack`; debuggerd reads both when dumping a native backtrace.
//! This module provides the task-side queries behind those files:
//!
//! - [`kernel_backtrace`] unwinds the target's kernel stack. For the calling
//!   task it captures the live stack; for a task that has fully switched out
//!   it unwinds the saved context-switch frame, exactly like the snapshot
//!   dump path. A task running on another CPU has no stable stack to walk, so
//!   the query returns `None` instead of racing its execution.
//! - [`wchan`] resolves the innermost non-scheduler frame of a blocked task
//!   to a kernel symbol name, matching Linux `get_wchan()` semantics (the
//!   scheduler machinery between the wait site and the switch is skipped).
//!
//! Symbol names come from the compact embedded symbol table
//! ([`backtrace::lookup_symbol`]); without it the queries degrade to "no
//! symbol" rather than failing.

use alloc::string::String;

use crate::KtaskRef;

unittest::path_mod_test!(tests, "../ut-tests/diag.rs");

/// Fragments identifying scheduler context-switch machinery on a blocked
/// task's stack. Linux `get_wchan()` skips `__schedule`/`schedule` frames the
/// same way so the reported name is the wait site (futex, epoll, ...), not
/// the switch itself. Matched against demangled names, so both plain asm
/// symbols (`context_switch`) and Rust paths (`ktask::park::park_task`) work.
const SCHEDULER_FRAME_MARKERS: [&str; 6] = [
    "context_switch",
    "switch_to",
    "blocked_resched",
    "park_task",
    "::resched",
    "schedule_tail",
];

/// Returns whether the target's saved context is stable for unwinding.
///
/// Mirrors the snapshot dump guard: a running task, or one still marked
/// `on_cpu` mid-switch, may be mutating its own stack right now.
fn has_stable_saved_context(task: &KtaskRef) -> bool {
    let inner = task.inner();
    if inner.is_running() {
        return false;
    }

    #[cfg(feature = "smp")]
    if inner.on_cpu() {
        return false;
    }

    #[cfg(not(feature = "smp"))]
    if crate::current_may_uninit().is_some_and(|curr| curr.ptr_eq(task)) {
        return false;
    }

    true
}

/// Unwinds the saved context-switch frame of a switched-out task.
#[cfg(target_arch = "x86_64")]
fn capture_saved(task: &KtaskRef) -> Option<backtrace::Backtrace> {
    let (fp, ip) = task.inner().ctx().backtrace_frame()?;
    Some(backtrace::Backtrace::capture_trap(fp, ip, 0))
}

/// Unwinds the saved context-switch frame of a switched-out task.
#[cfg(target_arch = "aarch64")]
fn capture_saved(task: &KtaskRef) -> Option<backtrace::Backtrace> {
    let ctx = task.inner().ctx();
    Some(backtrace::Backtrace::capture_trap(
        ctx.r29 as usize,
        ctx.lr as usize,
        ctx.lr as usize,
    ))
}

/// Architectures without a saved-frame unwinder report no kernel stack.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn capture_saved(_task: &KtaskRef) -> Option<backtrace::Backtrace> {
    None
}

/// Captures the target task's kernel stack backtrace.
///
/// - Calling task: the live stack (the procfs read frames themselves appear,
///   as they do in Linux's own `/proc/self/stack`).
/// - Fully switched-out task: the saved context-switch frame chain.
/// - Task running on another CPU (or mid-switch): `None`; its stack is not
///   stable enough to walk without stopping it.
///
/// Returns `None` on architectures without frame-pointer unwinding support.
pub fn kernel_backtrace(task: &KtaskRef) -> Option<backtrace::Backtrace> {
    if crate::current_may_uninit().is_some_and(|curr| curr.ptr_eq(task)) {
        return Some(backtrace::Backtrace::capture());
    }
    if !has_stable_saved_context(task) {
        return None;
    }
    capture_saved(task)
}

/// Returns the kernel wait-point symbol name of a blocked task.
///
/// Matches Linux `/proc/<tid>/wchan` semantics: `None` (rendered as `0` by
/// procfs) when the task is not blocked, when no stable saved stack exists,
/// or when no frame resolves to a non-scheduler symbol. The returned name is
/// demangled; allocation means this is for sleepable diagnostic context only.
pub fn wchan(task: &KtaskRef) -> Option<String> {
    if !task.inner().state().is_blocked() {
        return None;
    }
    if !has_stable_saved_context(task) {
        return None;
    }
    let backtrace = capture_saved(task)?;
    for frame in backtrace.raw_frames()? {
        let Some(symbol) = backtrace::lookup_symbol(frame.adjust_ip()) else {
            // Unsymbolicated glue (asm entry, stripped blob): keep walking
            // outward instead of reporting a raw address as a wait point.
            continue;
        };
        let name = symbol.demangled_name();
        if SCHEDULER_FRAME_MARKERS
            .iter()
            .any(|marker| name.contains(marker))
        {
            continue;
        }
        return Some(name);
    }
    None
}

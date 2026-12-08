// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux personality lifecycle hooks (permissive milestone).
//!
//! These are the call sites `aosp/kselinux/WIRING.md` §3 asks `kprocess` to
//! make. With the `aosp-selinux` feature off they compile to no-ops, so the
//! process lifecycle carries no SELinux cost in non-Android configurations.
//!
//! Contexts live in the `kselinux` side tables keyed by PID/TID for this
//! milestone; the exit hooks below retire them so a reused id never inherits a
//! stale context. Embedding `ProcSec`/`ThreadSec` into `Cred`/`Task` is the
//! production migration noted in WIRING.md.

/// The context the first-stage init process starts with.
#[cfg(feature = "aosp-selinux")]
const INIT_CONTEXT: &str = "u:r:kernel:s0";

/// Registers the initial process and its leader thread.
#[inline]
pub fn init_process(pid: u32) {
    #[cfg(feature = "aosp-selinux")]
    {
        kselinux::init_process(pid, INIT_CONTEXT, INIT_CONTEXT);
        kselinux::init_thread(pid);
    }
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = pid;
}

/// Copies a parent's process context to a forked child and registers the
/// child's leader thread.
#[inline]
pub fn fork_process(parent: u32, child: u32) {
    #[cfg(feature = "aosp-selinux")]
    {
        kselinux::fork_process(parent, child);
        kselinux::init_thread(child);
    }
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = (parent, child);
}

/// Copies a parent thread's creation attributes to a cloned thread.
#[inline]
pub fn fork_thread(parent: u32, child: u32) {
    #[cfg(feature = "aosp-selinux")]
    kselinux::fork_thread(parent, child);
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = (parent, child);
}

/// Registers a newly published thread.
#[inline]
pub fn init_thread(tid: u32) {
    #[cfg(feature = "aosp-selinux")]
    kselinux::init_thread(tid);
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = tid;
}

/// Retires a process's context on exit.
#[inline]
pub fn exit_process(pid: u32) {
    #[cfg(feature = "aosp-selinux")]
    kselinux::exit_process(pid);
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = pid;
}

/// Retires a thread's context on exit.
#[inline]
pub fn exit_thread(tid: u32) {
    #[cfg(feature = "aosp-selinux")]
    kselinux::exit_thread(tid);
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = tid;
}

/// Applies an execve's domain transition. `file_ctx` is the executable's
/// `security.selinux` label (or the unlabeled context when absent). Returns the
/// new current SID, or `0` when the personality is disabled.
#[inline]
pub fn exec_transition(pid: u32, tid: u32, file_ctx: &str) -> u32 {
    #[cfg(feature = "aosp-selinux")]
    {
        kselinux::exec_transition(pid, tid, file_ctx)
    }
    #[cfg(not(feature = "aosp-selinux"))]
    {
        let _ = (pid, tid, file_ctx);
        0
    }
}

/// Applies an execve's domain transition from the executable's raw
/// `security.selinux` xattr value (`None` when absent). The label is resolved
/// by the personality (`file_context`), so the exec path only supplies bytes.
/// Returns the new current SID, or `0` when the personality is disabled.
#[inline]
pub fn exec_transition_from_xattr(pid: u32, tid: u32, xattr: Option<&[u8]>) -> u32 {
    #[cfg(feature = "aosp-selinux")]
    {
        let file_ctx = kselinux::file_context(xattr);
        kselinux::exec_transition(pid, tid, &file_ctx)
    }
    #[cfg(not(feature = "aosp-selinux"))]
    {
        let _ = (pid, tid, xattr);
        0
    }
}

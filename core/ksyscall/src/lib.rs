// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Syscall adapter crate.
//!
//! `ksyscall` owns syscall number dispatch, Linux ABI decoding, user-pointer
//! marshalling, and routing to the real resource owners. It does not own the
//! long-lived state machines behind those syscalls.

#![no_std]
#![allow(
    clippy::unwrap_used,
    reason = "CG-021-no-panic-on-reachable-failure: case (b): 69 legacy diagnostic sites need \
              individual failure-contract review; new code remains subject to the \
              no-legitimate-failure-panic rule"
)]

#[macro_use]
extern crate klogger;

extern crate alloc;

mod arch;
mod cpuset;
mod dispatch;
mod g42cap;
mod g50loop;
mod g57cap;
mod io_mpx;
mod ipc;
#[cfg(feature = "memtrace")]
mod memtrace;
mod mm;
mod notify;
mod sync;
mod sys;
mod task;
mod time;
mod tombcap;
mod vfs;

pub use dispatch::handle_syscall;
pub use ktty::terminal;
pub use posix_fs::file;
pub use sys::sys_getrandom;
#[cfg(feature = "tee")]
pub use tee_kernel::tee;

/// Gated diagnostic (`xkernel.nftrace=1`): log a failed `execve` path lookup so
/// an iptables/netutils-wrapper `exit 127` (command not found) can be matched to
/// the exact path and errno. Zero hot-path cost beyond one relaxed load when off.
pub(crate) fn nftrace_exec_fail(path: &str, err: &kerrno::KError) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static CHECKED: AtomicBool = AtomicBool::new(false);
    static ON: AtomicBool = AtomicBool::new(false);
    if !CHECKED.load(Ordering::Relaxed) {
        let on = khal::firmware::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.nftrace=1");
        ON.store(on, Ordering::Relaxed);
        CHECKED.store(true, Ordering::Relaxed);
    }
    if ON.load(Ordering::Relaxed) {
        warn!("NFTRACE execve FAIL path={path:?} err={err:?}");
    }
}

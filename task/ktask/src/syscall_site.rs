// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-task current-syscall record for `/proc/<tid>/syscall`.
//!
//! Linux reports the syscall number, arguments, user stack pointer and user
//! program counter of a task stopped inside a syscall. X-Kernel has no
//! per-task pt_regs pointer, so the syscall layer records the entry site here
//! ([`SyscallSite::record`]) and clears it on return ([`SyscallSite::clear`]).
//!
//! Only the owning task writes its own record; other CPUs sample it with
//! [`SyscallSite::snapshot`]. Publication is a Release store of the syscall
//! number paired with an Acquire load, so a reader that sees an active number
//! observes at least the arguments of that entry. The record is a diagnostic
//! sample, not a synchronized snapshot: a task that enters its next syscall
//! while a reader is sampling may mix fields of two consecutive calls, the
//! same best-effort contract Linux's unlocked `task_current_syscall` walk
//! has. All fields are plain relaxed atomics (no lock, no fence on x86), so
//! the syscall-path cost is a handful of ordinary stores.

use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Sentinel syscall number meaning "not inside a syscall".
const NO_SYSCALL: i64 = -1;

/// A sampled syscall entry site.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyscallSiteSnapshot {
    /// Linux syscall number.
    pub sysno: u32,
    /// The six syscall arguments in ABI order.
    pub args: [u64; 6],
    /// User stack pointer at syscall entry.
    pub sp: u64,
    /// User program counter at syscall entry.
    pub pc: u64,
}

/// The current-syscall record owned by one task.
///
/// Written only by the owning task on its syscall path; see the module docs
/// for the publication and best-effort sampling contract.
#[derive(Debug)]
pub struct SyscallSite {
    sysno: AtomicI64,
    args: [AtomicU64; 6],
    sp: AtomicU64,
    pc: AtomicU64,
}

impl SyscallSite {
    /// Creates an inactive record.
    pub const fn new() -> Self {
        Self {
            sysno: AtomicI64::new(NO_SYSCALL),
            args: [const { AtomicU64::new(0) }; 6],
            sp: AtomicU64::new(0),
            pc: AtomicU64::new(0),
        }
    }

    /// Records a syscall entry. Call only from the owning task.
    pub fn record(&self, sysno: u32, args: [u64; 6], sp: u64, pc: u64) {
        for (slot, arg) in self.args.iter().zip(args) {
            slot.store(arg, Ordering::Relaxed);
        }
        self.sp.store(sp, Ordering::Relaxed);
        self.pc.store(pc, Ordering::Relaxed);
        // Publish the payload above before the number becomes visible.
        self.sysno.store(i64::from(sysno), Ordering::Release);
    }

    /// Marks the task as no longer inside a syscall. Call only from the
    /// owning task.
    pub fn clear(&self) {
        self.sysno.store(NO_SYSCALL, Ordering::Release);
    }

    /// Samples the record; `None` when the task is not inside a syscall.
    pub fn snapshot(&self) -> Option<SyscallSiteSnapshot> {
        let sysno = self.sysno.load(Ordering::Acquire);
        if sysno < 0 {
            return None;
        }
        Some(SyscallSiteSnapshot {
            sysno: sysno as u32,
            args: core::array::from_fn(|i| self.args[i].load(Ordering::Relaxed)),
            sp: self.sp.load(Ordering::Relaxed),
            pc: self.pc.load(Ordering::Relaxed),
        })
    }
}

impl Default for SyscallSite {
    fn default() -> Self {
        Self::new()
    }
}

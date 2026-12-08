// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-thread ptrace stop-state snapshot.
//!
//! Android's `crash_dump64` attaches to a crashing thread with `ptrace(2)` and
//! reads its register set (`PTRACE_GETREGS`) and memory (`PTRACE_PEEKDATA`) to
//! build a tombstone. A thread that is blocked in the kernel (the crashing
//! thread waits for `crash_dump64` after raising the fatal signal) cannot expose
//! a live `UserContext`; the kernel therefore publishes a snapshot of the user
//! registers captured at the trap that led to the block, plus the stopping
//! signal's `siginfo`. The snapshot is written by the user-return runtime
//! ([`crate::Thread::publish_ptrace_regs`]) and read by the ptrace syscall.
//!
//! The register layout matches the Linux x86_64 `struct user_regs_struct`
//! (27 `u64` slots); the signal-info layout matches `siginfo_t` padded to
//! 128 bytes. Both are stored as plain `u64` arrays so this crate stays free of
//! architecture-specific register types.

use alloc::sync::Arc;

use kpoll::PollSet;
use kspin::SpinNoIrq;

/// Number of `u64` slots in the Linux x86_64 `struct user_regs_struct`.
pub const USER_REGS_SLOTS: usize = 27;

/// Number of `u64` slots covering a 128-byte `siginfo_t`.
pub const SIGINFO_SLOTS: usize = 16;

/// Index of `rip` within [`USER_REGS_SLOTS`] (Linux `user_regs_struct`).
pub const REG_RIP: usize = 16;
/// Index of `rsp` within [`USER_REGS_SLOTS`] (Linux `user_regs_struct`).
pub const REG_RSP: usize = 19;
/// Index of `orig_rax` within [`USER_REGS_SLOTS`] (Linux `user_regs_struct`).
pub const REG_ORIG_RAX: usize = 15;

/// Snapshot of a thread's ptrace-visible stop state.
///
/// `regs_valid`/`siginfo_valid` gate whether the corresponding array has been
/// published; a freshly created thread has neither until its first trap.
#[derive(Clone, Copy)]
struct PtraceSnapshot {
    regs: [u64; USER_REGS_SLOTS],
    regs_valid: bool,
    siginfo: [u64; SIGINFO_SLOTS],
    siginfo_valid: bool,
    tracer: u32,
    /// Signal number that stopped this tracee (0 = not ptrace-stopped). A
    /// ptrace-attached tracee that receives a fatal signal records it here and
    /// blocks until the tracer resumes it, instead of terminating.
    stop_signal: i32,
}

impl Default for PtraceSnapshot {
    fn default() -> Self {
        Self {
            regs: [0; USER_REGS_SLOTS],
            regs_valid: false,
            siginfo: [0; SIGINFO_SLOTS],
            siginfo_valid: false,
            tracer: 0,
            stop_signal: 0,
        }
    }
}

/// Thread-owned ptrace stop-state cell.
pub(crate) struct PtraceState {
    snapshot: SpinNoIrq<PtraceSnapshot>,
    /// Fired by `PTRACE_CONT`/`PTRACE_DETACH` to wake a tracee blocked in a
    /// ptrace signal-stop. A tracee registers on it before blocking.
    resume_event: Arc<PollSet>,
}

impl PtraceState {
    /// Creates an empty (unpublished, untraced) stop-state cell.
    pub(crate) fn new() -> Self {
        Self {
            snapshot: SpinNoIrq::new(PtraceSnapshot::default()),
            resume_event: Arc::new(PollSet::new()),
        }
    }

    /// Publishes the user register snapshot captured at a trap.
    pub(crate) fn publish_regs(&self, regs: [u64; USER_REGS_SLOTS]) {
        let mut guard = self.snapshot.lock();
        guard.regs = regs;
        guard.regs_valid = true;
    }

    /// Publishes the stopping signal's `siginfo` (128-byte payload).
    pub(crate) fn publish_siginfo(&self, siginfo: [u64; SIGINFO_SLOTS]) {
        let mut guard = self.snapshot.lock();
        guard.siginfo = siginfo;
        guard.siginfo_valid = true;
    }

    /// Returns the published register snapshot, if any.
    pub(crate) fn regs(&self) -> Option<[u64; USER_REGS_SLOTS]> {
        let guard = self.snapshot.lock();
        guard.regs_valid.then_some(guard.regs)
    }

    /// Returns the published signal-info payload, if any.
    pub(crate) fn siginfo(&self) -> Option<[u64; SIGINFO_SLOTS]> {
        let guard = self.snapshot.lock();
        guard.siginfo_valid.then_some(guard.siginfo)
    }

    /// Records `tracer` as the attaching thread (0 clears the attachment).
    pub(crate) fn set_tracer(&self, tracer: u32) {
        self.snapshot.lock().tracer = tracer;
    }

    /// Returns the attaching thread's TID, or 0 when untraced.
    pub(crate) fn tracer(&self) -> u32 {
        self.snapshot.lock().tracer
    }

    /// Records a ptrace signal-stop by `signo` (the tracee then blocks until the
    /// tracer resumes it).
    pub(crate) fn set_stop_signal(&self, signo: i32) {
        self.snapshot.lock().stop_signal = signo;
    }

    /// Returns the stopping signal number, or 0 when not ptrace-stopped.
    pub(crate) fn stop_signal(&self) -> i32 {
        self.snapshot.lock().stop_signal
    }

    /// Clears the ptrace signal-stop (the tracer resumed the tracee).
    pub(crate) fn clear_stop_signal(&self) {
        self.snapshot.lock().stop_signal = 0;
    }

    /// Returns the resume event a blocked tracee registers on.
    pub(crate) fn resume_event(&self) -> &Arc<PollSet> {
        &self.resume_event
    }

    /// Wakes a tracee blocked in a ptrace signal-stop.
    pub(crate) fn wake_resume(&self) {
        self.resume_event.wake();
    }
}

impl Default for PtraceState {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/ptrace_state.rs");

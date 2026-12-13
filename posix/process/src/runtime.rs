// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! User-thread runtime helpers used by process-related syscalls.

use alloc::{sync::Arc, vec::Vec};
use core::ffi::c_long;

use bytemuck::AnyBitPattern;
use kalloc_types::KBox;
use kerrno::{KError, KResult, LinuxError};
use khal::uspace::{ExceptionKind, ReturnReason, UserContext};
use kidentity::PidHandle;
use kprocess::{
    AsThread, Pid, Thread, Tid, UserThreadRuntimeAction, current_user_process_address_space,
    current_user_thread, poll_cpu_timers_for, process_exit, process_signals, scheduler,
};
use ksignal::{SignalInfo, SignalOsAction, SignalSet, Signo};
use ktask::{PreparedTaskEntry, TaskInner, current};
use kuaccess::{atomic_cmpxchg_u32, atomic_load_u32};
use linux_raw_sys::general::{
    BUS_ADRERR, FUTEX_OWNER_DIED, FUTEX_TID_MASK, FUTEX_WAITERS, ROBUST_LIST_LIMIT, SEGV_ACCERR,
    SEGV_MAPERR, SS_ONSTACK,
};
use linux_sysno::Sysno;
use memspace::PageFaultOutcome;
use osvm::VirtPtr;
use posix_ipc::SHM_MANAGER;

/// Prepares a consuming user entry before process/thread creation starts.
///
/// Requires sleepable task context without locks needed by reclaim, I/O or
/// filesystem callbacks. KERNEL callback allocation may return NoMemory; no
/// child identity, parent link or thread slot has to be published by this API.
/// Captures are dropped on error without running the user loop.
pub fn prepare_user_entry(
    uctx: UserContext,
    set_child_tid: usize,
    dispatch_syscall: impl FnMut(&mut UserContext, &kprocess::Thread) -> UserThreadRuntimeAction
    + Send
    + 'static,
) -> KResult<PreparedTaskEntry> {
    #[cfg(target_arch = "x86_64")]
    let inherited = uctx.save_user_restorable();
    PreparedTaskEntry::new(move || {
        #[cfg(target_arch = "x86_64")]
        let uctx = {
            let mut uctx = uctx;
            uctx.restore_user_restorable(inherited);
            uctx
        };
        run_user_thread_loop(uctx, set_child_tid, dispatch_syscall);
    })
}

/// Constructs an unpublished user task with an already prepared entry.
///
/// `task_number` must identify the supplied `thread`; `entry` must describe its
/// prepared image. A nonzero child-TID writeback address stored in the entry
/// is consumed on first execution. Publish and activate the returned task
/// through `kprocess::publish_user_task` after completing parent-side setup.
/// The entry's syscall dispatcher runs in the task's process context.
/// Both the prepared entry and thread owner pass to the task without reallocation.
/// Requires task context; runtime destruction must be valid on cancellation.
/// Other task-construction allocations retain their existing infallible behavior.
///
/// See the complete identity, runtime and publication sequence in
/// [`spawn_init_process`](crate::spawn_init_process).
pub fn new_user_task(
    name: &str,
    entry: PreparedTaskEntry,
    task_number: Arc<PidHandle>,
    thread: KBox<Thread>,
) -> TaskInner {
    TaskInner::new_user(entry, name.into(), task_number, thread)
}

/// Cached cmdline value for the G43 child-side settle (`xkernel.g43childsettle_us=N`).
/// Returns the child first-return settle sleep in microseconds (0 = off).
fn g43_child_settle_us() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static VAL: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = VAL.load(Ordering::Relaxed);
    if cached != u64::MAX {
        return cached;
    }
    let parsed = khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .filter_map(|a| a.strip_prefix("xkernel.g43childsettle_us="))
        .next_back()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    VAL.store(parsed, Ordering::Relaxed);
    parsed
}

/// Cached cmdline gate for the G43 exit-side settle (`xkernel.g43exitsettle_us=N`).
/// An exiting thread wakes join/robust-futex waiters but never returns to user
/// space, so the post-FUTEX_WAKE settle never runs for it; the woken waiter
/// (e.g. system_server main joining package-parsing threads) can resume into
/// its ART suspended->runnable transition window before the mutator lock is
/// re-acquired. Yielding + sleeping here (cheap: the thread is dying anyway)
/// gives the woken waiter time to complete RegisterAsLocked. Default 0 = off.
fn g43_exit_settle_us() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static VAL: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = VAL.load(Ordering::Relaxed);
    if cached != u64::MAX {
        return cached;
    }
    let parsed = khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .filter_map(|a| a.strip_prefix("xkernel.g43exitsettle_us="))
        .next_back()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    VAL.store(parsed, Ordering::Relaxed);
    parsed
}

/// G43 exit-side settle: yield + sleep so a waiter woken by this thread's exit
/// completes its ART mutator re-acquisition before resuming Java. No-op when
/// `xkernel.g43exitsettle_us=0` (default).
fn g43_exit_settle() {
    let settle_us = g43_exit_settle_us();
    if settle_us > 0 {
        ktask::yield_now();
        ktask::sleep(ktime_types::TimeSpan::from_micros(settle_us));
    }
}

/// Cached cmdline gate for publishing ptrace register snapshots
/// (`xkernel.ptrace_regs=1`). Default off: a user thread that never enters the
/// kernel under ptrace pays nothing. When on, each trap publishes the user
/// register set so `crash_dump64` can read it with `PTRACE_GETREGS` while the
/// crashing thread waits blocked in the kernel.
#[cfg(target_arch = "x86_64")]
fn ptrace_regs_enabled() -> bool {
    use core::sync::atomic::{AtomicBool, Ordering};
    static VAL: AtomicBool = AtomicBool::new(false);
    static INIT: AtomicBool = AtomicBool::new(false);
    if !INIT.load(Ordering::Relaxed) {
        let on = khal::firmware::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|a| a == "xkernel.ptrace_regs=1");
        VAL.store(on, Ordering::Relaxed);
        INIT.store(true, Ordering::Relaxed);
    }
    VAL.load(Ordering::Relaxed)
}

/// Publishes the current trap's user registers as the thread's ptrace snapshot.
///
/// Slot order matches the Linux x86_64 `struct user_regs_struct`. No-op unless
/// `xkernel.ptrace_regs=1` (ptrace tombstones) or `xkernel.snaponly=1` (G56
/// owner-stack probe) is set, keeping the user-return hot path free of the
/// snapshot copy in normal boots. The snapshot is retained while the thread is
/// blocked, so its RSP names the user stack at the blocking syscall entry.
#[cfg(target_arch = "x86_64")]
fn publish_ptrace_snapshot(thr: &kprocess::Thread, uctx: &UserContext) {
    // The G56 snaponly owner-stack probe (`dump_one_userstack`) reads each
    // blocked thread's user RSP from this retained snapshot. Publish under
    // `xkernel.snaponly=1` as well as the ptrace tombstone gate: the probe sets
    // snaponly without `xkernel.ptrace_regs=1`, and a blocked thread's last trap
    // is its blocking syscall entry, so the snapshot RSP is exactly the user
    // stack to scan. Without this the snapshot stayed unpublished and every
    // owner-stack dump returned false (0 lines) while the snaponly-gated
    // FS_BASE map still resolved (artthread ok).
    if !ptrace_regs_enabled() && !g43_snaponly_on() {
        return;
    }
    let mut regs = [0_u64; kprocess::USER_REGS_SLOTS];
    regs[0] = uctx.r15;
    regs[1] = uctx.r14;
    regs[2] = uctx.r13;
    regs[3] = uctx.r12;
    regs[4] = uctx.rbp;
    regs[5] = uctx.rbx;
    regs[6] = uctx.r11;
    regs[7] = uctx.r10;
    regs[8] = uctx.r9;
    regs[9] = uctx.r8;
    regs[10] = uctx.rax;
    regs[11] = uctx.rcx;
    regs[12] = uctx.rdx;
    regs[13] = uctx.rsi;
    regs[14] = uctx.rdi;
    regs[kprocess::REG_ORIG_RAX] = uctx.orig_rax;
    regs[kprocess::REG_RIP] = uctx.rip;
    regs[17] = uctx.cs;
    regs[18] = uctx.rflags;
    regs[kprocess::REG_RSP] = uctx.rsp;
    regs[20] = uctx.ss;
    regs[21] = uctx.fs_base;
    regs[22] = uctx.gs_base;
    thr.publish_ptrace_regs(regs);
}

/// Non-x86_64 architectures do not publish an x86_64 register snapshot.
#[cfg(not(target_arch = "x86_64"))]
fn publish_ptrace_snapshot(_thr: &kprocess::Thread, _uctx: &UserContext) {}

/// Runs the current task as a user thread until the process exits.
#[expect(
    clippy::too_many_lines,
    reason = "CG-024-lint-exceptions: the user-return loop aggregates the G43 \
              trap/signal/ptrace-stop diagnostic and dispatch flow in one gated runtime path"
)]
pub(crate) fn run_user_thread_loop(
    mut uctx: UserContext,
    set_child_tid: usize,
    mut dispatch_syscall: impl FnMut(&mut UserContext, &kprocess::Thread) -> UserThreadRuntimeAction,
) {
    let curr = current();
    let thr = current_user_thread();

    if let Some(tid) = (set_child_tid as *mut Pid).check_non_null() {
        // The child is already published; a failed TID writeback must not prevent it running.
        let _ = posix_types::UserPtr::from(tid).write_vm(thr.tid());
        // G43 child-side settle (`xkernel.g43childsettle_us=N`): a freshly cloned
        // child yields + sleeps before its first user return so the forking
        // parent completes its ART suspended->runnable transition (state CAS
        // precedes mutator SharedLock/RegisterAsLocked) before the child runs.
        // Complements the parent-side clone settle; default 0 = off.
        let child_settle_us = g43_child_settle_us();
        if child_settle_us > 0 {
            ktask::yield_now();
            ktask::sleep(ktime_types::TimeSpan::from_micros(child_settle_us));
        }
    }

    info!("Enter user space: ip={:#x}, sp={:#x}", uctx.ip(), uctx.sp());

    while !thr.is_exiting() {
        // Syscall and signal handling have released their scoped kernel guards.
        // Never block inside the IRQ-off architecture transfer callbacks.
        let _ = ktask::freezer::checkpoint();
        #[cfg(target_arch = "x86_64")]
        let g43_entry_rip = uctx.ip();
        let reason = uctx.run(
            || {
                // SAFETY: UserContext masks IRQs and performs only audited
                // RCU-free architecture transfer after this callback. The loop
                // holds no RCU scope; task/thread references have independent ownership.
                unsafe { krcu::enter_user_quiescent() };
            },
            || {
                // SAFETY: UserContext restores kernel context on the same CPU
                // with IRQs masked, before dispatching any returned trap. Restore
                // watching before dispatching the trap.
                unsafe { krcu::exit_user_quiescent() };
            },
        );
        #[cfg(target_arch = "x86_64")]
        g43_record_entry(thr.tid(), g43_entry_rip as u64, &reason);
        #[cfg(target_arch = "x86_64")]
        if g43_snaponly_on() {
            // Reliable persistent TLS base from the kernel-owned UserContext field
            // (not a sampled rdmsr): stable for idle threads, no timing perturbation.
            crate::g43inv::record_fs_base(thr.tid(), uctx.fs_base);
        }
        // Publish the trap's user registers for a ptrace tracer (crash_dump64)
        // before the thread blocks in syscall/signal handling. Gated off by
        // default; see `publish_ptrace_snapshot`.
        publish_ptrace_snapshot(&thr, &uctx);
        let mut runtime_action = UserThreadRuntimeAction::Continue;

        match reason {
            ReturnReason::Syscall => {
                uctx.save_syscall_args();
                runtime_action = dispatch_syscall(&mut uctx, &thr);
            }
            ReturnReason::PageFault(addr, flags) => {
                g52_early_fs_check(&uctx, thr.tid(), addr.as_usize());
                let address_space = thr
                    .process()
                    .address_space()
                    .expect("current user thread must still expose process address space");
                let outcome = address_space.resolve_page_fault(addr, flags);
                #[cfg(target_arch = "x86_64")]
                g43_record_fault(
                    thr.tid(),
                    g43_entry_rip as u64,
                    addr.as_usize() as u64,
                    &outcome,
                );
                if outcome.is_retryable() {
                    if retryable_fault_continues(
                        &thr,
                        uctx.sp(),
                        flags.contains(khal::paging::MappingFlags::WRITE),
                    ) {
                        continue;
                    }
                } else if outcome == PageFaultOutcome::OutOfMemory {
                    kill_current_process_for_oom(addr.as_usize());
                } else if !outcome.is_resolved() {
                    report_unresolved_fault(&thr, &uctx, &address_space, addr, flags, outcome);
                }
                // G43: anchor the runtime libart base early from the first
                // resolved libart instruction-fetch fault (base = ip - file_off),
                // so exec-offset watchpoints arm before the crashing transition.
                #[cfg(target_arch = "x86_64")]
                if outcome.is_resolved() {
                    g43_capture_libart_base(&address_space, uctx.ip());
                }
            }
            ReturnReason::Interrupt => {
                ktask::check_preempt_pending();
            }
            #[expect(
                clippy::allow_attributes,
                reason = "CG-024-lint-exceptions: The exception label is used only by \
                          architecture-specific exception recovery branches"
            )]
            #[allow(
                unused_labels,
                reason = "CG-024-lint-exceptions: unused_labels: The exception label is used only \
                          by architecture-specific exception recovery branches"
            )]
            ReturnReason::Exception(exc_info) => 'exc: {
                let signo = match exc_info.kind() {
                    ExceptionKind::Misaligned => {
                        #[cfg(target_arch = "loongarch64")]
                        // SAFETY: This path only runs for a LoongArch misaligned-access
                        // exception reported by `uctx.run()`. The user context still
                        // contains the faulting instruction state, which is exactly the
                        // precondition required by `emulate_unaligned`.
                        if unsafe { uctx.emulate_unaligned() }.is_ok() {
                            break 'exc;
                        }
                        Signo::SIGBUS
                    }
                    ExceptionKind::Breakpoint => Signo::SIGTRAP,
                    ExceptionKind::IllegalInstruction => Signo::SIGILL,
                    _ => Signo::SIGTRAP,
                };
                raise_signal_fatal(SignalInfo::new_kernel(signo)).expect("Failed to send SIGTRAP");
            }
            reason => {
                warn!("Unexpected return reason: {reason:?}");
                raise_signal_fatal(SignalInfo::new_kernel(Signo::SIGSEGV))
                    .expect("Failed to send SIGSEGV");
            }
        }

        // Consume the previous trap's interrupt before checking pending signals.
        // A later clear is paired with another scan. Clearing after the last
        // scan would drop a group-exit notification queued in between, and the
        // following futex wait would not observe it.
        curr.clear_interrupt();

        // One probe decides whether the return tail has any work at all. When
        // it is clear, the loop goes straight back through `uctx.run`, whose
        // `enter_user_quiescent` already finishes deferred RCU reader cleanup
        // before the eret. This is the common syscall-return path.
        if !syscall_return_has_work(&thr, &uctx, runtime_action) {
            continue;
        }

        // The handler path dequeues a signal before entering userspace, so this
        // check cannot see that same instance again. A signal queued while the
        // handler blocked it becomes deliverable once `rt_sigreturn` restores
        // the previous mask; leaving it pending drops the handler until some
        // later trap, and an interruptible wait in between never notices it.
        // Restart was already applied or discarded when the signal frame was
        // built, so signal return must not roll the restored context back.
        // CPU-time timers and preemption run between the signal drains, and the
        // no-handler rewrite waits until those drains finish. A handler that
        // arrives in the gap must still see the restart code. The rescan is one
        // shot: a sender that keeps posting signals must not pin this thread in
        // the kernel before the handler runs.
        apply_syscall_restart(&thr, &mut uctx, runtime_action, || {
            poll_cpu_timers_for(&thr);
            ktask::check_preempt_pending();
        });
    }
}

/// Returns whether a retryable page fault should re-enter the fault loop
/// directly (`true`) or fall through to the user-return signal tail (`false`).
///
/// A retryable fault with a deliverable signal — notably a killable file-backed
/// wait interrupted by a pending fatal signal (Linux `VM_FAULT_RETRY` with
/// `fatal_signal_pending`) — must let the signal tail deliver that signal rather
/// than spin re-faulting forever. With no signal pending, retry the fault.
fn retryable_fault_continues(thr: &Thread, sp: usize, is_write: bool) -> bool {
    ktask::check_preempt_pending();
    // G43: a nested page fault taken while running a signal handler on the
    // alternate stack (e.g. ART FaultManager's SafeCopy reading the faulting
    // instruction bytes) must resolve via demand paging, not abort to deliver
    // the very signal being handled. Linux completes the handler-nested fault
    // resolution; aborting here makes SafeCopy fail, GetInstructionSize return
    // 0, IsInGeneratedCode decline, and the implicit null check become fatal.
    // Handler-nested fault (ART FaultManager SafeCopy reading instruction bytes)
    // must resolve via demand paging, not abort to deliver the signal being handled.
    if thr.signal_manager().stack_for_sp(sp).flags & SS_ONSTACK != 0 {
        return true;
    }
    // Refined G43 fix: only WRITE faults (anon-private COW, e.g. the nterp method
    // store) must re-execute the faulting store after resolution even with a pending
    // signal. READ faults (file-backed / goldfish pipe / graphics) keep normal
    // !may_have_signal signal-tail semantics — always-retrying them regressed the
    // graphics present path (composer vsync stall).
    if is_write {
        return true;
    }
    !thr.signal_manager().may_have_signal()
}

/// Reports an unresolved, non-retryable page fault to user space as a fatal
/// signal, distinguishing backing-store rejection (SIGBUS) from protection or
/// unmapped-address faults (SIGSEGV) through `si_code` (Linux semantics).
fn report_unresolved_fault(
    thr: &Thread,
    uctx: &UserContext,
    address_space: &kprocess::LiveAddressSpace,
    addr: memaddr::VirtAddr,
    flags: khal::paging::MappingFlags,
    outcome: PageFaultOutcome,
) {
    let (signo, code) = match outcome {
        PageFaultOutcome::BusError => (Signo::SIGBUS, BUS_ADRERR as i32),
        PageFaultOutcome::AccessDenied => (Signo::SIGSEGV, SEGV_ACCERR as i32),
        _ => (Signo::SIGSEGV, SEGV_MAPERR as i32),
    };
    let exe_path = thr.process().exe_path().unwrap_or_default();
    warn!(
        "segfault at {:#x} ip {:#x} sp {:#x} in {} pid={} outcome={:?} flags={:?}",
        addr,
        uctx.ip(),
        uctx.sp(),
        exe_path,
        thr.pid(),
        outcome,
        flags,
    );
    g43_fault_dump(uctx, address_space, addr);
    ktask::syscall_hist::dump(thr.tid());
    raise_signal_fatal(SignalInfo::new_fault(signo, code, addr.as_usize()))
        .expect("Failed to send fatal fault signal");
}

/// Returns whether the user-return tail has work beyond a plain re-entry.
///
/// Packs the independent lock-free projections into one probe: a deliverable
/// signal, an interrupted task, pending CPU-timer work, a pending reschedule, a
/// signal-return restart decision, and a syscall restart errno. A `false`
/// result lets the loop skip signal scanning, timer polling, the scheduling
/// checkpoint and restart handling. Deferred RCU cleanup is not skipped: the
/// next `enter_user_quiescent` runs it before returning to userspace.
fn syscall_return_has_work(
    thr: &Thread,
    uctx: &UserContext,
    runtime_action: UserThreadRuntimeAction,
) -> bool {
    runtime_action != UserThreadRuntimeAction::Continue
        || thr.signal_manager().may_have_signal()
        || current().is_interrupted()
        || thr.has_pending_cpu_timer_work()
        || ktask::needs_resched()
        || uctx.syscall_restart_error().is_some()
}

/// Anchors the runtime libart base from a resolved libart code fault (x86_64).
#[cfg(target_arch = "x86_64")]
fn g43_capture_libart_base(address_space: &kprocess::LiveAddressSpace, ip: usize) {
    if !g43_gate_on() || ktask::libart_base::get() != 0 {
        return;
    }
    let live = address_space.lock();
    if let Some(vma) = live.find_vma(memaddr::VirtAddr::from_usize(ip)) {
        let is_libart = vma
            .file_mapping()
            .and_then(|f| f.path.clone())
            .map(|p| p.ends_with("libart.so"))
            .unwrap_or(false);
        if is_libart {
            let off = vma
                .file_offset_for(memaddr::VirtAddr::from_usize(ip))
                .unwrap_or(0);
            let b = ip.wrapping_sub(off as usize) as u64;
            warn!("G43BASE anchor ip={ip:#x} off={off:#x} base={b:#x}");
            ktask::libart_base::set(b);
        }
    }
}

/// Cached cmdline gate for G43 fault diagnosis (`xkernel.g43fault=1`).
fn g43_gate_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0); // 0=unchecked 1=on 2=off
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.g43fault=1");
            GATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Cached cmdline gate for the lightweight G56 one-shot owner-map mode
/// (`xkernel.snaponly=1`): per-trap FS_BASE capture without the trap ring.
#[cfg(target_arch = "x86_64")]
fn g43_snaponly_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0);
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.snaponly=1");
            GATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Cached cmdline gate for skipping ptrace fatal-signal stops
/// (`xkernel.noptracestop=1`), a G43 bring-up workaround for crash_dump64
/// tombstone-pipeline stalls that park system_server main forever.
fn noptracestop_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0);
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.noptracestop=1");
            GATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Cached cmdline gate for the per-trap G43 ring + invariant check
/// (`xkernel.g43ring=0` disables). The crash dump stays gated by `g43fault`;
/// turning the per-trap ring off removes the Heisenbug overhead so the crash
/// reproduces at its natural boot time while the dump still captures it.
#[cfg(target_arch = "x86_64")]
fn g43_ring_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0); // 0=unchecked 1=on 2=off
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let off = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.g43ring=0");
            GATE.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

/// Records a user-return trap reason into the G43 trap ring (x86_64).
#[cfg(target_arch = "x86_64")]
fn g43_record_entry(tid: Tid, rip: u64, reason: &ReturnReason) {
    if !g43_gate_on() || !g43_ring_on() {
        return;
    }
    let (rc, addr) = match reason {
        ReturnReason::Syscall => (0u32, 0u64),
        ReturnReason::PageFault(a, _) => (1, a.as_usize() as u64),
        ReturnReason::Interrupt => (2, 0),
        _ => (3, 0),
    };
    // Skip resolved demand-paging page faults from the ring so it spans the
    // control-flow (futex wake/transition) sequence rather than flooding with
    // page-population noise; non-resolved faults are recorded by g43_record_fault.
    if rc != 1 {
        g43_trap::record(tid, rip, rc, addr, 0, 0);
    }
    crate::g43inv::check(tid, rip);
}

/// Dumps the G43 trap ring for `tid` (used by the invariant detector).
#[cfg(target_arch = "x86_64")]
pub(crate) fn g43_trap_dump(tid: Tid) {
    g43_trap::dump(tid);
}

/// Records a non-resolved page-fault outcome into the G43 trap ring (x86_64).
#[cfg(target_arch = "x86_64")]
fn g43_record_fault(tid: Tid, rip: u64, addr: u64, outcome: &PageFaultOutcome) {
    if !g43_gate_on() || outcome.is_resolved() {
        return;
    }
    let tag = if outcome.is_retryable() {
        1
    } else if *outcome == PageFaultOutcome::OutOfMemory {
        4
    } else {
        3
    };
    g43_trap::record(tid, rip, 1, addr, tag, 0);
}

/// G43 differential trap ring (x86_64, gated `xkernel.g43fault=1`): records the
/// user-entry RIP and the trap reason/address for each `uctx.run` return of the
/// crashing thread, so the exact kernel→user resume sequence leading to the
/// Nterp VA0 fault is visible. A page fault that resumes at a *different* RIP
/// than the faulting instruction (skipping the ART mutator RegisterAsLocked
/// store) is the kernel-vs-Linux differential under investigation. Zero hot-path
/// cost beyond one cached atomic load when the gate is off.
#[cfg(target_arch = "x86_64")]
mod g43_trap {
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    const SLOTS: usize = 64;
    const ENTRIES: usize = 48;

    struct Entry {
        rip: AtomicU64,
        addr: AtomicU64,
        // reason code (0 syscall,1 pagefault,2 interrupt,3 exception) plus
        // page-fault outcome tag in the high byte (0 none,1 retry,2 resolved,
        // 3 unresolved,4 oom).
        tag: AtomicU32,
        // ART invariant snapshot at trap time: low 16 bits = thread state word,
        // bit 16 = held_mutexes[kMutatorLock] is zero, bit 17 = state==kRunnable.
        // A run of (state==kRunnable && held==0) entries localizes the transition
        // window where RegisterAsLocked never set the held slot.
        art: AtomicU32,
    }
    struct Ring {
        idx: AtomicU32,
        entries: [Entry; ENTRIES],
    }
    impl Ring {
        const fn new() -> Self {
            Self {
                idx: AtomicU32::new(0),
                entries: [const {
                    Entry {
                        rip: AtomicU64::new(0),
                        addr: AtomicU64::new(0),
                        tag: AtomicU32::new(0),
                        art: AtomicU32::new(0),
                    }
                }; ENTRIES],
            }
        }
    }
    static RINGS: [Ring; SLOTS] = [const { Ring::new() }; SLOTS];

    pub(super) fn record(tid: u32, rip: u64, reason: u32, addr: u64, outcome: u32, art: u32) {
        let ring = &RINGS[(tid as usize) % SLOTS];
        let i = ring.idx.fetch_add(1, Ordering::Relaxed) as usize % ENTRIES;
        let e = &ring.entries[i];
        e.rip.store(rip, Ordering::Relaxed);
        e.addr.store(addr, Ordering::Relaxed);
        e.tag.store(reason | (outcome << 8), Ordering::Relaxed);
        e.art.store(art, Ordering::Relaxed);
    }

    pub(super) fn dump(tid: u32) {
        let ring = &RINGS[(tid as usize) % SLOTS];
        let end = ring.idx.load(Ordering::Relaxed);
        let start = end.saturating_sub(ENTRIES as u32);
        let mut line = alloc::string::String::new();
        for seq in start..end {
            let e = &ring.entries[(seq as usize) % ENTRIES];
            let tag = e.tag.load(Ordering::Relaxed);
            let rip = e.rip.load(Ordering::Relaxed);
            let addr = e.addr.load(Ordering::Relaxed);
            let art = e.art.load(Ordering::Relaxed);
            line.push_str(&alloc::format!(
                "[r{} o{} rip={rip:#x} a={addr:#x} s{}{}] ",
                tag & 0xff,
                tag >> 8,
                art & 0xffff,
                if art & (1 << 16) != 0 { "H0" } else { "H1" }
            ));
        }
        warn!("G43TRAP tid={tid} seq={start}..{end}: {line}");
    }
}

/// Gated fault-time context dump (G43 diagnosis, `xkernel.g43fault=1`).
///
/// Identifies the library backing the faulting ip (path + file offset for host
/// addr2line), the general-purpose registers, and a few instruction bytes.
/// Default off: a cached cmdline check, zero hot-path cost when disabled.
/// G52: read hardware `FS_BASE` immediately on the faulting CPU for a null-address
/// fault, before `resolve_page_fault`/`live.lock()` can reschedule or migrate this
/// thread. A later `rdmsr` (after a lock that may sleep) would read another CPU's
/// stale base and report a false mismatch; this early read proves whether the
/// unconditional `program_fs_base` fix keeps hardware FS equal to the thread's
/// validated TLS base at the instant of the fault. Gated by `xkernel.g43fault=1`.
#[cfg(target_arch = "x86_64")]
fn g52_early_fs_check(uctx: &UserContext, tid: Tid, fault_addr: usize) {
    if !g43_gate_on() || fault_addr != 0 {
        return;
    }
    let hw_fs_early: u64;
    // SAFETY: rdmsr IA32_FS_BASE is a side-effect-free privileged read of this
    // CPU's current FS base; IRQs were just re-enabled by run() but no sleep or
    // lock has occurred yet on this path, so the value is this thread's user base.
    unsafe {
        let lo: u32;
        let hi: u32;
        core::arch::asm!(
            "rdmsr",
            in("ecx") 0xC000_0100u32,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags),
        );
        hw_fs_early = (hi as u64) << 32 | lo as u64;
    }
    warn!(
        "G52 early-fs hw_fs={hw_fs_early:#x} saved_fs={:#x} match={} tid={tid}",
        uctx.fs_base,
        hw_fs_early == uctx.fs_base,
    );
}

/// G52 no-op on architectures without the x86 FS_BASE diagnostic.
#[cfg(not(target_arch = "x86_64"))]
fn g52_early_fs_check(_uctx: &UserContext, _tid: Tid, _fault_addr: usize) {}

fn g43_fault_dump(
    uctx: &UserContext,
    live: &kprocess::LiveAddressSpace,
    fault_addr: memaddr::VirtAddr,
) {
    if !g43_gate_on() {
        return;
    }
    let aspace = live.lock();
    let ip = uctx.ip();
    let sp = uctx.sp();
    // `describe` takes the guard as a parameter (does not capture it) so the MM
    // lock can be released before the fault-resolving CodeItem chain read.
    let describe = |g: &ksync::MutexGuard<'_, memspace::MmSpace>, addr: usize, label: &str| {
        let va = memaddr::VirtAddr::from_usize(addr);
        match g.find_vma(va) {
            Some(vma) => {
                let path = vma
                    .file_mapping()
                    .and_then(|f| f.path.clone())
                    .unwrap_or_else(|| alloc::string::String::from("<anon>"));
                let off = vma.file_offset_for(va).unwrap_or(0);
                if label == "ip" && path.ends_with("libart.so") {
                    ktask::libart_base::set(addr.wrapping_sub(off as usize) as u64);
                }
                warn!(
                    "G43 {label} {addr:#x} vma=[{:#x},{:#x}) file={path} file_off={off:#x}",
                    vma.start().as_usize(),
                    vma.end().as_usize(),
                );
            }
            None => warn!("G43 {label} {addr:#x} vma=<none>"),
        }
    };
    describe(&aspace, ip, "ip");
    describe(&aspace, sp, "sp");
    describe(&aspace, fault_addr.as_usize(), "fault");
    #[cfg(target_arch = "x86_64")]
    warn!(
        "G43 regs rax={:#x} rdi={:#x} rsi={:#x} rdx={:#x} rcx={:#x} r8={:#x} r9={:#x} rbp={:#x} \
         r13={:#x} r14={:#x} r15={:#x}",
        uctx.rax,
        uctx.rdi,
        uctx.rsi,
        uctx.rdx,
        uctx.rcx,
        uctx.r8,
        uctx.r9,
        uctx.rbp,
        uctx.r13,
        uctx.r14,
        uctx.r15,
    );
    #[cfg(target_arch = "aarch64")]
    warn!("G43 uctx {uctx:x?}");
    let mut bytes = [0u8; 16];
    if aspace
        .read(memaddr::VirtAddr::from_usize(ip), &mut bytes)
        .is_ok()
    {
        warn!("G43 insn@ip {bytes:02x?}");
    }
    #[cfg(target_arch = "x86_64")]
    let (dc, idx) = g43_art_decline_probe(live, &aspace, uctx, ip, sp);
    // Stack return-address candidates for a coarse backtrace.
    let mut stack = [0u8; 64];
    if aspace
        .read(memaddr::VirtAddr::from_usize(sp), &mut stack)
        .is_ok()
    {
        for (i, chunk) in stack.chunks_exact(8).enumerate() {
            let word = u64::from_le_bytes(chunk.try_into().unwrap_or([0; 8]));
            if word > 0x10000 {
                describe(&aspace, word as usize, &alloc::format!("stack[{i}]"));
            }
        }
    }
    // Release the MM lock before the fault-resolving CodeItem chain read, which
    // must drop/re-acquire the lock around demand-fault resolution (SafeCopy).
    drop(aspace);
    #[cfg(target_arch = "x86_64")]
    g43_trap::dump(current_user_thread().tid());
    #[cfg(target_arch = "x86_64")]
    g43_codeitem_chain(live, dc, idx, sp);
}

/// G43: compute the NterpGetDexPC CodeItem chain and actual dexpc to localize
/// the kDexNoIndex boundary failure. Reads are fault-resolving (lock → read;
/// if not present, drop the lock, resolve the demand fault like ART SafeCopy,
/// re-lock and re-read) so the dump sees the same bytes the FaultManager does.
#[cfg(target_arch = "x86_64")]
fn g43_codeitem_chain(
    live: &kprocess::LiveAddressSpace,
    declaring_class: Option<u64>,
    dex_method_index: u32,
    sp: usize,
) {
    // Fault-resolving read of up to 8 bytes (little-endian, zero-extended).
    let fr = |addr: usize, size: usize| -> Option<u64> {
        let va = memaddr::VirtAddr::from_usize(addr);
        let mut b = [0u8; 8];
        {
            let g = live.lock();
            if g.read(va, &mut b[..size]).is_ok() {
                return Some(u64::from_le_bytes(b));
            }
        }
        // Page not present: resolve the demand fault without holding the MM
        // lock (sleepable fault-loop context), then re-read.
        let outcome = live.resolve_page_fault(
            va,
            khal::paging::MappingFlags::READ | khal::paging::MappingFlags::USER,
        );
        if !outcome.is_resolved() {
            warn!("G43 chain resolve-fail addr={addr:#x} outcome={outcome:?}");
            return None;
        }
        let g = live.lock();
        g.read(va, &mut b[..size])
            .ok()
            .map(|_| u64::from_le_bytes(b))
    };
    // NterpGetDexPC reads the CodeItem via ArtMethod::data_ (the second ptr-sized
    // field, method+0x20), not dex_base+method_ids[].code_item_off. Replicate that
    // path first: method=[sp], entry=method+0x18, data_=method+0x20.
    if let Some(method) = fr(sp, 8) {
        let method = method as usize;
        let entry = fr(method.wrapping_add(0x18), 8);
        let data = fr(method.wrapping_add(0x20), 8);
        warn!("G43 chain2 method={method:#x} entry18={entry:?} data20={data:?}");
        if let Some(ci2) = data {
            let ci2 = ci2 as usize;
            let outs2 = fr(ci2.wrapping_add(4), 2);
            let isz2 = fr(ci2.wrapping_add(12), 4);
            if let (Some(outs2), Some(isz2)) = (outs2, isz2) {
                let outs2 = outs2 as usize;
                let isz2 = isz2 as usize;
                let dpp2 = sp.wrapping_add(8).wrapping_add((outs2 * 4 + 7) & !7);
                if let Some(saved2) = fr(dpp2, 8) {
                    let saved2 = saved2 as usize;
                    let insns2 = ci2.wrapping_add(16) & !1;
                    let raw2 = saved2.wrapping_sub(insns2);
                    let dexpc2 = raw2 >> 1;
                    warn!(
                        "G43 chain2 ci2={ci2:#x} align4={} outs={outs2} isz={isz2} dpp2={dpp2:#x} \
                         saved2={saved2:#x} insns2={insns2:#x} raw2={raw2:#x} dexpc2={dexpc2:#x} \
                         even={} inrange={}",
                        ci2 & 3 == 0,
                        raw2 & 1 == 0,
                        dexpc2 < isz2
                    );
                } else {
                    warn!("G43 chain2 saved dpp2={dpp2:#x} read-fail");
                }
            } else {
                warn!("G43 chain2 outs/isz ci2={ci2:#x} read-fail outs={outs2:?} isz={isz2:?}");
            }
        }
    } else {
        warn!("G43 chain2 method=[sp] read-fail");
    }
    // chain3: exact NterpGetDexPC non-JIT path. offset=(r13+15)&(-r13) where
    // r13=[[runtime+0x1f0]+0x170]; CodeItem = method[offset](u32) + [dex_file+0x18].
    let lb = ktask::libart_base::get() as usize;
    if lb != 0 {
        if let Some(method) = fr(sp, 8) {
            let method = method as usize;
            let rt = fr(lb.wrapping_add(0xe22d78), 8);
            let obj = rt.and_then(|r| fr((r as usize).wrapping_add(0x1f0), 8));
            let r13 = obj.and_then(|o| fr((o as usize).wrapping_add(0x170), 8));
            if let Some(r13) = r13 {
                let r13 = r13 as u32;
                let off = (r13.wrapping_add(15) & r13.wrapping_neg()) as usize;
                let mfield = fr(method.wrapping_add(off), 4);
                let dc = fr(method, 8);
                let dcache = dc.and_then(|c| fr((c as usize).wrapping_add(0x10), 8));
                let dfile = dcache.and_then(|c| fr((c as usize).wrapping_add(0x10), 8));
                let dbegin = dfile.and_then(|f| fr((f as usize).wrapping_add(0x18), 8));
                warn!(
                    "G43 chain3 r13={r13:#x} off={off:#x} mfield={mfield:?} dbegin={dbegin:?} \
                     dfile={dfile:?}"
                );
                if let (Some(mfield), Some(dbegin)) = (mfield, dbegin) {
                    let ci3 = (mfield as usize).wrapping_add(dbegin as usize);
                    let outs3 = fr(ci3.wrapping_add(4), 2);
                    let isz3 = fr(ci3.wrapping_add(12), 4);
                    if let (Some(outs3), Some(isz3)) = (outs3, isz3) {
                        let outs3 = outs3 as usize;
                        let isz3 = isz3 as usize;
                        let dpp3 = sp.wrapping_add(8).wrapping_add((outs3 * 4 + 7) & !7);
                        if let Some(saved3) = fr(dpp3, 8) {
                            let saved3 = saved3 as usize;
                            let insns3 = ci3.wrapping_add(16) & !1;
                            let raw3 = saved3.wrapping_sub(insns3);
                            let dexpc3 = raw3 >> 1;
                            warn!(
                                "G43 chain3 ci3={ci3:#x} align4={} outs={outs3} isz={isz3} \
                                 dpp3={dpp3:#x} saved3={saved3:#x} insns3={insns3:#x} \
                                 raw3={raw3:#x} dexpc3={dexpc3:#x} even={} inrange={}",
                                ci3 & 3 == 0,
                                raw3 & 1 == 0,
                                dexpc3 < isz3
                            );
                        } else {
                            warn!("G43 chain3 saved dpp3={dpp3:#x} read-fail");
                        }
                    } else {
                        warn!(
                            "G43 chain3 outs/isz ci3={ci3:#x} read-fail outs={outs3:?} \
                             isz={isz3:?}"
                        );
                    }
                }
            } else {
                warn!("G43 chain3 r13 read-fail rt={rt:?} obj={obj:?}");
            }
        }
    }
    let class = match declaring_class {
        Some(c) => c as usize,
        None => {
            warn!("G43 chain no declaring_class");
            return;
        }
    };
    let dex_cache = match fr(class.wrapping_add(0x10), 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=dex_cache class={class:#x} read-fail");
            return;
        }
    };
    let dex_file = match fr(dex_cache.wrapping_add(0x10), 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=dex_file dex_cache={dex_cache:#x} read-fail");
            return;
        }
    };
    let dex_base = match fr(dex_file.wrapping_add(0x8), 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=dex_base dex_file={dex_file:#x} read-fail");
            return;
        }
    };
    let method_ids = match fr(dex_file.wrapping_add(0x68), 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=method_ids dex_file={dex_file:#x} read-fail");
            return;
        }
    };
    let dex_idx = dex_method_index as usize;
    let code_item_off = match fr(method_ids.wrapping_add(dex_idx * 12).wrapping_add(8), 4) {
        Some(v) => v as usize,
        None => {
            warn!(
                "G43 chain step=code_item_off method_ids={method_ids:#x} idx={dex_idx} read-fail"
            );
            return;
        }
    };
    let code_item = dex_base.wrapping_add(code_item_off);
    {
        let g = live.lock();
        let va = memaddr::VirtAddr::from_usize(code_item);
        match g.find_vma(va) {
            Some(vma) => {
                let path = vma
                    .file_mapping()
                    .and_then(|f| f.path.clone())
                    .unwrap_or_else(|| alloc::string::String::from("<anon>"));
                warn!(
                    "G43 chain ci-vma ci={code_item:#x} align4={} vma=[{:#x},{:#x}) flags={:?} \
                     file={path} dex_base={dex_base:#x} method_ids={method_ids:#x} \
                     cio={code_item_off:#x}",
                    code_item & 3 == 0,
                    vma.start().as_usize(),
                    vma.end().as_usize(),
                    vma.flags(),
                );
            }
            None => warn!(
                "G43 chain ci-vma ci={code_item:#x} align4={} vma=<none> dex_base={dex_base:#x} \
                 method_ids={method_ids:#x} cio={code_item_off:#x}",
                code_item & 3 == 0,
            ),
        }
    }
    let outs = match fr(code_item.wrapping_add(4), 2) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=outs code_item={code_item:#x} read-fail");
            return;
        }
    };
    let insns_size = match fr(code_item.wrapping_add(12), 4) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=insns_size code_item={code_item:#x} read-fail");
            return;
        }
    };
    let dex_pc_ptr = sp.wrapping_add(8).wrapping_add((outs * 4 + 7) & !7);
    let saved = match fr(dex_pc_ptr, 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43 chain step=saved_dex_pc dpp={dex_pc_ptr:#x} read-fail");
            return;
        }
    };
    let insns = code_item.wrapping_add(16) & !1;
    let raw = saved.wrapping_sub(insns);
    let dexpc = raw >> 1;
    warn!(
        "G43 chain dex_base={dex_base:#x} cio={code_item_off:#x} ci={code_item:#x} outs={outs} \
         isz={insns_size} dpp={dex_pc_ptr:#x} saved={saved:#x} insns={insns:#x} raw={raw:#x} \
         dexpc={dexpc:#x} even={} inrange={}",
        raw & 1 == 0,
        dexpc < insns_size
    );
}

/// G43 decline-branch probe (x86_64): reads the ART thread state, mutator-lock
/// held slot, mutex state word, and Nterp method/declaring-class that the
/// FaultManager's IsInGeneratedCode inspects, to localize a decline.
#[cfg(target_arch = "x86_64")]
#[expect(
    clippy::too_many_lines,
    reason = "G43 diagnostic crash dump intentionally aggregates the full ART FaultManager \
              verification chain in one gated probe"
)]
fn g43_art_decline_probe(
    _live: &kprocess::LiveAddressSpace,
    aspace: &ksync::MutexGuard<'_, memspace::MmSpace>,
    uctx: &UserContext,
    ip: usize,
    sp: usize,
) -> (Option<u64>, u32) {
    let read_u64 = |addr: usize| -> Option<u64> {
        let mut b = [0u8; 8];
        aspace
            .read(memaddr::VirtAddr::from_usize(addr), &mut b)
            .ok()
            .map(|_| u64::from_le_bytes(b))
    };
    let fs_base = uctx.fs_base as usize;
    // G43 cross-CPU probe: compare the hardware FS_BASE (rdmsr at fault time,
    // kernel does not use FS_BASE so it still holds the user value) against the
    // trap-saved uctx.fs_base. A mismatch proves the per-CPU APPLIED_FS_BASE
    // cache let the thread run with a stale/wrong TLS base, so RegisterAsLocked
    // wrote held_mutexes into the wrong thread's TLS.
    #[cfg(target_arch = "x86_64")]
    {
        let hw_fs: usize;
        // SAFETY: rdmsr IA32_FS_BASE (0xC0000100) is a privileged read the
        // kernel may execute at any time; it has no side effects and only
        // returns the current FS base in edx:eax. IRQs are masked in the trap
        // return path so the value is stable for this comparison.
        unsafe {
            let lo: u32;
            let hi: u32;
            core::arch::asm!(
                "rdmsr",
                in("ecx") 0xC000_0100u32,
                out("eax") lo,
                out("edx") hi,
                options(nomem, nostack, preserves_flags),
            );
            hw_fs = ((hi as u64) << 32 | lo as u64) as usize;
        }
        warn!(
            "G43 fs-base-check hw_fs={hw_fs:#x} saved_fs={fs_base:#x} match={}",
            hw_fs == fs_base,
        );
    }
    let self_ptr = read_u64(fs_base);
    let state_ptr = self_ptr.and_then(|s| read_u64(s.wrapping_add(0x38) as usize));
    let state = state_ptr.and_then(|p| {
        let mut b = [0u8; 2];
        aspace
            .read(
                memaddr::VirtAddr::from_usize(p.wrapping_add(2) as usize),
                &mut b,
            )
            .ok()
            .map(|_| u16::from_le_bytes(b))
    });
    warn!(
        "G43 art-state fs_base={fs_base:#x} self={self_ptr:?} state_ptr={state_ptr:?} \
         state={state:?} kRunnable(0x43)={}",
        state == Some(0x43),
    );
    // G43 mutator-lock held probe: IsSharedHeld reads the mutator_lock_
    // global (libart base + 0xe20c10; fault ip is libart base + 0x387340,
    // so the global slot is ip + 0xa998d0 for this build), then its
    // byte[0x10] index into the thread's held-mutex array at
    // self + 0x7a8 + index*8. A mismatch localizes the decline to the
    // mutator lock rather than Nterp method-header validation.
    let read_u8 = |addr: usize| -> Option<u8> {
        let mut b = [0u8; 1];
        aspace
            .read(memaddr::VirtAddr::from_usize(addr), &mut b)
            .ok()
            .map(|_| b[0])
    };
    let mutator_slot = ip.wrapping_add(0xa998d0);
    let mutex = read_u64(mutator_slot);
    let held = mutex.and_then(|m| {
        let index = read_u8(m.wrapping_add(0x10) as usize)? as usize;
        // held_mutexes lives in the ART Thread object (state_ptr =
        // TLS_SLOT_ART_THREAD_SELF = *(fs_base+0x38)), not the bionic TLS
        // block self-pointer (*(fs_base)).
        let art_thread = state_ptr?;
        read_u64(art_thread.wrapping_add((0x7a8 + index * 8) as u64) as usize)
    });
    warn!(
        "G43 mutator-lock mutex={mutex:?} held={held:?} shared_held={}",
        match (mutex, held) {
            (Some(m), Some(h)) => m == h,
            _ => false,
        },
    );
    // G43 mutex state-word probe: dump the ReaderWriterMutex object head
    // (index byte 0x10, exclusive count 0x14, owner tid 0x18, and the
    // state words 0x0/0x4/0x8/0xc) to distinguish a genuinely unheld lock
    // from a per-thread held-mutex tracking inconsistency.
    if let Some(m) = mutex {
        let m = m as usize;
        let w = |off: usize| read_u64(m.wrapping_add(off));
        let index = read_u8(m.wrapping_add(0x10));
        // Read the mutex name string (name_ pointer at object offset 0x8;
        // offset 0x0 is the vtable) to confirm this is the mutator lock.
        let name = w(0x8).and_then(|p| {
            let mut b = [0u8; 24];
            aspace
                .read(memaddr::VirtAddr::from_usize(p as usize), &mut b)
                .ok()
                .map(|_| {
                    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                    alloc::string::String::from_utf8_lossy(&b[..end]).into_owned()
                })
        });
        warn!(
            "G43 mutex-state idx={index:?} name={name:?} w14={:?} w18={:?}",
            w(0x14),
            w(0x18),
        );
    }
    // G43 method probe: GetMethodAndReturnPcAndSp reads method = [SP] and
    // return_pc = fault_ip + GetInstructionSize(fault_ip). Log the method
    // word and its declaring-class slot so a null/misaligned method or
    // unresolved class can be distinguished from a missing OAT quick header.
    let method = read_u64(sp);
    // Nterp frame: r15=frame base, method stored at r15-0x10 (mov %r12,-0x10(%r15)),
    // r12=ArtMethod. FaultManager reads method=*(sp). Confirm sp vs r15-0x10 slot.
    let r15 = uctx.r15 as usize;
    let r12 = uctx.r12 as usize;
    let method_at_r15 = read_u64(r15.wrapping_sub(0x10));
    warn!(
        "G43 nterpframe sp={sp:#x} r15={r15:#x} r12={r12:#x} sp_eq_r15m10={} [sp]={method:?} \
         [r15-10]={method_at_r15:?}",
        sp == r15.wrapping_sub(0x10)
    );
    if let Some(m) = method {
        // Only hand off a valid ArtMethod: declaring_class_ (method+0 low32) must
        // be an ART heap Class pointer (0x7xxxxxxx), not code bytes from a return
        // address masquerading as the method slot.
        let dc = read_u64(m as usize).map(|v| v & 0xffff_ffff).unwrap_or(0);
        if dc & 0xf000_0000 == 0x7000_0000 {
            ktask::g43_method::store(m, sp as u64);
        }
    }
    let declaring_class_raw = method.and_then(|m| read_u64(m.wrapping_add(0x0) as usize));
    let declaring_class = declaring_class_raw.map(|v| v & 0xffff_ffff);
    // FaultManager verification chain: SafeVerifyClassClass reads cls->class_class
    // (Class::class_class_ at cls+0x10); GetOatQuickMethodHeader uses the method's
    // quick entry point (ArtMethod ptr_sized entry at +0x18) and return_pc=ip+3.
    let method_entry = method.and_then(|m| read_u64(m.wrapping_add(0x18) as usize));
    let return_pc = ip.wrapping_add(3);
    // Nterp verification chain: global NterpMethodHeader pointer (libart+0xe20238
    // = ip+0xa998f8 for this build), declaring_class status flags (Class::status_
    // at cls+0x70, NterpGetDexPC tests 0x40000/0x100/0x400), nterp entry range.
    // NterpGetDexPC kDexNoIndex conditions (nterp_helpers.cc:166):
    // Class::status_ @ declaring_class+0x40 (test 0x40000); access_flags @
    // method+4 (kAccNative 0x100 / 0x400 cmp 0x1400400); dex_method_index @
    // method+8 (==-1); frame dexpc @ sp+8+RoundUp(out_regs*4,8).
    let cls_status = declaring_class
        .and_then(|c| read_u64(c.wrapping_add(0x40) as usize))
        .unwrap_or(0);
    let access_flags = method
        .and_then(|m| read_u64(m.wrapping_add(4) as usize))
        .unwrap_or(0) as u32;
    let dex_method_index = method
        .and_then(|m| read_u64(m.wrapping_add(8) as usize))
        .unwrap_or(0) as u32;
    let libart_base = ip.wrapping_sub(0x387340);
    let nterp_entry = libart_base.wrapping_add(0x383310);
    let eq_nterp = method_entry == Some(nterp_entry as u64);
    let in_nterp = (libart_base + 0x383310..libart_base + 0x39266d).contains(&return_pc);
    let f0 = read_u64(sp).unwrap_or(0);
    let f1 = read_u64(sp.wrapping_add(8)).unwrap_or(0);
    let f2 = read_u64(sp.wrapping_add(16)).unwrap_or(0);
    let f3 = read_u64(sp.wrapping_add(24)).unwrap_or(0);
    warn!(
        "G43 method [sp]={method:?} dc={declaring_class:?} entry18={method_entry:?} \
         rpc={return_pc:#x} eq_nterp={eq_nterp} in_nterp={in_nterp}"
    );
    warn!(
        "G43 nterp dc={declaring_class:?} cls_status40={cls_status:#x} s40000={} \
         acc4={access_flags:#x} idx8={dex_method_index:#x}",
        cls_status & 0x40000 != 0
    );
    warn!(
        "G43 frame sp={sp:#x} f0={f0:#x} f1={f1:#x} f2={f2:#x} f3={f3:#x} eq_nterp={eq_nterp} \
         in_nterp={in_nterp}"
    );
    let sp_pa = aspace
        .query_pa(memaddr::VirtAddr::from_usize(sp))
        .map(|pa| pa.as_usize());
    let sp_pa8 = aspace
        .query_pa(memaddr::VirtAddr::from_usize(sp + 8))
        .map(|pa| pa.as_usize());
    warn!("G43 sp_pa sp={sp:#x} pa={sp_pa:?} pa8={sp_pa8:?}");

    (declaring_class, dex_method_index)
}

/// Robust futex list node for robust mutexes.
#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern, posix_types::UserRead)]
struct RobustList {
    next: *mut RobustList,
}

/// Head of a robust futex list with pending operation state.
#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern, posix_types::UserRead)]
struct RobustListHead {
    list: RobustList,
    futex_offset: c_long,
    list_op_pending: *mut RobustList,
}

const ROBUST_LIST_PI_TAG: usize = 1;

fn decode_robust_pointer(pointer: *mut RobustList) -> (*mut RobustList, bool) {
    let bits = pointer as usize;
    (
        (bits & !ROBUST_LIST_PI_TAG) as *mut RobustList,
        bits & ROBUST_LIST_PI_TAG != 0,
    )
}

/// Userspace robust-mutex lock word (`u32` futex value).
///
/// Layout matches the Linux robust-futex ABI: TID in the low bits, plus
/// `FUTEX_OWNER_DIED` / `FUTEX_WAITERS` in the high bits.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RobustFutexWord(u32);

impl RobustFutexWord {
    fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    fn bits(self) -> u32 {
        self.0
    }

    fn tid(self) -> Tid {
        self.0 & FUTEX_TID_MASK
    }

    /// Preserve `WAITERS`, clear the TID, and set `OWNER_DIED`.
    fn with_owner_died(self) -> Self {
        Self((self.0 & FUTEX_WAITERS) | FUTEX_OWNER_DIED)
    }
}

fn mark_futex_owner_died(address: usize, tid: Tid, is_pending: bool) -> KResult<Option<bool>> {
    loop {
        let observed = RobustFutexWord::from_bits(atomic_load_u32(address).map_err(KError::from)?);
        if observed.tid() != tid {
            // A non-PI lock operation can publish list_op_pending before the
            // userspace word. Linux wakes in the unlocked-word case so a
            // waiter cannot be stranded between those two stores.
            return Ok((is_pending && observed.bits() == 0).then_some(true));
        }
        let newval = observed.with_owner_died();
        let (exchanged, _) =
            atomic_cmpxchg_u32(address, observed.bits(), newval.bits()).map_err(KError::from)?;
        if exchanged {
            return Ok(Some(observed.bits() & FUTEX_WAITERS != 0));
        }
    }
}

fn handle_futex_death(
    entry: *mut RobustList,
    offset: i64,
    tid: Tid,
    is_pending: bool,
    is_pi: bool,
) -> KResult<()> {
    let address = (entry as u64)
        .checked_add_signed(offset)
        .ok_or(KError::InvalidInput)?;
    let address: usize = address.try_into().map_err(|_| KError::InvalidInput)?;
    let Some(has_waiters) = mark_futex_owner_died(address, tid, is_pending)? else {
        return Ok(());
    };
    if is_pi || !has_waiters {
        return Ok(());
    }

    let address_space = current_user_process_address_space();
    let key = kfutex::FutexKey::resolve(&address_space.lock(), address, false)?;
    kfutex::global_table().wake(key, 1, u32::MAX);
    // G43: settle so the robust-futex waiter woken by this exiting thread
    // completes its ART mutator re-acquisition before resuming Java.
    g43_exit_settle();
    Ok(())
}

/// Process robust futex list on thread exit and wake waiting threads.
fn exit_robust_list(head: *const RobustListHead, tid: Tid) {
    let mut limit = ROBUST_LIST_LIMIT;

    // SAFETY: `head` comes from the task's registered robust-list head, and we
    // only take the address of its embedded sentinel field for list termination checks.
    let end_ptr = unsafe { &raw const (*head).list };
    let Some(head) = posix_types::UserConstPtr::from(head).read_vm().ok() else {
        return;
    };
    let mut entry = head.list.next;
    let offset = head.futex_offset;
    let pending = head.list_op_pending;
    let (pending_address, pending_is_pi) = decode_robust_pointer(pending);

    loop {
        let (entry_address, entry_is_pi) = decode_robust_pointer(entry);
        if core::ptr::eq(entry_address, end_ptr.cast_mut()) {
            break;
        }
        let Some(next_entry) = posix_types::UserConstPtr::from(entry_address.cast_const())
            .read_vm()
            .map(|node| node.next)
            .ok()
        else {
            break;
        };
        if entry_address != pending_address
            && handle_futex_death(entry_address, offset, tid, false, entry_is_pi).is_err()
        {
            break;
        }
        entry = next_entry;

        limit -= 1;
        if limit == 0 {
            break;
        }
        ktask::yield_now();
    }

    if !pending_address.is_null() {
        // Robust-list cleanup is best effort; a stale user pointer must not stop exit.
        let _ = handle_futex_death(pending_address, offset, tid, true, pending_is_pi);
    }
}

/// Terminates every sibling thread before `execve` swaps the address space
/// (Linux `de_thread()`).
///
/// Concurrent `exec` is serialized on the process `exec` gate, so only one
/// thread ever sweeps. Every sibling receives a thread-directed `SIGKILL` and is
/// waited out, so only the execing thread remains when the caller proceeds. The
/// swept targets are marked so their fatal death leaves the group-exit
/// bookkeeping alone; a genuine concurrent `exit_group()` still marks it and
/// aborts this exec. The sweep also runs when the execing thread is not the group
/// leader, including the sole-surviving-non-leader case, so the group number
/// moves onto it.
///
/// Returns `true` when this thread was made to exit and the caller must not swap
/// the address space. Call only in the current user thread's sleepable context;
/// `join` blocks until every sibling has fully exited.
pub fn exec_de_thread() -> bool {
    let thr = current_user_thread();
    let process = thr.process();
    let tid = thr.tid();

    // Serialize concurrent `exec` before touching the thread group, matching
    // Linux `cred_guard_mutex`: a losing thread waits here and the winner's
    // sweep kills it, instead of two threads joining each other in a deadlock.
    let Some(_gate) = process.acquire_exec_gate(&current(), &thr) else {
        // Interrupted while waiting for the winner's takeover: its sweep SIGKILL
        // is pending, so terminate through the signal path (a sweep target is
        // exempt from the group-exit marking) rather than resume the old image.
        do_exit_from_signal(Signo::SIGKILL as i32);
        return true;
    };

    // A group exit already in flight (a sibling in `exit_group(2)`) must win
    // over `exec`; Linux `de_thread` returns `-EAGAIN` in this case.
    if process.is_group_exited() {
        do_exit(process.exit_code(), true);
        return true;
    }

    // Snapshot the fatal-signal counter: a genuine fatal signal delivered to an
    // already-marked sweep target must abort this exec instead of being absorbed
    // by the sweep exemption.
    let fatal_snapshot = process
        .signal_manager()
        .ok()
        .map(|manager| manager.fatal_signal_snapshot());

    // A sibling can publish between the snapshot and the joins, so sweep until
    // only this thread remains. Linux `de_thread` likewise waits for every
    // other thread to exit; a thread that publishes after the sweep makes the
    // leader-takeover precondition below fail, and that is fatal rather than a
    // silent stale-image survivor.
    loop {
        let siblings: Vec<_> = scheduler::process_tasks(process.as_ref())
            .into_iter()
            .filter(|task| task.as_thread().tid() != tid)
            .collect();
        if siblings.is_empty() {
            break;
        }

        for task in &siblings {
            // Mark the target so its fatal death does not mark the whole group
            // exited or broadcast a group kill; this thread orchestrates the
            // sweep and must survive it.
            task.as_thread().mark_exec_sweep_target();
        }
        for task in &siblings {
            // Delivers the uncatchable kill and interrupts the target, so a
            // sibling in interruptible sleep wakes to take it. The delivery
            // bypasses the fatal-signal epoch so it cannot abort this exec.
            let _ = process_signals::send_sweep_kill(task);
        }
        // Wait for every sibling to fully exit before touching the shared
        // address space, mirroring Linux waiting on each thread's exit.
        for task in siblings {
            let _ = task.join();
        }
    }

    // A concurrent genuine termination must win over this exec: a delivered
    // fatal signal bumps the epoch. Sweep kills are excluded from it, so they
    // cannot abort the exec they belong to. Terminate with the racing signal so
    // the parent observes the real `WIFSIGNALED` status instead of a clean exit
    // or the sweep's own SIGKILL. The epoch and signal number come from one
    // packed snapshot, so they cannot be mismatched.
    let racing_signal = process.signal_manager().ok().and_then(|manager| {
        let (epoch, signo) = manager.fatal_signal_snapshot();
        (fatal_snapshot.map(|snapshot| snapshot.0) != Some(epoch)).then_some(signo)
    });
    if let Some(signo) = racing_signal {
        do_exit_from_signal(signo as i32);
        return true;
    }
    // A group exit already marked without an epoch bump is `exit_group(2)`; its
    // own exit code is authoritative.
    if process.is_group_exited() {
        do_exit(process.exit_code(), true);
        return true;
    }

    // If the surviving thread is not the group leader, move the thread-group
    // identity onto it here, while this phase can still sleep. The number
    // directory entry moves once and the thread adopts the group number;
    // membership and cgroup key on the stable identity and need no change, so
    // the address-space exchange below stays a pure pointer swap. Takeover also
    // re-verifies the single-survivor invariant; failing it is fatal, otherwise
    // a late sibling would keep running against the old image.
    if !process.assume_leader_identity(&current()) {
        error!("exec_de_thread: leader identity takeover failed after the sibling sweep");
        do_exit(Signo::SIGSEGV as i32, true);
        return true;
    }
    // Linux `de_thread()` replaces the surviving leader's parent contract with
    // SIGCHLD before `begin_new_exec()` goes on to unshare files and install the
    // image. From here the old group cannot be resumed, so every later failure
    // is fatal and must still report the new contract.
    process.commit_exec_parent_contract();
    false
}

/// Tears down the current user thread and optionally terminates its siblings.
///
/// `exit_code` records the thread's status; `group_exit` requests SIGKILL for
/// surviving siblings. This marks the thread exited and returns to its trap
/// loop; it does not directly terminate the kernel task. Call only in the
/// current user thread's sleepable context, without reentering its teardown.
/// Last-thread resource cleanup precedes parent-visible process completion.
///
/// # Panics
///
/// The current-thread accessor panics if no user-thread runtime is installed.
pub fn do_exit(exit_code: i32, group_exit: bool) {
    do_exit_inner(exit_code, group_exit, false, true);
}

/// Tears down a kernel worker thread without publishing a process status.
///
/// A worker may be the last member after the ordinary threads exited; its
/// teardown must still run the process tail, but it must not replace the
/// status recorded by those threads.
pub fn do_exit_worker() {
    do_exit_inner(0, false, false, false);
}

/// Tears down the current thread after a fatal signal.
///
/// A `de_thread` sibling-sweep target is exempt from the group-exit marking:
/// the execing thread kills it on purpose and must survive the sweep. A target
/// that instead reaches `exit_group(2)` goes through [`do_exit`] and still
/// records the genuine group exit, so the exec aborts.
pub(crate) fn do_exit_from_signal(exit_code: i32) {
    do_exit_inner(exit_code, true, true, true);
}

/// Releases process-owned TEE sessions while the runtime and filesystem remain.
///
/// Runs in the last exiting user thread's sleepable context after TID retirement,
/// with no membership lock held. It uses no user memory or process descriptors.
#[cfg(feature = "tee")]
fn exit_tee() {
    if let Err(err) = tee_kernel::tee::tee_ta_release_sessions() {
        warn!("tee_ta_release_sessions on last-thread exit failed: {err:#010X?}");
    }
}

fn do_exit_inner(exit_code: i32, group_exit: bool, signal_death: bool, record_status: bool) {
    let curr = current();
    let thr = current_user_thread();
    let process = thr.process();

    info!("{} exit with code: {}", curr.id_name(), exit_code);

    // G43 ptrace: a tracer that exits must release its tracees (Linux ptrace_exit),
    // otherwise a tracee parked in ptrace_signal_stop waits forever for a resume
    // that never comes (e.g. crash_dump64 exits without PTRACE_DETACH, leaving
    // system_server main stuck). No-op for a process that attached no tracee.
    process.release_ptrace_children();

    let head = thr.robust_list_head() as *const RobustListHead;
    if !head.is_null() {
        exit_robust_list(head, thr.tid());
    }

    // Publish exit before the bucket sweep: a new user PI state rechecks this
    // flag while holding its bucket lock, closing attachment-after-sweep races.
    thr.set_exit();
    kfutex::global_table().exit_pi(&curr.clone());

    let clear_child_tid = thr.clear_child_tid() as *mut u32;
    if posix_types::UserPtr::from(clear_child_tid)
        .write_vm(0)
        .is_ok()
    {
        let key = process.address_space().and_then(|address_space| {
            let address_space = address_space.lock();
            kfutex::FutexKey::resolve(&address_space, clear_child_tid as usize, false)
        });
        if let Ok(key) = key {
            kfutex::global_table().wake(key, 1, u32::MAX);
            // G43: the join waiter woken by this exit never gets a post-wake
            // settle from us (we are exiting, not returning to user). Settle
            // here so it completes its ART mutator re-acquisition.
            g43_exit_settle();
        }
    }

    // Per-thread TEE session cleanup when this thread holds a session context.
    // tee_session_release_state() is a no-op when none exists. Safe here because
    // do_exit runs after syscall/trap return; tee_session_ctx must not be held.
    #[cfg(feature = "tee")]
    if let Err(e) = tee_kernel::tee::tee_session_release_state() {
        error!("tee_session_release_state on thread exit: {e:#010X?}");
    }

    // Release files before retiring membership so the last thread cannot
    // publish process completion while a sibling still owns descriptors.
    thr.files().exit_files();
    thr.detach_cgroup();
    // Membership removal hands this thread's raw user/system and scheduler
    // runtime to the group totals under the membership lock, reserves the
    // sole last-thread continuation and retires the global TID. The last
    // thread's handoff completes in `complete_process_exit` after cleanup,
    // before the parent can observe it.
    let is_last_thread = process_exit::finish_thread_exit(process, &curr, exit_code, record_status);

    if is_last_thread {
        #[cfg(feature = "tee")]
        exit_tee();

        if let Err(err) = process.exit_signal_handlers() {
            error!("exit_signal_handlers on process exit failed: {err:?}");
        }
        if let Err(err) = process.exit_mm() {
            error!("exit_mm on process exit failed: {err:?}");
        }

        // Detach shared memory before waking the parent, so that
        // waitpid() returns only after segments marked IPC_RMID
        // have been destroyed.
        SHM_MANAGER.lock().clear_proc_shm(process.pid());
        #[cfg(feature = "tee")]
        if let Err(err) = process.clear_tee_runtime_private() {
            error!("clear_tee_runtime_private on process exit failed: {err:?}");
        }

        if let Err(err) = process.exit_fs() {
            error!("exit_fs on process exit failed: {err:?}");
        }
        // Regression guard for the zombie-namespace contract: the socket etc.
        // Checked by unit tests that drive `do_exit()`; re-adding
        // `exit_namespaces()` here makes the still-unreaped identity lose the
        // `/proc/<pid>/ns/*` view that container runtimes pin.
        #[cfg(unittest)]
        assert!(
            process.mnt_ns().is_ok(),
            "do_exit must retain namespaces until wait_reap::release_zombie_namespaces"
        );
        // Namespace release is deferred to reap, like Linux release_task():
        // an unreaped zombie must keep serving /proc/<pid>/ns/* so runtimes
        // can pin the container init's namespaces.
        #[cfg(feature = "tipc")]
        if let Err(err) = process.close_all_tipc_handles() {
            error!("close_all_tipc_handles on process exit failed: {err:?}");
        }

        process_exit::complete_process_exit(process);
    }

    // A `de_thread` sweep target killed by the sweep's fatal signal must not
    // mark the group exited or broadcast a group kill: the execing thread
    // orchestrates that death and must survive it. The exemption applies only to
    // signal deaths, so a sweep target that instead calls `exit_group(2)` still
    // records the genuine group exit and makes the exec abort.
    let sweep_exempt = signal_death && thr.is_exec_sweep_target();
    if group_exit && !sweep_exempt && !process.is_group_exited() {
        process_exit::mark_group_exited(process);
        let sig = SignalInfo::new_kernel(Signo::SIGKILL);
        // `finish_thread_exit()` removed the current thread from the process
        // member table before group-exit delivery, so this broadcast targets
        // only surviving sibling threads.
        for task in kprocess::scheduler::process_tasks(process.as_ref()) {
            let tid = task.as_thread().tid();
            // A sibling may already have exited and needs no delivery.
            let _ = kprocess::process_signals::send_to_thread(None, tid, Some(sig.clone()));
        }
    }
}

// Without reclaim or global victim selection, terminate the allocating
// process so its MM can release backing. A valid exhausted mapping is not an
// unmapped address, and retrying without reclaim cannot make progress.
fn kill_current_process_for_oom(address: usize) {
    warn!(
        "page-fault OOM: killing pid={} at {address:#x}",
        current_user_thread().pid()
    );
    // Ordinary SIGKILL has no receipt and PendingSignals queues only its bit,
    // without allocating a node, so signal admission cannot return QueueFull.
    // Released signal configuration instead makes raise_signal_fatal exit
    // directly. This current-user-thread call therefore has no error result.
    raise_signal_fatal(SignalInfo::new_kernel(Signo::SIGKILL))
        .expect("ordinary SIGKILL admission requires no signal queue storage");
}

/// Queues a fatal signal for the current thread or exits the thread.
///
/// Runs in current-user-thread context. Synchronous faults must be delivered to
/// the faulting thread: user handlers such as Smithay's SIGBUS guard keep
/// thread-local state, so queueing through the process-wide pending set could
/// run the handler on a thread that cannot recover the fault. If the current
/// thread does not accept the signal, calls [`do_exit`] with the signal number.
///
/// # Errors
///
/// Forwards thread signal-manager errors when the runtime is gone.
///
/// # Panics
///
/// The current-user-thread accessor panics outside a user-thread runtime.
pub fn raise_signal_fatal(sig: SignalInfo) -> KResult<()> {
    let signo = sig.signo();
    info!("Send fatal signal {signo:?} to the current thread");
    let thr = current_user_thread();
    // Publish the stopping signal's siginfo for PTRACE_GETSIGINFO so crash_dump64
    // can record si_signo/si_code/si_addr in the tombstone. Layout matches the
    // Linux siginfo_t prefix: slot0 = signo|errno<<32, slot1 = code, slot2 = addr.
    let mut siginfo = [0_u64; kprocess::SIGINFO_SLOTS];
    siginfo[0] = (signo as u32 as u64) | ((sig.errno() as u32 as u64) << 32);
    siginfo[1] = sig.code() as u32 as u64;
    if let Some(addr) = sig.fault_address() {
        siginfo[2] = addr as u64;
    }
    thr.publish_ptrace_siginfo(siginfo);
    if signo == ksignal::Signo::SIGABRT {
        ktask::g57ring::dump(kprocess::current_user_pid() as usize);
    }
    let queued = thr
        .signal_manager()
        .send_signal(ksignal::SignalNotification::kernel_fallback(sig))?;
    if g43_gate_on() {
        // Disposition at fault time distinguishes a missing/reset handler
        // (Default -> terminate) from a registered handler that declines
        // (Handler -> ART FaultManager re-raise) and from a frame-setup failure.
        let disposition = thr
            .signal_manager()
            .process()
            .signal_action(signo)
            .map(|action| match action.disposition {
                ksignal::SignalDisposition::Default => "Default",
                ksignal::SignalDisposition::Ignore => "Ignore",
                ksignal::SignalDisposition::Handler(_) => "Handler",
            })
            .unwrap_or("query-failed");
        warn!(
            "G43 raise_signal_fatal signo={signo:?} queued={queued} disposition={disposition} \
             pid={} tid={}",
            thr.pid(),
            thr.tid(),
        );
    }
    if queued {
        ktask::signal_task(&current());
    } else if thr.ptrace_tracer() != 0 && signo != ksignal::Signo::SIGKILL {
        // G43 ptrace: a ptrace-attached tracee with no handler stops on the fatal
        // signal (signal-delivery-stop) so the tracer can inspect it, instead of
        // terminating the group immediately. SIGKILL is never ptrace-stoppable.
        // Only active when attached; the untraced fatal path is unchanged.
        if ptrace_signal_stop(&thr, signo as i32) {
            do_exit_from_signal(signo as i32);
        }
    } else {
        do_exit_from_signal(signo as i32);
    }

    Ok(())
}

/// Queues a synchronous fault for the current thread on its user-return path.
///
/// Unlike process-directed delivery, another thread cannot consume this fault.
/// If the fault is blocked or ignored, terminates the group with signal status.
/// The caller must be the current user task, outside interrupt/locked context,
/// and must pass kernel-generated fault information, never supplied siginfo.
pub fn raise_current_thread_fault(sig: SignalInfo) -> KResult<()> {
    let signo = sig.signo();
    if !current_user_thread()
        .signal_manager()
        .send_signal(ksignal::SignalNotification::kernel_fallback(sig))?
    {
        do_exit_from_signal(128 + signo as i32);
    }
    Ok(())
}

/// Handles one pending signal and returns the action that was performed.
///
/// `thr` and `uctx` must belong to the current user thread. `restore_blocked`
/// supplies the optional mask restoration passed to its signal manager.
/// Terminate/CoreDump/Stop actions perform group teardown; handlers and continue
/// actions retain the signal manager's context changes. Only Handler resolves
/// syscall restart state; Continue must not suppress the no-handler path.
/// Stop currently exits with code 1, and CoreDump exits without generating a
/// core file.
/// This may block and must not run in interrupt context.
/// Exited threads do not dequeue signals or construct further user frames.
///
/// # Returns
///
/// The OS action just performed, or `None` when nothing was delivered.
/// [`SignalOsAction::Handler`] means a user handler folded any restart code.
/// [`SignalOsAction::Continue`] means default `SIGCONT` was consumed and the
/// restart code is still the caller's to rewrite.
pub fn check_signals(
    thr: &Thread,
    uctx: &mut UserContext,
    restore_blocked: Option<SignalSet>,
) -> Option<SignalOsAction> {
    // do_exit returns to the kernel loop; its remaining iterations must not
    // touch user mappings or repeat teardown after membership/MM release.
    if thr.is_exiting() {
        return None;
    }
    let (sig, os_action) = thr.signal_manager().check_signals(uctx, restore_blocked)?;

    let signo = sig.signo();
    match os_action {
        SignalOsAction::Terminate | SignalOsAction::CoreDump => {
            // G43 ptrace: a ptrace-attached tracee receiving a fatal signal stops
            // (signal-delivery-stop) so the tracer (crash_dump64) can read its
            // registers/memory and build a tombstone, instead of terminating
            // immediately. Only active when attached (ptrace_tracer != 0), so the
            // normal fatal-signal path is unchanged for untraced threads.
            if thr.ptrace_tracer() != 0 {
                if ptrace_signal_stop(thr, signo as i32) {
                    do_exit_from_signal(signo as i32);
                }
            } else {
                do_exit_from_signal(signo as i32);
            }
        }
        SignalOsAction::Stop => do_exit_from_signal(1),
        SignalOsAction::Continue | SignalOsAction::Handler => {}
    }
    Some(os_action)
}

/// Blocks a ptrace-attached tracee in a signal-delivery-stop until the tracer
/// resumes it (`PTRACE_CONT`/`PTRACE_DETACH`).
///
/// Records the stopping signal, wakes the tracer's `waitpid`, then blocks on the
/// tracee's resume event. Returns `true` when the tracee was detached (the fatal
/// signal should now terminate it) and `false` when the tracer continued it
/// (suppress the signal). Runs in the sleepable user-return signal path.
fn ptrace_signal_stop(thr: &kprocess::Thread, signo: i32) -> bool {
    use core::{future::poll_fn, task::Poll};

    // G43 bring-up workaround: `xkernel.noptracestop=1` skips the ptrace stop so
    // a fatal signal is delivered directly instead of parking the tracee until
    // crash_dump64 detaches. crash_dump64's tombstone pipeline can stall (procfs
    // / tombstoned IPC), leaving system_server main parked forever; skipping the
    // stop lets the boot proceed toward Launcher.
    if noptracestop_on() {
        return false;
    }
    thr.ptrace_stop(signo);
    // Wake the tracer's waitpid so it observes the stop.
    if let Ok(task) = kprocess::task_by_tid(thr.ptrace_tracer())
        && let Some(tracer_thr) = task.try_as_thread()
    {
        tracer_thr.process().wake_ptrace_child_event();
    }
    // Block until the tracer clears the stop (CONT/DETACH). Register before the
    // recheck so a resume racing the registration is not lost.
    ktask::future::block_on(poll_fn(|cx| {
        if thr.ptrace_stop_signal() == 0 {
            return Poll::Ready(());
        }
        let mut registrations = kpoll::PollRegistrations::new();
        let mut context = registrations.context(cx);
        let _ = context.register(thr.ptrace_resume_event());
        drop(context);
        if thr.ptrace_stop_signal() == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }));
    // Detached (tracer cleared) -> terminate; continued -> suppress the signal.
    thr.ptrace_tracer() == 0
}

/// Drains pending signals around `between_scans`, then applies syscall restart.
///
/// The restart code is recorded before either drain. Every drain in this call
/// shares one handler flag. That flag drops the restart-block when the recorded
/// code is [`LinuxError::ERESTART_RESTARTBLOCK`]. The no-handler rewrite runs
/// only after those drains, so signal delivery still sees the code and can
/// publish `EINTR` into the handler frame. Default `SIGCONT` does not install
/// a handler, so the no-handler rewrite still runs.
///
/// `between_scans` is the timer poll and preemption check on the real return
/// path. One rescan then delivers a signal queued there. A handler ends the
/// drain so userspace runs it; further signals stay pending for the next return.
fn apply_syscall_restart(
    thr: &Thread,
    uctx: &mut UserContext,
    runtime_action: UserThreadRuntimeAction,
    between_scans: impl FnOnce(),
) {
    let restart_error = uctx.syscall_restart_error();
    let mut has_installed_handler = scan_installed_handler(thr, uctx);
    between_scans();
    // One rescan, not a loop on the interrupt flag. A peer that keeps posting
    // signals would otherwise hold this thread in the kernel: the flag never
    // stays clear, the handler never runs, and the CPU is never yielded.
    // Keep the first installed handler frame until userspace has run it. A
    // timer/preemption signal queued after that frame stays pending, with its
    // interrupt notification intact, for a later return (including sigreturn).
    // This intentionally does not promise immediate delivery inside a handler.
    if !has_installed_handler && current().is_interrupted() {
        let curr = current();
        // Clear only because this scan follows. A sender that races it keeps
        // the notification for the next return.
        curr.clear_interrupt();
        has_installed_handler = scan_installed_handler(thr, uctx);
    }
    if has_installed_handler && matches!(restart_error, Some(LinuxError::ERESTART_RESTARTBLOCK)) {
        current_user_thread().clear_restart_block();
    }
    restart_syscall_without_handler(uctx, runtime_action, has_installed_handler);
}

/// Non-handler signals one drain may consume before it stops.
///
/// A handler stops the drain immediately. This cap bounds the rest, so a sender
/// that re-queues signals between dequeues cannot spin the return path.
const MAX_NONHANDLER_SIGNALS_PER_DRAIN: usize = 8;

/// Returns whether this drain installed a user handler.
fn scan_installed_handler(thr: &Thread, uctx: &mut UserContext) -> bool {
    let mut delivered = 0;
    while delivered < MAX_NONHANDLER_SIGNALS_PER_DRAIN {
        let Some(action) = check_signals(thr, uctx, None) else {
            return false;
        };
        if matches!(action, SignalOsAction::Handler) {
            #[cfg(target_arch = "x86_64")]
            if g43_gate_on() {
                ktask::tf_arm::arm();
            }
            return true;
        }
        delivered += 1;
    }
    // The queue is still being refilled. Yield once so a same-CPU sender can
    // run, then leave the rest pending for a later return.
    if current().is_interrupted() {
        ktask::yield_now();
    }
    false
}

/// Replays one user-return restart decision without entering the trap loop.
#[cfg(unittest)]
pub fn replay_user_return_restart_for_test(
    thr: &Thread,
    uctx: &mut UserContext,
    skip_restart: bool,
) {
    replay_user_return_restart_with_gap_for_test(thr, uctx, skip_restart, || {});
}

/// Replays the return path with a hook between the first drain and the rescan.
///
/// Queue the late signal inside `between_scans`, then `interrupt()` the current
/// task. A queued signal left with a clear interrupt flag is not scanned again
/// before the restart rewrite.
#[cfg(unittest)]
pub fn replay_user_return_restart_with_gap_for_test(
    thr: &Thread,
    uctx: &mut UserContext,
    skip_restart: bool,
    between_scans: impl FnOnce(),
) {
    let runtime_action = if skip_restart {
        UserThreadRuntimeAction::SkipSyscallRestart
    } else {
        UserThreadRuntimeAction::Continue
    };
    apply_syscall_restart(thr, uctx, runtime_action, between_scans);
}

/// Rewinds a restartable syscall when no user handler was installed.
///
/// Timed futex wait uses [`LinuxError::ERESTART_RESTARTBLOCK`]: the syscall
/// number becomes `restart_syscall` so the stored absolute deadline still
/// applies. `SA_RESTART` is not consulted here. That flag only affects
/// [`LinuxError::ERESTARTSYS`] when a userspace handler actually runs, and a
/// delivered handler turns `ERESTART_RESTARTBLOCK` into `EINTR`. The caller
/// drops the restart-block in that case.
///
/// Consuming a default `SIGCONT` does not install a handler. The caller waits
/// until the signal scan finishes so a later handler can still reject restart.
/// `sigreturn` has already restored a context whose restart was decided.
fn restart_syscall_without_handler(
    uctx: &mut UserContext,
    runtime_action: UserThreadRuntimeAction,
    has_installed_handler: bool,
) {
    if has_installed_handler || runtime_action == UserThreadRuntimeAction::SkipSyscallRestart {
        return;
    }
    let Some(err) = uctx.syscall_restart_error() else {
        return;
    };

    match err {
        LinuxError::ERESTARTSYS | LinuxError::ERESTARTNOINTR | LinuxError::ERESTARTNOHAND => {
            uctx.rollback_syscall();
        }
        LinuxError::ERESTART_RESTARTBLOCK => {
            uctx.restart_with_syscall(Sysno::restart_syscall as usize);
        }
        _ => {}
    }
}

// x86 exposes syscall-origin state through set_sysno; other architectures keep
// it private to trap entry. Do not add an architecture API just for these tests.
#[cfg(all(unittest, target_arch = "x86_64"))]
unittest::path_mod_test!(tests, "../ut-tests/runtime/tests.rs");

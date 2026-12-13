// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `ptrace(2)` — minimal cross-task inspection for Android `crash_dump64`.
//!
//! Android's crash dumper attaches to a crashing thread and reads its register
//! set and memory to build a tombstone (abort message + backtrace). This is a
//! pragmatic subset of Linux ptrace aimed at that read-only inspection path:
//! `PTRACE_SEIZE`/`ATTACH` authorize and record the tracer, `PTRACE_GETREGS`/
//! `GETREGSET`/`GETSIGINFO` export the stop-state snapshot published by the
//! user-return runtime, and `PTRACE_PEEKDATA`/`PEEKUSER` read the tracee's
//! address space. Stop/resume requests (`INTERRUPT`/`CONT`/`SYSCALL`) are
//! accepted as no-ops because the crashing tracee is already blocked waiting
//! for the dumper; full single-step/stop semantics are not modelled.
//!
//! The register snapshot is captured at the trap that led to the tracee's block
//! (see `kprocess::Thread::publish_ptrace_regs`), gated by `xkernel.ptrace_regs=1`
//! so the user-return hot path pays nothing when tombstones are not collected.

use alloc::sync::Arc;

use kerrno::{KError, KResult};
use kprocess::AsThread;
#[cfg(target_arch = "x86_64")]
use linux_raw_sys::ptrace::PTRACE_GETREGS;
use linux_raw_sys::ptrace::{
    PTRACE_ATTACH, PTRACE_CONT, PTRACE_DETACH, PTRACE_GETEVENTMSG, PTRACE_GETREGSET,
    PTRACE_GETSIGINFO, PTRACE_INTERRUPT, PTRACE_PEEKDATA, PTRACE_PEEKTEXT, PTRACE_PEEKUSR,
    PTRACE_SEIZE, PTRACE_SETOPTIONS, PTRACE_SYSCALL, PTRACE_TRACEME,
};
use memaddr::VirtAddr;
use posix_types::{IoVec, UserPtr};

/// `ptrace(request, pid, addr, data)`.
///
/// Dispatches the read-only inspection subset used by `crash_dump64`. `addr` and
/// `data` carry request-specific operands (a tracee address, a user buffer, or a
/// register offset); see each arm for the Linux operand convention.
pub(crate) fn sys_ptrace(request: u32, pid: u32, addr: usize, data: usize) -> KResult<isize> {
    match request {
        PTRACE_TRACEME => {
            // Linux marks the caller traceable by its parent; the parent's
            // subsequent attach authorizes inspection. Record the parent as the
            // tracer so a following GETREGS/PEEKDATA from the parent succeeds.
            let caller = kprocess::current_user_thread();
            caller.set_ptrace_tracer(kprocess::current_user_ppid() as u32);
            Ok(0)
        }
        PTRACE_ATTACH | PTRACE_SEIZE => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            let caller = kprocess::current_user_thread();
            kprocess::ptrace::check_attach_real_creds_access(&caller, target)?;
            target.set_ptrace_tracer(caller.tid() as u32);
            // Linux reparents the tracee to the tracer for wait purposes; record
            // it in the tracer's ptrace-child list so waitpid reports its stops.
            caller.process().attach_ptrace_child(target.process());
            Ok(0)
        }
        PTRACE_DETACH => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            let caller = kprocess::current_user_thread();
            caller.process().detach_ptrace_child(target.process());
            target.set_ptrace_tracer(0);
            // Release a tracee blocked in a signal-stop; with the tracer cleared
            // it terminates on the pending fatal signal.
            target.clear_ptrace_stop();
            target.wake_ptrace_resume();
            Ok(0)
        }
        #[cfg(target_arch = "x86_64")]
        PTRACE_GETREGS => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            let regs = target.ptrace_regs().ok_or(KError::Io)?;
            UserPtr::<u64>::from(data)
                .write_vm_slice(&regs)
                .map_err(|_| KError::BadAddress)?;
            Ok(0)
        }
        PTRACE_GETREGSET => getregset(pid, addr, data),
        PTRACE_GETSIGINFO => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            let siginfo = target.ptrace_siginfo().ok_or(KError::Io)?;
            UserPtr::<u64>::from(data)
                .write_vm_slice(&siginfo)
                .map_err(|_| KError::BadAddress)?;
            Ok(0)
        }
        PTRACE_PEEKDATA | PTRACE_PEEKTEXT => peek_data(pid, addr, data),
        PTRACE_PEEKUSR => peek_user(pid, addr, data),
        PTRACE_GETEVENTMSG => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            // No ptrace event (clone/exec/exit) is modelled; report zero.
            UserPtr::<u64>::from(data)
                .write_vm(0)
                .map_err(|_| KError::BadAddress)?;
            Ok(0)
        }
        PTRACE_CONT | PTRACE_SYSCALL => {
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            // Resume a tracee blocked in a signal-stop, suppressing the stopping
            // signal (the tracer passed no signal to re-deliver). The tracee
            // stays attached; a re-fault stops it again.
            target.clear_ptrace_stop();
            target.wake_ptrace_resume();
            Ok(0)
        }
        PTRACE_INTERRUPT | PTRACE_SETOPTIONS => {
            // The crashing tracee is already blocked waiting for the dumper;
            // interrupt/options are accepted without modelling full ptrace-stop
            // semantics. Validate the tracer relationship.
            let task = target_task(pid)?;
            let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
            check_tracer(target)?;
            Ok(0)
        }
        _ => Err(KError::InvalidInput),
    }
}

/// Resolves `pid` to a live task handle (kept alive by the caller so the borrowed
/// thread reference stays valid).
fn target_task(pid: u32) -> KResult<ktask::KtaskRef> {
    kprocess::task_by_tid(pid)
}

/// Confirms the caller is the recorded tracer of `target`.
fn check_tracer(target: &kprocess::Thread) -> KResult<()> {
    let caller = kprocess::current_user_thread();
    if target.ptrace_tracer() == caller.tid() as u32 {
        Ok(())
    } else {
        Err(KError::OperationNotPermitted)
    }
}

/// `PTRACE_GETREGSET`: exports a register set through the user `iovec` at `data`.
///
/// Only `NT_PRSTATUS` (the general register set) is supported; the snapshot is
/// written as `u64` slots bounded by the descriptor's byte length.
fn getregset(pid: u32, addr: usize, data: usize) -> KResult<isize> {
    const NT_PRSTATUS: usize = 1;
    if addr != NT_PRSTATUS {
        return Err(KError::InvalidInput);
    }
    let task = target_task(pid)?;
    let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
    check_tracer(target)?;
    let regs = target.ptrace_regs().ok_or(KError::Io)?;
    let iov = UserPtr::<IoVec>::from(data)
        .read_vm()
        .map_err(|_| KError::BadAddress)?;
    if iov.iov_len < 0 {
        return Err(KError::InvalidInput);
    }
    let slots = (iov.iov_len as usize / 8).min(regs.len());
    UserPtr::<u64>::from(iov.iov_base as usize)
        .write_vm_slice(&regs[..slots])
        .map_err(|_| KError::BadAddress)?;
    Ok(0)
}

/// `PTRACE_PEEKDATA`: reads one word from the tracee's address space at `addr`.
///
/// The word is the syscall return value; Linux also stores it through `data`
/// when that pointer is non-null (glibc reads the return value).
fn peek_data(pid: u32, addr: usize, data: usize) -> KResult<isize> {
    let task = target_task(pid)?;
    let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
    check_tracer(target)?;
    let caller = kprocess::current_user_thread();
    let word = if Arc::ptr_eq(target.process(), caller.process()) {
        // Same address space: fault-protected user copy, no remote MM lock.
        UserPtr::<u64>::from(addr)
            .read_vm()
            .map_err(|_| KError::Io)?
    } else {
        let aspace = target.process().address_space()?;
        let mm = aspace.lock();
        let mut buf = [0_u8; 8];
        mm.read(VirtAddr::from(addr), &mut buf)?;
        u64::from_le_bytes(buf)
    };
    if let Some(out) = UserPtr::<u64>::from(data).check_non_null() {
        out.write_vm(word).map_err(|_| KError::BadAddress)?;
    }
    Ok(word as isize)
}

/// `PTRACE_PEEKUSR`: reads one word from the tracee's register snapshot.
///
/// `addr` is a byte offset into `struct user_regs_struct`; only aligned 8-byte
/// slots within the snapshot are readable.
fn peek_user(pid: u32, addr: usize, data: usize) -> KResult<isize> {
    let task = target_task(pid)?;
    let target = task.try_as_thread().ok_or(KError::NoSuchProcess)?;
    check_tracer(target)?;
    let regs = target.ptrace_regs().ok_or(KError::Io)?;
    if !addr.is_multiple_of(8) || addr / 8 >= regs.len() {
        return Err(KError::Io);
    }
    let word = regs[addr / 8];
    if let Some(out) = UserPtr::<u64>::from(data).check_non_null() {
        out.write_vm(word).map_err(|_| KError::BadAddress)?;
    }
    Ok(word as isize)
}

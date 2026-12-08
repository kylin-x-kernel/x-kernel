// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Generic signal-management syscalls.

use core::{future::poll_fn, task::Poll};

use kerrno::{KError, KResult, LinuxError};
use kfd_objects::signalfd::{Signalfd, SignalfdFlags};
use khal::uspace::UserContext;
use kpoll::PollRegistrations;
use kprocess::Pid;
use ksignal::{SignalInfo, SignalSet, SignalStack, Signo};
use linux_raw_sys::general::{
    MINSIGSTKSZ, O_NONBLOCK, O_RDWR, SI_TKILL, SI_USER, SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK,
    SS_DISABLE, SS_ONSTACK, timespec,
};
use posix_process::check_signals;
use posix_types::{
    TimeSpanLike, UserConstPtr, UserPtr, k_sigaction, k_sigaltstack, k_siginfo, k_sigset,
};

/// Manipulates the signal mask for the current thread.
///
/// See <https://man7.org/linux/man-pages/man2/rt_sigprocmask.2.html>.
pub(crate) fn sys_rt_sigprocmask(
    how: i32,
    set: UserConstPtr<k_sigset>,
    oldset: UserPtr<k_sigset>,
    sigsetsize: usize,
) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;

    let current_thread = kprocess::current_user_thread();
    let signal = current_thread.signal_manager();
    let old = signal.blocked();

    if let Some(oldset) = oldset.check_non_null() {
        oldset.write_vm(old.into())?;
    }

    if let Some(set) = set.check_non_null() {
        let set: SignalSet = set.read_vm()?.into();
        let set = match how as u32 {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(KError::InvalidInput),
        };

        debug!("sys_rt_sigprocmask <= {set:?}");
        signal.set_blocked(set);
    }

    Ok(0)
}

/// Sets or retrieves the action for a signal.
///
/// See <https://man7.org/linux/man-pages/man2/rt_sigaction.2.html>.
pub(crate) fn sys_rt_sigaction(
    signo: u32,
    act: UserConstPtr<k_sigaction>,
    oldact: UserPtr<k_sigaction>,
    sigsetsize: usize,
) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;

    let signo = Signo::from_raw(signo).ok_or(KError::InvalidInput)?;
    if matches!(signo, Signo::SIGKILL | Signo::SIGSTOP) {
        return Err(KError::InvalidInput);
    }

    let current_thread = kprocess::current_user_thread();
    let new_action = act
        .check_non_null()
        .map(UserConstPtr::read_vm)
        .transpose()?
        .map(Into::into);
    debug!("sys_rt_sigaction <= signo: {signo:?}, act: {new_action:?}");
    let old_action = current_thread
        .process()
        .signal_manager()?
        .replace_signal_action(signo, new_action)?;

    if let Some(oldact) = oldact.check_non_null() {
        oldact.write_vm(old_action.into())?;
    }
    Ok(0)
}

/// Returns the set of pending signals.
///
/// See <https://man7.org/linux/man-pages/man2/rt_sigpending.2.html>.
pub(crate) fn sys_rt_sigpending(set: UserPtr<k_sigset>, sigsetsize: usize) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;
    set.write_vm(
        kprocess::current_user_thread()
            .signal_manager()
            .pending()
            .into(),
    )?;
    Ok(0)
}

fn make_siginfo(signo: u32, code: i32) -> KResult<Option<SignalInfo>> {
    if signo == 0 {
        return Ok(None);
    }
    let signo = Signo::from_raw(signo).ok_or(KError::InvalidInput)?;
    Ok(Some(SignalInfo::new_user(
        signo,
        code,
        kprocess::current_user_thread().pid(),
    )))
}

/// Translates a caller-supplied process PID into the root number the process
/// table is keyed on.
///
/// PID arguments are written in the caller's active PID namespace — the same
/// view `getpid(2)`/`getppid(2)` and the `clone`/`fork` return value use — so
/// a `CLONE_NEWPID` child passing its own `getpid()` (1) must resolve to
/// itself, not to whatever holds the root number 1. A number no published
/// process carries in the caller's namespace is `ESRCH`, matching Linux
/// where a namespace-invisible PID does not exist; callers in the root
/// namespace skip the work entirely. Root numbers leak through root-keyed
/// surfaces such as the /proc listing until per-namespace procfs lands; the
/// boundary deliberately does NOT paper over that leak by falling back,
/// because doing so would let a namespace-internal caller reach outside it.
fn translate_caller_pid(pid: Pid) -> KResult<Pid> {
    let current = kprocess::current_user_thread();
    let observer = current.process().active_pid_namespace();
    if observer.is_root() {
        return Ok(pid);
    }
    kprocess::Process::resolve_pid_in_namespace(pid, &observer).ok_or(KError::NoSuchProcess)
}

/// Sends a signal to a process or process group.
///
/// See <https://man7.org/linux/man-pages/man2/kill.2.html>.
pub(crate) fn sys_kill(pid: i32, signo: u32) -> KResult<isize> {
    debug!("sys_kill: pid = {pid}, signo = {signo}");
    let sig = make_siginfo(signo, SI_USER as _)?;

    let signo = sig.as_ref().map(SignalInfo::signo);
    match pid {
        1.. => {
            let pid = translate_caller_pid(pid as _)?;
            kprocess::process_signals::check_process_signal(pid, signo)?;
            kprocess::process_signals::send_to_process(pid, sig)?
        }
        0 => {
            let pgid = kprocess::current_user_thread().process().group().pgid();
            kprocess::process_signals::send_to_process_group_checked(pgid, sig)?;
        }
        -1 => {
            kprocess::process_signals::send_to_all_processes_checked(sig)?;
        }
        ..-1 => {
            let pgid = pid.checked_neg().ok_or(KError::InvalidInput)? as Pid;
            kprocess::process_signals::send_to_process_group_checked(pgid, sig)?;
        }
    }
    Ok(0)
}

/// Sends a signal to a specific thread.
///
/// See <https://man7.org/linux/man-pages/man2/tkill.2.html>.
pub(crate) fn sys_tkill(tid: Pid, signo: u32) -> KResult<isize> {
    let sig = make_siginfo(signo, SI_TKILL)?;
    let signo = sig.as_ref().map(SignalInfo::signo);
    kprocess::process_signals::check_thread_signal(None, tid, signo)?;
    kprocess::process_signals::send_to_thread(None, tid, sig)?;
    Ok(0)
}

/// Sends a signal to a thread within a specific thread group.
///
/// See <https://man7.org/linux/man-pages/man2/tgkill.2.html>.
pub(crate) fn sys_tgkill(tgid: Pid, tid: Pid, signo: u32) -> KResult<isize> {
    let sig = make_siginfo(signo, SI_TKILL)?;
    let tgid = translate_caller_pid(tgid)?;
    let signo = sig.as_ref().map(SignalInfo::signo);
    kprocess::process_signals::check_thread_signal(Some(tgid), tid, signo)?;
    // G43: ART raises SIGABRT via tgkill after writing the CHECK abort message to
    // logd; dump the per-pid recent-logd ring so the "Check failed:" condition is
    // captured even though the fatal record itself may miss the socket hooks.
    if signo == Some(ksignal::Signo::SIGABRT) {
        crate::g57cap::dump_ring(kprocess::current_user_pid() as usize);
    }
    kprocess::process_signals::send_to_thread(Some(tgid), tid, sig)?;
    Ok(0)
}

/// Rejects a user-supplied `siginfo` record unless its sender claim is one a
/// plain caller may make.
///
/// Linux only lets a thread send a kernel-originated (`si_code >= 0`) or
/// `SI_TKILL` record to itself; anything else would forge another sender.
/// `target_id` is the identity that syscall compares with the caller's TID:
/// the `rt_sigqueueinfo(2)` target, the `rt_tgsigqueueinfo(2)` thread, or the
/// thread-group ID a pidfd names.
fn check_queued_siginfo_authority(target_id: Pid, sig: &SignalInfo) -> KResult<()> {
    if kprocess::current_user_thread().tid() != target_id
        && (sig.code() >= 0 || sig.code() == SI_TKILL)
    {
        return Err(KError::OperationNotPermitted);
    }
    Ok(())
}

/// Builds a queued signal payload for `rt_sigqueueinfo`-style syscalls.
///
/// `target_id` is the identity the calling syscall compares with the caller's
/// TID and must use the same numbering as `current_user_thread()`. For
/// `rt_sigqueueinfo(2)` that is the translated pid argument; for
/// `rt_tgsigqueueinfo(2)` it is the target thread.
pub(crate) fn make_queue_signal_info(
    target_id: Pid,
    signo: u32,
    sig: UserConstPtr<k_siginfo>,
) -> KResult<Option<SignalInfo>> {
    if signo == 0 {
        return Ok(None);
    }

    let signo = Signo::from_raw(signo).ok_or(KError::InvalidInput)?;
    let mut sig: SignalInfo = sig.read_vm()?.into();
    sig.set_signo(signo);
    check_queued_siginfo_authority(target_id, &sig)?;
    Ok(Some(sig))
}

/// Builds the signal payload for `pidfd_send_signal(2)`.
///
/// Unlike `rt_sigqueueinfo(2)`, Linux accepts a NULL `siginfo` here and
/// synthesizes the `kill(2)`-style `SI_USER` record itself
/// (`prepare_kill_siginfo`), so a pidfd-directed `SIGKILL` is valid on its
/// own. systemd depends on that form for every pidfd kill, including the
/// frozen user-namespace helper it must terminate while setting up a unit.
///
/// A supplied record must name the same signal as the syscall argument
/// (`EINVAL`), and a kernel or `SI_TKILL` code is only accepted when the
/// caller targets itself (`EPERM`). Signal zero still copies and validates a
/// supplied record, including the sender rule, before it becomes a no-op
/// probe.
pub(crate) fn make_pidfd_signal_info(
    tgid: Pid,
    signo: u32,
    sig: UserConstPtr<k_siginfo>,
) -> KResult<Option<SignalInfo>> {
    if signo == 0 {
        // Linux copies the record and runs both checks before
        // `kill_pid_info()` turns signal zero into a permission-only probe.
        let Some(sig) = sig.check_non_null() else {
            return Ok(None);
        };
        let info: SignalInfo = sig.read_vm()?.into();
        if info.raw_signo() != 0 {
            return Err(KError::InvalidInput);
        }
        check_queued_siginfo_authority(tgid, &info)?;
        return Ok(None);
    }

    let signo = Signo::from_raw(signo).ok_or(KError::InvalidInput)?;
    let Some(sig) = sig.check_non_null() else {
        let current = kprocess::current_user_thread();
        let mut info = SignalInfo::new_user(signo, SI_USER as _, current.pid());
        // `prepare_kill_siginfo()` reports the sender's real UID as well.
        info.set_sender_uid(kprocess::current_cred().ruid());
        return Ok(Some(info));
    };

    let info: SignalInfo = sig.read_vm()?.into();
    if info.raw_signo() != signo as i32 {
        return Err(KError::InvalidInput);
    }
    check_queued_siginfo_authority(tgid, &info)?;
    Ok(Some(info))
}

/// Queues a real-time signal with additional information to a process.
///
/// Linux's ABI is `(pid, signo, siginfo *)`, without a signal-set size.
pub(crate) fn sys_rt_sigqueueinfo(
    tgid: Pid,
    signo: u32,
    sig: UserConstPtr<k_siginfo>,
) -> KResult<isize> {
    let tgid = translate_caller_pid(tgid)?;
    let sig = make_queue_signal_info(tgid, signo, sig)?;
    let signo = sig.as_ref().map(SignalInfo::signo);
    kprocess::process_signals::check_process_signal(tgid, signo)?;
    kprocess::process_signals::send_to_process(tgid, sig)?;
    Ok(0)
}

/// Queues a real-time signal with additional information to a specific thread.
///
/// Linux's ABI is `(tgid, tid, signo, siginfo *)`, without a signal-set size.
pub(crate) fn sys_rt_tgsigqueueinfo(
    tgid: Pid,
    tid: Pid,
    signo: u32,
    sig: UserConstPtr<k_siginfo>,
) -> KResult<isize> {
    let tgid = translate_caller_pid(tgid)?;
    // Linux compares the sender's TID with the target *thread*, not with the
    // thread group, so any thread may queue a kernel-code record to itself.
    let sig = make_queue_signal_info(tid, signo, sig)?;
    let signo = sig.as_ref().map(SignalInfo::signo);
    kprocess::process_signals::check_thread_signal(Some(tgid), tid, signo)?;
    // G43: ART raises SIGABRT via tgkill after writing the CHECK abort message to
    // logd; dump the per-pid recent-logd ring so the "Check failed:" condition is
    // captured even though the fatal record itself may miss the socket hooks.
    if signo == Some(ksignal::Signo::SIGABRT) {
        crate::g57cap::dump_ring(kprocess::current_user_pid() as usize);
    }
    kprocess::process_signals::send_to_thread(Some(tgid), tid, sig)?;
    Ok(0)
}

/// Returns from a signal handler and restores context.
///
/// See <https://man7.org/linux/man-pages/man2/sigreturn.2.html>.
pub(crate) fn sys_rt_sigreturn(uctx: &mut UserContext) -> KResult<isize> {
    #[cfg(target_arch = "x86_64")]
    {
        if let Err(error) = restore_x86_signal(uctx) {
            // Like Linux's badframe path, malformed user state raises SIGSEGV
            // instead of reaching XRSTOR/IRET with unchecked hardware operands.
            posix_process::raise_current_thread_fault(SignalInfo::new_kernel(Signo::SIGSEGV))?;
            return Err(error);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    kprocess::current_user_thread()
        .signal_manager()
        .restore(uctx);
    Ok(uctx.retval() as isize)
}

#[cfg(target_arch = "x86_64")]
fn restore_x86_signal(uctx: &mut UserContext) -> KResult<()> {
    let uc = UserConstPtr::<ksignal::arch::UContext>::from(uctx.sp()).read_vm()?;
    uc.mcontext.validate()?;
    let fp_addr = uc.mcontext.fpregs;
    let fp = if fp_addr == 0 {
        kcpu::ExtendedState::default()
    } else {
        let mut bytes = [0u8; kcpu::SIGNAL_FP_BYTES];
        let prefix = UserConstPtr::<[u8; 512]>::from(fp_addr).read_vm()?;
        bytes[..512].copy_from_slice(&prefix);
        let length = kcpu::signal_fp_length(&prefix)?;
        if length > 512 {
            // The length was bounded by kcpu before copying any extension.
            use kio::Read;
            let address = fp_addr.checked_add(512).ok_or(KError::BadAddress)?;
            osvm::VmBytes::new(address as *const u8, length - 512)
                .read_exact(&mut bytes[512..length])?;
        }
        kcpu::ExtendedState::from_signal_bytes(&bytes[..length])?
    };
    // Publish only fully copied and validated state; no user references survive.
    uc.mcontext.restore(uctx);
    kprocess::current_user_thread()
        .signal_manager()
        .set_blocked(uc.sigmask);
    kcpu::userspace::restore_fp_state(&fp);
    Ok(())
}

/// Waits for a signal from a specified set with an optional timeout.
///
/// Waiter registration failure yields and retries instead of returning
/// `ENOMEM`, which [`rt_sigtimedwait(2)`](https://man7.org/linux/man-pages/man2/rt_sigtimedwait.2.html)
/// does not list as a valid errno.
///
/// See <https://man7.org/linux/man-pages/man2/rt_sigtimedwait.2.html>.
pub(crate) fn sys_rt_sigtimedwait(
    uctx: &mut UserContext,
    set: UserConstPtr<k_sigset>,
    info: UserPtr<k_siginfo>,
    timeout: UserConstPtr<timespec>,
    sigsetsize: usize,
) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;

    let set: SignalSet = set.read_vm()?.into();
    let timeout = if let Some(ts) = timeout.check_non_null() {
        let ts = ts.read_vm()?;
        Some(ts.try_into_time_span()?)
    } else {
        None
    };

    debug!("sys_rt_sigtimedwait => set = {set:?}, timeout = {timeout:?}");

    let current = ktask::current();
    let current_thread = kprocess::current_user_thread();
    let signal = current_thread.signal_manager();

    let old_blocked = signal.blocked();
    signal.set_blocked(old_blocked & !set);

    uctx.set_retval(-LinuxError::EINTR.into_raw() as usize);
    let mut registrations = PollRegistrations::new();
    let wait_signal = poll_fn(|cx| {
        loop {
            if let Some(sig) = signal.dequeue_signal(&set) {
                signal.set_blocked(old_blocked);
                return Poll::Ready(Some(sig));
            }
            if check_signals(&current_thread, uctx, Some(old_blocked)).is_some() {
                return Poll::Ready(None);
            }

            let mut context = registrations.context(cx);
            match current.poll_interrupt(&mut context) {
                // Interrupt won the check/register race: recheck pending signals
                // in this poll instead of sleeping without a registration.
                Ok(Poll::Ready(())) => continue,
                Ok(Poll::Pending) => return Poll::Pending,
                Err(_) => {
                    // Keep the temporary mask and retry; do not surface ENOMEM.
                    // `continue` re-enters dequeue/`check_signals`, so a signal
                    // that arrived around registration failure is not skipped
                    // the way the old restore-and-return-ENOMEM path could.
                    drop(context);
                    ktask::yield_now();
                    continue;
                }
            }
        }
    });

    let sig = match ktask::future::block_on(ktask::future::timeout(timeout, wait_signal)) {
        Err(_) => {
            signal.set_blocked(old_blocked);
            return Err(KError::WouldBlock);
        }
        Ok(None) => return Ok(0),
        Ok(Some(sig)) => sig,
    };
    let signo = sig.signo();

    if let Some(info) = info.check_non_null() {
        info.write_vm(sig.into())?;
    }

    Ok(signo as _)
}

/// Replaces the signal mask and suspends execution until a signal is delivered.
///
/// Completes with [`LinuxError::ERESTARTNOHAND`] so userspace observes `EINTR`,
/// matching POSIX `sigsuspend(2)`. Waiter registration failure yields and retries
/// instead of returning `ENOMEM`, which this syscall must not surface.
///
/// See <https://man7.org/linux/man-pages/man2/sigsuspend.2.html>.
pub(crate) fn sys_rt_sigsuspend(
    _uctx: &mut UserContext,
    set: UserConstPtr<k_sigset>,
    sigsetsize: usize,
) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;

    let current_thread = kprocess::current_user_thread();

    let set: SignalSet = set.read_vm()?.into();
    let signal = current_thread.signal_manager();
    let old_blocked = signal.set_blocked(set);
    signal.set_saved_sigmask(old_blocked);

    wait_for_deliverable_signal()
}

/// Suspends the current user thread without changing its signal mask.
///
/// Runs in sleepable user-thread context. A caught signal runs its handler and
/// then returns `EINTR`, even with `SA_RESTART`. Internally returns
/// [`LinuxError::ERESTARTNOHAND`] so the user-return path can restart the wait
/// when no handler is delivered. Waiter allocation failure yields and retries.
///
/// See <https://man7.org/linux/man-pages/man2/pause.2.html>.
#[cfg(target_arch = "x86_64")]
pub(crate) fn sys_pause() -> KResult<isize> {
    wait_for_deliverable_signal()
}

/// Blocks the current user thread until an unblocked signal is pending.
///
/// Must run in sleepable user-thread context without spinlocks held. Leaves
/// both the active and saved signal masks unchanged; the user-return path
/// handles signal disposition and syscall restart after this wait completes.
fn wait_for_deliverable_signal() -> KResult<isize> {
    let current = ktask::current();
    let current_thread = kprocess::current_user_thread();
    let signal = current_thread.signal_manager();
    let mut registrations = PollRegistrations::new();
    ktask::future::block_on(poll_fn(|cx| {
        loop {
            if !(signal.pending() & !signal.blocked()).is_empty() {
                return Poll::Ready(());
            }
            let mut context = registrations.context(cx);
            match current.poll_interrupt(&mut context) {
                // Interrupt won the check/register race: recheck pending signals
                // in this poll instead of sleeping without a registration.
                Ok(Poll::Ready(())) => continue,
                Ok(Poll::Pending) => return Poll::Pending,
                Err(_) => {
                    // Cannot sleep without a registration. Yield and retry
                    // rather than returning ENOMEM: POSIX/Linux require
                    // these waits to surface only EINTR (via ERESTARTNOHAND).
                    drop(context);
                    ktask::yield_now();
                    continue;
                }
            }
        }
    }));

    Err(KError::from(LinuxError::ERESTARTNOHAND))
}

/// Sets or retrieves the alternate signal stack.
///
/// See <https://man7.org/linux/man-pages/man2/sigaltstack.2.html>.
pub(crate) fn sys_sigaltstack(
    uctx: &UserContext,
    ss: UserConstPtr<k_sigaltstack>,
    old_ss: UserPtr<k_sigaltstack>,
) -> KResult<isize> {
    let current_thread = kprocess::current_user_thread();
    let signal = current_thread.signal_manager();
    let user_sp = uctx.sp();

    if let Some(old_ss) = old_ss.check_non_null() {
        old_ss.write_vm(signal.stack_for_sp(user_sp).into())?;
    }

    if let Some(ss) = ss.check_non_null() {
        if signal.is_on_signal_stack(user_sp) {
            return Err(KError::OperationNotPermitted);
        }

        let mut ss: SignalStack = ss.read_vm()?.into();
        match ss.flags {
            SS_DISABLE => {
                ss = SignalStack {
                    sp: 0,
                    flags: SS_DISABLE,
                    size: 0,
                };
            }
            0 | SS_ONSTACK => {}
            _ => return Err(KError::InvalidInput),
        }

        if ss.disabled() {
            ss = SignalStack {
                sp: 0,
                flags: SS_DISABLE,
                size: 0,
            };
        } else if ss.size < MINSIGSTKSZ as usize {
            return Err(KError::NoMemory);
        }

        signal.set_stack(ss);
    }
    Ok(0)
}

/// Creates or updates a `signalfd` file descriptor.
pub(crate) fn sys_signalfd4(
    fd: i32,
    mask: UserConstPtr<k_sigset>,
    sigsetsize: usize,
    flags: u32,
) -> KResult<isize> {
    posix_types::check_sigset_size(sigsetsize)?;

    // Unknown flag bits are rejected, but on the update path the remaining
    // flags are ignored: Linux only consults them when it allocates a new
    // descriptor (`get_unused_fd_flags`), and callers such as sd-event pass
    // `SFD_CLOEXEC` again when they widen an existing signalfd's mask.
    let flags = SignalfdFlags::from_bits(flags).ok_or(KError::InvalidInput)?;

    let mut mask: SignalSet = mask.read_vm()?.into();
    // SIGKILL and SIGSTOP cannot be caught, so they are silently removed
    // from the signalfd mask — matching Linux do_signalfd4 behavior.
    mask.remove(Signo::SIGKILL);
    mask.remove(Signo::SIGSTOP);

    if fd != -1 {
        let file = kprocess::current_files().get_file(fd)?;
        let signalfd = Signalfd::from_file(&file)?;
        let thread = kprocess::current_user_thread();
        signalfd.update_mask(mask, thread.signal_manager())?;
        return Ok(fd as _);
    }

    let file = Signalfd::new_file(
        mask,
        O_RDWR | (flags.bits() & O_NONBLOCK),
        kprocess::current_cred(),
    )?;

    kprocess::current_files()
        .add_file(file, flags.contains(SignalfdFlags::CLOEXEC))
        .map(|fd| fd as _)
}

unittest::path_mod_test!(tests_signal_number, "../../ut-tests/task/signal_number.rs");

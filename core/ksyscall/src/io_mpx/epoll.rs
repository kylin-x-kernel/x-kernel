// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Epoll syscalls.

use alloc::vec;

use bitflags::bitflags;
use kerrno::{KError, KResult};
use kfd_objects::epoll::{Epoll, EpollEvent, EpollFlags};
use kpoll::IoEvents;
use ktask::future::{self, block_on, poll_io};
use ktime_types::TimeSpan;
use linux_raw_sys::general::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, timespec,
};
use posix_types::{TimeSpanLike, UserConstPtr, UserPtr, k_epoll_event, k_sigset};

bitflags! {
    // Flags for the `epoll_create1` syscall.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct EpollCreateFlags: u32 {
        const CLOEXEC = EPOLL_CLOEXEC;
    }
}

/// Creates an epoll instance.
pub(crate) fn sys_epoll_create1(flags: u32) -> KResult<isize> {
    let flags = EpollCreateFlags::from_bits(flags).ok_or(KError::InvalidInput)?;
    debug!("sys_epoll_create1 <= flags: {flags:?}");

    kprocess::current_files()
        .add_file(
            Epoll::new_file(kprocess::current_cred())?,
            flags.contains(EpollCreateFlags::CLOEXEC),
        )
        .map(|fd| fd as isize)
}

/// Creates an epoll instance (legacy `epoll_create`): `size` must be
/// positive but is otherwise ignored, exactly like `epoll_create1(0)`.
#[cfg(target_arch = "x86_64")]
pub(crate) fn sys_epoll_create(size: i32) -> KResult<isize> {
    if size <= 0 {
        return Err(KError::InvalidInput);
    }
    sys_epoll_create1(0)
}

/// Adds, modifies, or removes an epoll interest.
pub(crate) fn sys_epoll_ctl(
    epfd: i32,
    op: u32,
    fd: i32,
    event: UserConstPtr<k_epoll_event>,
) -> KResult<isize> {
    let result = sys_epoll_ctl_inner(epfd, op, fd, event);
    // Bring-up diagnostic: Android Looper::addFd failures are otherwise
    // reported only as an opaque UNKNOWN_ERROR in userspace.
    if let Err(err) = &result
        && op != EPOLL_CTL_DEL
    {
        let path = kprocess::current_files().get_file(fd).ok().and_then(|f| {
            f.path()
                .absolute_path()
                .ok()
                .map(|p| alloc::format!("{p:?}"))
        });
        warn!("epoll_ctl failed: epfd={epfd} op={op} fd={fd} err={err:?} file={path:?}");
    }
    result
}

fn sys_epoll_ctl_inner(
    epfd: i32,
    op: u32,
    fd: i32,
    event: UserConstPtr<k_epoll_event>,
) -> KResult<isize> {
    let epoll_file = kprocess::current_files().get_file(epfd)?;
    let epoll = Epoll::from_file(&epoll_file)?;
    let file = kprocess::current_files().get_file(fd)?;
    debug!("sys_epoll_ctl <= epfd: {epfd}, op: {op}, fd: {fd}");

    // Linux orders this exactly so: the syscall wrapper copies the user event
    // for every operation except `DEL` (`ep_op_has_event`, `__do_sys_epoll_ctl`
    // -> EFAULT), then `do_epoll_ctl` tests `file_can_poll` (-> EPERM) *before*
    // dispatching on `op`, and only the dispatch reports an unknown operation
    // (-> EINVAL). Keeping the copy here and the gate before the dispatch means
    // an unpollable target answers EPERM even when `op` is also invalid, as
    // Linux does.
    let user_event = if op == EPOLL_CTL_DEL {
        None
    } else {
        Some(event.read_vm()?)
    };
    if !file.can_poll() {
        return Err(KError::OperationNotPermitted);
    }

    // Bit validation stays with the operation that needs the event, after the
    // gate: Linux rejects unknown event bits inside `ep_insert`/`ep_modify`.
    let parse_event = |event: k_epoll_event| -> KResult<(EpollEvent, EpollFlags)> {
        let events = IoEvents::from_bits_truncate(event.events());
        let flags =
            EpollFlags::from_bits(event.events() & !events.bits()).ok_or(KError::InvalidInput)?;
        Ok((
            EpollEvent {
                events,
                user_data: event.data(),
            },
            flags,
        ))
    };

    match op {
        EPOLL_CTL_ADD => {
            let (event, flags) = parse_event(user_event.ok_or(KError::InvalidInput)?)?;
            epoll.add(fd, file.clone(), event, flags)?;
        }
        EPOLL_CTL_MOD => {
            let (event, flags) = parse_event(user_event.ok_or(KError::InvalidInput)?)?;
            epoll.modify(fd, file.clone(), event, flags)?;
        }
        EPOLL_CTL_DEL => {
            epoll.delete(fd, file)?;
        }
        _ => return Err(KError::InvalidInput),
    }
    Ok(0)
}

fn do_epoll_wait(
    epfd: i32,
    events: UserPtr<k_epoll_event>,
    maxevents: i32,
    timeout: Option<TimeSpan>,
    sigmask: UserConstPtr<k_sigset>,
    sigsetsize: usize,
) -> KResult<isize> {
    // Linux validates `sigsetsize` only when a sigmask pointer is supplied:
    // `do_epoll_pwait` hands both arguments to `set_user_sigmask`, which returns
    // early for a NULL mask (fs/eventpoll.c). Go's runtime calls sigmask-less
    // `epoll_pwait` and leaves the size register uninitialized, so a residual
    // value outside `{0, size_of::<k_sigset>()}` failed the wait with EINVAL.
    if sigmask.check_non_null().is_some() {
        posix_types::check_sigset_size(sigsetsize)?;
    }
    debug!("sys_epoll_wait <= epfd: {epfd}, maxevents: {maxevents}, timeout: {timeout:?}");

    if maxevents <= 0 {
        return Err(KError::InvalidInput);
    }

    let epoll_file = kprocess::current_files().get_file(epfd)?;
    let epoll = Epoll::from_file(&epoll_file)?;
    // `posix-types::UserPtr` models copy-to-user semantics rather than a borrowed
    // mutable user slice, so we stage ready events in kernel memory and copy them
    // back once polling completes.
    let mut output = vec![k_epoll_event::default(); maxevents as usize];
    let sigmask = sigmask
        .check_non_null()
        .map(UserConstPtr::read_vm)
        .transpose()?;

    let ready =
        kprocess::current_user_thread().with_temp_blocked(sigmask.map(Into::into), || {
            match block_on(future::timeout(
                timeout,
                poll_io(epoll.as_ref(), IoEvents::IN, false, || {
                    epoll.poll_events(&mut output)
                }),
            )) {
                Ok(r) => r,
                Err(_) => Ok(0),
            }
        })?;

    events.write_vm_slice(&output[..ready])?;
    Ok(ready as isize)
}

/// Waits for epoll events with a millisecond timeout.
///
/// Any negative timeout waits indefinitely; zero polls without waiting.
pub(crate) fn sys_epoll_pwait(
    epfd: i32,
    events: UserPtr<k_epoll_event>,
    maxevents: i32,
    timeout_ms: i32,
    sigmask: UserConstPtr<k_sigset>,
    sigsetsize: usize,
) -> KResult<isize> {
    let timeout = if timeout_ms < 0 {
        None
    } else {
        Some(TimeSpan::from_millis(timeout_ms as u64))
    };
    do_epoll_wait(epfd, events, maxevents, timeout, sigmask, sigsetsize)
}

/// Waits for epoll events with a millisecond timeout (legacy `epoll_wait`):
/// identical to `epoll_pwait` without a signal mask.
#[cfg(target_arch = "x86_64")]
pub(crate) fn sys_epoll_wait(
    epfd: i32,
    events: UserPtr<k_epoll_event>,
    maxevents: i32,
    timeout_ms: i32,
) -> KResult<isize> {
    sys_epoll_pwait(
        epfd,
        events,
        maxevents,
        timeout_ms,
        UserConstPtr::default(),
        0,
    )
}

/// Waits for epoll events with a high-precision timeout.
pub(crate) fn sys_epoll_pwait2(
    epfd: i32,
    events: UserPtr<k_epoll_event>,
    maxevents: i32,
    timeout: UserConstPtr<timespec>,
    sigmask: UserConstPtr<k_sigset>,
    sigsetsize: usize,
) -> KResult<isize> {
    let timeout = timeout
        .check_non_null()
        .map(UserConstPtr::read_vm)
        .transpose()?
        .map(|timeout| timeout.try_into_time_span())
        .transpose()?;
    do_epoll_wait(epfd, events, maxevents, timeout, sigmask, sigsetsize)
}

unittest::path_mod_test!(
    tests_epoll_padding,
    "../../ut-tests/io_mpx/epoll/tests_epoll_padding.rs"
);

unittest::path_mod_test!(
    tests_epoll_negative_timeout,
    "../../ut-tests/io_mpx/epoll/tests_epoll_negative_timeout.rs"
);

unittest::path_mod_test!(
    #[cfg(target_arch = "x86_64")]
    mod tests_epoll_legacy,
    "../../ut-tests/io_mpx/epoll/tests_epoll_legacy.rs"
);

unittest::path_mod_test!(
    tests_epoll_sigmask,
    "../../ut-tests/io_mpx/epoll/tests_epoll_sigmask.rs"
);

unittest::path_mod_test!(
    tests_epoll_pollable,
    "../../ut-tests/io_mpx/epoll/tests_epoll_pollable.rs"
);

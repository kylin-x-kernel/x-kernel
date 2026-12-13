// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Syscall implementation and dispatch.
//!
//! This module is the core of the syscall interface. It dispatches system calls from user space
//! to the appropriate handler functions based on the syscall number.
//!
//! The module is organized into submodules for different categories:
//! - `vfs`: VFS/path-based operations
//! - `ipc`: IPC descriptor operations
//! - `io_mpx`: I/O multiplexing (select, poll, epoll)
//! - `mm`: Memory management
//! - `posix-net`: Network operations
//! - `sync`: Synchronization primitives
//! - `sys`: System information and control
//! - `task`: Process, thread, signal, and pidfd management
//! - `time`: Time and process-timer operations

#[cfg(target_arch = "riscv64")]
use kerrno::KResult;
use kerrno::LinuxError;
use khal::uspace::UserContext;
use kprocess::UserThreadRuntimeAction;
use linux_sysno::Sysno;
use posix_ipc::*;
use posix_mm::*;
use posix_net::*;

use crate::{io_mpx::*, ipc::*, sync::*, sys::*, task::*, time::*, vfs::*};

/// `riscv_flush_icache(start, end, flags)` — synchronize the instruction cache.
///
/// The address range is ignored, matching Linux. `flags` selects the scope:
/// [`SYS_RISCV_FLUSH_ICACHE_LOCAL`] flushes only the current hart (a single
/// `fence.i`); otherwise the flush is broadcast to every hart via IPI so that
/// self-modifying code stays visible after the task migrates. Reserved flag
/// bits are rejected with [`EINVAL`], matching Linux
/// `flags & ~SYS_RISCV_FLUSH_ICACHE_ALL` (the ABI declares `flags` as
/// `uintptr_t`, so high bits participate in the check).
///
/// [`EINVAL`]: LinuxError::EINVAL
#[cfg(target_arch = "riscv64")]
fn sys_riscv_flush_icache(flags: usize) -> KResult<isize> {
    const SYS_RISCV_FLUSH_ICACHE_LOCAL: usize = 1;
    if flags & !SYS_RISCV_FLUSH_ICACHE_LOCAL != 0 {
        return Err(LinuxError::EINVAL.into());
    }
    if flags & SYS_RISCV_FLUSH_ICACHE_LOCAL != 0 {
        karch::flush_icache_all_local();
    } else {
        karch::flush_icache_all();
    }
    Ok(0)
}

/// Clears the per-task syscall-site record when dispatch returns.
///
/// The record is published at entry for `/proc/<tid>/syscall`; a drop guard
/// (rather than an explicit clear at each return) keeps every exit path —
/// seccomp denial, `rt_sigreturn`, ordinary completion — consistent.
struct SyscallSiteGuard;

impl Drop for SyscallSiteGuard {
    fn drop(&mut self) {
        ktask::current().inner().clear_syscall_site();
    }
}

/// Dispatches the syscall number and raw arguments in `uctx` for the current thread.
///
/// # Arguments
///
/// - `uctx`: the current user thread's exclusively borrowed trap context.
/// - `thread`: the same calling thread, already held by the syscall entry loop;
///   the seccomp check reads its per-thread mode instead of re-deriving the
///   current task.
///
/// `uctx` must be the current user thread's exclusively borrowed trap context.
/// The runtime must have established current process/thread state, address-space
/// access, scheduler, allocator, and subsystem initialization. Despite the name,
/// this is a syscall thread path: handlers can block, allocate, replace the user
/// context on exec, or terminate the thread. Do not invoke from a hardware IRQ,
/// early boot, or while holding locks that prohibit sleeping.
///
/// # Returns
///
/// Writes the result register, encoding ordinary failures as negative Linux
/// errno (including `ENOSYS` for unknown/unsupported calls). Enabled TEE/TIPC
/// extensions retain their own status conventions. Returns `Continue`, or
/// `SkipSyscallRestart` after successful `rt_sigreturn`. The caller performs
/// the runtime action; dispatch itself does not enter user mode.
///
/// # Panics
///
/// Handler access to missing current process/thread state or uninitialized
/// providers can panic. Allocation failure follows kernel allocator policy.
#[expect(
    clippy::too_many_lines,
    reason = "CG-028-focused-functions: linear syscall dispatch table: one short match arm per \
              syscall number, arms share no state"
)]
pub fn handle_syscall(
    uctx: &mut UserContext,
    thread: &kprocess::Thread,
) -> UserThreadRuntimeAction {
    let Some(sysno) = Sysno::new(uctx.sysno()) else {
        warn!("Invalid syscall number: {}", uctx.sysno());
        uctx.set_retval(-LinuxError::ENOSYS.into_raw() as _);
        return UserThreadRuntimeAction::Continue;
    };

    trace!("Syscall {sysno:?}");

    // Publish this entry site for /proc/<tid>/syscall while the handler runs
    // (a blocked handler is exactly what the PMS-deadlock diagnosis reads).
    // The guard clears the record on every dispatch return path, including
    // seccomp denial and rt_sigreturn.
    ktask::current().inner().record_syscall_site(
        uctx.sysno() as u32,
        [
            uctx.arg0() as u64,
            uctx.arg1() as u64,
            uctx.arg2() as u64,
            uctx.arg3() as u64,
            uctx.arg4() as u64,
            uctx.arg5() as u64,
        ],
        uctx.sp() as u64,
        uctx.ip() as u64,
    );
    let _syscall_site_guard = SyscallSiteGuard;

    // Gated busy-loop detector (G50): silent unless a thread repeats one syscall
    // an abnormal number of consecutive times. One relaxed load when disabled.
    crate::g50loop::record_entry(uctx.sysno() as u32, uctx.arg0() as u64);

    // One-time installation of the filesystem notification routing for
    // inotify; afterwards this is one relaxed load per syscall.
    crate::notify::install_fs_notifier();

    // seccomp filters run before dispatch (Linux evaluates seccomp before
    // the syscall handler). The current thread's mode/chain decides whether
    // the syscall is allowed, gets an errno, or kills the process/thread.
    if let Some(seccomp_decision) = evaluate_seccomp(uctx, thread) {
        return seccomp_decision;
    }

    let result = match sysno {
        // fs ctl
        Sysno::ioctl => {
            let fd = uctx.arg0() as i32;
            let cmd = uctx.arg1() as u32;
            let arg = uctx.arg2();
            // Ask posix-net by exact SIOC* command, not the 0x89xx type
            // space. Unrecognized commands fall through to the file ioctl.
            match handle_net_ioctl(fd, cmd, arg).transpose() {
                Some(result) => result,
                None => sys_ioctl(fd, cmd, arg),
            }
        }
        Sysno::chdir => sys_chdir(uctx.arg0().into()),
        Sysno::fchdir => sys_fchdir(uctx.arg0() as _),
        Sysno::chroot => sys_chroot(uctx.arg0().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::mkdir => sys_mkdir(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::mkdirat => sys_mkdirat(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::mknod => sys_mknod(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mknodat => sys_mknodat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::getdents64 => sys_getdents64(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::link => sys_link(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::linkat => sys_linkat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::rmdir => sys_rmdir(uctx.arg0().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::unlink => sys_unlink(uctx.arg0().into()),
        Sysno::unlinkat => sys_unlinkat(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getcwd => sys_getcwd(uctx.arg0().into(), uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::symlink => sys_symlink(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::symlinkat => sys_symlinkat(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::rename => sys_rename(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::renameat => sys_renameat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::renameat2 => sys_renameat2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        Sysno::sync => sys_sync(),
        Sysno::syncfs => sys_syncfs(uctx.arg0() as _),
        Sysno::quotactl => sys_quotactl(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3(),
        ),
        Sysno::quotactl_fd => sys_quotactl_fd(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3(),
        ),

        // file ops
        #[cfg(target_arch = "x86_64")]
        Sysno::chown => sys_chown(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::lchown => sys_lchown(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fchown => sys_fchown(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fchownat => sys_fchownat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::chmod => sys_chmod(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::fchmod => sys_fchmod(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fchmodat | Sysno::fchmodat2 => sys_fchmodat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::readlink => sys_readlink(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2() as _),
        Sysno::readlinkat => sys_readlinkat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::utime => sys_utime(uctx.arg0().into(), uctx.arg1().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::utimes => sys_utimes(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::utimensat => sys_utimensat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::setxattr => sys_setxattr(
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::lsetxattr => sys_lsetxattr(
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::fsetxattr => sys_fsetxattr(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::getxattr => sys_getxattr(
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::lgetxattr => sys_lgetxattr(
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::fgetxattr => sys_fgetxattr(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::listxattr => sys_listxattr(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2() as _),
        Sysno::llistxattr => {
            sys_llistxattr(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::flistxattr => sys_flistxattr(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::removexattr => sys_removexattr(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::lremovexattr => sys_lremovexattr(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::fremovexattr => sys_fremovexattr(uctx.arg0() as _, uctx.arg1().into()),

        // fd ops
        #[cfg(target_arch = "x86_64")]
        Sysno::creat => sys_creat(uctx.arg0().into(), uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::open => sys_open(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::openat2 => sys_openat2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3(),
        ),
        Sysno::openat => sys_openat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::close => sys_close(uctx.arg0() as _),
        Sysno::close_range => sys_close_range(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::dup => sys_dup(uctx.arg0() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::dup2 => sys_dup2(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::dup3 => sys_dup3(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::fcntl => sys_fcntl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::flock => sys_flock(uctx.arg0() as _, uctx.arg1() as _),

        // io
        Sysno::read => sys_read(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::readv => sys_readv(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::write => {
            crate::g42cap::capture_write(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            crate::g57cap::capture_write(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            crate::tombcap::capture_write(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            sys_write(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::writev => {
            crate::g42cap::capture_writev(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            crate::g57cap::capture_writev(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            crate::tombcap::capture_writev(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            sys_writev(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::lseek => sys_lseek(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::truncate => sys_truncate(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::ftruncate => sys_ftruncate(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::fallocate => sys_fallocate(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::fsync => sys_fsync(uctx.arg0() as _),
        Sysno::fdatasync => sys_fdatasync(uctx.arg0() as _),
        Sysno::fadvise64 => sys_fadvise64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pread64 => sys_pread64(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pwrite64 => sys_pwrite64(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::preadv => sys_preadv(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::pwritev => sys_pwritev(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::preadv2 => sys_preadv2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::pwritev2 => sys_pwritev2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::process_vm_readv => crate::mm::sys_process_vm_readv(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::process_vm_writev => crate::mm::sys_process_vm_writev(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::sendfile => sys_sendfile(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::copy_file_range => sys_copy_file_range(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::splice => sys_splice(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),

        // io mpx
        Sysno::io_uring_setup => sys_io_uring_setup(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::io_uring_enter => sys_io_uring_enter(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::poll => sys_poll(uctx.arg0().into(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::ppoll => sys_ppoll(
            uctx.arg0().into(),
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::select => sys_select(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4().into(),
        ),
        Sysno::pselect6 => sys_pselect6(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4().into(),
            uctx.arg5().into(),
        ),
        Sysno::epoll_create1 => sys_epoll_create1(uctx.arg0() as _),
        Sysno::epoll_ctl => sys_epoll_ctl(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::epoll_pwait => sys_epoll_pwait(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        Sysno::epoll_pwait2 => sys_epoll_pwait2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        // x86_64 keeps the legacy epoll entries that newer architectures
        // dropped; some programs call the legacy entries directly.
        #[cfg(target_arch = "x86_64")]
        Sysno::epoll_create => sys_epoll_create(uctx.arg0() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::epoll_wait => sys_epoll_wait(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),

        // fs mount
        Sysno::mount => sys_mount(
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
            uctx.arg4().into(),
        ) as _,
        Sysno::umount2 => sys_umount2(uctx.arg0().into(), uctx.arg1() as _) as _,
        Sysno::pivot_root => sys_pivot_root(uctx.arg0().into(), uctx.arg1().into()),

        // new mount API
        Sysno::fsopen => sys_fsopen(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::fspick => sys_fspick(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::fsconfig => sys_fsconfig(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        Sysno::fsmount => sys_fsmount(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::move_mount => sys_move_mount(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        Sysno::open_tree => sys_open_tree(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::mount_setattr => sys_mount_setattr(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),

        // pipe
        Sysno::pipe2 => sys_pipe2(uctx.arg0().into(), uctx.arg1() as _),
        #[cfg(target_arch = "x86_64")]
        Sysno::pipe => sys_pipe2(uctx.arg0().into(), 0),

        // event
        Sysno::eventfd2 => sys_eventfd2(uctx.arg0() as _, uctx.arg1() as _),

        // inotify
        //
        // Moved out of the `dummy fds` group below. Returning ENOSYS here is
        // not a safe "probe and fall back" failure the way it is for
        // `memfd_secret`: Chromium's `base::FilePathWatcher` has no
        // equivalent fallback, so it reports `inotify_init() failed: Function
        // not implemented (38)` and its browser process then never finishes
        // starting up (no renderer is forked, no window is created). See
        // `kfd_objects::inotify` for the object.
        Sysno::inotify_init1 => sys_inotify_init1(uctx.arg0() as _),
        // The legacy `inotify_init()` is `inotify_init1(0)` on Linux, and
        // binaries built before the `_init1` spelling call it directly. It
        // exists only on the 32-bit and x86-64 system call tables this crate
        // lists; arm64 never had a separate number.
        #[cfg(any(target_arch = "x86_64", target_arch = "arm"))]
        Sysno::inotify_init => sys_inotify_init1(0),
        Sysno::inotify_add_watch => {
            sys_inotify_add_watch(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::inotify_rm_watch => sys_inotify_rm_watch(uctx.arg0() as _, uctx.arg1() as _),

        // pidfd
        Sysno::pidfd_open => sys_pidfd_open(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::pidfd_getfd => sys_pidfd_getfd(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::pidfd_send_signal => sys_pidfd_send_signal(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),

        // memfd
        Sysno::memfd_create => sys_memfd_create(uctx.arg0().into(), uctx.arg1() as _),

        // fs stat
        #[cfg(target_arch = "x86_64")]
        Sysno::stat => sys_stat(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::fstat => sys_fstat(uctx.arg0() as _, uctx.arg1().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::lstat => sys_lstat(uctx.arg0().into(), uctx.arg1().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::newfstatat => sys_fstatat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        #[cfg(not(target_arch = "x86_64"))]
        Sysno::fstatat => sys_fstatat(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::statx => sys_statx(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::access => sys_access(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::faccessat => sys_faccessat(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::faccessat2 => sys_faccessat2(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::statfs => sys_statfs(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::fstatfs => sys_fstatfs(uctx.arg0() as _, uctx.arg1().into()),

        // mm
        Sysno::brk => sys_brk(uctx.arg0() as _),
        Sysno::mmap => sys_mmap(
            uctx.arg0(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
            uctx.arg5() as _,
        ),
        Sysno::munmap => sys_munmap(uctx.arg0(), uctx.arg1() as _),
        Sysno::mprotect => sys_mprotect(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mincore => sys_mincore(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into()),
        Sysno::mremap => sys_mremap(
            uctx.arg0(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4(),
        ),
        Sysno::madvise => sys_madvise(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::msync => sys_msync(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mlock => sys_mlock(uctx.arg0(), uctx.arg1() as _),
        Sysno::mlock2 => sys_mlock2(uctx.arg0(), uctx.arg1() as _, uctx.arg2() as _),
        Sysno::mlockall => sys_mlockall(uctx.arg0() as _),
        Sysno::munlock => crate::mm::sys_munlock(uctx.arg0(), uctx.arg1() as _),
        Sysno::munlockall => sys_munlockall(),

        // task info
        Sysno::getpid => sys_getpid(),
        Sysno::getppid => sys_getppid(),
        Sysno::gettid => sys_gettid(),
        Sysno::getrusage => sys_getrusage(uctx.arg0() as _, uctx.arg1().into()),

        // task sched
        Sysno::sched_yield => sys_sched_yield(),
        Sysno::nanosleep => sys_nanosleep(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::clock_nanosleep => sys_clock_nanosleep(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
        ),
        Sysno::sched_getaffinity => {
            sys_sched_getaffinity(uctx.arg0() as _, uctx.arg1() as u32, uctx.arg2().into())
        }
        Sysno::sched_setaffinity => {
            sys_sched_setaffinity(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into())
        }
        Sysno::sched_getscheduler => sys_sched_getscheduler(uctx.arg0() as _),
        Sysno::sched_setscheduler => {
            sys_sched_setscheduler(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into())
        }
        Sysno::sched_getparam => sys_sched_getparam(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::sched_setparam => sys_sched_setparam(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::sched_get_priority_min => sys_sched_get_priority_min(uctx.arg0() as _),
        Sysno::sched_get_priority_max => sys_sched_get_priority_max(uctx.arg0() as _),
        Sysno::sched_rr_get_interval => {
            sys_sched_rr_get_interval(uctx.arg0() as _, uctx.arg1().into())
        }
        #[cfg(not(target_arch = "x86_64"))]
        Sysno::sched_rr_get_interval_time64 => {
            sys_sched_rr_get_interval(uctx.arg0() as _, uctx.arg1().into())
        }
        Sysno::sched_setattr => {
            sys_sched_setattr(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::sched_getattr => sys_sched_getattr(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::getcpu => sys_getcpu(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2()),
        Sysno::getpriority => sys_getpriority(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setpriority => sys_setpriority(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // task ops
        Sysno::execve => sys_execve(uctx, uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::execveat => sys_execveat(
            uctx,
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::set_tid_address => sys_set_tid_address(uctx.arg0()),
        #[cfg(target_arch = "x86_64")]
        Sysno::arch_prctl => sys_arch_prctl(uctx, uctx.arg0() as _, uctx.arg1() as _),
        Sysno::prctl => sys_prctl(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::prlimit64 => sys_prlimit64(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
        ),
        Sysno::getrlimit => sys_getrlimit(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::setrlimit => sys_setrlimit(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::capget => sys_capget(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::capset => sys_capset(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::umask => sys_umask(uctx.arg0() as _),
        Sysno::setreuid => sys_setreuid(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setregid => sys_setregid(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::setresuid => sys_setresuid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::setresgid => sys_setresgid(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::get_mempolicy => sys_get_mempolicy(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),

        // task management
        Sysno::clone => sys_clone(
            uctx,
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2(),
            uctx.arg3(),
            uctx.arg4(),
        ),
        Sysno::clone3 => sys_clone3(uctx, uctx.arg0(), uctx.arg1()),
        Sysno::unshare => sys_unshare(uctx.arg0()),
        Sysno::setns => sys_setns(uctx.arg0(), uctx.arg1()),
        #[cfg(target_arch = "x86_64")]
        Sysno::fork => sys_fork(uctx),
        #[cfg(target_arch = "x86_64")]
        Sysno::vfork => sys_vfork(uctx),
        Sysno::exit => sys_exit(uctx.arg0() as _),
        Sysno::exit_group => sys_exit_group(uctx.arg0() as _),
        Sysno::wait4 => sys_wait4(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::waitid => sys_waitid(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3() as _,
            uctx.arg4().into(),
        ),
        Sysno::ptrace => sys_ptrace(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::getsid => sys_getsid(uctx.arg0() as i32),
        Sysno::setsid => sys_setsid(),
        Sysno::getpgid => sys_getpgid(uctx.arg0() as i32),
        #[cfg(target_arch = "x86_64")]
        Sysno::getpgrp => sys_getpgrp(),
        Sysno::setpgid => sys_setpgid(uctx.arg0() as i32, uctx.arg1() as i32),

        // signal
        Sysno::rt_sigprocmask => sys_rt_sigprocmask(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::rt_sigaction => sys_rt_sigaction(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::rt_sigpending => sys_rt_sigpending(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::rt_sigreturn => sys_rt_sigreturn(uctx),
        Sysno::rt_sigtimedwait => sys_rt_sigtimedwait(
            uctx,
            uctx.arg0().into(),
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        #[cfg(target_arch = "x86_64")]
        Sysno::pause => sys_pause(),
        Sysno::rt_sigsuspend => sys_rt_sigsuspend(uctx, uctx.arg0().into(), uctx.arg1() as _),
        Sysno::kill => sys_kill(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::tkill => sys_tkill(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::tgkill => sys_tgkill(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::rt_sigqueueinfo => {
            sys_rt_sigqueueinfo(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into())
        }
        Sysno::rt_tgsigqueueinfo => sys_rt_tgsigqueueinfo(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::sigaltstack => sys_sigaltstack(uctx, uctx.arg0().into(), uctx.arg1().into()),
        Sysno::restart_syscall => sys_restart_syscall(),
        Sysno::futex => sys_futex(
            uctx.arg0().into(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5() as _,
        ),
        Sysno::get_robust_list => {
            sys_get_robust_list(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::set_robust_list => sys_set_robust_list(uctx.arg0().into(), uctx.arg1() as _),

        // sys
        Sysno::getuid => sys_getuid(),
        Sysno::geteuid => sys_geteuid(),
        Sysno::getgid => sys_getgid(),
        Sysno::getegid => sys_getegid(),
        Sysno::setuid => sys_setuid(uctx.arg0() as _),
        Sysno::setgid => sys_setgid(uctx.arg0() as _),
        Sysno::getresuid => {
            sys_getresuid(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::getresgid => {
            sys_getresgid(uctx.arg0().into(), uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::setfsuid => sys_setfsuid(uctx.arg0() as _),
        Sysno::setfsgid => sys_setfsgid(uctx.arg0() as _),
        Sysno::getgroups => sys_getgroups(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::setgroups => sys_setgroups(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::uname => sys_uname(uctx.arg0().into()),
        Sysno::sethostname => sys_sethostname(uctx.arg0().into(), uctx.arg1() as _),
        Sysno::reboot => sys_reboot(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::sysinfo => sys_sysinfo(uctx.arg0().into()),
        Sysno::syslog => sys_syslog(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getrandom => sys_getrandom(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::seccomp => sys_seccomp(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        #[cfg(target_arch = "riscv64")]
        Sysno::riscv_flush_icache => sys_riscv_flush_icache(uctx.arg2()),
        #[cfg(target_arch = "riscv64")]
        Sysno::riscv_hwprobe => sys_riscv_hwprobe(
            uctx.arg0().into(),
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),

        // sync
        Sysno::membarrier => sys_membarrier(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // time
        #[cfg(target_arch = "x86_64")]
        Sysno::time => sys_time(uctx.arg0().into()),
        Sysno::gettimeofday => sys_gettimeofday(uctx.arg0().into()),
        Sysno::settimeofday => sys_settimeofday(uctx.arg0().into(), uctx.arg1().into()),
        Sysno::times => sys_times(uctx.arg0().into()),
        Sysno::clock_gettime => sys_clock_gettime(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::clock_settime => sys_clock_settime(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::clock_getres => sys_clock_getres(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::getitimer => sys_getitimer(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::setitimer => sys_setitimer(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into()),
        #[cfg(target_arch = "x86_64")]
        Sysno::alarm => sys_alarm(uctx.arg0() as _),

        // msg
        Sysno::msgget => sys_msgget(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::msgsnd => sys_msgsnd(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
        ),
        Sysno::msgrcv => sys_msgrcv(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4() as _,
        ),
        Sysno::msgctl => sys_msgctl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into()),

        // shm
        Sysno::shmget => sys_shmget(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::shmat => sys_shmat(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::shmctl => sys_shmctl(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2().into()),
        Sysno::shmdt => sys_shmdt(uctx.arg0() as _),

        // net
        Sysno::socket => sys_socket(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),
        Sysno::socketpair => sys_socketpair(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
        ),
        Sysno::bind => sys_bind(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::connect => sys_connect(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getsockname => {
            sys_getsockname(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::getpeername => {
            sys_getpeername(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::listen => sys_listen(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::accept => sys_accept(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into()),
        Sysno::accept4 => sys_accept4(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2().into(),
            uctx.arg3() as _,
        ),
        Sysno::shutdown => sys_shutdown(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::sendto => {
            crate::g42cap::capture_sendto(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            crate::g57cap::capture_sendto(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            sys_sendto(
                uctx.arg0() as _,
                uctx.arg1() as _,
                uctx.arg2() as _,
                uctx.arg3() as _,
                uctx.arg4().into(),
                uctx.arg5() as _,
            )
        }
        Sysno::recvfrom => sys_recvfrom(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
            uctx.arg5().into(),
        ),
        Sysno::sendmsg => {
            crate::g42cap::capture_sendmsg(uctx.arg0() as _, uctx.arg1() as _);
            crate::g57cap::capture_sendmsg(uctx.arg0() as _, uctx.arg1() as _);
            sys_sendmsg(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _)
        }
        Sysno::recvmsg => sys_recvmsg(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2() as _),
        Sysno::getsockopt => sys_getsockopt(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4().into(),
        ),
        Sysno::setsockopt => sys_setsockopt(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2() as _,
            uctx.arg3().into(),
            uctx.arg4() as _,
        ),
        Sysno::sendmmsg => {
            crate::g57cap::capture_sendmmsg(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _);
            sys_sendmmsg(
                uctx.arg0() as _,
                uctx.arg1().into(),
                uctx.arg2() as _,
                uctx.arg3() as _,
            )
        }
        Sysno::recvmmsg => sys_recvmmsg(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2() as _,
            uctx.arg3() as _,
            uctx.arg4().into(),
        ),

        // signal file descriptors
        Sysno::signalfd4 => sys_signalfd4(
            uctx.arg0() as _,
            uctx.arg1().into(),
            uctx.arg2(),
            uctx.arg3() as _,
        ),

        // timer file descriptors
        Sysno::timerfd_create => sys_timerfd_create(uctx.arg0() as _, uctx.arg1() as _),
        Sysno::timerfd_settime => sys_timerfd_settime(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
        ),
        Sysno::timerfd_gettime => sys_timerfd_gettime(uctx.arg0() as _, uctx.arg1().into()),

        #[cfg(feature = "ebpf")]
        Sysno::bpf => posix_bpf::sys_bpf(uctx.arg0() as _, uctx.arg1() as _, uctx.arg2() as _),

        // userfaultfd: SIGBUS-mode subset for ART's compacting collector.
        Sysno::userfaultfd => sys_userfaultfd(uctx.arg0() as u32),

        // dummy fds
        Sysno::fanotify_init | Sysno::perf_event_open | Sysno::memfd_secret => sys_dummy_fd(sysno),

        Sysno::timer_create => {
            sys_timer_create(uctx.arg0() as _, uctx.arg1().into(), uctx.arg2().into())
        }
        Sysno::timer_gettime => sys_timer_gettime(uctx.arg0() as _, uctx.arg1().into()),
        Sysno::timer_settime => sys_timer_settime(
            uctx.arg0() as _,
            uctx.arg1() as _,
            uctx.arg2().into(),
            uctx.arg3().into(),
        ),
        Sysno::timer_delete => sys_timer_delete(uctx.arg0() as _),
        Sysno::timer_getoverrun => sys_timer_getoverrun(uctx.arg0() as _),

        // sync_file_range: return success (no-op, same as fsync for directories)
        Sysno::sync_file_range => Ok(0),

        // I/O priority scheduling is not modeled. Accept ioprio_set as a no-op
        // and report the default (class NONE, data 0) for ioprio_get so services
        // that request an I/O priority (systemd IOSchedulingClass=) do not fail
        // at the IOPRIO exec step.
        Sysno::ioprio_set => Ok(0),
        Sysno::ioprio_get => Ok(0),

        // Restartable sequences: registration/unregistration is implemented;
        // the critical-section abort hook is wired separately (see WIRING.md).
        Sysno::rseq => sys_rseq(
            uctx.arg0(),
            uctx.arg1() as u32,
            uctx.arg2() as i32,
            uctx.arg3() as u32,
        ),

        // TEE syscalls (500-599)
        #[cfg(feature = "tee")]
        _ if (500..600).contains(&uctx.sysno()) => {
            match tee_kernel::tee::handle_tee_syscall(sysno, uctx) {
                Ok(_) => Ok(tee_kernel::TEE_SUCCESS as isize),
                Err(errno) => Ok(errno as isize),
            }
        }

        // TIPC syscalls (>=600) return TIPC-specific error codes
        // (not Linux errno) so that rust-libtipc can map them correctly.
        #[cfg(feature = "tipc")]
        _ if uctx.sysno() >= 600 => match tipc::syscall::handle_tipc_syscall(sysno, uctx) {
            Ok(ret) => Ok(ret),
            Err(err) => Ok(tipc::error::kerror_to_tipc_errno(err, sysno) as isize),
        },

        _ => {
            let tid = kprocess::current_user_tid();
            warn!("Unimplemented syscall: {sysno} (tid={tid})");
            Err(kerrno::KError::Unsupported)
        }
    };

    debug!("Syscall {sysno} return {result:?}");

    let ret = result.unwrap_or_else(|err| err.into_syscall_return());
    uctx.set_retval(ret as _);
    crate::g50loop::record_return(ret as i64);
    // G43: record the post-syscall user RIP for resume-path control-flow calls
    // (rt_sigreturn restores the interrupted RIP here; futex/restart return to
    // their caller). A fault dump correlates this with the ART transition window.
    crate::g50loop::record_ctrl(sysno as u32, uctx.ip() as u64, ret as i64);
    enomsg_trace(sysno, ret as i64);

    // The signal frame already recorded whether the interrupted syscall should
    // restart. Applying that decision again would roll back the restored context.
    // Pending signals are still delivered by the caller: the handled signal was
    // dequeued before the handler ran, and one queued during the handler is a
    // new instance that becomes deliverable when this return restores the mask.
    if sysno == Sysno::rt_sigreturn && result.is_ok() {
        UserThreadRuntimeAction::SkipSyscallRestart
    } else {
        UserThreadRuntimeAction::Continue
    }
}

/// G43 diagnostic (`xkernel.enomsg=1`): logs any syscall returning `ENOMSG`
/// (-42) with its number and the calling task name, to pinpoint which IPC path
/// (e.g. `msgrcv` vs `recvmsg`) the Android tombstoned/crash_dump64 pipeline
/// fails on. Default off; the hot path pays one relaxed atomic load.
fn enomsg_trace(sysno: Sysno, ret: i64) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static ENABLED: AtomicBool = AtomicBool::new(false);
    static INIT: AtomicBool = AtomicBool::new(false);
    if ret != -42 {
        return;
    }
    if !INIT.load(Ordering::Relaxed) {
        let on = khal::firmware::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|a| a == "xkernel.enomsg=1");
        ENABLED.store(on, Ordering::Relaxed);
        INIT.store(true, Ordering::Relaxed);
    }
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let mut name = [0_u8; 16];
    let n = ktask::current().copy_name(&mut name);
    let name = core::str::from_utf8(&name[..n]).unwrap_or("?");
    let tid = kprocess::current_user_tid();
    let pid = kprocess::current_user_pid();
    warn!("ENOMSG sysno={sysno} pid={pid} tid={tid} comm={name}");
}

/// Evaluates the current thread's seccomp filters and, if a decision was
/// reached, applies it to `uctx`.
///
/// Returns `Some(action)` when seccomp decided the syscall must not be
/// dispatched normally: an errno was forced, or the process/thread was
/// killed. Returns `None` when the syscall is allowed to proceed.
fn evaluate_seccomp(
    uctx: &mut UserContext,
    thread: &kprocess::Thread,
) -> Option<UserThreadRuntimeAction> {
    use kseccomp::Decision;

    // The caller passes the thread the entry loop already holds. The disabled
    // case returns before building the `seccomp_data` snapshot, so an
    // unconfined process pays one lock-free mode load and no argument copying.
    let seccomp = thread.seccomp();
    let decision = if seccomp.is_disabled() {
        Decision::Allow
    } else {
        let data = kseccomp::SeccompData::new(
            uctx.sysno() as i32,
            audit_arch(),
            uctx.ip() as u64,
            [
                uctx.arg0() as u64,
                uctx.arg1() as u64,
                uctx.arg2() as u64,
                uctx.arg3() as u64,
                uctx.arg4() as u64,
                uctx.arg5() as u64,
            ],
        );
        seccomp.evaluate(&data)
    };

    match decision {
        Decision::Allow => None,
        Decision::Errno(errno) => {
            uctx.set_retval(-(errno as i32) as usize);
            Some(UserThreadRuntimeAction::Continue)
        }
        Decision::KillProcess => {
            // Kill the whole process (`SECCOMP_RET_KILL_PROCESS`, or a strict
            // mode violation, which Linux terminates with `SIGKILL`).
            posix_process::do_exit(seccomp_kill_signal(&kprocess::current_user_thread()), true);
            Some(UserThreadRuntimeAction::Continue)
        }
        Decision::KillThread => {
            // Kill only the current thread.
            posix_process::do_exit(seccomp_kill_signal(&kprocess::current_user_thread()), false);
            Some(UserThreadRuntimeAction::Continue)
        }
        Decision::Trap => {
            // Linux `SECCOMP_RET_TRAP`: the syscall is not executed and a
            // catchable SIGSYS describing it is forced on the thread. Android's
            // minijail log mode installs a SIGSYS handler that records the
            // violation and continues; killing here took down media.swcodec.
            const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;
            const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
            let arch = if cfg!(target_arch = "aarch64") {
                AUDIT_ARCH_AARCH64
            } else {
                AUDIT_ARCH_X86_64
            };
            let thread = kprocess::current_user_thread();
            let info = ksignal::SignalInfo::new_seccomp(uctx.ip(), uctx.sysno() as i32, arch);
            uctx.set_retval(-LinuxError::ENOSYS.into_raw() as _);
            let _ = kprocess::process_signals::send_to_thread(
                Some(thread.process().pid()),
                thread.tid(),
                Some(info),
            );
            Some(UserThreadRuntimeAction::Continue)
        }
        Decision::Unsupported => {
            // A value with no recognised action cannot be honoured; Linux
            // terminates the thread with SIGSYS rather than letting the
            // syscall through.
            posix_process::do_exit(seccomp_kill_signal(&kprocess::current_user_thread()), false);
            Some(UserThreadRuntimeAction::Continue)
        }
        Decision::UserNotif | Decision::Trace => {
            // The filter asked for a facility this kernel does not implement;
            // fail closed with ENOSYS rather than silently allowing.
            uctx.set_retval(-LinuxError::ENOSYS.into_raw() as _);
            Some(UserThreadRuntimeAction::Continue)
        }
    }
}

/// Returns the termination signal for a seccomp kill decision.
///
/// Linux's strict mode kills the offending thread with `SIGKILL`
/// (`__secure_computing_strict`), while a filter returning
/// `SECCOMP_RET_KILL_*` delivers `SIGSYS`.
fn seccomp_kill_signal(thread: &kprocess::Thread) -> i32 {
    if thread.seccomp().is_strict_allowlist() {
        ksignal::Signo::SIGKILL as i32
    } else {
        ksignal::Signo::SIGSYS as i32
    }
}

/// Returns the Linux audit architecture for the current build.
///
/// The value must match the target's `AUDIT_ARCH_*`: a filter that compares
/// `arch` against a different constant would silently take its fallback
/// branch.
fn audit_arch() -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        kseccomp::AUDIT_ARCH_X86_64
    }
    #[cfg(target_arch = "aarch64")]
    {
        kseccomp::AUDIT_ARCH_AARCH64
    }
    #[cfg(target_arch = "riscv64")]
    {
        kseccomp::AUDIT_ARCH_RISCV64
    }
    #[cfg(target_arch = "loongarch64")]
    {
        kseccomp::AUDIT_ARCH_LOONGARCH64
    }
    #[cfg(not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )))]
    {
        // The kernel does not target any other architecture today; a new one
        // must add its `AUDIT_ARCH_*` above rather than reporting a wrong
        // value to filters.
        compile_error!("no seccomp audit architecture for this target");
    }
}

unittest::path_mod_test!(tests, "../ut-tests/dispatch/tests.rs");

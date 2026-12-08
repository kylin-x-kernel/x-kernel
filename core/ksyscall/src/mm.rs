// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Cross-process memory access syscalls: `process_vm_readv` / `process_vm_writev`.
//!
//! Linux transfers data between the calling process's iovec buffers and another
//! process's address space without an intermediate copy into the target's own
//! syscall path. The iovec *descriptors* always live in the caller's memory;
//! only the `iov_base` addresses they name refer to local or remote buffers.
//!
//! The remote side is reached through the target's [`memspace::MmSpace`]
//! (the same capability the Binder driver uses for one-copy receive), while the
//! local side uses the exception-table-protected user copies in `osvm`/`kuaccess`.
//! A same-process target is handled entirely with user copies so the target MM
//! mutex is never held across a user-memory fault resolution on that same MM.

use alloc::sync::Arc;
use core::mem::MaybeUninit;

use kerrno::{KError, KResult};
use kprocess::AsThread;
use memaddr::VirtAddr;
use posix_types::{IoVec, UserConstPtr};

/// `UIO_MAXIOV`: the maximum number of iovec segments Linux accepts.
const IOV_MAX: usize = 1024;
/// Bounce chunk for the scatter-gather copy. Kept small so the transfer never
/// allocates proportionally to a (user-controlled) segment length.
const CHUNK: usize = 1024;

/// `process_vm_readv(pid, local_iov, liovcnt, remote_iov, riovcnt, flags)`.
///
/// Copies from the remote process's memory into the caller's buffers.
pub(crate) fn sys_process_vm_readv(
    pid: i32,
    local_iov: UserConstPtr<IoVec>,
    liovcnt: usize,
    remote_iov: UserConstPtr<IoVec>,
    riovcnt: usize,
    flags: usize,
) -> KResult<isize> {
    process_vm_rw(pid, local_iov, liovcnt, remote_iov, riovcnt, flags, false)
}

/// `process_vm_writev(pid, local_iov, liovcnt, remote_iov, riovcnt, flags)`.
///
/// Copies from the caller's buffers into the remote process's memory.
pub(crate) fn sys_process_vm_writev(
    pid: i32,
    local_iov: UserConstPtr<IoVec>,
    liovcnt: usize,
    remote_iov: UserConstPtr<IoVec>,
    riovcnt: usize,
    flags: usize,
) -> KResult<isize> {
    process_vm_rw(pid, local_iov, liovcnt, remote_iov, riovcnt, flags, true)
}

/// Shared body of `process_vm_readv`/`process_vm_writev`.
///
/// `vm_write` selects the direction: `false` reads remote→local, `true` writes
/// local→remote. The transfer length is the lesser of the two iovec totals, as
/// in Linux; the return value is the number of bytes actually moved.
fn process_vm_rw(
    pid: i32,
    local_iov: UserConstPtr<IoVec>,
    liovcnt: usize,
    remote_iov: UserConstPtr<IoVec>,
    riovcnt: usize,
    flags: usize,
    vm_write: bool,
) -> KResult<isize> {
    // Linux rejects any nonzero flag and oversized segment counts with EINVAL.
    if flags != 0 || liovcnt > IOV_MAX || riovcnt > IOV_MAX {
        return Err(KError::InvalidInput);
    }

    let local = IoVec::load_from_user(local_iov, liovcnt)?;
    let remote = IoVec::load_from_user(remote_iov, riovcnt)?;
    let local_total = validate_iovs(&local)?;
    let remote_total = validate_iovs(&remote)?;
    let total = local_total.min(remote_total);
    if total == 0 {
        return Ok(0);
    }

    // Resolve the target through its thread-group leader (tid == tgid) and apply
    // the same PTRACE_MODE_ATTACH_REALCREDS check pidfd_getfd uses.
    let caller = kprocess::current_user_thread();
    let target_task = kprocess::task_by_tid(pid as u32)?;
    let target_thread = target_task.try_as_thread().ok_or(KError::NoSuchProcess)?;
    kprocess::ptrace::check_attach_real_creds_access(&caller, target_thread)?;
    let target_process = target_thread.process();

    // readv: source is remote, destination local. writev: the reverse.
    let (src, dst) = if vm_write {
        (&local, &remote)
    } else {
        (&remote, &local)
    };

    let copied = if Arc::ptr_eq(target_process, caller.process()) {
        // Same address space on both sides: pure user copies, no MM lock held.
        copy_iovecs(total, src, dst, read_user_bytes, write_user_bytes)?
    } else {
        let aspace = target_process.address_space()?;
        let mm = aspace.lock();
        if vm_write {
            copy_iovecs(total, src, dst, read_user_bytes, |addr, buf| {
                mm.write(VirtAddr::from(addr), buf)
            })?
        } else {
            copy_iovecs(
                total,
                src,
                dst,
                |addr, buf| mm.read(VirtAddr::from(addr), buf),
                write_user_bytes,
            )?
        }
    };
    Ok(copied as isize)
}

/// Validates segment lengths and returns the aggregate byte count.
///
/// Mirrors `IoVectorBuf::from_iovecs`: rejects negative lengths and total
/// overflow. The segment-count bound is enforced by the caller.
fn validate_iovs(iovs: &[IoVec]) -> KResult<usize> {
    let mut total = 0usize;
    for iov in iovs {
        if iov.iov_len < 0 {
            return Err(KError::InvalidInput);
        }
        total = total
            .checked_add(iov.iov_len as usize)
            .ok_or(KError::InvalidInput)?;
    }
    if total > isize::MAX as usize {
        return Err(KError::InvalidInput);
    }
    Ok(total)
}

/// A byte cursor over an iovec array, skipping zero-length segments.
struct IovCursor<'a> {
    iovs: &'a [IoVec],
    seg: usize,
    off: usize,
}

impl<'a> IovCursor<'a> {
    fn new(iovs: &'a [IoVec]) -> Self {
        Self {
            iovs,
            seg: 0,
            off: 0,
        }
    }

    /// Returns the current segment's base pointer and remaining byte count.
    fn peek(&mut self) -> Option<(*mut u8, usize)> {
        while self.seg < self.iovs.len() {
            let iov = &self.iovs[self.seg];
            let len = iov.iov_len as usize;
            if self.off < len {
                return Some((iov.iov_base.wrapping_add(self.off), len - self.off));
            }
            self.seg += 1;
            self.off = 0;
        }
        None
    }

    fn advance(&mut self, n: usize) {
        self.off += n;
    }
}

/// Scatter-gather copy of `total` bytes between two iovec arrays.
///
/// `read_src` fills a kernel chunk from a source address; `write_dst` drains it
/// to a destination address. Both sides may be user memory or a remote MM; the
/// caller supplies the appropriate accessors. A fault propagates as an error
/// after any prefix already transferred (side effects are not rolled back).
fn copy_iovecs(
    total: usize,
    src: &[IoVec],
    dst: &[IoVec],
    mut read_src: impl FnMut(usize, &mut [u8]) -> KResult<()>,
    mut write_dst: impl FnMut(usize, &[u8]) -> KResult<()>,
) -> KResult<usize> {
    let mut src_cursor = IovCursor::new(src);
    let mut dst_cursor = IovCursor::new(dst);
    let mut chunk = [0u8; CHUNK];
    let mut copied = 0usize;
    while copied < total {
        let Some((src_base, src_avail)) = src_cursor.peek() else {
            break;
        };
        let Some((dst_base, dst_avail)) = dst_cursor.peek() else {
            break;
        };
        let n = src_avail.min(dst_avail).min(total - copied).min(CHUNK);
        read_src(src_base as usize, &mut chunk[..n])?;
        write_dst(dst_base as usize, &chunk[..n])?;
        src_cursor.advance(n);
        dst_cursor.advance(n);
        copied += n;
    }
    Ok(copied)
}

/// Reads user memory into an initialized kernel buffer via the fault-protected
/// `osvm` path.
fn read_user_bytes(addr: usize, buf: &mut [u8]) -> KResult<()> {
    // SAFETY: `MaybeUninit<u8>` has the same layout as `u8`; `buf` is a live,
    // exclusively borrowed kernel slice. `read_vm_bytes` initializes exactly
    // `buf.len()` bytes on success before the caller reads them as `u8`.
    let uninit = unsafe {
        core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<MaybeUninit<u8>>(), buf.len())
    };
    osvm::read_vm_bytes(addr as *const u8, uninit).map_err(Into::into)
}

/// Writes a kernel buffer to user memory via the fault-protected `osvm` path.
fn write_user_bytes(addr: usize, buf: &[u8]) -> KResult<()> {
    osvm::write_vm_bytes(addr as *mut u8, buf).map_err(Into::into)
}

/// `munlock(addr, len)` — unlock a previously locked region.
///
/// X-Kernel has no swap and treats `mlock`/`mlock2` as no-ops (every page is
/// already resident), so unlocking is likewise a no-op. ART calls `munlock` on
/// GC/image regions and previously logged `ENOSYS` for each call. Linux rounds
/// `addr` down to a page boundary and returns 0; an empty length is a no-op.
pub(crate) fn sys_munlock(_addr: usize, _length: usize) -> KResult<isize> {
    Ok(0)
}

unittest::path_mod_test!(tests, "../ut-tests/process_vm.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `userfaultfd(2)` — the SIGBUS-mode subset ART's compacting collector uses.
//!
//! ART's concurrent copying collector (CMC) moves heap pages with
//! `mremap(MREMAP_DONTUNMAP)` and registers the emptied range with a
//! userfaultfd created in `UFFD_FEATURE_SIGBUS` mode. A thread that touches a
//! not-yet-compacted page receives `SIGBUS`; ART's handler compacts the page
//! and resolves the fault with `UFFDIO_COPY`. In this mode there are no events
//! to read from the descriptor and nothing ever sleeps in the kernel waiting
//! for a page, so the whole subset is:
//!
//! - `UFFDIO_API` — negotiate features (only `SIGBUS`) and the ioctl bitmask;
//! - `UFFDIO_REGISTER` / `UFFDIO_UNREGISTER` — mark a missing-page range;
//! - `UFFDIO_COPY` / `UFFDIO_ZEROPAGE` — resolve a fault by filling pages;
//! - `UFFDIO_WAKE` — a no-op (nothing sleeps in SIGBUS mode).
//!
//! # Split of responsibility
//!
//! This module owns the descriptor, the ioctl ABI surface and the feature
//! negotiation. The actual address-space effects — recording a registered
//! range, delivering `SIGBUS` on a missing-page fault, and filling pages on
//! `COPY`/`ZEROPAGE` — belong to `mm/memspace`, which is owned elsewhere. They
//! are reached through the [`UffdMmOps`] hook installed by the integration
//! layer (see `WIRING.md`). Until that hook is installed, `REGISTER`, `COPY`
//! and `ZEROPAGE` return `ENOSYS`; `API` and `WAKE` work standalone.
//!
//! `mremap(MREMAP_DONTUNMAP)` itself is already implemented in `mmap.rs` and
//! needs no userfaultfd-specific change.
//!
//! # Reference
//!
//! Linux `fs/userfaultfd.c` (SIGBUS mode), `include/uapi/linux/userfaultfd.h`;
//! zeroemu `src/kernel/uffd.rs` (Apache-2.0).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anon_inodefs::AnonInodeFs;
use kerrno::{KError, KResult};
use ksync::{Mutex, static_lock};
use kvfs::{FMode, FileOperations, OpenFlags, VfsError, VfsFile, VfsResult};
use posix_types::UserPtr;

/// `UFFD_USER_MODE_ONLY`: only user-mode faults are handled (the only mode
/// this kernel supports).
const UFFD_USER_MODE_ONLY: u32 = 1;
/// `O_CLOEXEC` / `O_NONBLOCK` open flags accepted by `userfaultfd(2)`.
const O_CLOEXEC: u32 = 0o2_000_000;
const O_NONBLOCK: u32 = 0o4_000;
/// `UFFD_FEATURE_SIGBUS`: deliver SIGBUS instead of queuing a fault event.
const UFFD_FEATURE_SIGBUS: u64 = 1 << 7;
/// `UFFDIO_REGISTER_MODE_MISSING`: register missing-page faults.
const UFFDIO_REGISTER_MODE_MISSING: u64 = 1;
/// `UFFDIO_COPY_MODE_DONTWAKE` / `UFFDIO_COPY_MODE_WP`.
const UFFDIO_COPY_MODE_DONTWAKE: u64 = 1;
const UFFDIO_COPY_MODE_WP: u64 = 2;
/// `UFFDIO_ZEROPAGE_MODE_DONTWAKE`.
const UFFDIO_ZEROPAGE_MODE_DONTWAKE: u64 = 1;
/// Sentinel meaning `UFFDIO_API` has not run yet.
const NO_API: u64 = u64::MAX;
/// The ioctl type byte (`_UFFDIO` magic 0xAA).
const UFFD_TYPE: u32 = 0xAA;
/// Handshake magic accepted by `UFFDIO_API` (same as the type byte).
const UFFD_API: u64 = UFFD_TYPE as u64;

/// Ioctl command numbers (`_UFFDIO_*`), used to build the negotiated bitmask.
const NR_REGISTER: u32 = 0x00;
const NR_UNREGISTER: u32 = 0x01;
const NR_WAKE: u32 = 0x02;
const NR_COPY: u32 = 0x03;
const NR_ZEROPAGE: u32 = 0x04;
const NR_API: u32 = 0x3F;

/// Shared userfaultfd context. The address-space hook holds a reference so a
/// fault can check whether the descriptor is still open.
pub struct UffdCtx {
    /// Whether the descriptor is still open; cleared on drop.
    pub open: AtomicBool,
}

impl Default for UffdCtx {
    fn default() -> Self {
        Self {
            open: AtomicBool::new(true),
        }
    }
}

/// The userfaultfd kernel object behind the anonymous-inode descriptor.
pub struct Uffd {
    ctx: Arc<UffdCtx>,
    features: AtomicU64,
}

impl Uffd {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ctx: Arc::new(UffdCtx::default()),
            features: AtomicU64::new(NO_API),
        })
    }

    /// The shared context an address-space fault hook consults.
    pub fn ctx(&self) -> &Arc<UffdCtx> {
        &self.ctx
    }
}

impl Drop for Uffd {
    fn drop(&mut self) {
        self.ctx.open.store(false, Ordering::Release);
    }
}

/// Address-space operations the userfaultfd ioctls delegate to `memspace`.
///
/// The integration layer implements this against the current address space
/// and installs it with [`install_mm_ops`]. Keeping it a hook lets this crate
/// own the ABI without editing `mm/memspace`.
pub trait UffdMmOps: Send + Sync {
    /// Register `[start, start+len)` for missing-page SIGBUS delivery.
    fn register(&self, ctx: &Arc<UffdCtx>, start: usize, len: usize) -> KResult<()>;
    /// Unregister a previously registered range.
    fn unregister(&self, ctx: &Arc<UffdCtx>, start: usize, len: usize) -> KResult<()>;
    /// Fill `[dst, dst+len)` from `src` (or zero when `None`), returning the
    /// bytes resolved and an optional error for the unresolved tail.
    fn fill(
        &self,
        ctx: &Arc<UffdCtx>,
        dst: usize,
        len: usize,
        src: Option<usize>,
    ) -> KResult<(usize, Option<KError>)>;
}

static_lock! {
    /// The installed address-space hook. `None` until the integration layer
    /// wires `memspace`; register/copy/zeropage then report `ENOSYS`.
    static UFFD_MM_OPS: Mutex<Option<Arc<dyn UffdMmOps>>> = Mutex::new(None);
}

/// Installs the address-space hook (integration entry point, see `WIRING.md`).
pub fn install_mm_ops(ops: Arc<dyn UffdMmOps>) {
    *UFFD_MM_OPS.lock() = Some(ops);
}

/// `userfaultfd(2)` entry point: creates the descriptor and installs it.
///
/// # Errors
///
/// `EINVAL` for unknown flag bits; forwards anonymous-inode and descriptor
/// table errors.
pub fn sys_userfaultfd(flags: u32) -> KResult<isize> {
    if flags & !(O_CLOEXEC | O_NONBLOCK | UFFD_USER_MODE_ONLY) != 0 {
        return Err(KError::InvalidInput);
    }
    let state = Uffd::new();
    let open_flags =
        OpenFlags::from_bits(flags & (O_CLOEXEC | O_NONBLOCK)).ok_or(KError::InvalidInput)?;
    let file = AnonInodeFs::global().get_file(
        "[userfaultfd]",
        Arc::new(UffdFops),
        state,
        FMode::READ | FMode::WRITE,
        open_flags,
        kprocess::current_cred(),
    )?;
    let cloexec = flags & O_CLOEXEC != 0;
    let fd = kprocess::current_files().add_file(file, cloexec)?;
    Ok(fd as isize)
}

/// Reads one little-endian `u64` from the ioctl argument block.
fn read_u64(arg: usize, offset: usize) -> VfsResult<u64> {
    let addr = arg.checked_add(offset).ok_or(VfsError::InvalidInput)?;
    UserPtr::<u64>::from(addr)
        .read_vm()
        .map_err(|_| VfsError::BadAddress)
}

/// Writes one little-endian `u64` to the ioctl argument block.
fn write_u64(arg: usize, offset: usize, value: u64) -> VfsResult<()> {
    let addr = arg.checked_add(offset).ok_or(VfsError::InvalidInput)?;
    UserPtr::<u64>::from(addr)
        .write_vm(value)
        .map_err(|_| VfsError::BadAddress)
}

/// Validates a whole-page, non-empty, non-overflowing range.
fn page_range(start: u64, len: u64) -> VfsResult<()> {
    let page = memaddr::PAGE_SIZE_4K as u64;
    if !start.is_multiple_of(page)
        || !len.is_multiple_of(page)
        || len == 0
        || start.checked_add(len).is_none()
    {
        return Err(VfsError::InvalidInput);
    }
    Ok(())
}

struct UffdFops;

impl UffdFops {
    fn state(file: &VfsFile) -> VfsResult<Arc<Uffd>> {
        file.private_data_get::<Uffd>()
            .ok_or(VfsError::BadFileDescriptor)
    }
}

impl FileOperations for UffdFops {
    fn ioctl(&self, file: &VfsFile, _cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        if (cmd >> 8) & 0xFF != UFFD_TYPE {
            return Err(VfsError::NotATty);
        }
        let uffd = Self::state(file)?;
        let nr = cmd & 0xFF;
        match nr {
            NR_API => ioctl_api(&uffd, arg),
            NR_REGISTER => ioctl_register(&uffd, arg),
            NR_UNREGISTER => ioctl_unregister(&uffd, arg),
            NR_WAKE => ioctl_wake(arg),
            NR_COPY => ioctl_copy(&uffd, arg),
            NR_ZEROPAGE => ioctl_zeropage(&uffd, arg),
            _ => Err(VfsError::InvalidInput),
        }
    }
}

/// Whether an `UFFDIO_API` handshake is acceptable: the magic matches, only
/// supported features are requested, and no handshake has happened yet.
fn api_accepted(api: u64, features: u64, current: u64) -> bool {
    api == UFFD_API && features & !UFFD_FEATURE_SIGBUS == 0 && current == NO_API
}

/// `UFFDIO_API`: negotiate features once. Only `SIGBUS` is supported.
fn ioctl_api(uffd: &Uffd, arg: usize) -> VfsResult<usize> {
    let api = read_u64(arg, 0)?;
    let features = read_u64(arg, 8)?;
    if !api_accepted(api, features, uffd.features.load(Ordering::Acquire)) {
        // Linux zeroes the output fields on a refused handshake.
        let _ = write_u64(arg, 8, 0);
        let _ = write_u64(arg, 16, 0);
        return Err(VfsError::InvalidInput);
    }
    uffd.features.store(features, Ordering::Release);
    write_u64(arg, 8, UFFD_FEATURE_SIGBUS)?;
    write_u64(
        arg,
        16,
        (1 << NR_REGISTER) | (1 << NR_UNREGISTER) | (1 << NR_API),
    )?;
    Ok(0)
}

/// Returns the negotiated features, or `EINVAL` before `UFFDIO_API`.
fn negotiated(uffd: &Uffd) -> VfsResult<u64> {
    let features = uffd.features.load(Ordering::Acquire);
    if features == NO_API {
        return Err(VfsError::InvalidInput);
    }
    Ok(features)
}

/// Returns the installed address-space hook, or `ENOSYS` before wiring.
fn mm_ops() -> VfsResult<Arc<dyn UffdMmOps>> {
    UFFD_MM_OPS
        .lock()
        .clone()
        .ok_or(VfsError::from(kerrno::LinuxError::ENOSYS))
}

/// `UFFDIO_REGISTER`: mark a missing-page range for SIGBUS delivery.
fn ioctl_register(uffd: &Uffd, arg: usize) -> VfsResult<usize> {
    let features = negotiated(uffd)?;
    let start = read_u64(arg, 0)?;
    let len = read_u64(arg, 8)?;
    let mode = read_u64(arg, 16)?;
    page_range(start, len)?;
    if mode != UFFDIO_REGISTER_MODE_MISSING || features & UFFD_FEATURE_SIGBUS == 0 {
        return Err(VfsError::InvalidInput);
    }
    mm_ops()?.register(uffd.ctx(), start as usize, len as usize)?;
    write_u64(
        arg,
        24,
        (1 << NR_WAKE) | (1 << NR_COPY) | (1 << NR_ZEROPAGE),
    )?;
    Ok(0)
}

/// `UFFDIO_UNREGISTER`: drop a registered range.
fn ioctl_unregister(uffd: &Uffd, arg: usize) -> VfsResult<usize> {
    negotiated(uffd)?;
    let start = read_u64(arg, 0)?;
    let len = read_u64(arg, 8)?;
    page_range(start, len)?;
    mm_ops()?.unregister(uffd.ctx(), start as usize, len as usize)?;
    Ok(0)
}

/// `UFFDIO_WAKE`: nothing sleeps in SIGBUS mode, so this only validates.
fn ioctl_wake(arg: usize) -> VfsResult<usize> {
    page_range(read_u64(arg, 0)?, read_u64(arg, 8)?)?;
    Ok(0)
}

/// `UFFDIO_COPY`: resolve a fault by copying pages from a user source.
fn ioctl_copy(uffd: &Uffd, arg: usize) -> VfsResult<usize> {
    negotiated(uffd)?;
    let dst = read_u64(arg, 0)?;
    let src = read_u64(arg, 8)?;
    let len = read_u64(arg, 16)?;
    let mode = read_u64(arg, 24)?;
    // Linux pre-fills the output with -EINVAL before validating.
    write_u64(arg, 32, KError::InvalidInput.into_syscall_return() as u64)?;
    page_range(dst, len)?;
    page_range(src, len)?;
    if mode & !(UFFDIO_COPY_MODE_DONTWAKE | UFFDIO_COPY_MODE_WP) != 0
        || (src < dst + len && dst < src + len)
    {
        return Err(VfsError::InvalidInput);
    }
    let (done, err) = mm_ops()?.fill(uffd.ctx(), dst as usize, len as usize, Some(src as usize))?;
    report_fill(arg, 32, done, err)
}

/// `UFFDIO_ZEROPAGE`: resolve a fault by zeroing pages.
fn ioctl_zeropage(uffd: &Uffd, arg: usize) -> VfsResult<usize> {
    negotiated(uffd)?;
    let start = read_u64(arg, 0)?;
    let len = read_u64(arg, 8)?;
    let mode = read_u64(arg, 16)?;
    write_u64(arg, 24, KError::InvalidInput.into_syscall_return() as u64)?;
    page_range(start, len)?;
    if mode & !UFFDIO_ZEROPAGE_MODE_DONTWAKE != 0 {
        return Err(VfsError::InvalidInput);
    }
    let (done, err) = mm_ops()?.fill(uffd.ctx(), start as usize, len as usize, None)?;
    report_fill(arg, 24, done, err)
}

/// Reports a fill result as Linux does: bytes resolved in the output field,
/// and `EAGAIN` when only part of the range was resolved.
fn report_fill(arg: usize, field: usize, done: usize, err: Option<KError>) -> VfsResult<usize> {
    match err {
        None => {
            write_u64(arg, field, done as u64)?;
            Ok(0)
        }
        Some(e) if done == 0 => {
            write_u64(arg, field, e.into_syscall_return() as u64)?;
            Err(VfsError::from(e))
        }
        Some(_) => {
            write_u64(arg, field, done as u64)?;
            Err(VfsError::from(kerrno::LinuxError::EAGAIN))
        }
    }
}

unittest::path_mod_test!(tests, "../ut-tests/uffd.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 tombstone capture (`xkernel.tombcap=1`).
//!
//! Android's `crash_dump64` builds a tombstone (abort message + backtrace) and
//! writes it to `/data/tombstones/tombstone_XX` through `write`/`writev`. Reading
//! that file back needs a working guest adb/tombstoned pipeline, which is offline
//! during the crash loop. This hook instead copies the tombstone text straight
//! out of `crash_dump64`'s write payload into the kernel log, so the ART CHECK
//! "Check failed:" condition and the Nterp decline backtrace are observable
//! without any guest userspace cooperation.
//!
//! Match is by current task name (`crash_dump64`/`crash_dump32` spawn many
//! short-lived pids, so a single learned pid would miss them). Default off: the
//! write/writev hot path pays only one relaxed atomic load when disabled.

use core::{
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Per-record byte cap copied to the kernel log (a tombstone spans many records).
const CAP_BYTES: usize = 4096;
/// Total records printed before the capture disables itself (bounds overhead).
const REPORT_BUDGET: usize = 4096;

static ENABLED: AtomicBool = AtomicBool::new(false);
static BUDGET: AtomicUsize = AtomicUsize::new(0);

#[macros::register_init]
fn register_tombcap() {
    let on = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.tombcap=1");
    ENABLED.store(on, Ordering::Relaxed);
    BUDGET.store(REPORT_BUDGET, Ordering::Relaxed);
}

/// Returns whether the current task is a crash dumper whose writes carry the
/// tombstone text.
fn is_crash_dumper() -> bool {
    let mut name = [0_u8; 16];
    let n = ktask::current().copy_name(&mut name);
    let name = &name[..n];
    name.starts_with(b"crash_dump64") || name.starts_with(b"crash_dump32")
}

/// Copies a user payload into the kernel log when the budget allows.
fn report(fd: usize, buf: usize, len: usize) {
    if len == 0 || !is_crash_dumper() {
        return;
    }
    if BUDGET.fetch_sub(1, Ordering::Relaxed) == 0 {
        BUDGET.store(0, Ordering::Relaxed);
        ENABLED.store(false, Ordering::Relaxed);
        return;
    }
    let n = len.min(CAP_BYTES);
    let mut scratch = [MaybeUninit::<u8>::uninit(); CAP_BYTES];
    // SAFETY: `read_vm_bytes` is fault-protected (exception table); on success it
    // initializes exactly `n` bytes of `scratch`, which `from_utf8_lossy` then
    // reads as initialized `u8`.
    let ok = osvm::read_vm_bytes(buf as *const u8, &mut scratch[..n]).is_ok();
    if !ok {
        return;
    }
    // SAFETY: `read_vm_bytes` succeeded, initializing `scratch[..n]`.
    let bytes = unsafe { core::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), n) };
    let pid = kprocess::current_user_pid() as usize;
    let tid = kprocess::current_user_tid();
    let text = alloc::string::String::from_utf8_lossy(bytes);
    warn!("TOMBCAP pid={pid} tid={tid} fd={fd} {text}");
}

/// `write(fd, buf, len)` hook: captures the crash dumper's tombstone payload.
pub(crate) fn capture_write(fd: usize, buf: usize, len: usize) {
    if ENABLED.load(Ordering::Relaxed) {
        report(fd, buf, len);
    }
}

/// `writev(fd, iov, iovcnt)` hook: captures each iovec of the tombstone payload.
pub(crate) fn capture_writev(fd: usize, iov: usize, iovcnt: usize) {
    if !ENABLED.load(Ordering::Relaxed) || iovcnt == 0 {
        return;
    }
    if !is_crash_dumper() {
        return;
    }
    // `struct iovec` = { base, len }, 16 bytes on every supported 64-bit arch.
    let n = iovcnt.min(64);
    let mut desc = [MaybeUninit::<u8>::uninit(); 16 * 64];
    // SAFETY: `read_vm_bytes` is fault-protected; on success it initializes
    // `n * 16` bytes of `desc`.
    if osvm::read_vm_bytes(iov as *const u8, &mut desc[..n * 16]).is_err() {
        return;
    }
    for i in 0..n {
        // SAFETY: `desc[..n*16]` is initialized; `add(i)` stays within the
        // initialized iovec slots (i < n).
        let iov_ptr = unsafe { desc.as_ptr().cast::<[usize; 2]>().add(i) };
        // SAFETY: `iov_ptr` addresses an initialized iovec slot; read unaligned.
        let pair = unsafe { iov_ptr.read_unaligned() };
        let (base, len) = (pair[0], pair[1]);
        if len > 0 {
            report(fd, base, len);
        }
    }
}

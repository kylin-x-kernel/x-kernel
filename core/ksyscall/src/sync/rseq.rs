// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `rseq(2)` syscall: restartable sequences registration.
//!
//! Linux `rseq` lets userspace run a critical section that the kernel aborts
//! (rather than lets complete) if the thread is preempted, migrated, or
//! receives a signal inside it. ART's concurrent copying collector and
//! bionic's `__rseq`-based fast paths use it. The kernel side has two halves:
//!
//! 1. **Registration** — the thread publishes a `struct rseq` in its own
//!    memory; the kernel records the pointer, length and abort signature.
//! 2. **Abort** — on preempt/migrate/signal the kernel clears the user
//!    `rseq_cs` pointer so the userspace abort handler runs.
//!
//! This module implements the registration half and the state an abort hook
//! needs. The abort half requires scheduler, signal and migration hooks in
//! `ktask`/`ksignal`/`kprocess`, which are owned elsewhere; see `WIRING.md`.
//! Until those hooks land, a registered critical section is never aborted by
//! the kernel, which is safe for bring-up (userspace simply completes it) but
//! does not yet provide the full rseq guarantee.
//!
//! # Storage
//!
//! Registration state lives in a global `tid -> RseqState` map because the
//! `Thread` object (`kprocess`) is not editable from this crate. The map is
//! consulted only on register/unregister and on the (future) abort hook, never
//! on the syscall fast path. `WIRING.md` records the preferred end state:
//! move the field onto `Thread` for O(1) abort and automatic exit cleanup.
//!
//! # Reference
//!
//! Linux `include/uapi/linux/rseq.h` and `kernel/rseq.c`.

use alloc::collections::BTreeMap;

use kerrno::{KError, KResult};
use ksync::{Mutex, static_lock};

/// `RSEQ_FLAG_UNREGISTER`: the call removes a prior registration.
const RSEQ_FLAG_UNREGISTER: i32 = 1;
/// `sizeof(struct rseq)` on the supported 64-bit architectures (the original
/// 32-byte layout; extended layouts append fields after it).
const RSEQ_BASE_SIZE: u32 = 32;
/// Upper bound on the registration length (Linux caps it at `PAGE_SIZE`).
const RSEQ_MAX_SIZE: u32 = 4096;
/// Required alignment of the user `struct rseq` (Linux requires natural
/// alignment to the base structure size; glibc aligns to 32).
const RSEQ_ALIGN: usize = 32;

/// A thread's registered restartable-sequence area.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RseqState {
    /// User pointer to `struct rseq`.
    pub ptr: usize,
    /// Registered length in bytes.
    pub len: u32,
    /// Abort signature the kernel compares before clearing `rseq_cs`.
    pub sig: u32,
}

static_lock! {
    /// Registration table keyed by thread id. Task context only; the lock may
    /// sleep because inserting allocates a map node.
    static RSEQ_REGISTRY: Mutex<BTreeMap<u32, RseqState>> = Mutex::new(BTreeMap::new());
}

/// `rseq(2)` entry point.
///
/// # Errors
///
/// `EINVAL` for an unknown flag, a misaligned/empty/oversized area, or an
/// unregister that does not match the current registration; `EBUSY` when a
/// different area is already registered on this thread.
pub(crate) fn sys_rseq(rseq: usize, rseq_len: u32, flags: i32, sig: u32) -> KResult<isize> {
    if flags & !RSEQ_FLAG_UNREGISTER != 0 {
        return Err(KError::InvalidInput);
    }
    validate_area(rseq, rseq_len)?;
    let tid = kprocess::current_user_tid();
    if flags & RSEQ_FLAG_UNREGISTER != 0 {
        unregister(tid, rseq, rseq_len, sig)
    } else {
        register(tid, rseq, rseq_len, sig)
    }
}

/// Validates the user area's alignment and length (Linux `sys_rseq` checks).
fn validate_area(rseq: usize, rseq_len: u32) -> KResult<()> {
    if rseq == 0 || !rseq.is_multiple_of(RSEQ_ALIGN) {
        return Err(KError::InvalidInput);
    }
    if !(RSEQ_BASE_SIZE..=RSEQ_MAX_SIZE).contains(&rseq_len) {
        return Err(KError::InvalidInput);
    }
    Ok(())
}

/// Records (or refreshes) a registration for `tid`.
fn register(tid: u32, ptr: usize, len: u32, sig: u32) -> KResult<isize> {
    let mut registry = RSEQ_REGISTRY.lock();
    if let Some(existing) = registry.get(&tid) {
        // Re-registering the same area refreshes the signature; a different
        // area is refused until the old one is unregistered.
        if existing.ptr != ptr || existing.len != len {
            return Err(KError::ResourceBusy);
        }
    }
    registry.insert(tid, RseqState { ptr, len, sig });
    Ok(0)
}

/// Removes a registration that must exactly match the caller's area.
fn unregister(tid: u32, ptr: usize, len: u32, sig: u32) -> KResult<isize> {
    let mut registry = RSEQ_REGISTRY.lock();
    match registry.get(&tid) {
        Some(existing) if existing.ptr == ptr && existing.len == len && existing.sig == sig => {
            registry.remove(&tid);
            Ok(0)
        }
        _ => Err(KError::InvalidInput),
    }
}

/// Returns the registered area for `tid`, if any.
///
/// The abort hook (scheduler/signal/migration) reads this to decide whether a
/// critical section must be aborted. See `WIRING.md`.
#[cfg_attr(
    not(unittest),
    expect(
        dead_code,
        reason = "CG-024-lint-exceptions: rseq abort hook is wired at integration (WIRING.md)"
    )
)]
pub(crate) fn registered_state(tid: u32) -> Option<RseqState> {
    RSEQ_REGISTRY.lock().get(&tid).copied()
}

/// Drops a thread's registration. The thread-exit path must call this so a
/// reused tid never inherits a stale area. See `WIRING.md`.
#[cfg_attr(
    not(unittest),
    expect(
        dead_code,
        reason = "CG-024-lint-exceptions: rseq exit cleanup is wired at integration (WIRING.md)"
    )
)]
pub(crate) fn remove(tid: u32) {
    RSEQ_REGISTRY.lock().remove(&tid);
}

unittest::path_mod_test!(tests, "../../ut-tests/sync/rseq.rs");

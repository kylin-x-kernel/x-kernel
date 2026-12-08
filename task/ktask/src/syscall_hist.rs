// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 syscall-history dumper sink.
//!
//! The per-thread syscall-history ring lives in the syscall layer (`ksyscall`),
//! which depends on this crate rather than the reverse. The fault-dump path in
//! the process runtime needs to print that history at fault time, so the syscall
//! layer registers a dumper here at init and the runtime calls [`dump`] without
//! a dependency cycle. Default null: a no-op until the syscall layer arms it.

use core::sync::atomic::{AtomicPtr, Ordering};

/// Registered dumper: `fn(tid)` prints the thread's recent syscall history.
static DUMPER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the syscall-history dumper (called once from the syscall layer).
pub fn register_dumper(f: fn(u32)) {
    DUMPER.store(f as *mut (), Ordering::Release);
}

/// Dumps the recent syscall history of `tid` if a dumper is registered.
///
/// No-op when the syscall layer has not armed history (default off, zero cost).
pub fn dump(tid: u32) {
    let ptr = DUMPER.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: the pointer was stored by `register_dumper` from a valid
        // `fn(u32)` item and is never freed; the atomic acquire/release pair
        // publishes the function item before any caller observes it.
        let f: fn(u32) = unsafe { core::mem::transmute(ptr) };
        f(tid);
    }
}

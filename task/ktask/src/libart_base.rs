// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 runtime libart-base sink.
//!
//! The instruction-execution watchpoint (`kcpu::g43wp`) resolves libart file
//! offsets against the runtime libart load base, which varies with ASLR per
//! boot/restart. The process-runtime fault path can derive the exact base from a
//! libart-backed fault RIP (`base = ip - file_offset`), but `posix-process` does
//! not depend on `kcpu`. This sink lets the runtime publish the base without a
//! dependency cycle; the syscall layer registers a forwarder to `kcpu` at init.
//! Default null: a no-op until armed.

use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

static FORWARD: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static BASE: AtomicU64 = AtomicU64::new(0);

/// Registers the base forwarder (called once from the syscall layer).
pub fn register_forwarder(f: fn(u64)) {
    FORWARD.store(f as *mut (), Ordering::Release);
}

/// Returns the captured runtime libart base (0 = not yet captured).
pub fn get() -> u64 {
    BASE.load(Ordering::Relaxed)
}

/// Publishes a runtime libart base derived from a libart-backed fault RIP.
///
/// Idempotent per value; forwards to the registered `kcpu` watchpoint resolver.
pub fn set(base: u64) {
    if base == 0 || BASE.swap(base, Ordering::Relaxed) == base {
        return;
    }
    let ptr = FORWARD.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: the pointer was stored by `register_forwarder` from a valid
        // `fn(u64)` item and is never freed; acquire/release publishes it.
        let f: fn(u64) = unsafe { core::mem::transmute(ptr) };
        f(base);
    }
}

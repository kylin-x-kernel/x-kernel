// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 logd-ring dump sink (fatal SIGABRT delivery).
//!
//! `posix-process` delivers a fatal SIGABRT and wants the syscall layer's
//! per-pid recent-logd ring dumped (ART CHECK "Check failed:" precedes Runtime
//! aborting). `posix-process` does not depend on `ksyscall`, so the syscall
//! layer registers a forwarder to `g57cap::dump_ring` here at init.

use core::sync::atomic::{AtomicPtr, Ordering};

static DUMP: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the logd-ring dump forwarder (called once from the syscall layer).
pub fn register(f: fn(usize)) {
    DUMP.store(f as *mut (), Ordering::Release);
}

/// Dumps the recent logd ring for `pid`, if registered.
pub fn dump(pid: usize) {
    let ptr = DUMP.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: the pointer was stored by `register` from a valid `fn(usize)`
        // item and is never freed; acquire/release publishes it before callers.
        let f: fn(usize) = unsafe { core::mem::transmute(ptr) };
        f(pid);
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 TF forward-trace arm sink (handler entry).
//!
//! The process runtime installs a user signal handler (ART FaultManager) and
//! wants to single-step it (TF) to trace NterpGetDexPC's actual frame/dexpc
//! computation. `posix-process` does not depend on `kcpu`, so the syscall layer
//! registers a forwarder to `kcpu::g43wp::tf_arm_handler` here at init.

use core::sync::atomic::{AtomicPtr, Ordering};

static ARM: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the TF handler-arm forwarder (called once from the syscall layer).
pub fn register(f: fn()) {
    ARM.store(f as *mut (), Ordering::Release);
}

/// Arms a TF forward-trace window at signal-handler entry, if registered.
pub fn arm() {
    let ptr = ARM.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: the pointer was stored by `register` from a valid `fn()` item
        // and is never freed; acquire/release publishes it before any caller.
        let f: fn() = unsafe { core::mem::transmute(ptr) };
        f();
    }
}

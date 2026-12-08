// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Late-init callbacks registered by built-in subsystems.
//!
//! `#[macros::register_init]` entries run early in boot, before the virtual
//! filesystems are mounted and the network stack is prepared. Subsystems that
//! need a mounted `/dev`, AF_UNIX sockets or a filesystem context (for example
//! the Android property and logd services) register a late callback here
//! instead; the runtime drains the list once those services are ready, before
//! PID 1 is spawned.
//!
//! Registration happens during the single-threaded `init_cb` pass; the drain
//! runs in sleepable late-init task context. Callbacks must not panic on
//! reachable failure and must not hold a lock the runtime already holds.

use alloc::vec::Vec;

use kspin::{SpinNoPreempt, static_lock};

static_lock! {
    static LATE_INIT: SpinNoPreempt<Vec<fn()>> = SpinNoPreempt::new(Vec::new());
}

/// Register a callback to run after filesystem/network late initialization.
///
/// Intended for `#[macros::register_init]` entries that cannot do their work
/// at early initcall time. The callback runs in sleepable task context, in
/// registration order, before PID 1 is spawned.
pub fn register_late_init(callback: fn()) {
    LATE_INIT.lock().push(callback);
}

/// Run and clear the registered late callbacks in registration order.
///
/// The registry lock is released before any callback runs, so a callback may
/// sleep or register further work without deadlocking the registry.
pub(crate) fn run_late_init() {
    let callbacks = core::mem::take(&mut *LATE_INIT.lock());
    for callback in callbacks {
        callback();
    }
}

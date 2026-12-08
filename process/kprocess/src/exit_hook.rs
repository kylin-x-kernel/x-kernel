// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process-exit hooks for subsystems that own per-process state.
//!
//! A subsystem (for example the Android Binder driver) registers a callback
//! keyed by PID; the exit path runs it exactly once before the process's
//! address space and descriptor table are retired, so the callback can still
//! observe live kernel state and notify peers.
//!
//! # Contract
//!
//! - [`notify_process_exit`] drains the hooks for a PID under the registry lock,
//!   then runs them **after** releasing it: a callback may register or unregister
//!   hooks, and must not run under the registry lock.
//! - A callback must not be invoked while the caller holds a lock that the
//!   callback itself takes (lock order: exit path → subsystem lock). The Binder
//!   callback takes the binder World lock, which the exit path never holds.
//! - Hooks run in task context during exit; they may sleep. They must not panic
//!   on reachable failure.
//! - Registration is idempotent per returned handle; [`unregister_exit_hook`]
//!   removes a still-pending hook (for example when a binder fd is closed before
//!   the process exits).

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use ksync::{Mutex, static_lock};
use posix_types::Pid;

/// A callback run once when its process exits.
pub type ExitHook = Arc<dyn Fn() + Send + Sync>;

static_lock! {
    static HOOKS: Mutex<BTreeMap<Pid, Vec<(u64, ExitHook)>>> = Mutex::new(BTreeMap::new());
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

/// Registers `hook` to run when `pid` exits, returning a handle for removal.
pub fn register_exit_hook(pid: Pid, hook: ExitHook) -> u64 {
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    HOOKS.lock().entry(pid).or_default().push((handle, hook));
    handle
}

/// Removes a still-pending hook. Returns whether it was found.
pub fn unregister_exit_hook(pid: Pid, handle: u64) -> bool {
    let mut hooks = HOOKS.lock();
    let Some(list) = hooks.get_mut(&pid) else {
        return false;
    };
    let before = list.len();
    list.retain(|&(h, _)| h != handle);
    let removed = list.len() != before;
    if list.is_empty() {
        hooks.remove(&pid);
    }
    removed
}

/// Runs and removes every hook registered for `pid`, exactly once.
///
/// Called by the exit path before address-space/descriptor retirement. The
/// registry lock is released before any callback runs.
pub fn notify_process_exit(pid: Pid) {
    let drained = HOOKS.lock().remove(&pid);
    if let Some(list) = drained {
        for (_, hook) in list {
            hook();
        }
    }
}

unittest::path_mod_test!(tests, "../ut-tests/exit_hook.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Exit-hook registry tests.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};

use unittest::{assert, assert_eq, def_test};

use super::{notify_process_exit, register_exit_hook, unregister_exit_hook};

#[def_test]
fn hook_runs_once_on_exit() {
    let count = Arc::new(AtomicU32::new(0));
    let c = count.clone();
    let pid = 9001;
    register_exit_hook(
        pid,
        Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }),
    );
    notify_process_exit(pid);
    notify_process_exit(pid);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[def_test]
fn unregister_prevents_run() {
    let count = Arc::new(AtomicU32::new(0));
    let c = count.clone();
    let pid = 9002;
    let handle = register_exit_hook(
        pid,
        Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert!(unregister_exit_hook(pid, handle));
    notify_process_exit(pid);
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[def_test]
fn multiple_hooks_all_run() {
    let count = Arc::new(AtomicU32::new(0));
    let pid = 9003;
    for _ in 0..3 {
        let c = count.clone();
        register_exit_hook(
            pid,
            Arc::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );
    }
    notify_process_exit(pid);
    assert_eq!(count.load(Ordering::SeqCst), 3);
}

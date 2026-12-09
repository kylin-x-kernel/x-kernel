// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use unittest::{assert, assert_eq, def_test};

use super::ConfigReread;

#[def_test]
fn config_reread_retries_a_consumed_irq_and_stops_on_success() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let reread = ConfigReread::new(move || counter.fetch_add(1, Ordering::AcqRel) < 2).unwrap();
    reread.update();
    // No new config IRQ arrives. Expedite two actual delayed occurrences.
    reread.work.flush().unwrap();
    reread.work.flush().unwrap();
    reread.work.shutdown().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 3);
}

#[def_test]
fn teardown_cancels_delayed_reread_and_releases_the_device() {
    let resource = Arc::new(());
    let weak = Arc::downgrade(&resource);
    let reread = ConfigReread::new(move || {
        let _resource = &resource;
        true
    })
    .unwrap();
    reread.update();
    reread.work.shutdown().unwrap();
    drop(reread);
    assert!(weak.upgrade().is_none());
}

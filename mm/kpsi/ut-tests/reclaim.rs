// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PSI reclaim tests: watermark ordering, the pass contract and the stub.

use core::sync::atomic::{AtomicU64, Ordering};

use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn watermarks_order() {
    let (min, low, high) = watermarks((4u64 << 30) / 4096);
    assert!(0 < min && min < low && low < high);
}

#[def_test]
fn watermarks_zero() {
    assert_eq!(watermarks(0), (0, 0, 0));
}

#[def_test]
fn stub_check_is_noop() {
    // The stub models an empty machine: no RAM, no free pages, no reclaim.
    // Global counters are shared with concurrent reclaim tests, so this test
    // asserts the stub's own contract rather than a global delta.
    let stub = StubReclaim;
    assert_eq!(stub.ram_pages(), 0);
    assert_eq!(stub.free_pages(), 0);
    assert_eq!(watermarks(stub.ram_pages()), (0, 0, 0));
    check(&stub);
}

/// A provider that records the requested target and frees half of it.
struct FakeReclaim {
    ram: u64,
    free: AtomicU64,
    requested: AtomicU64,
}

impl FakeReclaim {
    fn new(ram: u64, free: u64) -> Self {
        Self {
            ram,
            free: AtomicU64::new(free),
            requested: AtomicU64::new(0),
        }
    }
}

impl ReclaimProvider for FakeReclaim {
    fn ram_pages(&self) -> u64 {
        self.ram
    }

    fn free_pages(&self) -> u64 {
        self.free.load(Ordering::Relaxed)
    }

    fn reclaim(&self, target_pages: u64) -> u64 {
        self.requested.store(target_pages, Ordering::Relaxed);
        let freed = target_pages / 2;
        self.free.fetch_add(freed, Ordering::Relaxed);
        freed
    }
}

#[def_test]
fn pass_reclaims_toward_the_high_watermark() {
    // 1000 pages => min 15, low 25, high 40.
    let provider = FakeReclaim::new(1000, 10);
    check(&provider);
    assert_eq!(provider.requested.load(Ordering::Relaxed), 30);
    assert_eq!(provider.free_pages(), 25);
}

#[def_test]
fn pass_above_high_watermark_does_not_reclaim() {
    let provider = FakeReclaim::new(1000, 40);
    check(&provider);
    assert_eq!(provider.requested.load(Ordering::Relaxed), 0);
    assert_eq!(provider.free_pages(), 40);
}

#[def_test]
fn empty_machine_is_not_reclaimed() {
    let provider = FakeReclaim::new(0, 0);
    check(&provider);
    assert_eq!(provider.requested.load(Ordering::Relaxed), 0);
}

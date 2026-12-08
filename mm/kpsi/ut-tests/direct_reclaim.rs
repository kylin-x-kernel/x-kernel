// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `memory.high` direct-reclaim target math.

use unittest::{assert_eq, def_test};

use super::{MAX_RECLAIM_BATCH, PAGE_SIZE, high_reclaim_target};

#[def_test]
fn unlimited_high_never_reclaims() {
    assert_eq!(high_reclaim_target(u64::MAX, None), None);
    assert_eq!(high_reclaim_target(0, None), None);
}

#[def_test]
fn at_or_below_high_never_reclaims() {
    assert_eq!(
        high_reclaim_target(100 * PAGE_SIZE, Some(100 * PAGE_SIZE)),
        None
    );
    assert_eq!(
        high_reclaim_target(99 * PAGE_SIZE, Some(100 * PAGE_SIZE)),
        None
    );
    assert_eq!(high_reclaim_target(0, Some(0)), None);
}

#[def_test]
fn crossing_high_reclaims_at_least_one_page() {
    // Over by a single byte: still one page of reclaim.
    assert_eq!(
        high_reclaim_target(100 * PAGE_SIZE + 1, Some(100 * PAGE_SIZE)),
        Some(1)
    );
}

#[def_test]
fn overage_maps_to_pages() {
    assert_eq!(
        high_reclaim_target(110 * PAGE_SIZE, Some(100 * PAGE_SIZE)),
        Some(10)
    );
    // A partial page of overage floors to the whole pages crossed.
    assert_eq!(
        high_reclaim_target(110 * PAGE_SIZE + PAGE_SIZE / 2, Some(100 * PAGE_SIZE)),
        Some(10)
    );
}

#[def_test]
fn large_overage_is_capped() {
    assert_eq!(
        high_reclaim_target(100_000 * PAGE_SIZE, Some(100 * PAGE_SIZE)),
        Some(MAX_RECLAIM_BATCH)
    );
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PSI accounting tests: decay, scaling, format, totals, and window folding.

use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn decay_full_stays_full() {
    assert_eq!(decay_avg(FIXED_1, EXP_10S, true), FIXED_1);
}

#[def_test]
fn decay_idle_reaches_zero() {
    let mut avg = FIXED_1;
    for _ in 0..200 {
        avg = decay_avg(avg, EXP_10S, false);
    }
    assert_eq!(avg, 0);
}

#[def_test]
fn decay_running_rises() {
    assert!(decay_avg(0, EXP_10S, true) > 0);
}

#[def_test]
fn pct_scaling() {
    assert_eq!(fixed_to_pct_x100(FIXED_1), 10000);
    assert_eq!(fixed_to_pct_x100(0), 0);
    assert_eq!(fixed_to_pct_x100(FIXED_1 / 2), 5000);
}

#[def_test]
fn format_has_both_lines() {
    let text = format(Resource::Memory);
    assert!(text.starts_with("some avg10="));
    assert!(text.contains("full avg10="));
    assert!(text.contains("total="));
}

#[def_test]
fn record_updates_total() {
    record_stall(Resource::Memory, StallKind::Some, 5_000_000);
    assert!(total_us(Resource::Memory, StallKind::Some) >= 5000);
}

#[def_test]
fn update_folds_window() {
    record_stall(Resource::Io, StallKind::Some, 1_000_000_000);
    update(now_ns() + SAMPLE_PERIOD_NS);
    assert!(avg_fixed(Resource::Io, StallKind::Some, 0) > 0);
}

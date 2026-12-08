// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PSI trigger tests: command parsing, bounds, and fire/clear/unregister.

use unittest::{assert, assert_eq, def_test};

use super::*;
use crate::account::{self, Resource, StallKind};

#[def_test]
fn parse_some() {
    assert_eq!(
        parse_trigger_command(b"some 150000 1000000\n").unwrap(),
        (StallKind::Some, 150000, 1000000)
    );
}

#[def_test]
fn parse_full() {
    assert_eq!(
        parse_trigger_command(b"full 100000 500000").unwrap(),
        (StallKind::Full, 100000, 500000)
    );
}

#[def_test]
fn parse_rejects_extra_token() {
    assert!(parse_trigger_command(b"some 1 500000 2").is_err());
}

#[def_test]
fn parse_rejects_bad_kind() {
    assert!(parse_trigger_command(b"half 1 500000").is_err());
}

#[def_test]
fn parse_rejects_nonnumeric() {
    assert!(parse_trigger_command(b"some x 500000").is_err());
}

#[def_test]
fn validate_bounds() {
    assert!(validate(100000, 1000000).is_ok());
    assert!(validate(1000000, 1000000).is_err());
    assert!(validate(1, 499999).is_err());
    assert!(validate(1, 10000001).is_err());
}

#[def_test]
fn create_fires_and_clears() {
    let trigger = create(Resource::Cpu, StallKind::Some, 1000, 500000).unwrap();
    account::record_stall(Resource::Cpu, StallKind::Some, 2_000_000);
    evaluate(Resource::Cpu, account::now_ns() + 500_000_000 + 1);
    assert!(trigger.take_event());
    assert!(!trigger.take_event());
    drop(trigger);
}

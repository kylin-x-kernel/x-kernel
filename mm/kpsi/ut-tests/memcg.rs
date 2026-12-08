// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-cgroup pressure tests: attribution, hierarchy, triggers, pruning.

use unittest::{assert, assert_eq, def_test};

use super::*;
use crate::account::{self, StallKind};

#[def_test]
fn none_identity_has_no_state() {
    assert!(get_or_create(MemcgId::NONE).is_none());
}

#[def_test]
fn attribute_bills_node_and_ancestors() {
    let root = memacct::root();
    let child = memacct::create_child(&root);
    let leaf = memacct::create_child(&child);
    attribute(&leaf, StallKind::Some, 5_000_000);
    // The leaf and both ancestors carry the span (hierarchical pressure).
    for node in [&leaf, &child, &root] {
        let pressure = get_or_create(node.id()).unwrap();
        assert!(pressure.total_us(StallKind::Some) >= 5000);
        // full is not measured per-cgroup; it stays zero.
        assert_eq!(pressure.total_us(StallKind::Full), 0);
    }
}

#[def_test]
fn unobserved_cgroup_formats_zero() {
    let root = memacct::root();
    let child = memacct::create_child(&root);
    let text = format(child.id());
    assert!(text.starts_with("some avg10=0.00"));
    assert!(text.contains("full avg10=0.00"));
    assert!(text.contains("total=0"));
}

#[def_test]
fn trigger_fires_on_attributed_stall() {
    let root = memacct::root();
    let child = memacct::create_child(&root);
    let pressure = get_or_create(child.id()).unwrap();
    let trigger = pressure
        .create_trigger(StallKind::Some, 1000, 500_000)
        .unwrap();
    attribute(&child, StallKind::Some, 2_000_000);
    // Advance past both the averaging period and the trigger window so the
    // worker fold definitely runs and evaluates the trigger.
    update(account::now_ns() + account::SAMPLE_PERIOD_NS + 500_000_000 + 1);
    assert!(trigger.take_event());
    assert!(!trigger.take_event());
    drop(trigger);
}

#[def_test]
fn update_prunes_retired_cgroup() {
    let root = memacct::root();
    let child = memacct::create_child(&root);
    let id = child.id();
    attribute(&child, StallKind::Some, 1_000_000);
    assert!(format(id).contains("total=1000"));
    // Retire the cgroup and drop every holder but the registry.
    memacct::remove(id);
    drop(child);
    update(account::now_ns() + account::SAMPLE_PERIOD_NS);
    // With the cgroup gone and no trigger/holder, the entry is pruned and a
    // read falls back to the zero report.
    assert!(format(id).contains("total=0"));
}

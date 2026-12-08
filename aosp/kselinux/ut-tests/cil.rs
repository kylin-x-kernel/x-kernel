// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! CIL parser tests: classes, attributes, transitions, bools, SIDs, caps.

use alloc::string::ToString;

use unittest::{assert, assert_eq, def_test};

use crate::test_common::mini;

#[def_test]
fn class_indices_follow_classorder() {
    let p = mini();
    assert_eq!(p.class_index("security"), Some(1));
    assert_eq!(p.class_index("process"), Some(2));
    assert_eq!(p.class_index("file"), Some(3));
    assert_eq!(p.classes.len(), 6);
    assert_eq!(p.class(2).unwrap().perms[1], "transition");
}

#[def_test]
fn direct_transitions() {
    let p = mini();
    let process = p.class_index("process").unwrap();
    assert_eq!(
        p.transition("init", "logd_exec", process, None),
        Some("logd")
    );
    assert_eq!(
        p.transition("kernel", "init_exec", process, None),
        Some("init")
    );
    assert_eq!(p.transition("init", "system_file", process, None), None);
}

#[def_test]
fn attribute_transitions() {
    let p = mini();
    let process = p.class_index("process").unwrap();
    // init_only attribute holds just init.
    assert_eq!(
        p.transition("init", "hal_audio_default_exec", process, None),
        Some("hal_audio_default")
    );
    assert_eq!(
        p.transition("shell", "hal_audio_default_exec", process, None),
        None
    );
    // not_init = (and (domain) (not (init kernel))) -> shell, logd.
    assert_eq!(
        p.transition("shell", "test_exec", process, None),
        Some("test_t")
    );
    assert_eq!(p.transition("init", "test_exec", process, None), None);
}

#[def_test]
fn class_scoped_and_named_transitions() {
    let p = mini();
    let file = p.class_index("file").unwrap();
    let process = p.class_index("process").unwrap();
    let anon = p.class_index("anon_inode").unwrap();
    assert_eq!(
        p.transition("shell", "tmpfs", file, None),
        Some("appdomain_tmpfs")
    );
    assert_eq!(p.transition("shell", "tmpfs", process, None), None);
    assert_eq!(
        p.transition("shell", "shell", anon, Some("[userfaultfd]")),
        Some("shell_userfaultfd")
    );
    assert_eq!(
        p.transition("shell", "shell", anon, Some("[io_uring]")),
        None
    );
}

#[def_test]
fn bools_sids_caps() {
    let p = mini();
    assert_eq!(p.bools, [("test_bool".to_string(), true)]);
    assert_eq!(
        p.sids[0],
        ("kernel".to_string(), "u:r:kernel:s0".to_string())
    );
    assert!(p.caps.iter().any(|c| c == "open_perms"));
}

#[def_test]
fn aliases_resolve() {
    let p = mini();
    assert_eq!(p.type_name("rs_data_file"), Some("app_exec_data_file"));
}

#[def_test]
fn empty_policy_is_empty() {
    let p = crate::cil::parse_cil(&[""]);
    assert!(p.is_empty());
}

#[def_test]
fn malformed_text_does_not_panic() {
    // Truncated and unbalanced expressions must be skipped, not panic.
    let p = crate::cil::parse_cil(&["(type ", "(class", "((((", "(type ok)", "\"unterminated"]);
    assert!(p.type_id("ok").is_some());
}

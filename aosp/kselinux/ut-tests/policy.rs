// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Policy context-algebra tests: canonicalization, validity, compute_create.

use unittest::{assert, assert_eq, def_test};

use crate::{
    policy::{ContextError, Policy},
    test_common::mini,
};

#[def_test]
fn validity() {
    let p = mini();
    assert!(p.valid("u", "r", "init"));
    assert!(p.valid("u", "object_r", "system_file"));
    assert!(!p.valid("u", "r", "system_file"));
    assert!(!p.valid("u", "r", "no_such_type"));
    assert!(!p.valid("x", "r", "init"));
}

#[def_test]
fn canonical_forms() {
    let p = mini();
    assert_eq!(p.canonical("u:r:init:s0\0").unwrap(), "u:r:init:s0");
    assert_eq!(p.canonical("u:r:init:s0-s0").unwrap(), "u:r:init:s0");
    assert_eq!(
        p.canonical("u:object_r:rs_data_file:s0").unwrap(),
        "u:object_r:app_exec_data_file:s0"
    );
    assert_eq!(
        p.canonical("u:r:shell:s0:c512,c768").unwrap(),
        "u:r:shell:s0:c512,c768"
    );
    assert_eq!(
        p.canonical("u:r:shell:s0-s0:c0.c1023").unwrap(),
        "u:r:shell:s0-s0:c0.c1023"
    );
}

#[def_test]
fn canonical_rejects_malformed() {
    let p = mini();
    for bad in [
        "u:r:init",
        "u:r:nope:s0",
        "u:r:system_file:s0",
        "u:r:init:x0",
        "u:r:init:s0 ",
        "u:r:init:s0:d1",
    ] {
        assert_eq!(p.canonical(bad), Err(ContextError::Invalid));
    }
}

#[def_test]
fn canonical_without_policy_checks_shape_only() {
    assert_eq!(
        Policy::default().canonical("u:r:anything:s0").unwrap(),
        "u:r:anything:s0"
    );
}

#[def_test]
fn canonical_shape_accepts_types_absent_from_partial_policy() {
    // A partial CIL model rejects a type the binary policydb defines; the
    // shape-only path (used when the raw image is loaded but unparsed) accepts
    // the well-formed context so init's setexeccon("u:r:vendor_init:s0") works.
    let p = mini();
    assert_eq!(p.canonical("u:r:vendor_init:s0"), Err(ContextError::Invalid));
    assert_eq!(
        crate::policy::canonical_shape("u:r:vendor_init:s0").unwrap(),
        "u:r:vendor_init:s0"
    );
    assert_eq!(
        crate::policy::canonical_shape("u:r:init:s0-s0\0").unwrap(),
        "u:r:init:s0"
    );
    for bad in ["u:r:init", "u:r:init:x0", "u:r:init:s0 ", "u::r:s0"] {
        assert_eq!(crate::policy::canonical_shape(bad), Err(ContextError::Invalid));
    }
}

#[def_test]
fn compute_create_process_transition() {
    let p = mini();
    let process = p.class_index("process").unwrap();
    assert_eq!(
        p.compute_create("u:r:init:s0", "u:object_r:logd_exec:s0", process, None)
            .unwrap(),
        "u:r:logd:s0"
    );
    // No rule: a process keeps its context.
    assert_eq!(
        p.compute_create("u:r:init:s0", "u:object_r:system_file:s0", process, None)
            .unwrap(),
        "u:r:init:s0"
    );
}

#[def_test]
fn compute_create_objects_take_parent_type() {
    let p = mini();
    let file = p.class_index("file").unwrap();
    let dir = p.class_index("dir").unwrap();
    assert_eq!(
        p.compute_create("u:r:shell:s0", "u:object_r:tmpfs:s0", file, None)
            .unwrap(),
        "u:object_r:appdomain_tmpfs:s0"
    );
    assert_eq!(
        p.compute_create(
            "u:r:shell:s0-s0:c0.c1023",
            "u:object_r:system_file:s0",
            dir,
            None
        )
        .unwrap(),
        "u:object_r:system_file:s0"
    );
}

#[def_test]
fn compute_create_named_and_socket() {
    let p = mini();
    let anon = p.class_index("anon_inode").unwrap();
    let sock = p.class_index("unix_stream_socket").unwrap();
    assert_eq!(
        p.compute_create("u:r:shell:s0", "u:r:shell:s0", anon, Some("[userfaultfd]"))
            .unwrap(),
        "u:object_r:shell_userfaultfd:s0"
    );
    assert_eq!(
        p.compute_create("u:r:shell:s0", "u:r:shell:s0", sock, None)
            .unwrap(),
        "u:r:shell:s0"
    );
}

#[def_test]
fn compute_create_rejects_invalid_source() {
    let p = mini();
    let process = p.class_index("process").unwrap();
    assert_eq!(
        p.compute_create("u:r:bogus:s0", "u:r:shell:s0", process, None),
        Err(ContextError::Invalid)
    );
}

#[def_test]
fn allow_rule_grants_union_and_attribute() {
    let p = mini();
    let file = p.class_index("file").unwrap();
    // domain (attribute) -> test_exec file (read execute) = bits 1|3 = 10.
    assert_eq!(
        p.mask_for("u:r:init:s0", "u:object_r:test_exec:s0", file),
        10
    );
    assert!(p.allows("u:r:shell:s0", "u:object_r:test_exec:s0", file, 10));
    // write (mask 4) is not granted.
    assert!(!p.allows("u:r:init:s0", "u:object_r:test_exec:s0", file, 4));
    // A partial subset of the grant is allowed.
    assert!(p.allows("u:r:init:s0", "u:object_r:test_exec:s0", file, 2));
}

#[def_test]
fn allow_rule_denies_unknown_type_or_class() {
    let p = mini();
    let file = p.class_index("file").unwrap();
    assert!(!p.allows("u:r:bogus:s0", "u:object_r:test_exec:s0", file, 1));
    assert!(!p.allows("u:r:init:s0", "u:object_r:bogus:s0", file, 1));
    assert_eq!(p.mask_for("u:r:init:s0", "u:object_r:test_exec:s0", 999), 0);
    // A zero request is trivially granted.
    assert!(p.allows("u:r:init:s0", "u:object_r:test_exec:s0", file, 0));
}

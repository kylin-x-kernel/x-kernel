// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SID interning tests.

use unittest::{assert, assert_eq, def_test};

use crate::sid::{SID_NONE, SidTable};

#[def_test]
fn intern_is_idempotent_and_dense() {
    let mut s = SidTable::new();
    assert_eq!(s.intern("u:r:init:s0"), 1);
    assert_eq!(s.intern("u:r:init:s0"), 1);
    assert_eq!(s.intern("u:r:shell:s0"), 2);
    assert_eq!(s.len(), 2);
}

#[def_test]
fn resolve_and_none() {
    let mut s = SidTable::new();
    let a = s.intern("u:r:init:s0");
    let ctx = s.get(a).unwrap();
    assert_eq!(ctx.as_ref(), "u:r:init:s0");
    assert_eq!(s.get_string(a).unwrap(), "u:r:init:s0");
    assert!(s.get(SID_NONE).is_none());
    assert!(s.get(999).is_none());
}

#[def_test]
fn context_bytes_are_nul_terminated() {
    let mut s = SidTable::new();
    let a = s.intern("u:r:init:s0");
    assert_eq!(s.context_bytes(a).unwrap(), b"u:r:init:s0\0".to_vec());
    assert!(s.context_bytes(SID_NONE).is_none());
}

#[def_test]
fn empty_table() {
    let s = SidTable::new();
    assert!(s.is_empty());
    assert_eq!(s.len(), 0);
}

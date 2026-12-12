// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Tests for DeviceObject field 1 (name), mounted via crate-internal
//! `cfg(unittest)` path_mod_test.

use alloc::string::String;
use unittest::{assert_eq, def_test};

use crate::DeviceObject;

/// Construction holds the name: the read port returns exactly what was
/// moved in, byte for byte.
#[def_test]
fn construction_holds_name() {
    let obj = DeviceObject::new(String::from("0000:00:01.0"));
    assert_eq!(obj.name(), "0000:00:01.0");
}

/// The read port borrows: no allocation, no copy — the returned &str
/// points into the object's own storage (lifetime-bound).
#[def_test]
fn name_read_is_a_borrow() {
    let obj = DeviceObject::new(String::from("platform-dev.0"));
    let borrowed: &str = obj.name();
    assert_eq!(borrowed, "platform-dev.0");
    // Object still alive and usable after the borrow.
    assert_eq!(obj.name(), borrowed);
}

/// Ownership moves in: the caller's String is consumed (moved), not
/// cloned. After construction the original binding is gone (compile-time
/// guarantee); the object is the sole owner.
#[def_test]
fn name_ownership_moves_in() {
    let name = String::from("serial-0");
    let obj = DeviceObject::new(name);
    // `name` is moved — using it here would not compile.
    assert_eq!(obj.name(), "serial-0");
}

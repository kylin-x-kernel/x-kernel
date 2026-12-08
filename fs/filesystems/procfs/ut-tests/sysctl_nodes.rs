// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Stored-sysctl read/store behavior. Uses unique path keys so parallel tests
//! do not pollute each other through the global store.

use alloc::string::ToString;

use kvfs::SimpleFileOps;
use unittest::{assert_eq, def_test};

use super::{StoredSysctl, store, stored};

#[def_test]
fn read_reports_default_before_first_write() {
    let node = StoredSysctl::new("test/sysctl/default_a".to_string(), "0");
    let v = node.read_all().unwrap(); assert_eq!(v.as_ref(), b"0\n");
}

#[def_test]
fn read_reports_stored_value_after_write() {
    let path = "test/sysctl/roundtrip_b";
    store(path, "2".to_string());
    let node = StoredSysctl::new(path.to_string(), "0");
    let v = node.read_all().unwrap(); assert_eq!(v.as_ref(), b"2\n");
    let s = stored(path); assert_eq!(s.as_deref(), Some("2"));
}

#[def_test]
fn stored_value_overwrites_default() {
    let path = "test/sysctl/overwrite_c";
    let node = StoredSysctl::new(path.to_string(), "1");
    let v = node.read_all().unwrap(); assert_eq!(v.as_ref(), b"1\n");
    store(path, "0".to_string());
    let v = node.read_all().unwrap(); assert_eq!(v.as_ref(), b"0\n");
}

#[def_test]
fn multiline_value_roundtrips_verbatim() {
    let path = "test/sysctl/multiline_d";
    store(path, "1 2 3 4".to_string());
    let node = StoredSysctl::new(path.to_string(), "0");
    let v = node.read_all().unwrap(); assert_eq!(v.as_ref(), b"1 2 3 4\n");
}
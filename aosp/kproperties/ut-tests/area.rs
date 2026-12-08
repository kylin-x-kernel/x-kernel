// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `prop_area` tests: trie, serial publication, `ro.*`, long values, limits.

use alloc::{string::String, vec::Vec};

use ksync::Mutex;
use unittest::{assert, assert_eq, def_test};

use super::{
    AREA_SIZE, BT, FindMode, HEADER, LONG_FLAG, MAGIC, MemStore, NoWake, PROP_ERROR_INVALID_NAME,
    PROP_ERROR_INVALID_VALUE, PROP_ERROR_READ_ONLY, PROP_SUCCESS, PROP_VALUE_MAX, PropArea,
    VERSION, WakeHook,
};

/// Wake hook that records the offsets it was asked to wake.
struct RecordWake {
    offsets: Mutex<Vec<u64>>,
}

impl RecordWake {
    fn new() -> Self {
        Self {
            offsets: Mutex::new(Vec::new()),
        }
    }
}

impl WakeHook for RecordWake {
    fn wake(&self, offset: u64) {
        self.offsets.lock().push(offset);
    }
}

fn area() -> PropArea<MemStore> {
    PropArea::new(MemStore::new()).unwrap()
}

fn get_str(area: &PropArea<MemStore>, name: &str) -> Option<String> {
    area.get(name)
        .unwrap()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn long_value(len: usize) -> String {
    "x".repeat(len)
}

#[def_test]
fn header_is_initialized() {
    let area = area();
    assert_eq!(area.r32(8).unwrap(), MAGIC);
    assert_eq!(area.r32(12).unwrap(), VERSION);
    // Root node (BT) plus the aligned dirty-backup area are reserved.
    assert_eq!(area.r32(0).unwrap(), BT + PROP_VALUE_MAX as u32);
}

#[def_test]
fn set_get_roundtrip() {
    let area = area();
    assert_eq!(area.set("persist.test", "hello", &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "persist.test"); assert_eq!(v.as_deref(), Some("hello")); }
    assert_eq!(get_str(&area, "persist.absent"), None);
}

#[def_test]
fn multi_component_trie() {
    let area = area();
    assert_eq!(area.set("a.b.c", "v", &NoWake), PROP_SUCCESS);
    assert_eq!(area.set("a.b.d", "w", &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "a.b.c"); assert_eq!(v.as_deref(), Some("v")); }
    { let v = get_str(&area, "a.b.d"); assert_eq!(v.as_deref(), Some("w")); }
    assert_eq!(get_str(&area, "a.b"), None);
}

#[def_test]
fn sibling_order_shorter_first() {
    let area = area();
    // Insert in an order that exercises both BST branches and the
    // shorter-name-first comparison.
    assert_eq!(area.set("aa", "1", &NoWake), PROP_SUCCESS);
    assert_eq!(area.set("a", "2", &NoWake), PROP_SUCCESS);
    assert_eq!(area.set("aaa", "3", &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "a"); assert_eq!(v.as_deref(), Some("2")); }
    { let v = get_str(&area, "aa"); assert_eq!(v.as_deref(), Some("1")); }
    { let v = get_str(&area, "aaa"); assert_eq!(v.as_deref(), Some("3")); }
}

#[def_test]
fn update_publishes_even_serial_and_backs_up_old_value() {
    let area = area();
    assert_eq!(area.set("persist.x", "one", &NoWake), PROP_SUCCESS);
    assert_eq!(area.set("persist.x", "two", &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "persist.x"); assert_eq!(v.as_deref(), Some("two")); }

    let info = area
        .find("persist.x", &[], FindMode::Lookup)
        .unwrap()
        .unwrap();
    let serial = area.r32(HEADER + info as u64).unwrap();
    // Published serial is even (dirty bit cleared) and carries the new length.
    assert_eq!(serial & 1, 0);
    assert_eq!(serial >> 24, 3);
    // The dirty-backup area holds the previous value.
    assert_eq!(area.rbytes(HEADER + BT as u64, 3).unwrap(), b"one");
}

#[def_test]
fn read_only_first_write_wins() {
    let area = area();
    assert_eq!(area.set("ro.build.id", "ABC", &NoWake), PROP_SUCCESS);
    assert_eq!(
        area.set("ro.build.id", "XYZ", &NoWake),
        PROP_ERROR_READ_ONLY
    );
    { let v = get_str(&area, "ro.build.id"); assert_eq!(v.as_deref(), Some("ABC")); }
}

#[def_test]
fn long_read_only_value_roundtrips() {
    let area = area();
    let value = long_value(100);
    assert_eq!(area.set("ro.long", &value, &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "ro.long"); assert_eq!(v.as_deref(), Some(value.as_str())); }

    let info = area
        .find("ro.long", &[], FindMode::Lookup)
        .unwrap()
        .unwrap();
    let serial = area.r32(HEADER + info as u64).unwrap();
    assert!(serial & LONG_FLAG != 0);
}

#[def_test]
fn long_non_read_only_value_rejected() {
    let area = area();
    let value = long_value(PROP_VALUE_MAX);
    assert_eq!(
        area.set("persist.long", &value, &NoWake),
        PROP_ERROR_INVALID_VALUE
    );
    assert_eq!(get_str(&area, "persist.long"), None);
}

#[def_test]
fn value_length_boundary() {
    let area = area();
    let max_inline = long_value(PROP_VALUE_MAX - 1);
    assert_eq!(area.set("persist.b", &max_inline, &NoWake), PROP_SUCCESS);
    { let v = get_str(&area, "persist.b"); assert_eq!(v.as_deref(), Some(max_inline.as_str())); }
}

#[def_test]
fn invalid_names_rejected() {
    let area = area();
    for name in ["", ".a", "a.", "a..b", "bad name", "a/b", "a\tb"] {
        assert_eq!(
            area.set(name, "v", &NoWake),
            PROP_ERROR_INVALID_NAME,
            "name {name:?} should be invalid"
        );
    }
}

#[def_test]
fn area_full_reports_invalid_value() {
    let area = area();
    // Force the bump pointer to the last byte so the next node cannot fit.
    area.w32(0, (AREA_SIZE - HEADER) as u32 - 1).unwrap();
    assert!(area.alloc(BT).unwrap().is_none());
    assert_eq!(area.set("new.prop", "v", &NoWake), PROP_ERROR_INVALID_VALUE);
}

#[def_test]
fn wake_reports_area_serial_offset() {
    let area = area();
    let wake = RecordWake::new();
    assert_eq!(area.set("persist.w", "1", &wake), PROP_SUCCESS);
    assert_eq!(area.set("persist.w", "2", &wake), PROP_SUCCESS);
    let offsets = wake.offsets.lock();
    // Every set bumps the area serial at absolute offset 4.
    assert!(offsets.contains(&4));
    // The update also wakes the record's serial offset (HEADER + info).
    assert!(offsets.iter().any(|&off| off >= HEADER));
}

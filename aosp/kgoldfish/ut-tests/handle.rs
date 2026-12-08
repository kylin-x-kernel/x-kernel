// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pure handle-table transitions (no VFS / DMA).

use unittest::{assert, assert_eq, def_test};

use super::HandleTable;

#[def_test]
fn new_table_is_empty() {
    let t: HandleTable<u64> = HandleTable::new();
    assert!(t.is_empty());
    assert_eq!(t.len(), 0);
    assert!(t.get(1).is_none());
}

#[def_test]
fn insert_returns_nonzero_unique_handles() {
    let mut t = HandleTable::new();
    let a = t.insert(10);
    let b = t.insert(20);
    assert!(a != 0 && b != 0);
    assert!(a != b);
    assert_eq!(t.len(), 2);
}

#[def_test]
fn get_returns_inserted_value() {
    let mut t = HandleTable::new();
    let h = t.insert(42);
    assert_eq!(t.get(h), Some(42));
    assert_eq!(t.get(h + 1), None);
}

#[def_test]
fn remove_releases_only_that_handle() {
    let mut t = HandleTable::new();
    let a = t.insert(1);
    let b = t.insert(2);
    assert_eq!(t.remove(a), Some(1));
    assert!(t.get(a).is_none());
    assert_eq!(t.get(b), Some(2));
    assert_eq!(t.len(), 1);
    assert_eq!(t.remove(a), None);
}

#[def_test]
fn handles_are_not_reused_after_remove() {
    let mut t = HandleTable::new();
    let a = t.insert(1);
    t.remove(a);
    let b = t.insert(2);
    assert!(b != a);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pure ashmem region state transitions (no VFS / user memory).

use kvfs::VfsError;
use unittest::{assert, assert_eq, def_test};

use super::AshmemRegion;
use crate::uapi::PROT_ALL;

#[def_test]
fn new_region_defaults() {
    let r = AshmemRegion::new();
    assert_eq!(r.size(), 0);
    assert_eq!(r.prot_mask(), PROT_ALL);
    assert_eq!(r.name(), "dev/ashmem");
    assert!(!r.is_mapped());
    assert!(r.file_id() != 0);
}

#[def_test]
fn set_and_get_name() {
    let r = AshmemRegion::new();
    assert!(r.set_name("region-a").is_ok());
    assert_eq!(r.name(), "region-a");
}

#[def_test]
fn set_and_get_size() {
    let r = AshmemRegion::new();
    assert!(r.set_size(8192).is_ok());
    assert_eq!(r.size(), 8192);
}

#[def_test]
fn prot_mask_only_narrows() {
    let r = AshmemRegion::new();
    // Remove EXEC: allowed.
    assert!(r.set_prot_mask(PROT_ALL & !4).is_ok());
    assert_eq!(r.prot_mask(), PROT_ALL & !4);
    // Re-add EXEC: refused.
    assert_eq!(r.set_prot_mask(PROT_ALL), Err(VfsError::InvalidInput));
    assert_eq!(r.prot_mask(), PROT_ALL & !4);
}

#[def_test]
fn file_ids_are_unique() {
    let a = AshmemRegion::new();
    let b = AshmemRegion::new();
    assert!(a.file_id() != b.file_id());
}

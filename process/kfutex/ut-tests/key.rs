// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `FutexKey::shared` construction: alignment and page-bound validation.

use unittest::{assert, assert_eq, def_test};
use vmobj::{FileObjectId, VmObjectId};

use super::FutexKey;

fn object() -> VmObjectId {
    VmObjectId::File(FileObjectId::from_raw(7))
}

#[def_test]
fn shared_accepts_aligned_offset() {
    let key = FutexKey::shared(object(), 3, 128);
    assert!(key.is_ok());
}

#[def_test]
fn shared_rejects_unaligned_offset() {
    assert!(FutexKey::shared(object(), 0, 2).is_err());
    assert!(FutexKey::shared(object(), 0, 1).is_err());
}

#[def_test]
fn shared_rejects_offset_past_page() {
    assert!(FutexKey::shared(object(), 0, 4096).is_err());
    assert!(FutexKey::shared(object(), 0, u16::MAX).is_err());
}

#[def_test]
fn shared_same_word_same_key() {
    let a = FutexKey::shared(object(), 5, 64).unwrap();
    let b = FutexKey::shared(object(), 5, 64).unwrap();
    assert_eq!(a, b);
}

#[def_test]
fn shared_different_page_different_key() {
    let a = FutexKey::shared(object(), 5, 64).unwrap();
    let b = FutexKey::shared(object(), 6, 64).unwrap();
    assert!(a != b);
}

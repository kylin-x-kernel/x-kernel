// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Binder arena size-validation tests (mapping paths need a live address space
//! and are exercised by the binder integration guest tests).

use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn accepts_page_aligned_up_to_cap() {
    assert!(validate_arena_size(PAGE_SIZE_4K).is_ok());
    assert!(validate_arena_size(BINDER_ARENA_MAX).is_ok());
    assert!(validate_arena_size(2 * PAGE_SIZE_4K).is_ok());
}

#[def_test]
fn rejects_zero_misaligned_oversized() {
    assert_eq!(validate_arena_size(0), Err(KError::InvalidInput));
    assert_eq!(
        validate_arena_size(PAGE_SIZE_4K + 1),
        Err(KError::InvalidInput)
    );
    assert_eq!(
        validate_arena_size(BINDER_ARENA_MAX + PAGE_SIZE_4K),
        Err(KError::InvalidInput)
    );
}

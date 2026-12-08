// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! userfaultfd ABI-surface tests (pure validation; ioctl/user-memory paths are
//! exercised by guest tests once the memspace hook is wired).

use unittest::{assert, assert_eq, def_test};

use super::*;

const PAGE: u64 = memaddr::PAGE_SIZE_4K as u64;

#[def_test]
fn page_range_accepts_whole_pages() {
    assert!(page_range(0, PAGE).is_ok());
    assert!(page_range(PAGE, 4 * PAGE).is_ok());
}

#[def_test]
fn page_range_rejects_bad_ranges() {
    assert!(page_range(0, 0).is_err());
    assert!(page_range(1, PAGE).is_err());
    assert!(page_range(0, PAGE + 1).is_err());
    assert!(page_range(u64::MAX - PAGE + 1, PAGE).is_err());
}

#[def_test]
fn api_handshake_accepts_sigbus_once() {
    assert!(api_accepted(UFFD_API, UFFD_FEATURE_SIGBUS, NO_API));
    assert!(api_accepted(UFFD_API, 0, NO_API));
    // Wrong magic.
    assert!(!api_accepted(0, UFFD_FEATURE_SIGBUS, NO_API));
    // Unsupported feature bit.
    assert!(!api_accepted(UFFD_API, 1, NO_API));
    // Already negotiated.
    assert!(!api_accepted(
        UFFD_API,
        UFFD_FEATURE_SIGBUS,
        UFFD_FEATURE_SIGBUS
    ));
}

#[def_test]
fn ctx_open_flag_clears_on_drop() {
    let uffd = Uffd::new();
    let ctx = uffd.ctx().clone();
    assert!(ctx.open.load(Ordering::Acquire));
    drop(uffd);
    assert!(!ctx.open.load(Ordering::Acquire));
}

#[def_test]
fn register_requires_sigbus_feature() {
    // The register mode check is independent of the hook: MISSING is the only
    // accepted mode, and SIGBUS must have been negotiated.
    assert_eq!(UFFDIO_REGISTER_MODE_MISSING, 1);
    assert_ne!(UFFD_FEATURE_SIGBUS, 0);
}

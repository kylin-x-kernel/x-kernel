// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Access-decision tests: permissive allow + audit, enforcing deny, AVC cache
//! and the enforce/status switch. Global-state tests are `serial` and restore
//! permissive + no policy so parallel tests are unaffected.

use unittest::{assert, assert_eq, def_test};

use crate::test_common::MINI;

#[def_test]
fn audit_access_allows_and_counts() {
    let before = crate::access_audit_count();
    assert!(crate::audit_access(
        "u:r:init:s0",
        "u:object_r:system_file:s0",
        "file",
        4
    ));
    assert!(crate::audit_access(
        "u:r:init:s0",
        "u:object_r:unlabeled:s0",
        "dir",
        1
    ));
    assert_eq!(crate::access_audit_count(), before + 2);
}

#[def_test]
fn audit_access_never_denies_even_unknown_class() {
    assert!(crate::audit_access("", "", "no_such_class", u32::MAX));
}

#[def_test(serial)]
fn enforcing_denies_ungranted_permissive_allows() {
    crate::load_policy(&[MINI]);
    crate::set_enforcing(true);
    // MINI grants domain -> test_exec file (read execute) = bits 1|3 = 10.
    assert!(crate::audit_access(
        "u:r:init:s0",
        "u:object_r:test_exec:s0",
        "file",
        10
    ));
    // write (bit 2) is not granted: enforcing denies.
    let denied_before = crate::access_denied_count();
    assert!(!crate::audit_access(
        "u:r:init:s0",
        "u:object_r:test_exec:s0",
        "file",
        4
    ));
    assert_eq!(crate::access_denied_count(), denied_before + 1);
    // Permissive records the denial but allows.
    crate::set_enforcing(false);
    assert!(crate::audit_access(
        "u:r:init:s0",
        "u:object_r:test_exec:s0",
        "file",
        4
    ));
    crate::clear_policy();
}

#[def_test(serial)]
fn avc_caches_and_policy_load_clears() {
    crate::load_policy(&[MINI]);
    let hits_before = crate::avc_stats().1;
    crate::audit_access("u:r:init:s0", "u:object_r:test_exec:s0", "file", 10);
    crate::audit_access("u:r:init:s0", "u:object_r:test_exec:s0", "file", 10);
    assert!(crate::avc_stats().1 > hits_before);
    assert!(crate::avc_entries() >= 1);
    // A policy load invalidates the cache.
    crate::load_policy(&[MINI]);
    assert_eq!(crate::avc_entries(), 0);
    crate::clear_policy();
}

#[def_test(serial)]
fn enforce_write_toggles_and_status_syncs() {
    let ino = crate::selinuxfs_lookup(crate::selinuxfs::ROOT, "enforce").unwrap();
    crate::selinuxfs_write(ino, b"1").unwrap();
    assert!(crate::is_enforcing());
    let page = crate::selinuxfs_status_page();
    assert_eq!(u32::from_le_bytes(page[8..12].try_into().unwrap()), 1);
    crate::selinuxfs_write(ino, b"0").unwrap();
    assert!(!crate::is_enforcing());
    let page = crate::selinuxfs_status_page();
    assert_eq!(u32::from_le_bytes(page[8..12].try_into().unwrap()), 0);
}

#[def_test]
fn perm_mask_uses_class_bit_order() {
    // Pure policy query (no global state): a name's bit is its position in the
    // class permission list. MINI file = (ioctl read write execute ...).
    let p = crate::test_common::mini();
    let file = p.class_index("file").unwrap();
    assert_eq!(p.perm_mask(file, &["read"]), 2);
    assert_eq!(p.perm_mask(file, &["write"]), 4);
    assert_eq!(p.perm_mask(file, &["execute"]), 8);
    assert_eq!(p.perm_mask(file, &["read", "execute"]), 10);
    assert_eq!(p.perm_mask(file, &["no_such_perm"]), 0);
    let dir = p.class_index("dir").unwrap();
    assert_eq!(p.perm_mask(dir, &["search"]), 8);
    assert_eq!(p.perm_mask(999, &["read"]), 0);
}

#[def_test(serial)]
fn kvfs_sink_translates_may_bits_and_enforces() {
    // The VFS hook passes Linux MAY_* bits (MAY_EXEC=1, MAY_WRITE=2, MAY_READ=4);
    // the sink must translate them into the policy's class bit order before the
    // AVC decision. MINI grants domain -> test_exec file (read execute).
    crate::load_policy(&[MINI]);
    crate::init_process(900, "u:r:init:s0", "u:r:init:s0");
    let tcon = "u:object_r:test_exec:s0";

    // Permissive: even an ungranted write is allowed (but audited).
    crate::set_enforcing(false);
    assert!(crate::kvfs_access_sink("file", 4, 900, 900, Some(tcon)));
    assert!(crate::kvfs_access_sink("file", 2, 900, 900, Some(tcon)));

    // Enforcing: read (MAY_READ=4) and execute (MAY_EXEC=1) are granted;
    // write (MAY_WRITE=2) is not, so it is denied.
    crate::set_enforcing(true);
    assert!(crate::kvfs_access_sink("file", 4, 900, 900, Some(tcon)));
    assert!(crate::kvfs_access_sink("file", 1, 900, 900, Some(tcon)));
    assert!(!crate::kvfs_access_sink("file", 2, 900, 900, Some(tcon)));
    // An unlabeled object has no allow rule: denied in enforcing.
    assert!(!crate::kvfs_access_sink("file", 4, 900, 900, None));

    // Restore global state for the parallel tests.
    crate::set_enforcing(false);
    crate::clear_policy();
    crate::exit_process(900);
}

#[def_test(serial)]
fn exec_attr_shape_fallback_when_binary_policy_loaded() {
    // A partial CIL model lacks `vendor_init`; without a raw binary policy the
    // well-formed-but-unknown context is rejected (init setexeccon would EINVAL).
    crate::load_policy(&[MINI]);
    assert!(crate::attr_write(1, 1, crate::context::EXEC, b"u:r:vendor_init:s0", 1).is_err());
    // Loading a binary policydb image (stored raw, unparsed) enables the
    // shape-only fallback so init's vendor_init subcontext can set execcon.
    let load_ino = crate::selinuxfs::ROOT + 1; // "load" is the first fixed node.
    crate::selinuxfs_write(load_ino, &[0u8; 16]).unwrap();
    assert!(crate::attr_write(1, 1, crate::context::EXEC, b"u:r:vendor_init:s0", 1).is_ok());
    // Malformed contexts are still rejected even with a raw policy present.
    assert!(crate::attr_write(1, 1, crate::context::EXEC, b"u:r:init", 1).is_err());
    crate::clear_policy();
    crate::set_enforcing(false);
}

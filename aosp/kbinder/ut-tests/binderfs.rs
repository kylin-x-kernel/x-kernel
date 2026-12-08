// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! binderfs projection tests: the `binder` type mounts with `binder-control`
//! and the three default context devices, and `stats=` options are accepted.
//! Device-registration tests are `serial` because they touch the global cdev
//! registry; option parsing is pure and parallel-safe.

use kvfs::{Filename, LookupFlags, LookupIntent, Mount, NodeType, SuperBlockFlags, VfsError};
use unittest::{assert, assert_eq, def_test};

use super::{BINDER, BINDERFS_MAJOR, CONTROL, HWBINDER, VNDBINDER};

fn lookup(root: &kvfs::Path, name: &str) -> kvfs::VfsResult<kvfs::Path> {
    let cred = kcred::initial_cred();
    Filename::new(name).lookup_at(
        root,
        root,
        LookupIntent::Stat,
        LookupFlags::no_follow(),
        &cred,
    )
}

#[def_test(serial)]
fn mount_projects_control_and_default_devices() {
    let sb = super::new_binderfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();

    for (name, id) in [
        ("binder-control", CONTROL),
        ("binder", BINDER),
        ("hwbinder", HWBINDER),
        ("vndbinder", VNDBINDER),
    ] {
        let path = lookup(&root, name).unwrap();
        assert_eq!(path.node_type(), NodeType::CharacterDevice);
        assert_eq!(path.inode().rdev(), id);
    }

    // The private major is the one binderfs reserved.
    assert_eq!(BINDER.major(), BINDERFS_MAJOR);

    // Unknown entries are absent.
    assert_eq!(lookup(&root, "nope").unwrap_err(), VfsError::NotFound);
}

#[def_test(serial)]
fn ensure_registered_is_idempotent() {
    super::ensure_registered();
    super::ensure_registered();
    // A second mount reuses the same registration without error.
    let _ = super::new_binderfs(SuperBlockFlags::empty()).unwrap();
}

#[def_test]
fn parse_accepts_stats_modes_and_empty() {
    assert!(super::parse_mount_options(None).is_ok());
    assert!(super::parse_mount_options(Some(b"")).is_ok());
    assert!(super::parse_mount_options(Some(b"stats=global")).is_ok());
    assert!(super::parse_mount_options(Some(b"stats=on")).is_ok());
    assert!(super::parse_mount_options(Some(b"stats=off")).is_ok());
}

#[def_test]
fn parse_stops_at_nul_in_page_sized_buffer() {
    // The mount data arrives as a NUL-terminated string inside a page-sized
    // buffer whose tail is uninitialized (non-UTF8) bytes; only the prefix
    // before the first NUL is the option string.
    let mut data = [0xFFu8; 64];
    data[..12].copy_from_slice(b"stats=global");
    data[12] = 0;
    assert!(super::parse_mount_options(Some(&data)).is_ok());
}

#[def_test]
fn parse_rejects_bad_stats_value() {
    assert_eq!(
        super::parse_mount_options(Some(b"stats=bogus")),
        Err(VfsError::InvalidInput)
    );
}
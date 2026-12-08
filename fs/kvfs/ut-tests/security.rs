// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux hook tests: the inode-label cache, label publication from xattr
//! bytes, and the wiring of the sink's deny decision into `permission`/xattr.
//!
//! The access sink is a global `Once`. In a combined build the real `kselinux`
//! personality installs it at boot, so these tests must not clobber it: they
//! install a controllable test sink only when none is present (kvfs-only
//! builds) and otherwise exercise the sink-independent label plumbing. The
//! enforcing decision itself is covered by `kselinux`'s audit tests.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use kcred::Cred;
use unittest::{assert, assert_eq, def_test};

use super::{
    inode_label, is_active, note_selinux_label, register_access_sink, set_inode_label, xattr_access,
    initial_selinux_label, register_initial_label_sink,
};
use crate::{
    FileOperations, InodeOperations, NodeFlags, NodePermission, NodeType, Permission, Umode,
    VfsError, VfsInode, VfsInodeInit, XattrName,
};

struct TestOps;
impl InodeOperations for TestOps {}
impl FileOperations for TestOps {}

fn test_inode() -> Arc<VfsInode> {
    let init = VfsInodeInit::new(
        1,
        0,
        Umode::new(
            NodeType::RegularFile,
            NodePermission::from_bits_truncate(0o700),
        ),
    )
    .with_owner_links_and_rdev(0, 0, 1, Default::default());
    VfsInode::new_file_with_flags(Arc::new(TestOps), NodeFlags::empty(), init)
}

/// A test sink whose decision is driven by [`TEST_DENY`], installed only when no
/// personality sink is present.
static TEST_DENY: AtomicBool = AtomicBool::new(false);
fn test_sink(_class: &str, _perms: u32, _pid: u32, _tid: u32, _label: Option<&str>) -> bool {
    !TEST_DENY.load(Ordering::Relaxed)
}

#[def_test]
fn label_cache_set_get_clear() {
    set_inode_label(101, Some("u:object_r:tmpfs:s0"));
    let label = inode_label(101);
    assert_eq!(label.as_deref(), Some("u:object_r:tmpfs:s0"));
    set_inode_label(101, Some("u:object_r:system_file:s0"));
    let label = inode_label(101);
    assert_eq!(label.as_deref(), Some("u:object_r:system_file:s0"));
    set_inode_label(101, None);
    assert!(inode_label(101).is_none());
}

#[def_test(serial)]
fn note_label_and_denial_wiring() {
    let installed = !is_active();
    if installed {
        register_access_sink(test_sink);
    }

    // Label publication works with any active sink (test sink or personality).
    note_selinux_label(102, Some(b"u:object_r:tmpfs:s0\0"));
    let label = inode_label(102);
    assert_eq!(label.as_deref(), Some("u:object_r:tmpfs:s0"));
    // A non-UTF-8 value leaves the cached label unchanged.
    note_selinux_label(102, Some(&[0xff, 0xfe]));
    let label = inode_label(102);
    assert_eq!(label.as_deref(), Some("u:object_r:tmpfs:s0"));
    note_selinux_label(102, None);
    assert!(inode_label(102).is_none());

    // The deny decision is only forceable with the controllable test sink.
    if installed {
        let inode = test_inode();
        let cred = Cred::new(0, 0);
        let name = XattrName::new(b"user.test".to_vec()).unwrap();

        TEST_DENY.store(true, Ordering::Relaxed);
        assert_eq!(
            inode.permission(Permission::MAY_READ, &cred),
            Err(VfsError::PermissionDenied)
        );
        assert!(!xattr_access(&inode, &name, false));

        TEST_DENY.store(false, Ordering::Relaxed);
        assert!(inode.permission(Permission::MAY_READ, &cred).is_ok());
        assert!(xattr_access(&inode, &name, false));
    }
}

/// With a personality active, an inode with no stored `security.selinux` must
/// still report an initial context (NUL-terminated), never `ENODATA` — Linux
/// labels every inode at creation, and restorecon's `lgetfilecon`→`lsetfilecon`
/// sequence depends on it. Without a personality the filesystem's `ENODATA`
/// stands (the substitution is gated on `is_active`).
#[def_test(serial)]
fn initial_label_present_only_when_active() {
    let installed = !is_active();
    if installed {
        register_access_sink(test_sink);
        register_initial_label_sink(|| "u:object_r:test_file:s0");
    }

    let label = initial_selinux_label().expect("active personality provides an initial label");
    assert_eq!(label.last(), Some(&0u8));
    let text = core::str::from_utf8(&label[..label.len() - 1]).unwrap();
    assert!(text.starts_with("u:object_r:"));
    if installed {
        assert_eq!(text, "u:object_r:test_file:s0");
    }
}

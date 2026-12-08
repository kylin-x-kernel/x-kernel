// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Dcache shrinker tests: unused-dentry selection, referenced-entry retention,
//! and inode reclaim safety (negative / clean / unlinked).

use alloc::{string::String, sync::Arc};

use unittest::{assert, assert_eq, def_test};

use crate::{
    Dentry, FileOperations, FileSystemType, InodeOperations, NodeFlags, NodePermission, NodeType,
    StatFs, SuperBlock, SuperBlockOperations, Umode, VfsInode, VfsInodeInit, VfsResult,
};

struct MockFs;

static MOCK_FS: MockFs = MockFs;
static MOCK_TYPE: FileSystemType = FileSystemType::internal("shrinker-mockfs");

impl SuperBlockOperations for MockFs {
    fn statfs(&self, _super_block: &SuperBlock, _dentry: &Dentry) -> VfsResult<StatFs> {
        Ok(StatFs {
            fs_type: 0,
            block_size: 4096,
            blocks: 0,
            blocks_free: 0,
            blocks_available: 0,
            file_count: 0,
            free_file_count: 0,
            name_length: 255,
            fragment_size: 0,
        })
    }
}

struct FileOps;

impl InodeOperations for FileOps {}
impl FileOperations for FileOps {}

fn root_super_block() -> (Arc<SuperBlock>, Dentry) {
    let root = Dentry::new_dir_from_inode(
        VfsInode::new_dir_with_defaults(
            NodeFlags::empty(),
            VfsInodeInit::new(
                1,
                0,
                Umode::new(NodeType::Directory, NodePermission::from_bits_truncate(0o755)),
            ),
        ),
        None,
        String::new(),
    );
    let super_block = SuperBlock::new(&MOCK_TYPE, &MOCK_FS, |_| root.clone());
    (super_block, root)
}

/// Caches a clean regular-file child under `root`; the returned dentry is the
/// caller's reference. Dropping it leaves the dcache as the sole owner.
fn file_child(root: &Dentry, number: u64, name: &str) -> Dentry {
    let inode = VfsInode::new_file(
        Arc::new(FileOps),
        VfsInodeInit::new(
            number,
            0,
            Umode::new(NodeType::RegularFile, NodePermission::from_bits_truncate(0o644)),
        ),
    );
    let child = Dentry::new_file_from_inode(inode, Some(root.clone()), String::from(name));
    root.insert_cache(String::from(name), child.clone());
    child
}

#[def_test]
fn shrink_evicts_unused_and_retains_referenced() {
    let (super_block, root) = root_super_block();
    // Two dentries the dcache alone retains (caller reference dropped).
    file_child(&root, 10, "a");
    file_child(&root, 11, "b");
    // One dentry an external owner still holds.
    let held = file_child(&root, 12, "c");
    assert!(!held.is_shrinkable());

    let victims = super_block.shrink_dentry_cache(16);
    assert_eq!(victims.len(), 2);
    // The referenced entry stays hashed; the unused ones left the dcache.
    assert!(root.lookup_cache("c").is_some());
    assert!(root.lookup_cache("a").is_none());
    assert!(root.lookup_cache("b").is_none());
    drop(victims);
    drop(held);
}

#[def_test]
fn shrink_respects_entry_budget() {
    let (super_block, root) = root_super_block();
    for number in 20..28 {
        file_child(&root, number, &alloc::format!("entry{number}"));
    }
    // Each call selects at most the requested budget.
    let victims = super_block.shrink_dentry_cache(3);
    assert_eq!(victims.len(), 3);
    drop(victims);
}

#[def_test]
fn negative_dentry_is_reclaimable() {
    let negative = Dentry::new_negative(None, String::from("missing"));
    assert!(super::inode_is_reclaimable(&negative));
}

#[def_test]
fn clean_file_dentry_is_reclaimable() {
    let (_super_block, root) = root_super_block();
    let child = file_child(&root, 40, "clean");
    assert!(super::inode_is_reclaimable(&child));
}

#[def_test]
fn unlinked_inode_is_reclaimable() {
    let (_super_block, root) = root_super_block();
    let child = file_child(&root, 41, "unlinked");
    child.set_link_count(0);
    assert!(super::inode_is_reclaimable(&child));
}
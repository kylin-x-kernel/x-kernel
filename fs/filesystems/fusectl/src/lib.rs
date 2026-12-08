// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Minimal `fusectl` virtual filesystem (Android vold bring-up).
//!
//! Android's `vold` enumerates `/sys/fs/fuse/connections` with a C++
//! `std::filesystem::directory_iterator`. Without a registered `fusectl`
//! type the `mount -t fusectl` fails `ENODEV`, the directory does not exist,
//! and the iterator throws an uncaught `filesystem_error` that aborts vold
//! (`reboot,vold-failed`):
//!
//! ```text
//! terminating with uncaught exception of type
//!   NSt3__14__fs10filesystem16filesystem_errorE:
//!   filesystem error: in directory_iterator::directory_iterator(...):
//!   No such file or directory [/sys/fs/fuse/connections]
//! ```
//!
//! # Bring-up scope
//!
//! The tree is synthetic: `connections/` is an empty directory. No FUSE
//! connection is established yet, so enumeration yields nothing and vold
//! proceeds. Real FUSE connection control (abort/waiting files per connection)
//! is a later subsystem.
//!
//! # Mountpoint
//!
//! The mountpoint directories (`/sys/fs/fuse`, `/sys/fs/fuse/connections`) are
//! projected by sysfs, mirroring `fs/selinux` and `kernel/tracing`. vold/init
//! performs the mount itself; the kernel only registers the type and provides
//! the mountpoint.

#![no_std]

extern crate alloc;

use alloc::sync::Arc;

use kvfs::{
    DirMapping, FileSystemType, FsContext, FsContextOperations, Path, SimpleDir, SimpleFs,
    SuperBlock, SuperBlockFlags, VfsResult, get_tree_nodev,
};

/// Linux `FUSECTL_SUPER_MAGIC`.
const FUSECTL_MAGIC: u32 = 0x6573_5543;

/// Builds the fusectl root tree. The mountpoint `/sys/fs/fuse/connections`
/// *is* the connections directory: Linux fusectl's root holds one subdir per
/// active FUSE connection directly (no extra `connections/` level). With no
/// FUSE connection established the root is empty and vold's enumeration and
/// `abort_fuse` loop do nothing.
fn root_dir(fs: Arc<SimpleFs>) -> kvfs::DirMaker {
    SimpleDir::new_maker(fs, Arc::new(DirMapping::new()))
}

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &Path,
    _lookup_pwd: &Path,
) -> VfsResult<Arc<SuperBlock>> {
    get_tree_nodev(context, |file_system_type, flags| {
        SimpleFs::new_with_superblock_flags(file_system_type, FUSECTL_MAGIC, flags, root_dir)
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered fusectl filesystem type (nodev; vold/init mounts it).
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev("fusectl", init_fs_context);

/// Creates a fusectl superblock (used by tests).
pub fn new_fusectl(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(&FILE_SYSTEM_TYPE, FUSECTL_MAGIC, flags, root_dir)
}

#[macros::register_init]
fn init_fusectl() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("fusectl type must register once");
}

unittest::path_mod_test!(tests, "../ut-tests/fusectl.rs");

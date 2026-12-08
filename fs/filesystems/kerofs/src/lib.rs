// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read-only EROFS filesystem and Android image-chain parsing for X-Kernel.
//!
//! EROFS is the filesystem of modern Android system partitions and APEX
//! payloads. This crate provides:
//!
//! - a read-only EROFS core ([`Erofs`]) supporting flat-plain, flat-inline and
//!   LZ4-compressed (full and compact index) files, directories, symlinks and
//!   extended attributes;
//! - a KVFS adapter registering the `erofs` filesystem type (mount, lookup,
//!   readdir, file read, symlink following; mutation returns `EROFS`);
//! - Android image-chain parsing helpers ([`image`]): GPT, dynamic-partition
//!   `super` (LP metadata), logical partitions, and APEX zip archives.
//!
//! The on-disk format and compressed read path follow Linux `fs/erofs` and the
//! Apache-2.0 reference implementation in zeroemu `src/image/` (commit
//! 752b8ca9). The image helpers only parse; `fs_boot` mounting integration is
//! described in `WIRING.md`.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_FS_EROFS`. The crate is not yet wired into the
//! workspace, `fs/Kconfig` or `api/kfeat`; see `WIRING.md` for the exact edits
//! the integrator must make.

#![cfg_attr(any(not(test), doc), no_std)]

extern crate alloc;

pub mod block;
mod compress;
mod dev;
mod dir;
mod error;
pub mod image;
mod inflate;
mod inode;
#[path = "super.rs"]
mod superblock;
mod vfs;

use alloc::sync::Arc;

pub use compress::decompress_into;
pub use dev::{Device, ErofsDevice, ExtentDevice, MemDevice};
pub use dir::{
    ErofsDirEntry, FT_BLKDEV, FT_CHRDEV, FT_DIR, FT_FIFO, FT_REG_FILE, FT_SOCK, FT_SYMLINK,
};
pub use error::{ErofsError, ErofsResult};
pub use inflate::inflate;
pub use inode::{
    ErofsInode, LAYOUT_COMPRESSED_COMPACT, LAYOUT_COMPRESSED_FULL, LAYOUT_FLAT_INLINE,
    LAYOUT_FLAT_PLAIN,
};
use kvfs::{FileSystemType, FsContext, FsContextOperations, Path, SuperBlock, VfsResult};
pub use superblock::Erofs;
pub use vfs::ErofsFilesystem;

fn erofs_get_tree(
    context: &mut FsContext<'_>,
    lookup_root: &Path,
    lookup_pwd: &Path,
) -> VfsResult<Arc<SuperBlock>> {
    kvfs::get_tree_bdev(
        context,
        lookup_root,
        lookup_pwd,
        ErofsFilesystem::fill_super,
    )
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(erofs_get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::device_backed("erofs", init_fs_context);

#[macros::register_init]
fn init_erofs_fs() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("EROFS filesystem type must register once");
}

unittest::path_mod_test!(erofs_tests, "../ut-tests/erofs.rs");
unittest::path_mod_test!(compress_tests, "../ut-tests/compress.rs");
unittest::path_mod_test!(image_tests, "../ut-tests/image.rs");

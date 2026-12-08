// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! KVFS adapter for read-only EROFS.
//!
//! Follows the FAT adapter pattern (`fs/filesystems/fat`): a `fill_super` that
//! reads the superblock from the canonical block device, publishes a root
//! dentry, and installs per-inode operation tables. EROFS is immutable, so the
//! core reader is shared without a filesystem mutex and every mutation hook
//! returns `EROFS`. Only the block-device cursor needs a lock, because
//! `SeekableDisk` carries a movable read position.

use alloc::{string::String, sync::Arc};

use block::BlockDevice;
use fs_block::SeekableDisk;
use kalloc_types::{AllocFlags, KBox};
use ksync::Mutex;
use ktime_types::SystemTime;
use kvfs::{
    AddressSpaceOperations, Dentry, DeviceId, DirContext, DirEntrySink, FileDirOperations,
    FileOperations, InodeDirOperations, InodeOperations, InodeSymlinkOperations, LockedDentry,
    MAX_LFS_FILESIZE, Metadata, MetadataUpdate, NodeFlags, NodeType, StatFs, SuperBlock,
    SuperBlockOperations, Umode, VfsError, VfsFile, VfsInode, VfsInodeInit, VfsResult,
};

use crate::{
    dev::{Device, ErofsDevice},
    dir::ErofsDirEntry,
    error::{ErofsError, ErofsResult},
    inode::ErofsInode,
    superblock::Erofs,
};

/// Linux `EROFS_SUPER_MAGIC`.
const EROFS_SUPER_MAGIC: u32 = 0xE0F5_E1E2;

/// Maps a core error to the errno the VFS reports.
pub(crate) fn into_vfs_err(error: ErofsError) -> VfsError {
    match error {
        ErofsError::BadMagic | ErofsError::InvalidData | ErofsError::OutOfRange => {
            VfsError::InvalidData
        }
        ErofsError::Unsupported => VfsError::OperationNotSupported,
        ErofsError::Device => VfsError::from(kerrno::LinuxError::EIO),
        ErofsError::NoMemory => VfsError::NoMemory,
    }
}

/// A mounted read-only EROFS instance.
pub struct ErofsFilesystem {
    core: Arc<Erofs>,
}

impl ErofsFilesystem {
    /// Fills a newly reserved EROFS superblock from its canonical block device.
    pub(crate) fn fill_super(super_block: &Arc<SuperBlock>) -> VfsResult<()> {
        let dev = super_block
            .block_device()
            .ok_or(VfsError::NoSuchDevice)?
            .clone();
        let device = BlockErofsDevice::new(dev)?;
        let core = Arc::new(Erofs::open(device).map_err(into_vfs_err)?);
        let block_size = core.block_size();
        let fs = Arc::new(Self { core: core.clone() });

        super_block.initialize_with_private(
            &EROFS_SUPER_OPERATIONS,
            KBox::new_nowait(fs.clone())?,
            block_size,
            MAX_LFS_FILESIZE,
            |super_block| {
                let root = core.inode(core.root_nid()).map_err(into_vfs_err)?;
                let node = Arc::new(ErofsNode {
                    fs: fs.clone(),
                    ino: root,
                });
                let init = inode_init(&node.ino, block_size);
                let root_inode = super_block
                    .get_or_init_inode(node.ino.nid, || VfsInode::new_openable_dir(node, init));
                Ok::<_, VfsError>(Dentry::new_dir_from_inode(root_inode, None, String::new()))
            },
        )
    }
}

struct ErofsSuperOperations;

static EROFS_SUPER_OPERATIONS: ErofsSuperOperations = ErofsSuperOperations;

impl SuperBlockOperations for ErofsSuperOperations {
    fn statfs(&self, super_block: &SuperBlock, _dentry: &Dentry) -> VfsResult<StatFs> {
        let fs = super_block.private::<Arc<ErofsFilesystem>>()?;
        let bs = fs.core.block_size();
        Ok(StatFs {
            fs_type: EROFS_SUPER_MAGIC,
            block_size: bs as u32,
            blocks: fs.core.device_len() / bs,
            blocks_free: 0,
            blocks_available: 0,
            file_count: 0,
            free_file_count: 0,
            name_length: 255,
            fragment_size: bs as u32,
        })
    }
}

/// Block-device-backed [`ErofsDevice`].
///
/// `SeekableDisk` owns a movable cursor, so reads are serialized by a mutex.
/// The device length is captured once at mount; EROFS images are immutable.
struct BlockErofsDevice {
    disk: Mutex<SeekableDisk>,
    len: u64,
}

impl BlockErofsDevice {
    #[expect(
        clippy::new_ret_no_self,
        reason = "CG-024-lint-exceptions: constructor returns the shared Arc device handle"
    )]
    fn new(dev: Arc<BlockDevice>) -> VfsResult<Device> {
        let len = dev.size();
        let disk = SeekableDisk::new_with_flags(dev, AllocFlags::NOWAIT)?;
        Ok(Arc::new(Self {
            disk: Mutex::new(disk),
            len,
        }))
    }
}

impl ErofsDevice for BlockErofsDevice {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> ErofsResult<()> {
        let mut disk = self.disk.lock();
        disk.set_position(offset).map_err(|_| ErofsError::Device)?;
        let mut done = 0usize;
        while done < buf.len() {
            let n = disk
                .read(&mut buf[done..])
                .map_err(|_| ErofsError::Device)?;
            if n == 0 {
                return Err(ErofsError::OutOfRange);
            }
            done += n;
        }
        Ok(())
    }
}

/// Empty address-space table for inodes read through `FileOperations::read`
/// rather than the page cache (symlinks and special files).
struct ErofsAddressSpaceOperations;

static EROFS_ADDRESS_SPACE_OPERATIONS: ErofsAddressSpaceOperations = ErofsAddressSpaceOperations;

impl AddressSpaceOperations for ErofsAddressSpaceOperations {}

/// Per-inode adapter shared by regular files, directories, symlinks and special
/// files; behaviour branches on the decoded POSIX mode.
pub(crate) struct ErofsNode {
    fs: Arc<ErofsFilesystem>,
    ino: ErofsInode,
}

impl ErofsNode {
    fn node_type(&self) -> NodeType {
        NodeType::from((self.ino.mode >> 12) as u8)
    }

    fn is_dir(&self) -> bool {
        self.node_type() == NodeType::Directory
    }

    fn is_symlink(&self) -> bool {
        self.node_type() == NodeType::Symlink
    }

    fn metadata(&self) -> Metadata {
        let bs = self.fs.core.block_size();
        let mtime = SystemTime::from_unix_seconds(self.ino.mtime as i64);
        Metadata {
            inode: self.ino.nid,
            device: 0,
            nlink: self.ino.nlink as u64,
            mode: Umode::from_bits(self.ino.mode as u16),
            uid: self.ino.uid,
            gid: self.ino.gid,
            size: self.ino.size,
            block_size: bs,
            blocks: self.ino.size.div_ceil(512),
            rdev: rdev_of(&self.ino),
            atime: mtime,
            mtime,
            ctime: mtime,
        }
    }
}

/// Decodes a special-file device number from the inode's raw field.
fn rdev_of(ino: &ErofsInode) -> DeviceId {
    match NodeType::from((ino.mode >> 12) as u8) {
        NodeType::CharacterDevice | NodeType::BlockDevice => {
            let dev = ino.raw;
            let major = (dev & 0x000f_ffff) >> 8;
            let minor = (dev & 0xff) | ((dev >> 12) & 0x000f_ff00);
            DeviceId::new(major, minor)
        }
        _ => DeviceId::default(),
    }
}

/// Builds the resident-inode initializer from a decoded EROFS inode.
fn inode_init(ino: &ErofsInode, block_size: u64) -> VfsInodeInit {
    let mtime = SystemTime::from_unix_seconds(ino.mtime as i64);
    VfsInodeInit::new(ino.nid, ino.size, Umode::from_bits(ino.mode as u16))
        .with_owner_links_and_rdev(ino.uid, ino.gid, ino.nlink as u64, rdev_of(ino))
        .with_stat_data(block_size, ino.size.div_ceil(512), mtime, mtime, mtime)
}

/// Loads a child inode by node id and wraps it in the right VFS inode kind.
fn child_inode(fs: &Arc<ErofsFilesystem>, nid: u64) -> VfsResult<Arc<VfsInode>> {
    let ino = fs.core.inode(nid).map_err(into_vfs_err)?;
    let bs = fs.core.block_size();
    let init = inode_init(&ino, bs);
    let node = Arc::new(ErofsNode {
        fs: fs.clone(),
        ino,
    });
    Ok(match node.node_type() {
        NodeType::Directory => VfsInode::new_openable_dir(node, init),
        NodeType::Symlink => VfsInode::new_symlink_with_address_space_and_flags(
            node,
            NodeFlags::empty(),
            &EROFS_ADDRESS_SPACE_OPERATIONS,
            init,
        ),
        NodeType::CharacterDevice | NodeType::BlockDevice | NodeType::Fifo | NodeType::Socket => {
            VfsInode::new_special(node, NodeFlags::empty(), init)
        }
        _ => VfsInode::new_file(node, init),
    })
}

impl InodeOperations for ErofsNode {
    fn getattr(
        &self,
        _idmap: &kvfs::MountIdmap,
        _path: Option<&kvfs::Path>,
        _request_mask: kvfs::GetattrRequestMask,
        _query_flags: kvfs::GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        Ok(self.metadata())
    }

    fn setattr(
        &self,
        _idmap: &kvfs::MountIdmap,
        _dentry: &Dentry,
        _update: MetadataUpdate,
    ) -> VfsResult<MetadataUpdate> {
        Err(VfsError::ReadOnlyFilesystem)
    }

    fn directory_operations(&self) -> Option<&dyn InodeDirOperations> {
        if self.is_dir() { Some(self) } else { None }
    }

    fn symlink_operations(&self) -> Option<&dyn InodeSymlinkOperations> {
        if self.is_symlink() { Some(self) } else { None }
    }
}

impl InodeDirOperations for ErofsNode {
    fn lookup(
        &self,
        _dir: &VfsInode,
        dentry: &LockedDentry<'_>,
        _flags: kvfs::InodeLookupFlags,
    ) -> VfsResult<Option<Dentry>> {
        let name = dentry.name();
        let nid = self.fs.core.lookup(&self.ino, name).map_err(into_vfs_err)?;
        let Some(nid) = nid else {
            return Ok(None);
        };
        let inode = child_inode(&self.fs, nid)?;
        dentry.instantiate_or_alias(inode)
    }
}

impl InodeSymlinkOperations for ErofsNode {
    fn get_link(
        &self,
        _dentry: Option<&Dentry>,
        _inode: &VfsInode,
        _done: &mut kvfs::DelayedCall,
    ) -> VfsResult<String> {
        let data = self.fs.core.read(&self.ino).map_err(into_vfs_err)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }
}

impl FileOperations for ErofsNode {
    fn supports_read(&self) -> bool {
        !self.is_dir()
    }

    fn read(&self, _file: &VfsFile, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        if self.is_dir() {
            return Err(VfsError::IsADirectory);
        }
        self.fs
            .core
            .read_range(&self.ino, offset, buf)
            .map_err(into_vfs_err)
    }

    fn dir_operations(&self) -> Option<&dyn FileDirOperations> {
        if self.is_dir() { Some(self) } else { None }
    }
}

impl FileDirOperations for ErofsNode {
    fn iterate_shared(&self, _file: &VfsFile, ctx: &mut DirContext<'_>) -> VfsResult<usize> {
        let entries = self.fs.core.readdir(&self.ino).map_err(into_vfs_err)?;
        let start = ctx.pos() as usize;
        let mut count = 0usize;
        for (i, entry) in entries.iter().enumerate().skip(start) {
            let node_type = dir_entry_node_type(entry);
            // The dirent only carries the inode number; the child inode is
            // instantiated lazily by lookup, so readdir does no per-entry I/O
            // beyond reading the directory itself.
            if !ctx.accept(&entry.name, entry.nid, node_type, (i + 1) as u64) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }
}

/// Maps an `EROFS_FT_*` dirent type to a VFS node type.
fn dir_entry_node_type(entry: &ErofsDirEntry) -> NodeType {
    match entry.file_type {
        crate::dir::FT_DIR => NodeType::Directory,
        crate::dir::FT_SYMLINK => NodeType::Symlink,
        crate::dir::FT_CHRDEV => NodeType::CharacterDevice,
        crate::dir::FT_BLKDEV => NodeType::BlockDevice,
        crate::dir::FT_FIFO => NodeType::Fifo,
        crate::dir::FT_SOCK => NodeType::Socket,
        _ => NodeType::RegularFile,
    }
}

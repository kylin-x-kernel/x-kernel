// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VFS inode identity and inode cache helpers.

use alloc::{
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    fmt,
    hash::{Hash, Hasher},
    sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

use bitflags::bitflags;
use hashbrown::HashMap;
use kalloc_types::KBox;
use kcred::Cred;
use kerrno::{KResult, LinuxError};
use klazy::{Lazy, Once};
use ktask::WaitQueue;
use ktime_types::SystemTime;

use super::{
    dentry::DentryAlias,
    device::{ChrdevEntry, block_device_file_operations, character_device_file_operations},
};
use crate::{
    AddressSpace, AddressSpaceOperations, DelayedCall, Dentry, DeviceId, FiemapExtentInfo,
    FileOperations, InodeTimes, LockedDentry, Metadata, MetadataUpdate, MountIdmap, Mutex,
    NodePermission, NodeType, Path, Permission, RwLock, RwLockReadGuard, RwLockWriteGuard,
    SetattrTime, SuperBlock, Umode, VfsError, VfsFileBuilder, VfsResult, XattrName, XattrNameSink,
    XattrSetFlags,
    address_space::{default_address_space_operations, empty_address_space_operations},
    generic_permission,
    pipe::{PipeObject, fifo_file_operations},
};

const IOP_CACHED_LINK: u16 = 0x0040;
const INODE_BYTES_PER_BLOCK: u64 = 512;
static INODE_CACHE: Lazy<InodeCache> = Lazy::new(InodeCache::new);
static LAST_INODE_NUMBER: AtomicU64 = AtomicU64::new(1);

/// Allocates a non-zero inode number for pseudo filesystems.
///
/// This is the VFS counterpart of Linux `get_next_ino()`. Inode numbers only
/// need to remain unique among simultaneously live pseudo inodes; wraparound
/// therefore skips the reserved zero value.
pub fn get_next_ino() -> u64 {
    loop {
        let inode = LAST_INODE_NUMBER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if inode != 0 {
            return inode;
        }
    }
}

/// Timestamp operation requested by an automatic VFS time update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InodeUpdateTime {
    /// Update the access time.
    Access,
    /// Update the modification and status-change times.
    ChangeAndModification,
}

bitflags! {
    /// Flags describing special inode behaviors.
    #[derive(Debug, Clone, Copy)]
    pub struct NodeFlags: u32 {
        /// Indicates that this file should not be cached.
        ///
        /// For instance, files in `/proc` or `/sys` may contain dynamic data
        /// that should not be cached.
        const NON_CACHEABLE = 0x0002;

        /// Indicates that this file should always be cached.
        ///
        /// For instance, files in tmpfs relies on page caching and do not have
        /// a backing device.
        const ALWAYS_CACHE = 0x0004;

        /// Indicates that operations on this file are always blocking.
        ///
        /// This could prevent higher layers from attempting to add unnecessary
        /// non-blocking handling.
        const BLOCKING = 0x0008;

        /// Inode is private to internal kernel users.
        const PRIVATE = 0x0010;

        /// Inode is an anonymous inode.
        const ANON_INODE = 0x0020;

        /// Inode contents and metadata cannot be modified.
        const IMMUTABLE = 0x0040;

        /// Inode contents may only be extended by append operations.
        const APPEND_ONLY = 0x0080;

        /// Inode is a quota backing file and must not be charged recursively.
        const NO_QUOTA = 0x0100;

        /// Automatic access-time updates are disabled for this inode.
        const NO_ATIME = 0x0200;
    }
}

bitflags! {
    /// Lookup semantics passed to `InodeDirOperations::lookup`.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct InodeLookupFlags: u32 {
    }
}

bitflags! {
    /// Rename semantics passed through the VFS namespace operation.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct RenameFlags: u32 {
        /// Fail if the destination already exists.
        const NOREPLACE = 1 << 0;
        /// Atomically exchange the source and destination.
        const EXCHANGE = 1 << 1;
        /// Leave a whiteout at the source location.
        const WHITEOUT = 1 << 2;
    }
}

impl RenameFlags {
    /// Returns whether the requested rename modes cannot be combined.
    pub const fn has_conflicting_modes(self) -> bool {
        self.contains(Self::EXCHANGE) && self.intersects(Self::NOREPLACE.union(Self::WHITEOUT))
    }
}

bitflags! {
    /// Attribute fields requested from `InodeOperations::getattr`.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct GetattrRequestMask: u32 {
    }

    /// Query semantics passed to `InodeOperations::getattr`.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct GetattrQueryFlags: u32 {
    }
}

/// Directory inode operations.
///
/// Namespace entry points are called by the VFS while holding the locks needed
/// for the operation. Slow lookup holds the parent lock shared. Mutation holds
/// the parent lock exclusive and also locks source or victim inodes when Linux
/// directory-locking rules require it. Dentry arguments that carry operation
/// names are passed as [`LockedDentry`], allowing callbacks to borrow
/// `dentry.name()` without cloning.
///
/// Lookup follows Linux `->lookup`: a miss leaves the supplied dentry negative
/// and returns `Ok(None)`, while a found inode normally instantiates that same
/// dentry and also returns `Ok(None)`. `Ok(Some(_))` is reserved for an existing
/// directory alias, matching `d_splice_alias()`. Create-like callbacks must
/// instantiate the supplied dentry before returning success.
///
/// Implementations may sleep, but must not re-enter namespace operations on the
/// same VFS objects while these locks are held.
pub trait InodeDirOperations: Send + Sync {
    fn lookup(
        &self,
        _dir: &VfsInode,
        _dentry: &LockedDentry<'_>,
        _flags: InodeLookupFlags,
    ) -> VfsResult<Option<Dentry>> {
        Err(VfsError::NotADirectory)
    }

    fn create(
        &self,
        _idmap: &MountIdmap,
        _dir: &VfsInode,
        _dentry: &LockedDentry<'_>,
        _mode: Umode,
        _exclusive: bool,
        _cred: &Cred,
    ) -> VfsResult<()> {
        Err(VfsError::PermissionDenied)
    }

    fn link(
        &self,
        _old_dentry: &Dentry,
        _dir: &VfsInode,
        _new_dentry: &LockedDentry<'_>,
    ) -> VfsResult<()> {
        Err(VfsError::NotADirectory)
    }

    fn unlink(&self, _dir: &VfsInode, _dentry: &LockedDentry<'_>) -> VfsResult<()> {
        Err(VfsError::NotADirectory)
    }

    fn symlink(
        &self,
        _idmap: &MountIdmap,
        _dir: &VfsInode,
        _dentry: &LockedDentry<'_>,
        _symname: &str,
        _cred: &Cred,
    ) -> VfsResult<()> {
        Err(VfsError::NotADirectory)
    }

    fn mkdir(
        &self,
        _idmap: &MountIdmap,
        _dir: &VfsInode,
        _dentry: &LockedDentry<'_>,
        _mode: Umode,
        _cred: &Cred,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotPermitted)
    }

    fn rmdir(&self, dir: &VfsInode, dentry: &LockedDentry<'_>) -> VfsResult<()> {
        self.unlink(dir, dentry)
    }

    fn mknod(
        &self,
        _idmap: &MountIdmap,
        _dir: &VfsInode,
        _dentry: &LockedDentry<'_>,
        _mode: Umode,
        _device: DeviceId,
        _cred: &Cred,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotPermitted)
    }

    fn rename(
        &self,
        _idmap: &MountIdmap,
        _old_dir: &VfsInode,
        _old_dentry: &LockedDentry<'_>,
        _new_dir: &VfsInode,
        _new_dentry: &LockedDentry<'_>,
        _flags: RenameFlags,
    ) -> VfsResult<()> {
        Err(VfsError::NotADirectory)
    }
}

/// Derives the initial owner and mode for a newly allocated inode.
///
/// The filesystem UID comes from the subjective credential. A set-group-ID
/// parent directory contributes its GID to every child and propagates the
/// set-group-ID bit to newly created subdirectories, matching
/// `inode_init_owner()` in Linux.
pub fn inode_init_owner(dir: &VfsInode, mode: Umode, cred: &Cred) -> (Umode, u32, u32) {
    let (parent_permission, parent_gid) = dir.attributes.creation_mode_context();
    let mut permission = mode.permission();
    let gid = if parent_permission.contains(NodePermission::SET_GID) {
        if mode.node_type() == NodeType::Directory {
            permission.insert(NodePermission::SET_GID);
        }
        parent_gid
    } else {
        cred.fsgid()
    };
    (mode.with_permission(permission), cred.fsuid(), gid)
}

/// Symbolic-link inode operations.
pub trait InodeSymlinkOperations: Send + Sync {
    fn get_link(
        &self,
        dentry: Option<&Dentry>,
        inode: &VfsInode,
        done: &mut DelayedCall,
    ) -> VfsResult<String>;
}

/// Inode-scoped FIEMAP operation.
pub trait InodeFiemapOperations: Send + Sync {
    /// Reports allocated extents intersecting the requested byte range.
    fn fiemap(
        &self,
        inode: &VfsInode,
        info: &mut FiemapExtentInfo<'_>,
        start: u64,
        length: u64,
    ) -> VfsResult<()>;
}

/// Optional FIEMAP capability borrowed from a VFS inode.
pub struct FiemapCapability<'a> {
    inode: &'a VfsInode,
    operations: &'a dyn InodeFiemapOperations,
}

impl FiemapCapability<'_> {
    /// Runs FIEMAP under the inode lock that serializes mapping changes.
    pub fn map(&self, info: &mut FiemapExtentInfo<'_>, start: u64, length: u64) -> VfsResult<()> {
        match self.inode.node_type() {
            NodeType::RegularFile => {
                let _data_guard = self.inode.data_lock.read();
                self.operations.fiemap(self.inode, info, start, length)
            }
            NodeType::Directory => {
                let _inode_guard = self.inode.lock_inode_shared();
                self.operations.fiemap(self.inode, info, start, length)
            }
            _ => Err(VfsError::OperationNotSupported),
        }
    }
}

/// Applies the default automatic timestamp policy through `setattr`.
/// Publishes only timestamps returned by the filesystem; unchanged values skip
/// the backend call. Requires the same sleepable context as `update_time`.
///
/// # Errors
/// Returns the filesystem error without publishing a partial timestamp update.
pub fn generic_update_time(
    ops: &(impl InodeOperations + ?Sized),
    idmap: &MountIdmap,
    dentry: &Dentry,
    inode: &VfsInode,
    timestamp: SystemTime,
    update: InodeUpdateTime,
) -> VfsResult<()> {
    let times = inode.times();
    let is_unchanged = match update {
        InodeUpdateTime::Access => times.accessed_at == timestamp,
        InodeUpdateTime::ChangeAndModification => {
            times.modified_at == timestamp && times.changed_at == timestamp
        }
    };
    if is_unchanged {
        return Ok(());
    }
    let (atime, mtime, ctime) = match update {
        InodeUpdateTime::Access => (Some(timestamp), None, None),
        InodeUpdateTime::ChangeAndModification => (None, Some(timestamp), Some(timestamp)),
    };
    let applied = ops.setattr(
        idmap,
        dentry,
        MetadataUpdate {
            atime,
            mtime,
            ctime,
            ..Default::default()
        },
    )?;
    if let Some(atime) = applied.atime {
        inode.set_accessed_at(atime);
    }
    if let Some(mtime) = applied.mtime {
        inode.set_modified_at(mtime);
    }
    if let Some(ctime) = applied.ctime {
        inode.set_changed_at(ctime);
    }
    Ok(())
}

/// Miscellaneous inode attributes used by filesystem attribute operations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileAttr {
    /// Filesystem flags in the `FS_*_FL` representation.
    pub flags: u32,
    /// Filesystem project identifier.
    pub project_id: u32,
    /// Whether the caller supplied the flags-only representation.
    pub flags_valid: bool,
}

/// Inode operation table installed on VFS inodes.
pub trait InodeOperations: Send + Sync + 'static {
    /// Supplies filesystem-owned cache admission and removal accounting.
    /// Called once while constructing the inode, before publication.
    /// The provider must obey [`pagecache::CacheResidency`]'s lock contract.
    fn cache_residency(&self) -> Option<Arc<dyn pagecache::CacheResidency>> {
        None
    }

    /// Changes a regular file's length while its inode data and address-space
    /// invalidate locks are held exclusively.
    ///
    /// The default publishes the size and invalidates cached mappings for a
    /// file with no independent backing store. Filesystems with backing state
    /// override this method to prepare it, call [`VfsInode::truncate_setsize`]
    /// exactly once, then release obsolete backing blocks.
    fn set_len(&self, inode: &VfsInode, len: u64) -> VfsResult<()> {
        inode.truncate_setsize(len)
    }

    /// Checks access to this inode for the supplied task credentials.
    fn permission(
        &self,
        _idmap: &MountIdmap,
        inode: &VfsInode,
        permission: Permission,
        cred: &Cred,
    ) -> VfsResult<()> {
        generic_permission(inode, permission, cred)
    }

    /// Returns directory operations when this inode supports directory lookup.
    fn directory_operations(&self) -> Option<&dyn InodeDirOperations> {
        None
    }

    /// Returns symlink operations when this inode supports link following.
    fn symlink_operations(&self) -> Option<&dyn InodeSymlinkOperations> {
        None
    }

    /// Returns FIEMAP operations when this inode exposes extent mappings.
    fn fiemap_operations(&self) -> Option<&dyn InodeFiemapOperations> {
        None
    }

    /// Reads filesystem-specific flags and project identity.
    fn fileattr_get(&self, _inode: &VfsInode) -> VfsResult<FileAttr> {
        Err(VfsError::from(kerrno::LinuxError::ENOTTY))
    }

    /// Applies filesystem-specific flags and project identity.
    fn fileattr_set(&self, _inode: &VfsInode, _attributes: FileAttr) -> VfsResult<()> {
        Err(VfsError::from(kerrno::LinuxError::ENOTTY))
    }

    /// Updates inode metadata and returns the values actually applied.
    ///
    /// The default implementation is the common fallback for inodes whose
    /// metadata lives solely in the resident [`VfsInode`], mirroring the Linux
    /// VFS layer where `notify_change()` routes an inode without a
    /// `->setattr` method to `simple_setattr()`. Owner, permission mode, and
    /// timestamp updates are accepted and published to the resident attributes,
    /// so anonymous inodes without backing storage (pipes, pseudo-filesystem
    /// roots) support `fchownat`, `fchmod`, and `utimensat` without installing
    /// a dedicated table. The fallback presumes the inode's identity and
    /// metadata are its own: an inode deliberately shared across unrelated
    /// files (the `anon_inodefs` singleton) must override `setattr` to keep
    /// rejection semantics, because a fallback update there would mutate
    /// metadata that every holder of the shared inode observes. Size changes
    /// are refused: these inodes carry no truncate semantics, and reporting a
    /// fabricated size through `fstat` would misrepresent them. This matches
    /// Linux, where truncation of a non-regular file is rejected with
    /// `EINVAL` before any `->setattr` runs.
    ///
    /// Filesystems must omit fields they ignored and return any value they
    /// normalized to match their storage or protocol representation. KVFS
    /// publishes only the returned values to the resident inode.
    ///
    /// Authorization already happened at the VFS `Path` layer (`chown`,
    /// `chmod`, `set_times`, and `truncate` check ownership and write access
    /// before reaching this table), so implementations apply the update
    /// without re-running policy checks.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] by default when a size change is
    /// requested. Filesystem implementations may return other errors when
    /// validation or persistence fails; on error KVFS does not publish any
    /// returned metadata.
    fn setattr(
        &self,
        _idmap: &MountIdmap,
        _dentry: &Dentry,
        update: MetadataUpdate,
    ) -> VfsResult<MetadataUpdate> {
        if update.size.is_some() {
            return Err(VfsError::InvalidInput);
        }
        Ok(update)
    }

    /// Applies an automatic VFS timestamp update to the resident `inode`.
    ///
    /// `timestamp` already satisfies the superblock's timestamp limits. The
    /// default compares resident values, calls `setattr`, and publishes only
    /// the returned timestamps. Filesystems owning resident attributes may
    /// compare, update, and mark them dirty in one critical section instead.
    /// Backing persistence may be deferred according to filesystem sync rules.
    /// KVFS does not publish timestamps again after this callback returns.
    ///
    /// # Errors
    ///
    /// Returns any error reported while applying the timestamp update.
    /// Implementations must complete fallible checks before publishing values.
    fn update_time(
        &self,
        idmap: &MountIdmap,
        dentry: &Dentry,
        inode: &VfsInode,
        timestamp: SystemTime,
        update: InodeUpdateTime,
    ) -> VfsResult<()> {
        generic_update_time(self, idmap, dentry, inode, timestamp, update)
    }

    /// Returns metadata for this inode.
    fn getattr(
        &self,
        _idmap: &MountIdmap,
        path: Option<&Path>,
        _request_mask: GetattrRequestMask,
        _query_flags: GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        let path = path.ok_or(VfsError::InvalidInput)?;
        Ok(path.metadata())
    }

    /// Reads an extended attribute from this inode.
    fn get_xattr(
        &self,
        _dentry: &Dentry,
        _inode: &VfsInode,
        _name: &XattrName,
    ) -> VfsResult<Vec<u8>> {
        Err(VfsError::OperationNotSupported)
    }

    /// Streams complete extended-attribute names stored on this inode.
    fn list_xattrs(
        &self,
        _dentry: &Dentry,
        _inode: &VfsInode,
        _sink: &mut dyn XattrNameSink,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }

    /// Creates or replaces an extended attribute on this inode.
    fn set_xattr(
        &self,
        _dentry: &Dentry,
        _inode: &VfsInode,
        _name: &XattrName,
        _value: &[u8],
        _flags: XattrSetFlags,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }

    /// Removes an extended attribute from this inode.
    fn remove_xattr(
        &self,
        _dentry: &Dentry,
        _inode: &VfsInode,
        _name: &XattrName,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotSupported)
    }
}

struct EmptyInodeOperations;

impl InodeOperations for EmptyInodeOperations {}

static EMPTY_INODE_OPERATIONS: Lazy<Arc<EmptyInodeOperations>> =
    Lazy::new(|| Arc::new(EmptyInodeOperations));

/// Inode operations for in-memory objects (anonymous pipes, ...) whose
/// metadata lives entirely in the KVFS-resident inode.
///
/// `setattr` accepts the update unchanged so owner/mode/timestamp changes on
/// such objects succeed exactly like their Linux counterparts (e.g.
/// `fchown` on a pipe). KVFS publishes the returned values to the resident
/// inode. A requested size change is refused: only regular files can change
/// length, and the common truncate boundary already rejects special files.
struct MetadataOnlyInodeOperations;

impl InodeOperations for MetadataOnlyInodeOperations {
    fn setattr(
        &self,
        _idmap: &MountIdmap,
        _dentry: &Dentry,
        update: MetadataUpdate,
    ) -> VfsResult<MetadataUpdate> {
        if update.size.is_some() {
            return Err(VfsError::InvalidInput);
        }
        Ok(update)
    }
}

static METADATA_ONLY_INODE_OPERATIONS: Lazy<Arc<MetadataOnlyInodeOperations>> =
    Lazy::new(|| Arc::new(MetadataOnlyInodeOperations));

/// Returns inode operations for in-memory objects with resident metadata.
pub fn metadata_only_inode_operations() -> Arc<dyn InodeOperations> {
    METADATA_ONLY_INODE_OPERATIONS.clone()
}

#[derive(Clone, Copy, Debug)]
struct InodeTimestamp {
    sec: i64,
    nsec: u32,
}

impl InodeTimestamp {
    fn zero() -> Self {
        Self { sec: 0, nsec: 0 }
    }

    fn from_system_time(value: SystemTime) -> Self {
        Self {
            sec: value.unix_seconds(),
            nsec: value.subsec_nanos(),
        }
    }

    fn as_system_time(self) -> SystemTime {
        SystemTime::from_unix_parts(self.sec, self.nsec)
            .expect("cached inode timestamp is normalized")
    }
}

#[derive(Clone, Copy, Debug)]
struct InodeBlockAccounting {
    bytes: u16,
    blocks: u64,
}

impl InodeBlockAccounting {
    fn new(blocks: u64, bytes: u16) -> Self {
        Self { bytes, blocks }
    }

    fn set_allocated_bytes(&mut self, bytes: u64) {
        self.blocks = bytes >> 9;
        self.bytes = (bytes & (INODE_BYTES_PER_BLOCK - 1)) as u16;
    }
}

#[derive(Clone, Copy)]
struct InodeOwner {
    uid: u32,
    gid: u32,
}

impl InodeOwner {
    fn new(uid: u32, gid: u32) -> Self {
        Self { uid, gid }
    }
}

#[derive(Clone, Copy)]
struct StoredInodeTimes {
    accessed_at: InodeTimestamp,
    modified_at: InodeTimestamp,
    changed_at: InodeTimestamp,
}

impl StoredInodeTimes {
    fn new(
        accessed_at: InodeTimestamp,
        modified_at: InodeTimestamp,
        changed_at: InodeTimestamp,
    ) -> Self {
        Self {
            accessed_at,
            modified_at,
            changed_at,
        }
    }
}

struct InodeMode {
    node_type: NodeType,
    permission: Mutex<NodePermission>,
}

impl InodeMode {
    fn new(mode: Umode) -> Self {
        Self {
            node_type: mode.node_type(),
            permission: Mutex::new(mode.permission()),
        }
    }

    fn mode(&self) -> Umode {
        Umode::new(self.node_type, *self.permission.lock())
    }

    fn set_permission(&self, permission: NodePermission) {
        *self.permission.lock() = permission;
    }
}

struct InodeIdentity {
    super_block: Once<Weak<SuperBlock>>,
    number: u64,
    aliases: Mutex<Vec<DentryAlias>>,
}

impl InodeIdentity {
    fn new(number: u64) -> Self {
        Self {
            super_block: Once::new(),
            number,
            aliases: Mutex::default(),
        }
    }

    fn number(&self) -> u64 {
        self.number
    }

    fn bind_super_block(&self, super_block: &Arc<SuperBlock>) {
        let requested = Arc::downgrade(super_block);
        let bound = self.super_block.call_once(|| requested.clone());
        // Linux assigns `i_sb` when allocating an inode and never rebinds it.
        assert!(
            Weak::ptr_eq(bound, &requested),
            "one VFS inode identity must not belong to multiple superblocks"
        );
    }

    fn super_block(&self) -> Option<Arc<SuperBlock>> {
        self.super_block.get().and_then(Weak::upgrade)
    }

    fn cache_key(&self) -> Option<InodeCacheKey> {
        self.super_block
            .get()
            .map(|super_block| InodeCacheKey::new(super_block.clone(), self.number))
    }

    fn add_alias(&self, dentry: &Dentry, is_directory: bool) -> bool {
        let mut aliases = self.aliases.lock();
        aliases.retain(DentryAlias::is_live);
        if aliases.iter().any(|alias| alias.points_to(dentry)) {
            return true;
        }
        if is_directory && !aliases.is_empty() {
            return false;
        }
        aliases.push(DentryAlias::new(dentry));
        true
    }

    /// Adds `dentry` as an alias, or returns the live directory alias that
    /// blocks the add, under a single lock.
    ///
    /// Splitting this into `add_alias` followed by `directory_alias` leaves a
    /// window where a concurrent drop of the alias's last strong reference can
    /// retire it between the two calls, so the follow-up lookup finds nothing.
    /// Performing the retain, the conflict check, and the upgrade atomically
    /// closes that window; the loop only retries if an alias is retired while
    /// the lock is held.
    fn add_alias_or_existing(&self, dentry: &Dentry, is_directory: bool) -> Result<(), Dentry> {
        let mut aliases = self.aliases.lock();
        loop {
            aliases.retain(DentryAlias::is_live);
            if aliases.iter().any(|alias| alias.points_to(dentry)) {
                return Ok(());
            }
            if is_directory && !aliases.is_empty() {
                match aliases.first().and_then(DentryAlias::upgrade) {
                    Some(existing) => return Err(existing),
                    None => continue,
                }
            }
            aliases.push(DentryAlias::new(dentry));
            return Ok(());
        }
    }

    fn directory_alias(&self) -> Option<Dentry> {
        let mut aliases = self.aliases.lock();
        aliases.retain(DentryAlias::is_live);
        aliases.first().and_then(DentryAlias::upgrade)
    }
}

/// Filesystem-owned storage for the generic attributes of one VFS inode.
///
/// Filesystems whose private inode component already contains the generic
/// inode fields can implement this interface so KVFS and the filesystem use
/// one attribute state. This is the object-oriented equivalent of embedding
/// Linux `struct inode` in a filesystem-private inode structure.
pub trait InodeAttributeOperations: Send + Sync {
    /// Returns the behavior flags owned by the resident attribute storage.
    fn flags(&self) -> NodeFlags;

    /// Returns whether the immutable bit rejects content and metadata changes.
    ///
    /// Backends whose flags live in an atomic override this to test one bit
    /// instead of projecting every behavior flag.
    fn is_immutable(&self) -> bool {
        self.flags().contains(NodeFlags::IMMUTABLE)
    }

    /// Builds a snapshot using the inode number owned by the VFS identity.
    fn fill_metadata(&self, inode_number: u64, block_size: u64) -> Metadata;

    /// Returns the resident access, modification, and status-change
    /// timestamps under a single storage lock.
    ///
    /// Implementations read cached resident state and never refresh from
    /// backing store. This is the cheap counterpart to
    /// [`InodeAttributeOperations::fill_metadata`] for callers that only need
    /// timestamps, such as the RELATIME and equal-to-now early-exit
    /// predicates in `Path::touch_atime` and `Path::update_cmtime`; it
    /// parallels Linux reading `inode->{i_atime,i_mtime,i_ctime}` directly
    /// instead of filling a `struct kstat`.
    fn times(&self) -> InodeTimes;

    /// Returns the inode mode without requiring a full metadata snapshot.
    fn mode(&self) -> Umode;

    /// Returns the inode owner without requiring a full metadata snapshot.
    fn owner(&self) -> (u32, u32);

    /// Returns the inode link count without requiring a full metadata snapshot.
    fn link_count(&self) -> u64;

    /// Returns the inode generation number.
    fn generation(&self) -> u32;

    /// Returns the inode device number without requiring a full metadata snapshot.
    fn rdev(&self) -> DeviceId;

    /// Returns the visible inode size without requiring a full metadata snapshot.
    fn size(&self) -> u64;

    /// Returns the allocated 512-byte block count.
    fn blocks(&self) -> u64;

    /// Updates permission bits without changing the inode type.
    fn set_permission(&self, permission: NodePermission);

    /// Updates the inode owner.
    fn set_owner(&self, uid: u32, gid: u32);

    /// Updates the link count.
    fn set_link_count(&self, link_count: u64);

    /// Increments the link count.
    fn increment_link_count(&self);

    /// Decrements the link count.
    fn decrement_link_count(&self);

    /// Updates the visible inode size.
    fn set_size(&self, size: u64);

    /// Updates the last-access timestamp.
    fn set_accessed_at(&self, value: SystemTime);

    /// Updates the last-modification timestamp.
    fn set_modified_at(&self, value: SystemTime);

    /// Updates the last-status-change timestamp.
    fn set_changed_at(&self, value: SystemTime);

    /// Updates the number of allocated bytes.
    fn set_allocated_bytes(&self, bytes: u64);

    /// Adds to allocated-byte accounting.
    fn add_allocated_bytes(&self, bytes: u64);

    /// Subtracts from allocated-byte accounting.
    fn subtract_allocated_bytes(&self, bytes: u64);
}

struct OwnedInodeAttributes {
    flags: NodeFlags,
    mode: InodeMode,
    owner: Mutex<InodeOwner>,
    link_count: Mutex<u64>,
    generation: u32,
    rdev: DeviceId,
    size: Mutex<u64>,
    times: Mutex<StoredInodeTimes>,
    block_accounting: Mutex<InodeBlockAccounting>,
}

impl OwnedInodeAttributes {
    fn new(init: VfsInodeInit, flags: NodeFlags) -> Self {
        Self {
            flags,
            mode: InodeMode::new(init.mode),
            owner: Mutex::new(InodeOwner::new(init.uid, init.gid)),
            link_count: Mutex::new(init.link_count),
            generation: init.generation,
            rdev: init.rdev,
            size: Mutex::new(init.size),
            times: Mutex::new(StoredInodeTimes::new(
                init.accessed_at,
                init.modified_at,
                init.changed_at,
            )),
            block_accounting: Mutex::new(InodeBlockAccounting::new(init.blocks, init.block_bytes)),
        }
    }

    fn mode(&self) -> Umode {
        self.mode.mode()
    }

    fn set_permission(&self, permission: NodePermission) {
        self.mode.set_permission(permission);
    }

    fn owner(&self) -> (u32, u32) {
        let owner = *self.owner.lock();
        (owner.uid, owner.gid)
    }

    fn set_owner(&self, uid: u32, gid: u32) {
        *self.owner.lock() = InodeOwner::new(uid, gid);
    }

    fn link_count(&self) -> u64 {
        *self.link_count.lock()
    }

    fn set_link_count(&self, link_count: u64) {
        *self.link_count.lock() = link_count;
    }

    fn increment_link_count(&self) {
        let mut link_count = self.link_count.lock();
        *link_count = link_count.saturating_add(1);
    }

    fn decrement_link_count(&self) {
        let mut link_count = self.link_count.lock();
        debug_assert!(*link_count > 0);
        *link_count = link_count.saturating_sub(1);
    }

    fn generation(&self) -> u32 {
        self.generation
    }

    fn rdev(&self) -> DeviceId {
        self.rdev
    }

    fn size(&self) -> u64 {
        *self.size.lock()
    }

    fn set_size(&self, size: u64) {
        *self.size.lock() = size;
    }

    fn set_accessed_at(&self, value: SystemTime) {
        let mut times = self.times.lock();
        times.accessed_at = InodeTimestamp::from_system_time(value);
    }

    fn set_modified_at(&self, value: SystemTime) {
        let mut times = self.times.lock();
        times.modified_at = InodeTimestamp::from_system_time(value);
    }

    fn set_changed_at(&self, value: SystemTime) {
        let mut times = self.times.lock();
        times.changed_at = InodeTimestamp::from_system_time(value);
    }

    fn blocks(&self) -> u64 {
        self.block_accounting.lock().blocks
    }

    fn set_allocated_bytes(&self, bytes: u64) {
        self.block_accounting.lock().set_allocated_bytes(bytes);
    }

    fn add_allocated_bytes(&self, bytes: u64) {
        let mut accounting = self.block_accounting.lock();
        let allocated = accounting
            .blocks
            .saturating_mul(INODE_BYTES_PER_BLOCK)
            .saturating_add(u64::from(accounting.bytes))
            .saturating_add(bytes);
        accounting.set_allocated_bytes(allocated);
    }

    fn subtract_allocated_bytes(&self, bytes: u64) {
        let mut accounting = self.block_accounting.lock();
        let allocated = accounting
            .blocks
            .saturating_mul(INODE_BYTES_PER_BLOCK)
            .saturating_add(u64::from(accounting.bytes))
            .saturating_sub(bytes);
        accounting.set_allocated_bytes(allocated);
    }

    fn fill_metadata(&self, inode_number: u64, block_size: u64) -> Metadata {
        let (uid, gid) = self.owner();
        let times = *self.times.lock();
        Metadata {
            device: 0,
            inode: inode_number,
            nlink: self.link_count(),
            mode: self.mode(),
            uid,
            gid,
            size: self.size(),
            block_size,
            blocks: self.blocks(),
            rdev: self.rdev(),
            atime: times.accessed_at.as_system_time(),
            mtime: times.modified_at.as_system_time(),
            ctime: times.changed_at.as_system_time(),
        }
    }

    fn times(&self) -> InodeTimes {
        let stored = self.times.lock();
        InodeTimes {
            accessed_at: stored.accessed_at.as_system_time(),
            modified_at: stored.modified_at.as_system_time(),
            changed_at: stored.changed_at.as_system_time(),
        }
    }
}

impl InodeAttributeOperations for OwnedInodeAttributes {
    fn flags(&self) -> NodeFlags {
        self.flags
    }

    fn is_immutable(&self) -> bool {
        self.flags.contains(NodeFlags::IMMUTABLE)
    }

    fn fill_metadata(&self, inode_number: u64, block_size: u64) -> Metadata {
        OwnedInodeAttributes::fill_metadata(self, inode_number, block_size)
    }

    fn times(&self) -> InodeTimes {
        OwnedInodeAttributes::times(self)
    }

    fn mode(&self) -> Umode {
        OwnedInodeAttributes::mode(self)
    }

    fn owner(&self) -> (u32, u32) {
        OwnedInodeAttributes::owner(self)
    }

    fn link_count(&self) -> u64 {
        OwnedInodeAttributes::link_count(self)
    }

    fn generation(&self) -> u32 {
        OwnedInodeAttributes::generation(self)
    }

    fn rdev(&self) -> DeviceId {
        OwnedInodeAttributes::rdev(self)
    }

    fn size(&self) -> u64 {
        OwnedInodeAttributes::size(self)
    }

    fn blocks(&self) -> u64 {
        OwnedInodeAttributes::blocks(self)
    }

    fn set_permission(&self, permission: NodePermission) {
        OwnedInodeAttributes::set_permission(self, permission);
    }

    fn set_owner(&self, uid: u32, gid: u32) {
        OwnedInodeAttributes::set_owner(self, uid, gid);
    }

    fn set_link_count(&self, link_count: u64) {
        OwnedInodeAttributes::set_link_count(self, link_count);
    }

    fn increment_link_count(&self) {
        OwnedInodeAttributes::increment_link_count(self);
    }

    fn decrement_link_count(&self) {
        OwnedInodeAttributes::decrement_link_count(self);
    }

    fn set_size(&self, size: u64) {
        OwnedInodeAttributes::set_size(self, size);
    }

    fn set_accessed_at(&self, value: SystemTime) {
        OwnedInodeAttributes::set_accessed_at(self, value);
    }

    fn set_modified_at(&self, value: SystemTime) {
        OwnedInodeAttributes::set_modified_at(self, value);
    }

    fn set_changed_at(&self, value: SystemTime) {
        OwnedInodeAttributes::set_changed_at(self, value);
    }

    fn set_allocated_bytes(&self, bytes: u64) {
        OwnedInodeAttributes::set_allocated_bytes(self, bytes);
    }

    fn add_allocated_bytes(&self, bytes: u64) {
        OwnedInodeAttributes::add_allocated_bytes(self, bytes);
    }

    fn subtract_allocated_bytes(&self, bytes: u64) {
        OwnedInodeAttributes::subtract_allocated_bytes(self, bytes);
    }
}

struct InodeAttributes {
    operations: Arc<dyn InodeAttributeOperations>,
    operation_flags: AtomicU16,
    block_bits: u8,
}

impl InodeAttributes {
    fn new(init: VfsInodeInit, flags: NodeFlags) -> Self {
        Self::from_operations(
            Arc::new(OwnedInodeAttributes::new(init, flags)),
            init.block_bits,
        )
    }

    fn from_operations(operations: Arc<dyn InodeAttributeOperations>, block_bits: u8) -> Self {
        Self {
            operations,
            operation_flags: AtomicU16::new(0),
            block_bits,
        }
    }

    fn metadata(&self, inode_number: u64) -> Metadata {
        self.operations
            .fill_metadata(inode_number, 1_u64 << self.block_bits)
    }

    fn times(&self) -> InodeTimes {
        self.operations.times()
    }

    fn mode(&self) -> Umode {
        self.operations.mode()
    }

    fn node_type(&self) -> NodeType {
        self.mode().node_type()
    }

    fn flags(&self) -> NodeFlags {
        self.operations.flags()
    }

    fn is_immutable(&self) -> bool {
        self.operations.is_immutable()
    }

    fn operation_flags(&self) -> u16 {
        self.operation_flags.load(Ordering::Acquire)
    }

    fn insert_operation_flags(&self, flags: u16) {
        let _ = self.operation_flags.fetch_or(flags, Ordering::AcqRel);
    }

    fn set_permission(&self, permission: NodePermission) {
        self.operations.set_permission(permission);
    }

    fn creation_mode_context(&self) -> (NodePermission, u32) {
        let (_, gid) = self.operations.owner();
        (self.operations.mode().permission(), gid)
    }

    fn set_owner(&self, uid: u32, gid: u32) {
        self.operations.set_owner(uid, gid);
    }

    fn link_count(&self) -> u64 {
        self.operations.link_count()
    }

    fn set_link_count(&self, link_count: u64) {
        self.operations.set_link_count(link_count);
    }

    fn increment_link_count(&self) {
        self.operations.increment_link_count();
    }

    fn decrement_link_count(&self) {
        self.operations.decrement_link_count();
    }

    fn generation(&self) -> u32 {
        self.operations.generation()
    }

    fn rdev(&self) -> DeviceId {
        self.operations.rdev()
    }

    fn size(&self) -> u64 {
        self.operations.size()
    }

    fn set_size(&self, size: u64) {
        self.operations.set_size(size);
    }

    fn set_accessed_at(&self, value: SystemTime) -> SystemTime {
        self.operations.set_accessed_at(value);
        value
    }

    fn set_modified_at(&self, value: SystemTime) -> SystemTime {
        self.operations.set_modified_at(value);
        value
    }

    fn set_changed_at(&self, value: SystemTime) -> SystemTime {
        self.operations.set_changed_at(value);
        value
    }

    fn block_bits(&self) -> u8 {
        self.block_bits
    }

    fn allocated_bytes(&self) -> u64 {
        self.operations
            .blocks()
            .saturating_mul(INODE_BYTES_PER_BLOCK)
    }

    fn add_allocated_bytes(&self, bytes: u64) {
        self.operations.add_allocated_bytes(bytes);
    }

    fn subtract_allocated_bytes(&self, bytes: u64) {
        self.operations.subtract_allocated_bytes(bytes);
    }

    fn set_allocated_bytes(&self, bytes: u64) {
        self.operations.set_allocated_bytes(bytes);
    }

    fn fill_metadata(&self, inode_number: u64) -> Metadata {
        self.metadata(inode_number)
    }
}

struct InodeSpecialState {
    character_device: Mutex<Weak<ChrdevEntry>>,
    pipe: Mutex<Option<Arc<PipeObject>>>,
    cached_link: Once<String>,
}

impl InodeSpecialState {
    fn new() -> Self {
        Self {
            character_device: Mutex::new(Weak::new()),
            pipe: Mutex::new(None),
            cached_link: Once::new(),
        }
    }

    fn character_device(&self) -> Option<Arc<ChrdevEntry>> {
        self.character_device.lock().upgrade()
    }

    fn set_character_device(&self, entry: Weak<ChrdevEntry>) {
        *self.character_device.lock() = entry;
    }

    fn set_cached_link(&self, link: String) {
        self.cached_link.call_once(|| link);
    }

    fn cached_link(&self) -> Option<String> {
        self.cached_link.get().cloned()
    }
}

/// VFS inode identity shared by one or more directory entries.
///
/// This is the VFS-level owner for inode-scoped state. Path-specific state
/// belongs on a dentry; filesystem-owned inode state is kept in `private_data`.
/// Releasing the final strong reference may synchronously run filesystem inode
/// eviction and sleep. It must therefore happen in sleepable task context,
/// without holding a non-sleepable lock or a lock required by inode teardown.
pub struct VfsInode {
    identity: InodeIdentity,
    attributes: InodeAttributes,
    write_count: AtomicUsize,
    read_count: AtomicUsize,
    notification_mask: AtomicU32,
    data_lock: RwLock<()>,
    /// Serializes metadata, privilege revocation and namespace changes
    /// (Linux's `i_rwsem`). Acquire after the writable-mount lock and before
    /// [`Self::lock_data`]; the writeback path never takes it.
    i_rwsem: RwLock<()>,
    inode_operations: Arc<dyn InodeOperations>,
    file_operations: Arc<dyn FileOperations>,
    private_data: Arc<dyn Any + Send + Sync>,
    mapping: Arc<AddressSpace>,
    special_state: InodeSpecialState,
    file_locks: klazy::Once<KBox<crate::locks::FileLockContext>>,
    /// Counts content substitutions (write, truncate, fallocate, native copy).
    ///
    /// Consumers that cache file bytes, such as the exec ELF header cache,
    /// key on this generation so an in-place rewrite cannot reuse headers
    /// from an earlier version of the same file.
    content_generation: AtomicU64,
    /// Cached `security.capability` presence packed with a generation counter.
    ///
    /// Low eight bits hold [`FileCapabilityState`]; the upper bits count every
    /// installed or removed attribute, so a revocation that observed a value
    /// can detect that a concurrent capability operation overtook it.
    capability_state: AtomicU64,
    /// Whether this inode may carry extended attributes.
    ///
    /// Backends that can answer from on-disk metadata set it at load and the
    /// VFS keeps it set when an attribute is installed, so an ordinary content
    /// write can skip the attribute store entirely (Linux `S_NOSEC`).
    has_extended_attributes: AtomicBool,
}

/// Cached presence of the `security.capability` attribute on an inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileCapabilityState {
    /// Not consulted yet; the first write performs one store lookup.
    Unknown = 0,
    /// The attribute exists.
    Present = 1,
    /// The attribute is known to be absent (or the store has no xattrs).
    Absent  = 2,
}

impl FileCapabilityState {
    const fn from_raw(raw: u64) -> Self {
        match raw & 0xff {
            1 => Self::Present,
            2 => Self::Absent,
            _ => Self::Unknown,
        }
    }
}

fn decode_file_capability_state(packed: u64) -> FileCapabilityState {
    FileCapabilityState::from_raw(packed)
}

/// Packs a new state and generation into an inode's capability cache word.
fn pack_file_capability(observed: u64, state: FileCapabilityState) -> u64 {
    ((observed >> 8).wrapping_add(1) << 8) | state as u64
}

/// Weak reference to a VFS inode identity.
pub type WeakVfsInode = Weak<VfsInode>;

struct NoOpenFileOperations;
impl FileOperations for NoOpenFileOperations {
    fn open(self: Arc<Self>, _inode: &VfsInode, _file: &mut VfsFileBuilder) -> VfsResult<()> {
        Err(VfsError::from(LinuxError::ENXIO))
    }
}

fn no_open_file_operations() -> Arc<dyn FileOperations> {
    Arc::new(NoOpenFileOperations)
}

/// Returns the shared no-op inode operation table.
///
/// The table carries no method overrides, so it inherits the trait defaults:
/// DAC permission checks, the common metadata-update fallback, and rejection
/// of every capability the inode does not declare. This is the counterpart of
/// Linux `empty_iops`, the table `inode_init_always()` installs before a
/// filesystem assigns its own.
pub fn empty_inode_operations() -> Arc<dyn InodeOperations> {
    EMPTY_INODE_OPERATIONS.clone()
}

fn init_special_inode(
    node_type: NodeType,
    rdev: DeviceId,
) -> (Option<Arc<dyn FileOperations>>, DeviceId) {
    match node_type {
        NodeType::CharacterDevice => (Some(character_device_file_operations()), rdev),
        NodeType::BlockDevice => (Some(block_device_file_operations()), rdev),
        NodeType::Fifo => (Some(fifo_file_operations()), DeviceId::default()),
        NodeType::Socket => (None, DeviceId::default()),
        _ => (None, DeviceId::default()),
    }
}

/// Inode fields supplied by a filesystem while materializing a VFS inode.
#[derive(Clone, Copy, Debug)]
pub struct VfsInodeInit {
    number: u64,
    mode: Umode,
    size: u64,
    uid: u32,
    gid: u32,
    link_count: u64,
    rdev: DeviceId,
    generation: u32,
    accessed_at: InodeTimestamp,
    modified_at: InodeTimestamp,
    changed_at: InodeTimestamp,
    block_bytes: u16,
    block_bits: u8,
    blocks: u64,
    has_extended_attributes: bool,
}

impl VfsInodeInit {
    /// Build the required inode fields.
    pub fn new(number: u64, size: u64, mode: Umode) -> Self {
        Self {
            number,
            mode,
            size,
            uid: 0,
            gid: 0,
            link_count: 1,
            rdev: DeviceId::default(),
            generation: 0,
            accessed_at: InodeTimestamp::zero(),
            modified_at: InodeTimestamp::zero(),
            changed_at: InodeTimestamp::zero(),
            block_bytes: 0,
            block_bits: 0,
            blocks: 0,
            has_extended_attributes: false,
        }
    }

    /// Marks whether the inode may carry extended attributes.
    ///
    /// A backend that cannot tell from its on-disk metadata leaves this clear;
    /// the VFS then learns about attributes when they are installed.
    pub const fn with_extended_attributes(mut self, has: bool) -> Self {
        self.has_extended_attributes = has;
        self
    }

    /// Returns whether the inode may carry extended attributes.
    pub(crate) const fn has_extended_attributes(self) -> bool {
        self.has_extended_attributes
    }

    /// Build inode fields from a metadata snapshot.
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self::new(metadata.inode, metadata.size, metadata.mode)
            .with_owner_links_and_rdev(metadata.uid, metadata.gid, metadata.nlink, metadata.rdev)
            .with_stat_data(
                metadata.block_size,
                metadata.blocks,
                metadata.atime,
                metadata.mtime,
                metadata.ctime,
            )
    }

    /// Returns the inode object type encoded in the mode.
    pub fn node_type(&self) -> NodeType {
        self.mode.node_type()
    }

    /// Returns the inode number.
    pub fn inode_number(&self) -> u64 {
        self.number
    }

    /// Override the cached inode size.
    pub fn with_size(mut self, size: u64) -> Self {
        self.size = size;
        self
    }

    /// Set cached owner, link-count, and special-device metadata.
    pub fn with_owner_links_and_rdev(
        mut self,
        uid: u32,
        gid: u32,
        link_count: u64,
        rdev: DeviceId,
    ) -> Self {
        self.uid = uid;
        self.gid = gid;
        self.link_count = link_count;
        self.rdev = rdev;
        self
    }

    /// Set the cached generation number.
    pub fn with_generation(mut self, generation: u32) -> Self {
        self.generation = generation;
        self
    }

    /// Set cached block accounting and timestamps.
    pub fn with_stat_data(
        mut self,
        block_size: u64,
        blocks: u64,
        atime: SystemTime,
        mtime: SystemTime,
        ctime: SystemTime,
    ) -> Self {
        self.accessed_at = InodeTimestamp::from_system_time(atime);
        self.modified_at = InodeTimestamp::from_system_time(mtime);
        self.changed_at = InodeTimestamp::from_system_time(ctime);
        self.block_bits = inode_blkbits(block_size);
        self.blocks = blocks;
        self
    }
}

struct InodeParts {
    private_data: Arc<dyn Any + Send + Sync>,
    inode_operations: Arc<dyn InodeOperations>,
    file_operations: Option<Arc<dyn FileOperations>>,
    flags: NodeFlags,
    address_space_operations: &'static dyn AddressSpaceOperations,
    init: VfsInodeInit,
}

impl VfsInode {
    /// Publishes the event mask aggregated by the notification registry.
    ///
    /// The registry must serialize every update, including removal, under its
    /// routing lock. Publish additions before making a subscription available,
    /// and remove interest only after detaching it. Release/acquire orders the
    /// hint; the registry and instance locks still validate each delivery.
    pub fn set_notification_mask(&self, mask: u32) {
        self.notification_mask.store(mask, Ordering::Release);
    }

    /// Whether any registered watch can receive one of these event bits.
    pub fn watches_notifications(&self, mask: u32) -> bool {
        self.notification_mask.load(Ordering::Acquire) & mask != 0
    }

    /// Returns or initializes the advisory-lock context for task-context callers.
    ///
    /// Initialization uses NOWAIT because competing Once callers spin. The
    /// initializer constructs only empty lock lists and a mutex; it must not
    /// acquire the context's mutex, sleep, or change to the default KBox policy.
    /// Returns `NoMemory` without publishing a context, allowing a later retry.
    pub(crate) fn file_locks(&self) -> VfsResult<&crate::locks::FileLockContext> {
        self.init_file_locks(|| KBox::new_nowait(crate::locks::FileLockContext::new()))
    }

    fn init_file_locks(
        &self,
        allocate: impl FnOnce() -> VfsResult<KBox<crate::locks::FileLockContext>>,
    ) -> VfsResult<&crate::locks::FileLockContext> {
        self.file_locks
            .try_call_once(allocate)
            .map(|context| &**context)
    }

    pub(crate) fn existing_file_locks(&self) -> Option<&crate::locks::FileLockContext> {
        self.file_locks.get().map(|context| &**context)
    }

    /// Constructs an inode whose filesystem operation object also stores its
    /// generic attributes.
    ///
    /// This keeps filesystem-private and generic inode state in one composed
    /// object instead of maintaining a second VFS attribute copy.
    pub fn new_with_inode_attribute_operations<T>(
        node: Arc<T>,
        address_space_operations: &'static dyn AddressSpaceOperations,
        mut init: VfsInodeInit,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations + InodeAttributeOperations,
    {
        let node_type = init.node_type();
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let flags = node.flags();
        let attribute_operations: Arc<dyn InodeAttributeOperations> = node.clone();
        let (file_operations, address_space_operations) = match node_type {
            NodeType::Directory => {
                let file_operations: Arc<dyn FileOperations> = node.clone();
                (Some(file_operations), empty_address_space_operations())
            }
            NodeType::RegularFile | NodeType::Unknown => {
                let file_operations: Arc<dyn FileOperations> = node.clone();
                (Some(file_operations), address_space_operations)
            }
            NodeType::Symlink => (None, address_space_operations),
            NodeType::CharacterDevice
            | NodeType::BlockDevice
            | NodeType::Fifo
            | NodeType::Socket => {
                let (file_operations, rdev) = init_special_inode(node_type, init.rdev);
                init.rdev = rdev;
                (file_operations, empty_address_space_operations())
            }
        };
        Self::from_parts_with_attribute_operations(
            InodeParts {
                private_data,
                inode_operations,
                file_operations,
                flags,
                address_space_operations,
                init,
            },
            attribute_operations,
        )
    }

    /// Construct an inode identity for a non-directory node.
    pub fn new_file<T>(node: Arc<T>, init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let file_operations: Arc<dyn FileOperations> = node;
        Self::new_file_with_operations(
            private_data,
            inode_operations,
            file_operations,
            NodeFlags::empty(),
            init,
        )
    }

    /// Construct an inode identity for a non-directory node with explicit flags.
    pub fn new_file_with_flags<T>(node: Arc<T>, flags: NodeFlags, init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let file_operations: Arc<dyn FileOperations> = node;
        Self::new_file_with_operations(private_data, inode_operations, file_operations, flags, init)
    }

    /// Construct a file inode whose address space is implemented by `node`.
    pub fn new_file_with_address_space<T>(
        node: Arc<T>,
        address_space_operations: &'static dyn AddressSpaceOperations,
        init: VfsInodeInit,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let file_operations: Arc<dyn FileOperations> = node.clone();
        Self::new_file_with_address_space_operations(
            private_data,
            inode_operations,
            Some(file_operations),
            NodeFlags::empty(),
            address_space_operations,
            init,
        )
    }

    /// Construct an address-space-backed file inode with explicit flags.
    pub fn new_file_with_address_space_and_flags<T>(
        node: Arc<T>,
        flags: NodeFlags,
        address_space_operations: &'static dyn AddressSpaceOperations,
        init: VfsInodeInit,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let file_operations: Arc<dyn FileOperations> = node.clone();
        Self::new_file_with_address_space_operations(
            private_data,
            inode_operations,
            Some(file_operations),
            flags,
            address_space_operations,
            init,
        )
    }

    /// Construct a symbolic-link inode whose address space is implemented by `node`.
    pub fn new_symlink_with_address_space_and_flags<T>(
        node: Arc<T>,
        flags: NodeFlags,
        address_space_operations: &'static dyn AddressSpaceOperations,
        init: VfsInodeInit,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations,
    {
        debug_assert_eq!(init.mode.node_type(), NodeType::Symlink);
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        Self::new_file_with_address_space_operations(
            private_data,
            inode_operations,
            None,
            flags,
            address_space_operations,
            init,
        )
    }

    /// Constructs a cached symbolic-link inode with no file or address-space operations.
    pub(crate) fn new_cached_symlink<T>(
        node: Arc<T>,
        flags: NodeFlags,
        init: VfsInodeInit,
        target: String,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations,
    {
        debug_assert_eq!(init.mode.node_type(), NodeType::Symlink);
        debug_assert!(node.symlink_operations().is_some());
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node;
        let inode =
            Self::new_file_with_operation_tables(private_data, inode_operations, None, flags, init);
        inode.set_cached_link(target);
        inode
    }

    /// Construct a special inode from filesystem-filled inode fields.
    pub fn new_special<T>(node: Arc<T>, flags: NodeFlags, mut init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations,
    {
        let node_type = init.node_type();
        debug_assert!(matches!(
            node_type,
            NodeType::CharacterDevice | NodeType::BlockDevice | NodeType::Fifo | NodeType::Socket
        ));
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let (file_operations, rdev) = init_special_inode(node_type, init.rdev);
        init.rdev = rdev;
        Self::from_parts(InodeParts {
            private_data,
            inode_operations,
            file_operations,
            flags,
            address_space_operations: empty_address_space_operations(),
            init,
        })
    }

    /// Construct an inode identity from explicit inode and file operation tables.
    pub fn new_file_with_operations(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        file_operations: Arc<dyn FileOperations>,
        flags: NodeFlags,
        init: VfsInodeInit,
    ) -> Arc<Self> {
        Self::new_file_with_operation_tables(
            private_data,
            inode_operations,
            Some(file_operations),
            flags,
            init,
        )
    }

    /// Construct a non-directory inode with no-open file operations.
    pub fn new_file_with_inode_operations(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        flags: NodeFlags,
        init: VfsInodeInit,
    ) -> Arc<Self> {
        Self::new_file_with_operation_tables(private_data, inode_operations, None, flags, init)
    }

    fn new_file_with_operation_tables(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        file_operations: Option<Arc<dyn FileOperations>>,
        flags: NodeFlags,
        mut init: VfsInodeInit,
    ) -> Arc<Self> {
        let node_type = init.mode.node_type();
        let is_special = matches!(
            node_type,
            NodeType::CharacterDevice | NodeType::BlockDevice | NodeType::Fifo | NodeType::Socket
        );
        let ops = if is_special {
            empty_address_space_operations()
        } else {
            default_address_space_operations(flags, node_type)
        };
        let rdev = if is_special {
            init.rdev
        } else {
            DeviceId::default()
        };
        init.rdev = rdev;
        let flags =
            if node_type == NodeType::RegularFile && !flags.contains(NodeFlags::ALWAYS_CACHE) {
                flags | NodeFlags::NON_CACHEABLE
            } else {
                flags
            };
        Self::from_parts(InodeParts {
            private_data,
            inode_operations,
            file_operations,
            flags,
            address_space_operations: ops,
            init,
        })
    }

    fn new_file_with_address_space_operations(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        file_operations: Option<Arc<dyn FileOperations>>,
        flags: NodeFlags,
        ops: &'static dyn crate::AddressSpaceOperations,
        init: VfsInodeInit,
    ) -> Arc<Self> {
        let node_type = init.mode.node_type();
        debug_assert_ne!(node_type, NodeType::Directory);
        Self::from_parts(InodeParts {
            private_data,
            inode_operations,
            file_operations,
            flags,
            address_space_operations: ops,
            init,
        })
    }

    fn from_parts(parts: InodeParts) -> Arc<Self> {
        let init = parts.init;
        let attributes = InodeAttributes::new(init, parts.flags);
        Self::from_parts_with_attributes(parts, attributes)
    }

    fn from_parts_with_attribute_operations(
        parts: InodeParts,
        operations: Arc<dyn InodeAttributeOperations>,
    ) -> Arc<Self> {
        let metadata = operations.fill_metadata(parts.init.number, 1_u64 << parts.init.block_bits);
        assert_eq!(
            metadata.inode, parts.init.number,
            "inode attribute operations must describe the constructed inode"
        );
        assert_eq!(
            metadata.mode.node_type(),
            parts.init.node_type(),
            "inode attribute operations must preserve the constructed inode type"
        );
        let attributes = InodeAttributes::from_operations(operations, parts.init.block_bits);
        Self::from_parts_with_attributes(parts, attributes)
    }

    fn from_parts_with_attributes(parts: InodeParts, attributes: InodeAttributes) -> Arc<Self> {
        let InodeParts {
            private_data,
            inode_operations,
            file_operations,
            flags: _,
            address_space_operations,
            init,
        } = parts;
        let residency = inode_operations.cache_residency();
        crate::diag::inode_alloc();
        Arc::new_cyclic(move |this| Self {
            identity: InodeIdentity::new(init.number),
            attributes,
            write_count: AtomicUsize::new(0),
            read_count: AtomicUsize::new(0),
            notification_mask: AtomicU32::new(0),
            data_lock: RwLock::new(()),
            i_rwsem: RwLock::new(()),
            inode_operations,
            file_operations: file_operations.unwrap_or_else(no_open_file_operations),
            private_data,
            mapping: AddressSpace::with_residency(
                this.clone(),
                address_space_operations,
                residency,
            ),
            special_state: InodeSpecialState::new(),
            file_locks: klazy::Once::new(),
            has_extended_attributes: AtomicBool::new(init.has_extended_attributes()),
            content_generation: AtomicU64::new(0),
            capability_state: AtomicU64::new(FileCapabilityState::Unknown as u64),
        })
    }

    pub(crate) fn acquire_write_access(&self) {
        let previous = self.write_count.fetch_add(1, Ordering::AcqRel);
        debug_assert_ne!(previous, usize::MAX);
    }

    pub(crate) fn release_write_access(&self) {
        let previous = self.write_count.fetch_sub(1, Ordering::AcqRel);
        debug_assert_ne!(previous, 0);
    }

    pub(crate) fn acquire_read_access(&self) {
        let previous = self.read_count.fetch_add(1, Ordering::AcqRel);
        debug_assert_ne!(previous, usize::MAX);
    }

    pub(crate) fn release_read_access(&self) {
        let previous = self.read_count.fetch_sub(1, Ordering::AcqRel);
        debug_assert_ne!(previous, 0);
    }

    /// Revokes leases conflicting with an open or truncate; Linux
    /// `break_lease`. A filesystem object without an allocated lock context
    /// has no leases, matching the inline empty check in Linux.
    ///
    /// # Errors
    ///
    /// Forwards [`crate::locks::FileLockContext::break_leases`] errors:
    /// `WouldBlock` when `nonblock` and a conflict was marked, or
    /// `LinuxError::ERESTARTSYS` when an interruptible wait was signalled.
    pub(crate) fn break_leases(&self, want_write: bool, nonblock: bool) -> KResult<()> {
        match self.existing_file_locks() {
            None => Ok(()),
            Some(locks) => locks.break_leases(want_write, nonblock),
        }
    }

    /// Installs the initial session for a newly created anonymous pipe inode.
    ///
    /// Call before publishing the inode or either file, using the session
    /// whose initial reader and writer correspond to those files.
    ///
    /// # Panics
    ///
    /// Panics if the inode already has a pipe session.
    pub fn init_anonymous_pipe(&self, pipe: Arc<PipeObject>) {
        let mut slot = self.special_state.pipe.lock();
        assert!(slot.is_none(), "pipe inode already initialized");
        *slot = Some(pipe);
    }

    pub(crate) fn acquire_pipe(&self) -> VfsResult<Arc<PipeObject>> {
        let mut slot = self.special_state.pipe.lock();
        let pipe = slot.get_or_insert_with(PipeObject::new_empty);
        pipe.acquire_file()?;
        Ok(pipe.clone())
    }

    pub(crate) fn release_pipe(&self, pipe: &Arc<PipeObject>) {
        let mut slot = self.special_state.pipe.lock();
        assert!(
            slot.as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, pipe)),
            "released pipe is not attached to its inode"
        );
        if pipe.release_file() {
            *slot = None;
        }
    }

    /// Returns the number of open files holding write access to this inode.
    pub fn write_count(&self) -> usize {
        self.write_count.load(Ordering::Acquire)
    }

    /// Returns the number of read-only open files on this inode, Linux
    /// `i_readcount`; lease setting compares both counts with the requestor's
    /// own contribution.
    pub(crate) fn read_count(&self) -> usize {
        self.read_count.load(Ordering::Acquire)
    }

    /// Construct a directory inode without directory file operations.
    pub fn new_dir<T>(node: Arc<T>, init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node;
        Self::new_dir_with_inode_operations(
            private_data,
            inode_operations,
            NodeFlags::empty(),
            init,
        )
    }

    /// Construct a directory inode without directory file operations.
    pub fn new_dir_with_flags<T>(node: Arc<T>, flags: NodeFlags, init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node;
        Self::new_dir_with_inode_operations(private_data, inode_operations, flags, init)
    }

    /// Construct a directory inode with default operation tables.
    pub fn new_dir_with_defaults(flags: NodeFlags, init: VfsInodeInit) -> Arc<Self> {
        Self::new_dir_with_inode_operations(Arc::new(()), empty_inode_operations(), flags, init)
    }

    fn new_dir_with_inode_operations(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        flags: NodeFlags,
        init: VfsInodeInit,
    ) -> Arc<Self> {
        let is_directory = init.mode.node_type() == NodeType::Directory;
        debug_assert!(is_directory);
        Self::from_parts(InodeParts {
            private_data,
            inode_operations,
            flags,
            file_operations: None,
            address_space_operations: empty_address_space_operations(),
            init,
        })
    }

    /// Construct an openable directory inode from a shared operation object.
    pub fn new_openable_dir<T>(node: Arc<T>, init: VfsInodeInit) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        Self::new_openable_dir_with_flags(node, NodeFlags::empty(), init)
    }

    /// Construct an openable directory inode with explicit inode flags.
    pub fn new_openable_dir_with_flags<T>(
        node: Arc<T>,
        flags: NodeFlags,
        init: VfsInodeInit,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + InodeOperations + FileOperations,
    {
        let private_data: Arc<dyn Any + Send + Sync> = node.clone();
        let inode_operations: Arc<dyn InodeOperations> = node.clone();
        let file_operations: Arc<dyn FileOperations> = node;
        Self::new_dir_with_operations(private_data, inode_operations, file_operations, flags, init)
    }

    /// Construct a directory inode identity from explicit operation tables.
    pub fn new_dir_with_operations(
        private_data: Arc<dyn Any + Send + Sync>,
        inode_operations: Arc<dyn InodeOperations>,
        file_operations: Arc<dyn FileOperations>,
        flags: NodeFlags,
        init: VfsInodeInit,
    ) -> Arc<Self> {
        let is_directory = init.mode.node_type() == NodeType::Directory;
        debug_assert!(is_directory);
        Self::from_parts(InodeParts {
            private_data,
            inode_operations,
            file_operations: Some(file_operations),
            flags,
            address_space_operations: empty_address_space_operations(),
            init,
        })
    }

    /// Gets the inode number of the node.
    pub fn inode(&self) -> u64 {
        self.identity.number()
    }

    /// Updates the metadata of the node.
    ///
    /// An applied size is published through
    /// [`Self::update_size_after_backing_change`], so cached folios and
    /// mappings are resized or invalidated before this returns.
    /// Acquires the inode lock, exclusive; callers must not already hold the
    /// inode or data locks. Timestamp requests use the dedicated typed entry.
    pub fn update_metadata(&self, dentry: &Dentry, update: MetadataUpdate) -> VfsResult<()> {
        let _inode_guard = self.lock_inode_exclusive();
        self.update_metadata_locked(dentry, update)
    }

    /// Updates metadata while the caller already holds the inode lock.
    ///
    /// - `dentry`: the dentry whose backing inode is updated.
    /// - `update`: requested field changes; timestamps are truncated to inode granularity.
    ///
    /// Returns: `()` after size/time/mode/owner are published.
    ///
    /// Errors: immutability and backend `setattr` errors propagate unchanged.
    ///
    /// Locking: caller must hold the inode lock; this does not reacquire it.
    pub(crate) fn update_metadata_locked(
        &self,
        dentry: &Dentry,
        update: MetadataUpdate,
    ) -> VfsResult<()> {
        if self
            .flags()
            .intersects(NodeFlags::IMMUTABLE | NodeFlags::APPEND_ONLY)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        self.apply_metadata_update(dentry, update)
    }

    /// Removes set-ID privileges before an authorized content change.
    ///
    /// A legal append must revoke inherited privileges even though explicit
    /// chmod requests are forbidden. Only set-ID bits can be cleared here.
    ///
    /// Locking: caller must hold the inode lock (exclusive) and the superblock
    /// write admission; this does not reacquire the inode lock.
    pub(crate) fn remove_setid_bits_locked(
        &self,
        dentry: &Dentry,
        bits: NodePermission,
    ) -> VfsResult<()> {
        self.check_mutable()?;
        let mut mode = self.metadata().mode.permission();
        mode.remove(bits & (NodePermission::SET_UID | NodePermission::SET_GID));
        self.apply_metadata_update(
            dentry,
            MetadataUpdate {
                mode: Some(mode),
                ..Default::default()
            },
        )
    }

    /// Applies an authorized timestamp request without losing touch semantics.
    /// The inode lock precedes the data lock, as in fileattr publication.
    /// Only a request setting both times to now may touch an append-only inode.
    ///
    /// # Errors
    /// Rejects protected or unauthorized requests and propagates permission and
    /// backend errors. Callers must not already hold the inode or data locks.
    pub(crate) fn set_times(
        &self,
        dentry: &Dentry,
        atime: Option<SetattrTime>,
        mtime: Option<SetattrTime>,
        cred: &Cred,
    ) -> VfsResult<()> {
        if atime.is_none() && mtime.is_none() {
            return Ok(());
        }
        let _inode_guard = self.lock_inode_exclusive();
        let _data_guard = self.lock_data();
        let is_touch = matches!(
            (atime, mtime),
            (Some(SetattrTime::Current), Some(SetattrTime::Current))
        );
        let flags = self.flags();
        if flags.contains(NodeFlags::IMMUTABLE)
            || flags.contains(NodeFlags::APPEND_ONLY) && !is_touch
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let metadata = self.metadata();
        let is_owner = cred.fsuid() == metadata.uid;
        if !is_owner
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &dentry.user_namespace(),
                &metadata,
                kcred::CAP_FOWNER,
            )
        {
            if !is_touch {
                return Err(VfsError::OperationNotPermitted);
            }
            self.permission(Permission::MAY_WRITE, cred)?;
        }
        let now = self.current_time();
        self.apply_metadata_update(
            dentry,
            MetadataUpdate {
                atime: atime.map(|time| time.resolve(now)),
                mtime: mtime.map(|time| time.resolve(now)),
                ctime: Some(now),
                ..Default::default()
            },
        )
    }

    /// Publishes a validated update while the caller retains the inode lock.
    /// Timestamp requests also retain the data lock; do not reacquire either lock.
    fn apply_metadata_update(&self, dentry: &Dentry, mut update: MetadataUpdate) -> VfsResult<()> {
        let changed = update.size.is_some()
            || update.mode.is_some()
            || update.owner.is_some()
            || update.atime.is_some()
            || update.mtime.is_some();
        update.atime = update.atime.map(|time| self.truncate_timestamp(time));
        update.mtime = update.mtime.map(|time| self.truncate_timestamp(time));
        update.ctime = update.ctime.map(|time| self.truncate_timestamp(time));
        if changed && update.ctime.is_none() {
            update.ctime = Some(self.current_time());
        }
        let applied = self
            .inode_operations
            .as_ref()
            .setattr(&MountIdmap, dentry, update)?;
        if let Some(size) = applied.size {
            self.update_size_after_backing_change(size)?;
        }
        if let Some(atime) = applied.atime {
            self.set_accessed_at(atime);
        }
        if let Some(mtime) = applied.mtime {
            self.set_modified_at(mtime);
        }
        if let Some(ctime) = applied.ctime {
            self.set_changed_at(ctime);
        }
        if let Some(mode) = applied.mode {
            self.attributes.set_permission(mode);
        }
        if let Some((uid, gid)) = applied.owner {
            self.attributes.set_owner(uid, gid);
        }
        Ok(())
    }

    pub(crate) fn update_time(
        &self,
        dentry: &Dentry,
        timestamp: SystemTime,
        update: InodeUpdateTime,
    ) -> VfsResult<()> {
        self.inode_operations
            .update_time(&MountIdmap, dentry, self, timestamp, update)
    }

    /// Gets the size of the node.
    #[expect(
        clippy::len_without_is_empty,
        reason = "CG-024-lint-exceptions: clippy::len_without_is_empty: Length is the inode byte \
                  size, not collection membership; directories have separate entry semantics"
    )]
    pub fn len(&self) -> VfsResult<u64> {
        Ok(self.size())
    }

    /// Returns the cached file size.
    pub fn size(&self) -> u64 {
        self.attributes.size()
    }

    /// Sets the cached size a `stat` reports.
    ///
    /// This is the kernel-side equivalent of `inode->i_size`: pseudo
    /// filesystems use it to describe a node whose size is known when the node
    /// is created (a live block device's capacity, an exported dma-buf).
    pub fn set_size(&self, size: u64) {
        self.attributes.set_size(size);
    }

    pub(crate) fn set_len(&self, len: u64) -> VfsResult<()> {
        let _data_guard = self.data_lock.write();
        if self
            .flags()
            .intersects(NodeFlags::IMMUTABLE | NodeFlags::APPEND_ONLY)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let _invalidate_guard = self.mapping.lock_invalidate_exclusive();
        self.inode_operations.set_len(self, len)?;
        if self.size() == len {
            Ok(())
        } else {
            Err(VfsError::InvalidData)
        }
    }

    /// Publishes the size prepared by an inode `set_len` or `fallocate`
    /// implementation.
    ///
    /// - `len`: new visible size in bytes.
    ///
    /// Returns: `()` after the size, mapped view and cached folios are updated.
    ///
    /// Errors: address-space truncation errors propagate unchanged.
    ///
    /// Locking: caller must hold the inode data lock and the address-space
    /// invalidate lock exclusively; [`Self::set_len`] and
    /// [`crate::VfsFile::fallocate`] hold both. Call this before releasing
    /// blocks still reachable from cached folios.
    pub fn truncate_setsize(&self, len: u64) -> VfsResult<()> {
        self.mapping.truncate_setsize(len)
    }

    /// Records a file length already changed by the backing filesystem.
    pub fn update_size_after_backing_change(&self, len: u64) -> VfsResult<()> {
        let _data_guard = self.data_lock.write();
        self.update_size_after_backing_change_locked(len)
    }

    /// Records a backing-store size change; caller must hold the inode data
    /// lock exclusively.
    pub fn update_size_after_backing_change_locked(&self, len: u64) -> VfsResult<()> {
        self.mapping.truncate_setsize_after_backing_change(len)
    }

    /// Publishes growth after a backing regular file has accepted write bytes.
    /// Other inode types do not acquire a data size from scalar writes.
    pub fn grow_size_after_backing_write(&self, end: u64) -> VfsResult<()> {
        if self.node_type() != NodeType::RegularFile {
            return Ok(());
        }
        let _data_guard = self.data_lock.write();
        self.grow_size_after_backing_write_locked(end)
    }

    /// Publishes growth after a backing write; caller must hold the inode data
    /// lock exclusively. Other inode types do not acquire a data size from
    /// scalar writes.
    pub fn grow_size_after_backing_write_locked(&self, end: u64) -> VfsResult<()> {
        if self.node_type() != NodeType::RegularFile {
            return Ok(());
        }
        if end > self.size() {
            self.mapping.truncate_setsize_after_backing_change(end)?;
        }
        Ok(())
    }

    /// Excludes buffered content mutation while changing backing-file policy.
    /// Acquire before filesystem-private mutation and mapping invalidation locks.
    pub fn lock_data(&self) -> RwLockWriteGuard<'_, ()> {
        self.data_lock.write()
    }

    /// Exclusively holds the inode lock (Linux `inode_lock`).
    ///
    /// Covers metadata, privilege revocation and namespace changes: `setxattr`,
    /// `chown`, `truncate`, native copies, ordinary buffered writes and
    /// namespace operations agree on one order. Acquire after the writable-mount
    /// lock and before [`Self::lock_data`]. Non-reentrant; writeback never takes
    /// it.
    pub(crate) fn lock_inode_exclusive(&self) -> RwLockWriteGuard<'_, ()> {
        self.i_rwsem.write()
    }

    /// Shares the inode lock (Linux `inode_lock_shared`).
    ///
    /// Covers lookup, exec security sampling, directory fiemap and restricted
    /// single-folio overwrites. Acquire after the writable-mount lock.
    pub fn lock_inode_shared(&self) -> RwLockReadGuard<'_, ()> {
        self.i_rwsem.read()
    }

    /// Tries to take the inode lock exclusively without waiting.
    ///
    /// Returns: `Some` guard when uncontended; `None` lets a writer fall back to
    /// shared admission.
    pub(crate) fn try_lock_inode_exclusive(&self) -> Option<RwLockWriteGuard<'_, ()>> {
        self.i_rwsem.try_write()
    }

    /// Pins the absence of revocable privileges until the content write completes.
    /// Shares the inode lock so a concurrent revoke or `setxattr` (exclusive) is
    /// excluded; a writer falling back to exclusive admission must recheck live.
    pub(crate) fn lock_unprivileged_write(&self) -> Option<RwLockReadGuard<'_, ()>> {
        let guard = self.i_rwsem.read();
        (self.node_type() == NodeType::RegularFile && self.write_privileges_to_check().is_none())
            .then_some(guard)
    }

    /// Samples the privilege metadata that an ordinary write may need to revoke.
    /// Shared admission and exclusive revocation use the same eligibility check.
    pub(crate) fn write_privileges_to_check(&self) -> Option<(NodePermission, bool)> {
        let permission = self.mode().permission();
        let has_attributes = self.has_extended_attributes();
        (permission.intersects(NodePermission::SET_UID | NodePermission::SET_GID) || has_attributes)
            .then_some((permission, has_attributes))
    }

    pub(crate) fn lock_data_shared(&self) -> crate::RwLockReadGuard<'_, ()> {
        self.data_lock.read()
    }

    pub(crate) fn try_lock_data_shared(&self) -> VfsResult<crate::RwLockReadGuard<'_, ()>> {
        self.data_lock.try_read().ok_or(VfsError::WouldBlock)
    }

    /// Refreshes mutable cached attributes from a validated backing inode.
    ///
    /// This does not change the cached size because truncate ordering may
    /// require page-cache invalidation between backing-filesystem phases. Use
    /// [`Self::update_metadata_after_backing_change`] when the backing size is
    /// already final and no split truncate sequence is in progress.
    pub fn update_attributes_after_backing_change(&self, metadata: &Metadata) -> VfsResult<()> {
        let expected_block_size = 1_u64 << self.attributes.block_bits();
        if metadata.inode != self.inode()
            || metadata.mode.node_type() != self.node_type()
            || metadata.block_size != expected_block_size
            || metadata.rdev != self.attributes.rdev()
        {
            return Err(VfsError::InvalidInput);
        }

        self.attributes.set_permission(metadata.mode.permission());
        self.attributes.set_owner(metadata.uid, metadata.gid);
        self.attributes.set_link_count(metadata.nlink);
        self.attributes.set_accessed_at(metadata.atime);
        self.attributes.set_modified_at(metadata.mtime);
        self.attributes.set_changed_at(metadata.ctime);
        self.attributes
            .set_allocated_bytes(metadata.blocks.saturating_mul(INODE_BYTES_PER_BLOCK));
        Ok(())
    }

    /// Refreshes size and mutable cached attributes from a validated backing
    /// inode after a completed backing-store mutation.
    pub fn update_metadata_after_backing_change(&self, metadata: &Metadata) -> VfsResult<()> {
        self.update_attributes_after_backing_change(metadata)?;
        self.update_size_after_backing_change(metadata.size)
    }

    /// Builds a metadata snapshot from cached inode attributes.
    pub fn metadata(&self) -> Metadata {
        self.attributes.fill_metadata(self.inode())
    }

    pub(crate) fn check_mutable(&self) -> VfsResult<()> {
        if self.attributes.is_immutable() {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(())
    }

    /// Checks access through this inode's permission operation.
    pub fn permission(&self, permission: Permission, cred: &Cred) -> VfsResult<()> {
        // SELinux (or any installed access sink) decides first; a denial is
        // EACCES, as Linux's security_inode_permission. Permissive/no-sink
        // always allows, so this never denies by default.
        if !crate::security::inode_access(self, permission) {
            return Err(VfsError::PermissionDenied);
        }
        if permission.contains(Permission::MAY_WRITE) {
            self.check_mutable()?;
        }
        self.inode_operations
            .permission(&MountIdmap, self, permission, cred)
    }

    /// Returns metadata through this inode's operation family.
    pub fn getattr(
        &self,
        path: &Path,
        request_mask: GetattrRequestMask,
        query_flags: GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        self.inode_operations
            .as_ref()
            .getattr(&MountIdmap, Some(path), request_mask, query_flags)
    }

    pub(crate) fn fileattr_get(&self) -> VfsResult<FileAttr> {
        self.inode_operations.fileattr_get(self)
    }

    pub(crate) fn fileattr_set(&self, attributes: FileAttr) -> VfsResult<()> {
        self.inode_operations.fileattr_set(self, attributes)
    }

    /// Returns this inode's optional FIEMAP capability.
    pub fn fiemap_capability(&self) -> Option<FiemapCapability<'_>> {
        self.inode_operations
            .fiemap_operations()
            .map(|operations| FiemapCapability {
                inode: self,
                operations,
            })
    }

    pub(crate) fn get_xattr(&self, dentry: &Dentry, name: &XattrName) -> VfsResult<Vec<u8>> {
        self.inode_operations.get_xattr(dentry, self, name)
    }

    pub(crate) fn list_xattrs(
        &self,
        dentry: &Dentry,
        sink: &mut dyn XattrNameSink,
    ) -> VfsResult<()> {
        self.inode_operations.list_xattrs(dentry, self, sink)
    }

    pub(crate) fn set_xattr(
        &self,
        dentry: &Dentry,
        name: &XattrName,
        value: &[u8],
        flags: XattrSetFlags,
    ) -> VfsResult<()> {
        self.inode_operations
            .set_xattr(dentry, self, name, value, flags)
    }

    pub(crate) fn remove_xattr(&self, dentry: &Dentry, name: &XattrName) -> VfsResult<()> {
        self.inode_operations.remove_xattr(dentry, self, name)
    }

    /// Writes and waits for inode data without journal or device persistence.
    pub fn sync(&self) -> VfsResult<()> {
        self.mapping.write_and_wait_range(0..u64::MAX)
    }

    /// Returns the flags of the node.
    pub fn flags(&self) -> NodeFlags {
        self.attributes.flags()
    }

    /// Returns the cached `security.capability` presence.
    /// Returns the generation of this inode's content.
    ///
    /// Bumped whenever a write, truncate, fallocate or native copy may have
    /// substituted bytes; consumers cache parsed content against it.
    pub fn content_generation(&self) -> u64 {
        self.content_generation.load(Ordering::Acquire)
    }

    /// Records a possible content substitution.
    pub fn bump_content_generation(&self) {
        self.content_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn file_capability_state(&self) -> FileCapabilityState {
        decode_file_capability_state(self.capability_state.load(Ordering::Acquire))
    }

    /// Returns the packed state and generation for a compare-and-swap update.
    pub(crate) fn file_capability_snapshot(&self) -> u64 {
        self.capability_state.load(Ordering::Acquire)
    }

    /// Decodes the presence recorded in a snapshot from [`Self::file_capability_snapshot`].
    pub(crate) fn file_capability_state_of(&self, snapshot: u64) -> FileCapabilityState {
        decode_file_capability_state(snapshot)
    }

    /// Records a capability operation, bumping the generation.
    pub(crate) fn mark_file_capability(&self, state: FileCapabilityState) {
        let _ =
            self.capability_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                    Some(pack_file_capability(current, state))
                });
    }

    /// Records the state only while no other capability operation intervened.
    pub(crate) fn try_mark_file_capability(
        &self,
        observed: u64,
        state: FileCapabilityState,
    ) -> bool {
        self.capability_state
            .compare_exchange(
                observed,
                pack_file_capability(observed, state),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Returns whether this inode may carry extended attributes.
    pub fn has_extended_attributes(&self) -> bool {
        self.has_extended_attributes.load(Ordering::Relaxed)
    }

    /// Records that an extended attribute was installed on this inode.
    pub(crate) fn mark_extended_attributes(&self) {
        self.has_extended_attributes.store(true, Ordering::Relaxed);
    }

    /// Returns operation flags cached on this inode.
    fn operation_flags(&self) -> u16 {
        self.attributes.operation_flags()
    }

    /// Returns the link count.
    pub fn link_count(&self) -> u64 {
        self.attributes.link_count()
    }

    /// Returns the inode generation number.
    pub fn generation(&self) -> u32 {
        self.attributes.generation()
    }

    /// Returns a typed handle to the filesystem-owned private data this
    /// inode was constructed with, if its type matches.
    pub fn private_data_get<T: core::any::Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.private_data.clone().downcast::<T>().ok()
    }

    /// Returns the special-device id.
    pub fn rdev(&self) -> DeviceId {
        self.attributes.rdev()
    }

    pub(super) fn character_device(&self) -> Option<Arc<ChrdevEntry>> {
        self.special_state.character_device()
    }

    pub(super) fn set_character_device(&self, entry: Weak<ChrdevEntry>) {
        self.special_state.set_character_device(entry);
    }

    /// Store a cached symbolic-link target.
    pub fn set_cached_link(&self, link: String) {
        self.special_state.set_cached_link(link);
        self.attributes.insert_operation_flags(IOP_CACHED_LINK);
    }

    pub(crate) fn cached_link(&self) -> Option<String> {
        self.special_state.cached_link()
    }

    /// Returns the cached mode without building a metadata snapshot.
    pub(crate) fn mode(&self) -> Umode {
        self.attributes.mode()
    }

    /// Returns the cached owner uid and gid without building a snapshot.
    pub(crate) fn owner(&self) -> (u32, u32) {
        self.attributes.operations.owner()
    }

    /// Returns the VFS node type for this inode.
    pub fn node_type(&self) -> NodeType {
        self.attributes.node_type()
    }

    /// Returns `true` if this inode is not a directory.
    pub fn is_file(&self) -> bool {
        self.node_type() != NodeType::Directory
    }

    /// Returns `true` if this inode wraps a directory node.
    pub fn is_dir(&self) -> bool {
        self.node_type() == NodeType::Directory
    }

    pub(crate) fn open_file_operations(&self) -> &Arc<dyn FileOperations> {
        &self.file_operations
    }

    /// Opens this already-resolved inode into an existing open-file builder.
    ///
    /// This is the path-based delegation hook used by the bare `/dev/ptmx`
    /// character node: after resolving the opener's `/dev/pts/ptmx` to a
    /// devpts instance, the fallback multiplexer forwards the open to that
    /// instance's inode so the pair is published in the right filesystem
    /// (Linux `devpts_acquire()` semantics). Permission checks belong to the
    /// caller's original open path, not this resolved-inode forward.
    pub fn open_file(&self, file: &mut VfsFileBuilder) -> VfsResult<()> {
        self.file_operations.clone().open(self, file)
    }

    pub(crate) fn magic_link(&self) -> Option<Arc<dyn crate::MagicLinkOps>> {
        self.file_operations.clone().magic_link()
    }

    fn require_directory_operations(&self) -> VfsResult<&dyn InodeDirOperations> {
        self.inode_operations
            .as_ref()
            .directory_operations()
            .ok_or(VfsError::NotADirectory)
    }

    fn require_symlink_operations(&self) -> VfsResult<&dyn InodeSymlinkOperations> {
        self.inode_operations
            .as_ref()
            .symlink_operations()
            .ok_or(VfsError::InvalidData)
    }

    pub(crate) fn supports_directory_operations(&self) -> bool {
        self.inode_operations
            .as_ref()
            .directory_operations()
            .is_some()
    }

    pub(crate) fn supports_symlink_operations(&self) -> bool {
        self.inode_operations
            .as_ref()
            .symlink_operations()
            .is_some()
    }

    pub(crate) fn create_with_mode(
        &self,
        dentry: &Dentry,
        mode: Umode,
        exclusive: bool,
        cred: &Cred,
    ) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?.create(
            &MountIdmap,
            self,
            &dentry,
            mode,
            exclusive,
            cred,
        )
    }

    /// Applies the VFS SGID, umask, permission-mask, and node-type policy.
    pub(crate) fn prepare_create_mode(
        &self,
        mode: Umode,
        umask: NodePermission,
        allowed_permission: NodePermission,
        node_type: NodeType,
        cred: &Cred,
    ) -> Umode {
        let (parent_permission, parent_gid) = self.attributes.creation_mode_context();
        let mut permission = mode.permission();
        // Linux `mode_strip_sgid()` reaches the credential check only for a
        // non-directory SGID+group-executable mode below an SGID directory.
        let parent_ns = self
            .super_block()
            .map(|super_block| super_block.user_ns())
            .unwrap_or_else(|_| kcred::initial_user_namespace());
        let parent_metadata = self.metadata();
        let should_strip_set_gid = mode.node_type() != NodeType::Directory
            && permission.contains(NodePermission::SET_GID | NodePermission::GROUP_EXEC)
            && parent_permission.contains(NodePermission::SET_GID)
            && !cred.in_group(parent_gid)
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &parent_ns,
                &parent_metadata,
                kcred::CAP_FSETID,
            );
        if should_strip_set_gid {
            permission.remove(NodePermission::SET_GID);
        }
        permission.remove(umask);
        permission &= allowed_permission;
        Umode::new(node_type, permission)
    }

    pub(crate) fn lookup_child(&self, dentry: &Dentry) -> VfsResult<Option<Dentry>> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?
            .lookup(self, &dentry, InodeLookupFlags::empty())
    }

    /// Create a directory child below this directory inode.
    pub(crate) fn mkdir(&self, dentry: &Dentry, mode: Umode, cred: &Cred) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?
            .mkdir(&MountIdmap, self, &dentry, mode, cred)
    }

    pub(crate) fn mknod_with_mode(
        &self,
        dentry: &Dentry,
        mode: Umode,
        device: DeviceId,
        cred: &Cred,
    ) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?
            .mknod(&MountIdmap, self, &dentry, mode, device, cred)
    }

    /// Create a symbolic link below this directory inode.
    pub(crate) fn symlink(&self, dentry: &Dentry, target: &str, cred: &Cred) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?
            .symlink(&MountIdmap, self, &dentry, target, cred)
    }

    /// Link `source` below this directory inode.
    pub(crate) fn link(&self, dentry: &Dentry, source: &Dentry) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?
            .link(source, self, &dentry)
    }

    /// Unlink a child below this directory inode.
    pub(crate) fn unlink(&self, dentry: &Dentry) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?.unlink(self, &dentry)
    }

    /// Remove a directory child below this directory inode.
    pub(crate) fn rmdir(&self, dentry: &Dentry) -> VfsResult<()> {
        let dentry = dentry.lock_location();
        self.require_directory_operations()?.rmdir(self, &dentry)
    }

    /// Rename a child from this directory inode to another directory inode.
    pub(crate) fn rename(
        &self,
        old_dentry: &Dentry,
        new_dir: &VfsInode,
        new_dentry: &Dentry,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        let old_dentry = old_dentry.lock_location();
        let new_dentry = new_dentry.lock_location();
        self.require_directory_operations()?.rename(
            &MountIdmap,
            self,
            &old_dentry,
            new_dir,
            &new_dentry,
            flags,
        )
    }

    /// Attempt to downcast the inode to a concrete node type.
    pub fn downcast<T: Any + Send + Sync>(&self) -> VfsResult<Arc<T>> {
        self.private_data
            .clone()
            .downcast()
            .map_err(|_| VfsError::InvalidInput)
    }

    /// Borrows the filesystem-private inode component.
    ///
    /// The returned reference is tied to this VFS inode, matching Linux's
    /// container-based lookup from `address_space::host` to the owning
    /// filesystem inode object without creating another owning reference.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] if the filesystem-private inode
    /// component is not of type `T`.
    pub fn private<T: Any + Send + Sync>(&self) -> VfsResult<&T> {
        self.private_data
            .as_ref()
            .downcast_ref::<T>()
            .ok_or(VfsError::InvalidInput)
    }

    /// Returns the live superblock that owns this inode identity.
    ///
    /// # Errors
    ///
    /// Returns `ESTALE` if this inode has not been attached to a superblock or
    /// the owning superblock has already been destroyed. A published hashed
    /// inode always has an owner; this error is for teardown or an unhashed
    /// inode used outside its owning VFS path.
    pub fn super_block(&self) -> VfsResult<Arc<SuperBlock>> {
        self.identity
            .super_block()
            .ok_or_else(|| VfsError::from(LinuxError::ESTALE))
    }

    /// Resolves the backing-device budget without duplicating it in the inode.
    pub(crate) fn readahead_pages(&self) -> usize {
        if self.node_type() == NodeType::BlockDevice {
            return block::lookup_block_device(self.rdev())
                .map_or(block::BackingDevInfo::DEFAULT_RA_PAGES, |device| {
                    device.disk().backing_dev_info().readahead_pages()
                });
        }
        self.super_block()
            .ok()
            .and_then(|sb| {
                sb.block_device()
                    .map(|device| device.disk().backing_dev_info().readahead_pages())
            })
            .unwrap_or(block::BackingDevInfo::DEFAULT_RA_PAGES)
    }

    /// Revokes mapped access, flushes and discards cached contents of a live inode.
    /// The caller excludes competing writers and holds no MM/completion lock.
    pub fn invalidate_cached_pages(&self) -> VfsResult<()> {
        self.mapping.invalidate_cached_pages()
    }

    pub(crate) fn address_space(&self) -> Arc<AddressSpace> {
        self.mapping.clone()
    }

    /// Borrows the mapping error channel while this inode keeps its owner alive.
    pub fn writeback_errors(&self) -> &crate::WritebackErrors {
        self.mapping.writeback_errors()
    }

    /// Read a dentry's symlink target as a string.
    pub fn read_link(&self, dentry: &Dentry) -> VfsResult<String> {
        if self.operation_flags() & IOP_CACHED_LINK != 0
            && let Some(link) = self.cached_link()
        {
            return Ok(link);
        }
        let mut done = crate::DelayedCall;
        self.require_symlink_operations()?
            .get_link(Some(dentry), self, &mut done)
    }

    fn evict_inode(&self) -> VfsResult<()> {
        if let Some(super_block) = self.identity.super_block() {
            super_block.evict_inode(self)
        } else {
            self.mapping.evict()
        }
    }

    /// Binds an initializing inode to its owner before cache publication.
    ///
    /// # Panics
    /// Panics if this identity already belongs to another superblock.
    pub(crate) fn bind_super_block(self: &Arc<Self>, super_block: &Arc<SuperBlock>) {
        if self.identity.super_block.get().is_some() {
            self.identity.bind_super_block(super_block);
            return;
        }
        self.identity.bind_super_block(super_block);
        super_block.register_inode(self);
    }

    pub(crate) fn add_dentry_alias(&self, dentry: &Dentry) -> bool {
        self.identity.add_alias(dentry, self.is_dir())
    }

    pub(crate) fn add_dentry_alias_or_existing(&self, dentry: &Dentry) -> Result<(), Dentry> {
        self.identity.add_alias_or_existing(dentry, self.is_dir())
    }

    pub(crate) fn directory_alias(&self) -> Option<Dentry> {
        if self.is_dir() {
            self.identity.directory_alias()
        } else {
            None
        }
    }

    /// Stores a prepared access timestamp without applying filesystem policy.
    pub fn set_accessed_at(&self, timestamp: SystemTime) -> SystemTime {
        self.attributes.set_accessed_at(timestamp)
    }

    /// Stores a prepared modification timestamp without applying filesystem policy.
    pub fn set_modified_at(&self, timestamp: SystemTime) -> SystemTime {
        self.attributes.set_modified_at(timestamp)
    }

    /// Stores a prepared change timestamp without applying filesystem policy.
    pub fn set_changed_at(&self, timestamp: SystemTime) -> SystemTime {
        self.attributes.set_changed_at(timestamp)
    }

    /// Sets the change timestamp to the current filesystem time.
    pub fn set_changed_at_to_now(&self) -> SystemTime {
        self.set_changed_at(self.current_time())
    }

    /// Returns the current wall-clock time, sampled once per kernel tick and
    /// truncated to this inode's filesystem capability.
    ///
    /// Repeated calls inside one tick return the same value, so callers can
    /// recognize an unchanged timestamp. The value is monotonic while the
    /// clock identity is unchanged; a backward clock update can step it down.
    pub fn current_time(&self) -> SystemTime {
        self.truncate_timestamp(ktime::realtime_coarse())
    }

    /// Truncates a timestamp to this inode's filesystem capability.
    pub fn truncate_timestamp(&self, timestamp: SystemTime) -> SystemTime {
        self.identity
            .super_block()
            .map_or(timestamp, |super_block| {
                super_block.truncate_timestamp(timestamp)
            })
    }

    /// Returns the resident access, modification, and status-change
    /// timestamps read under a single storage lock.
    pub fn times(&self) -> InodeTimes {
        self.attributes.times()
    }

    /// Sets the link count.
    pub fn set_link_count(&self, link_count: u64) {
        self.attributes.set_link_count(link_count);
    }

    /// Clears the link count.
    pub fn clear_link_count(&self) {
        self.set_link_count(0);
    }

    /// Increments the link count.
    pub fn increment_link_count(&self) {
        self.attributes.increment_link_count();
    }

    /// Decrements the link count.
    pub fn decrement_link_count(&self) {
        self.attributes.decrement_link_count();
    }

    /// Adds allocated bytes to block accounting.
    pub fn add_allocated_bytes(&self, bytes: u64) {
        self.attributes.add_allocated_bytes(bytes);
    }

    /// Subtracts allocated bytes from block accounting.
    pub fn subtract_allocated_bytes(&self, bytes: u64) {
        self.attributes.subtract_allocated_bytes(bytes);
    }

    /// Returns allocated bytes recorded by block accounting.
    pub fn allocated_bytes(&self) -> u64 {
        self.attributes.allocated_bytes()
    }

    /// Stores allocated bytes into block accounting.
    pub fn set_allocated_bytes(&self, bytes: u64) {
        self.attributes.set_allocated_bytes(bytes);
    }
}

fn inode_blkbits(block_size: u64) -> u8 {
    if block_size.is_power_of_two() {
        block_size.trailing_zeros() as u8
    } else {
        0
    }
}

impl fmt::Debug for VfsInode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VfsInode")
            .field("inode", &self.inode())
            .field("node_type", &self.node_type())
            .finish()
    }
}

impl Drop for VfsInode {
    fn drop(&mut self) {
        crate::diag::inode_drop();
        let cache = inode_cache();
        let cache_key = cache.begin_eviction(self);
        let result = self.evict_inode();
        if let Some(cache_key) = cache_key {
            cache.finish_eviction(self, &cache_key);
        }
        if let Err(err) = result {
            log::warn!("failed to evict inode {}: {err:?}", self.inode());
        }
        // Drop the cached SELinux label so an evicted inode's label does not
        // outlive it. No-op (one Acquire load) when no personality is installed.
        crate::security::note_selinux_label(self.inode(), None);
    }
}

enum CachedInodeState {
    New,
    Live(WeakVfsInode),
    Freeing(WeakVfsInode),
}

struct CachedInode {
    state: CachedInodeState,
    waiters: Arc<WaitQueue>,
}

impl CachedInode {
    fn new() -> Self {
        Self {
            state: CachedInodeState::New,
            waiters: Arc::new(WaitQueue::new()),
        }
    }
}

#[derive(Clone)]
struct InodeCacheKey {
    super_block: Weak<SuperBlock>,
    inode_number: u64,
}

impl InodeCacheKey {
    fn new(super_block: Weak<SuperBlock>, inode_number: u64) -> Self {
        Self {
            super_block,
            inode_number,
        }
    }

    fn from_super_block(super_block: &Arc<SuperBlock>, inode_number: u64) -> Self {
        Self::new(Arc::downgrade(super_block), inode_number)
    }
}

impl PartialEq for InodeCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.inode_number == other.inode_number
            && Weak::ptr_eq(&self.super_block, &other.super_block)
    }
}

impl Eq for InodeCacheKey {}

impl Hash for InodeCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.super_block.as_ptr().hash(state);
        self.inode_number.hash(state);
    }
}

/// VFS-wide cache for hashed inode identities, keyed by superblock and inode number.
///
/// New identities remain private until their filesystem-specific state is
/// initialized. Lookups wait while an inode is being initialized or freed,
/// matching Linux `I_NEW` and `I_FREEING` semantics. The live cache entry is a
/// weak reference, so dentry and open-file lifetimes still decide when final
/// eviction starts. Each key retains the superblock's `Weak` allocation
/// identity without keeping the superblock itself live or creating an ownership
/// cycle.
struct InodeCache {
    inodes: Mutex<HashMap<InodeCacheKey, CachedInode>>,
}

struct NewInodeReservation<'a> {
    cache: &'a InodeCache,
    key: InodeCacheKey,
    is_published: bool,
}

impl<'a> NewInodeReservation<'a> {
    fn new(cache: &'a InodeCache, key: InodeCacheKey) -> Self {
        Self {
            cache,
            key,
            is_published: false,
        }
    }

    fn publish(mut self, inode: &Arc<VfsInode>) {
        let mut inodes = self.cache.inodes.lock();
        let entry = inodes
            .get_mut(&self.key)
            .expect("an inode-cache reservation must retain its slot");
        assert!(
            matches!(entry.state, CachedInodeState::New),
            "an inode-cache reservation must remain I_NEW until publication"
        );
        entry.state = CachedInodeState::Live(Arc::downgrade(inode));
        let waiters = entry.waiters.clone();
        self.is_published = true;
        drop(inodes);
        waiters.notify_all(false);
    }
}

impl Drop for NewInodeReservation<'_> {
    fn drop(&mut self) {
        if self.is_published {
            return;
        }
        let mut inodes = self.cache.inodes.lock();
        let waiters = if matches!(
            inodes.get(&self.key),
            Some(entry) if matches!(entry.state, CachedInodeState::New)
        ) {
            inodes.remove(&self.key).map(|entry| entry.waiters)
        } else {
            None
        };
        drop(inodes);
        if let Some(waiters) = waiters {
            waiters.notify_all(false);
        }
    }
}

impl InodeCache {
    fn new() -> Self {
        Self {
            inodes: Mutex::default(),
        }
    }

    fn wait_for_transition(&self, key: &InodeCacheKey, waiters: &Arc<WaitQueue>) {
        waiters.wait_until(|| {
            let inodes = self.inodes.lock();
            match inodes.get(key) {
                None => true,
                Some(entry) if !Arc::ptr_eq(&entry.waiters, waiters) => true,
                Some(entry) => match &entry.state {
                    CachedInodeState::Live(inode) => inode.strong_count() != 0,
                    CachedInodeState::New | CachedInodeState::Freeing(_) => false,
                },
            }
        });
    }

    fn wait_for_evictions(&self, super_block: &SuperBlock) {
        loop {
            let pending = {
                let inodes = self.inodes.lock();
                inodes.iter().find_map(|(key, entry)| {
                    if !core::ptr::eq(key.super_block.as_ptr(), super_block) {
                        return None;
                    }
                    let is_freeing = match &entry.state {
                        CachedInodeState::Freeing(_) => true,
                        CachedInodeState::Live(inode) => inode.strong_count() == 0,
                        CachedInodeState::New => false,
                    };
                    is_freeing.then(|| (key.clone(), entry.waiters.clone()))
                })
            };
            let Some((key, waiters)) = pending else {
                return;
            };
            self.wait_for_transition(&key, &waiters);
        }
    }

    fn begin_eviction(&self, inode: &VfsInode) -> Option<InodeCacheKey> {
        let key = inode.identity.cache_key()?;
        let mut inodes = self.inodes.lock();
        let entry = inodes.get_mut(&key)?;
        let CachedInodeState::Live(cached) = &entry.state else {
            return None;
        };
        if !core::ptr::eq(cached.as_ptr(), inode) {
            return None;
        }
        let cached = cached.clone();
        entry.state = CachedInodeState::Freeing(cached);
        Some(key)
    }

    fn finish_eviction(&self, inode: &VfsInode, key: &InodeCacheKey) {
        let mut inodes = self.inodes.lock();
        let is_evicting_inode = matches!(
            inodes.get(key),
            Some(entry)
                if matches!(
                    &entry.state,
                    CachedInodeState::Freeing(cached)
                        if core::ptr::eq(cached.as_ptr(), inode)
                )
        );
        let waiters = is_evicting_inode
            .then(|| inodes.remove(key))
            .flatten()
            .map(|entry| entry.waiters);
        drop(inodes);
        if let Some(waiters) = waiters {
            waiters.notify_all(false);
        }
    }

    /// Looks up a live inode by inode number without loading it from disk.
    ///
    /// This method matches Linux `ilookup()`: it may sleep while the matching
    /// identity is being initialized or freed, retries after an unhashed
    /// identity, and returns `None` if no resident identity remains. Callers
    /// that must load an absent inode use [`Self::get_or_try_insert_with`].
    fn lookup(&self, super_block: &Arc<SuperBlock>, inode_number: u64) -> Option<Arc<VfsInode>> {
        let key = InodeCacheKey::from_super_block(super_block, inode_number);
        loop {
            let waiters = {
                let inodes = self.inodes.lock();
                match inodes.get(&key) {
                    None => return None,
                    Some(entry) => match &entry.state {
                        CachedInodeState::Live(inode) => match inode.upgrade() {
                            Some(inode) => return Some(inode),
                            None => entry.waiters.clone(),
                        },
                        CachedInodeState::New | CachedInodeState::Freeing(_) => {
                            entry.waiters.clone()
                        }
                    },
                }
            };
            self.wait_for_transition(&key, &waiters);
        }
    }

    /// Returns the live inode or fallibly initializes a new resident identity.
    ///
    /// Failed initialization removes the `I_NEW`-equivalent reservation and
    /// wakes waiters, allowing a later lookup to retry from disk.
    ///
    /// # Errors
    ///
    /// Returns the filesystem initializer's error without publishing an inode.
    ///
    /// # Panics
    ///
    /// Panics if the initializer violates the internal VFS contract by
    /// returning a different inode number.
    fn get_or_try_insert_with<E>(
        &self,
        super_block: &Arc<SuperBlock>,
        inode_number: u64,
        create_inode_fn: impl FnOnce() -> Result<Arc<VfsInode>, E>,
    ) -> Result<Arc<VfsInode>, E> {
        let key = InodeCacheKey::from_super_block(super_block, inode_number);
        loop {
            let waiters = {
                let mut inodes = self.inodes.lock();
                match inodes.get(&key) {
                    None => {
                        inodes.insert(key.clone(), CachedInode::new());
                        None
                    }
                    Some(entry) => match &entry.state {
                        CachedInodeState::Live(inode) => match inode.upgrade() {
                            Some(inode) => return Ok(inode),
                            None => Some(entry.waiters.clone()),
                        },
                        CachedInodeState::New | CachedInodeState::Freeing(_) => {
                            Some(entry.waiters.clone())
                        }
                    },
                }
            };
            let Some(waiters) = waiters else {
                break;
            };
            self.wait_for_transition(&key, &waiters);
        }

        let reservation = NewInodeReservation::new(self, key);

        let new_inode = create_inode_fn()?;
        assert_eq!(
            new_inode.inode(),
            inode_number,
            "an inode-cache initializer must return the reserved inode number"
        );
        reservation.publish(&new_inode);
        Ok(new_inode)
    }
}

fn inode_cache() -> &'static InodeCache {
    Lazy::force(&INODE_CACHE)
}

pub(crate) fn wait_for_inode_evictions(super_block: &SuperBlock) {
    inode_cache().wait_for_evictions(super_block);
}

pub(crate) fn lookup_inode(
    super_block: &Arc<SuperBlock>,
    inode_number: u64,
) -> Option<Arc<VfsInode>> {
    inode_cache().lookup(super_block, inode_number)
}

pub(crate) fn get_or_try_init_inode<E>(
    super_block: &Arc<SuperBlock>,
    inode_number: u64,
    init_inode_fn: impl FnOnce() -> Result<Arc<VfsInode>, E>,
) -> Result<Arc<VfsInode>, E> {
    inode_cache().get_or_try_insert_with(super_block, inode_number, || {
        let inode = init_inode_fn()?;
        inode.bind_super_block(super_block);
        Ok(inode)
    })
}

unittest::path_mod_test!(tests, "../../ut-tests/node_inode.rs");

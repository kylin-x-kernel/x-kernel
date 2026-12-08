// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Superblock state and filesystem statistics.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicU32, Ordering},
};

use hashbrown::HashMap;
use kalloc_types::KBox;
use klazy::{Lazy, Once};
use ktask::WaitQueue;
use ktime_types::{SystemTime, TimestampLimits};

use crate::{
    Dentry, DentryKey, DentryOperations, FileSystemType, Filename, FsContext, FsContextPurpose,
    LookupFlags, LookupIntent, MountFlags, Mutex, MutexGuard, NodeType, Path, RwLock,
    RwLockReadGuard, VfsError, VfsInode, VfsResult, WritebackControl, node,
};

/// Compares an extant superblock's read-only state with a mount request the
/// way Linux `get_tree_bdev()` does: a block-device superblock refuses EITHER
/// direction of change (`(fc->sb_flags ^ s->s_flags) & SB_RDONLY` -> EBUSY,
/// fs/super.c). Only block-backed superblocks get this check: Linux's
/// nodev/keyed reuse reaches `sget_fc()`'s `share_extant_sb` label, which
/// takes the extant superblock without comparing `SB_RDONLY` - read-only is
/// carried by the mount's own flag there, while the superblock's flag keeps
/// writes out either way. (`share_extant_sb` is Linux's symbol, not this
/// crate's.)
fn bdev_readonly_mismatch(current: SuperBlockFlags, requested: SuperBlockFlags) -> bool {
    (current ^ requested).contains(SuperBlockFlags::RDONLY)
}

pub(crate) fn validate_block_device_flags(
    block_device: &block::BlockDevice,
    flags: SuperBlockFlags,
) -> VfsResult<()> {
    if block_device.is_read_only() && !flags.contains(SuperBlockFlags::RDONLY) {
        return Err(VfsError::PermissionDenied);
    }
    Ok(())
}

/// Constructs a device-less superblock from a filesystem context.
pub fn get_tree_nodev(
    context: &FsContext<'_>,
    fill_super: impl FnOnce(&'static FileSystemType, SuperBlockFlags) -> VfsResult<Arc<SuperBlock>>,
) -> VfsResult<Arc<SuperBlock>> {
    fill_super(context.fs_type(), context.sb_flags())
}

/// Constructs a block-backed superblock from a filesystem context.
///
/// This is the VFS counterpart of Linux `get_tree_bdev()`: it resolves
/// `fc->source`, validates the resulting block-special inode and mount policy,
/// obtains the canonical `BlockDevice` from the block core, and invokes the
/// filesystem's fill operation only for a newly reserved identity. Existing
/// instances are reused by canonical filesystem type and block device,
/// corresponding to Linux `sget_dev()`. The one-shot closure may capture parsed
/// mount state without exposing filesystem-specific options to the generic VFS.
pub fn get_tree_bdev<F>(
    context: &FsContext<'_>,
    lookup_root: &Path,
    lookup_pwd: &Path,
    fill_super: F,
) -> VfsResult<Arc<SuperBlock>>
where
    F: FnOnce(&Arc<SuperBlock>) -> VfsResult<()>,
{
    let source = context
        .source()
        .filter(|source| !source.is_empty())
        .ok_or(VfsError::InvalidInput)?;
    let path = Filename::new(source).lookup_at(
        lookup_root,
        lookup_pwd,
        LookupIntent::Open,
        LookupFlags::follow(),
        context.cred(),
    )?;
    if path.inode().node_type() != NodeType::BlockDevice {
        return Err(VfsError::from(kerrno::LinuxError::ENOTBLK));
    }
    if path.mount().flags().contains(MountFlags::NODEV) {
        return Err(VfsError::PermissionDenied);
    }

    let device_number = path.inode().rdev();
    if device_number == crate::DeviceId::default() {
        return Err(VfsError::from(kerrno::LinuxError::ENXIO));
    }
    let device = block::lookup_block_device(device_number)
        .ok_or_else(|| VfsError::from(kerrno::LinuxError::ENXIO))?;
    super_block_registry().get_or_try_init_bdev(
        context.fs_type(),
        device,
        context.sb_flags(),
        fill_super,
    )
}

static SUPER_BLOCK_REGISTRY: Lazy<SuperBlockRegistry> = Lazy::new(SuperBlockRegistry::new);

/// Returns the VFS-wide superblock registry.
pub fn super_block_registry() -> &'static SuperBlockRegistry {
    Lazy::force(&SUPER_BLOCK_REGISTRY)
}

/// Synchronizes all live superblocks known to the VFS.
pub fn sync_filesystems() -> VfsResult<()> {
    super_block_registry().sync_filesystems()
}

#[derive(Debug, Default)]
struct SuperBlockSet {
    super_blocks: Vec<Weak<SuperBlock>>,
}

impl SuperBlockSet {
    fn register(&mut self, super_block: &Arc<SuperBlock>) {
        self.super_blocks.push(Arc::downgrade(super_block));
    }

    fn lookup_bdev(
        &mut self,
        file_system_type: &'static FileSystemType,
        block_device: &Arc<block::BlockDevice>,
        live_refs: &mut Vec<Arc<SuperBlock>>,
    ) -> Option<Arc<SuperBlock>> {
        let mut matching = None;
        self.super_blocks
            .retain(|registered| match registered.upgrade() {
                Some(super_block) => {
                    if matching.is_none()
                        && core::ptr::eq(super_block.file_system_type(), file_system_type)
                        && super_block.block_device().is_some_and(|registered_device| {
                            Arc::ptr_eq(registered_device, block_device)
                        })
                    {
                        matching = Some(super_block.clone());
                    }
                    // A temporary Weak upgrade can become the final owner.
                    // Defer its drop so driver release cannot reenter this lock.
                    live_refs.push(super_block);
                    true
                }
                None => false,
            });
        matching
    }

    fn unregister(&mut self, super_block: &SuperBlock) {
        if let Some(index) = self
            .super_blocks
            .iter()
            .position(|registered| core::ptr::eq(registered.as_ptr(), super_block))
        {
            self.super_blocks.swap_remove(index);
        }
    }

    fn live_super_blocks(&mut self) -> Vec<Arc<SuperBlock>> {
        let mut live = Vec::new();
        self.super_blocks
            .retain(|super_block| match super_block.upgrade() {
                Some(super_block) => {
                    live.push(super_block);
                    true
                }
                None => false,
            });
        live
    }
}

/// VFS-wide owner for live superblocks.
#[derive(Debug, Default)]
pub struct SuperBlockRegistry {
    super_blocks: Mutex<SuperBlockSet>,
}

impl SuperBlockRegistry {
    fn new() -> Self {
        Self::default()
    }

    fn register(&self, super_block: &Arc<SuperBlock>) {
        self.super_blocks.lock().register(super_block);
    }

    fn get_or_try_init_bdev<F>(
        &self,
        file_system_type: &'static FileSystemType,
        block_device: Arc<block::BlockDevice>,
        flags: SuperBlockFlags,
        fill_super: F,
    ) -> VfsResult<Arc<SuperBlock>>
    where
        F: FnOnce(&Arc<SuperBlock>) -> VfsResult<()>,
    {
        let mut fill_super = Some(fill_super);
        loop {
            let mut live_refs = Vec::new();
            let (super_block, is_new) = {
                let mut super_blocks = self.super_blocks.lock();
                match super_blocks.lookup_bdev(file_system_type, &block_device, &mut live_refs) {
                    Some(super_block) => (super_block, false),
                    None => {
                        let candidate = SuperBlock::allocate(
                            file_system_type,
                            Some(block_device.clone()),
                            flags,
                        );
                        super_blocks.register(&candidate);
                        (candidate, true)
                    }
                }
            };
            drop(live_refs);
            if is_new {
                let fill_super = fill_super
                    .take()
                    .expect("a fill callback is consumed only by a new superblock");
                let initialize = || -> VfsResult<()> {
                    let mut mode = block::BlockOpenMode::READ | block::BlockOpenMode::EXCLUSIVE;
                    mode.set(
                        block::BlockOpenMode::WRITE,
                        !flags.contains(SuperBlockFlags::RDONLY),
                    );
                    let claim = block_device.open(mode, Some(super_block.clone()))?;
                    super_block.block_device_claim.call_once(|| claim);
                    validate_block_device_flags(&block_device, flags)?;
                    fill_super(&super_block)
                };
                match initialize() {
                    Ok(()) => super_block.finish_initialization(),
                    Err(error) => {
                        super_block.release_block_device();
                        {
                            let mut super_blocks = self.super_blocks.lock();
                            super_block.fail_initialization();
                            super_blocks.unregister(&super_block);
                        }
                        super_block.lifecycle_waiters.notify_all(false);
                        return Err(error);
                    }
                }
                return Ok(super_block);
            }

            if !super_block.wait_until_available_or_dead() {
                continue;
            }
            if bdev_readonly_mismatch(super_block.flags(), flags) {
                return Err(VfsError::ResourceBusy);
            }
            return Ok(super_block);
        }
    }

    /// Returns a snapshot of live superblocks and prunes dropped ones.
    pub fn live_super_blocks(&self) -> Vec<Arc<SuperBlock>> {
        self.super_blocks.lock().live_super_blocks()
    }

    /// Synchronizes all live superblocks.
    pub fn sync_filesystems(&self) -> VfsResult<()> {
        for super_block in self.live_super_blocks() {
            super_block.sync_fs()?;
        }
        Ok(())
    }
}

/// Superblock-wide filesystem operations.
///
/// A superblock owns one mounted filesystem instance and the state shared by
/// all inodes in that instance. This boundary must not contain per-open-file
/// state.
pub trait SuperBlockOperations: Send + Sync + 'static {
    /// Returns quota control methods when the filesystem implements quotas.
    fn quota_operations(&self) -> Option<&dyn crate::QuotaOperations> {
        None
    }

    /// Formats filesystem-specific mount options, each with a leading comma.
    fn show_options(&self, _super_block: &SuperBlock) -> alloc::string::String {
        alloc::string::String::new()
    }

    /// Returns filesystem statistics.
    fn statfs(&self, super_block: &SuperBlock, dentry: &Dentry) -> VfsResult<StatFs>;

    /// Returns the timestamp representation supported by this filesystem.
    ///
    /// The default matches Linux `alloc_super()`: full signed 64-bit seconds
    /// at whole-second precision. Filesystems with a different on-disk or
    /// protocol representation should override this during `fill_super()`.
    fn timestamp_limits(&self, _super_block: &SuperBlock) -> TimestampLimits {
        TimestampLimits::default()
    }

    /// Writes back superblock-owned dirty state.
    ///
    /// [`SuperBlock::sync_fs`] calls this hook only after writing back dirty
    /// page-cache state for all live inodes registered on the superblock and
    /// after giving the filesystem a chance to write inode-owned metadata.
    /// Filesystems should use this hook for superblock-wide metadata, journal
    /// checkpoint, and device flush work rather than for discovering ordinary
    /// dirty file data.
    fn sync_fs(&self, _super_block: &SuperBlock) -> VfsResult<()> {
        Ok(())
    }

    /// Releases filesystem-wide resources after final inode writeback and eviction.
    ///
    /// Runs under final mount shutdown exclusion in sleepable task context.
    /// Filesystems must drop inode references outside their own mutation locks.
    /// The default has no filesystem resources to release.
    fn put_super(&self, _super_block: &SuperBlock) -> VfsResult<()> {
        Ok(())
    }

    /// Writes back filesystem-owned metadata for one inode.
    fn write_inode(&self, _inode: &VfsInode, _control: &mut WritebackControl) -> VfsResult<()> {
        Ok(())
    }

    /// Releases filesystem-owned inode state during final inode teardown.
    ///
    /// KVFS calls this after the hashed inode identity enters its freeing state
    /// and before removing that identity from the inode cache, corresponding to
    /// Linux `I_FREEING` around `super_operations::evict_inode`. Implementations
    /// must not reacquire the same `(superblock, inode number)` identity because
    /// lookup waits for this callback to finish. They may load unrelated inode
    /// identities provided that doing so cannot form a cyclic eviction dependency.
    /// This callback may sleep and perform I/O.
    ///
    /// The default drops the inode page cache without treating final teardown
    /// as ordinary writeback.
    fn evict_inode(&self, inode: &VfsInode) -> VfsResult<()> {
        default_evict_inode(inode)
    }
}

/// Releases the VFS-owned state for an inode with no filesystem-specific
/// teardown requirements.
pub fn default_evict_inode(inode: &VfsInode) -> VfsResult<()> {
    inode.address_space().truncate_final()
}

/// Large-file page-cache limit for 64-bit VFS offsets.
pub const MAX_LFS_FILESIZE: u64 = i64::MAX as u64;

bitflags::bitflags! {
    /// VFS superblock flags corresponding to Linux `super_block::s_flags`.
    ///
    /// Per-mount policy belongs to [`crate::MountFlags`] instead. In
    /// particular, `RELATIME` is a mount flag rather than a superblock flag.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct SuperBlockFlags: u32 {
        /// Filesystem is read-only.
        const RDONLY = 1 << 0;
        /// Do not update access times.
        const NOATIME = 1 << 10;
        /// Do not update directory access times.
        const NODIRATIME = 1 << 11;
    }
}

/// Atomic storage that preserves [`SuperBlockFlags`] as the semantic interface.
///
/// A private bit grants the active reconfiguration permission to accept changes.
/// Read-only notification revokes it in the same atomic update as setting RDONLY.
/// Relaxed ordering suffices: this word does not publish filesystem state.
#[derive(Debug)]
struct AtomicSuperBlockFlags(AtomicU32);

const SUPERBLOCK_RECONFIGURE_ALLOWED: u32 = 1 << 31;
const _: () = assert!(SuperBlockFlags::all().bits() & SUPERBLOCK_RECONFIGURE_ALLOWED == 0);

/// The umount write lock permits exactly one flag reconfiguration at a time.
pub(crate) struct SuperBlockFlagUpdate<'a> {
    flags: &'a AtomicSuperBlockFlags,
    initial: SuperBlockFlags,
}

impl AtomicSuperBlockFlags {
    fn new(flags: SuperBlockFlags) -> Self {
        Self(AtomicU32::new(
            flags.bits() & !SUPERBLOCK_RECONFIGURE_ALLOWED,
        ))
    }

    fn load(&self) -> SuperBlockFlags {
        SuperBlockFlags::from_bits_truncate(self.0.load(Ordering::Relaxed))
    }

    fn mark_read_only(&self) {
        let _ = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                // Revoke even if RDONLY was already set: a writable remount may
                // have validated a healthy read-only filesystem before this event.
                Some((current | SuperBlockFlags::RDONLY.bits()) & !SUPERBLOCK_RECONFIGURE_ALLOWED)
            });
    }

    fn begin_reconfigure(&self) -> SuperBlockFlagUpdate<'_> {
        let previous = self
            .0
            .fetch_or(SUPERBLOCK_RECONFIGURE_ALLOWED, Ordering::Relaxed);
        SuperBlockFlagUpdate {
            flags: self,
            initial: SuperBlockFlags::from_bits_truncate(previous),
        }
    }
}

impl SuperBlockFlagUpdate<'_> {
    pub(crate) fn commit(
        &self,
        flags: SuperBlockFlags,
        apply: impl FnOnce() -> VfsResult<()>,
    ) -> VfsResult<()> {
        // Acceptance precedes filesystem side effects. Notifications after
        // this point remain effective, but cannot turn an applied remount into
        // a failed syscall. No flags change if the filesystem application fails.
        self.flags
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                if current & SUPERBLOCK_RECONFIGURE_ALLOWED == 0
                    && !flags.contains(SuperBlockFlags::RDONLY)
                {
                    None
                } else {
                    Some(current)
                }
            })
            .map_err(|_| VfsError::ReadOnlyFilesystem)?;
        apply()?;
        let _ = self
            .flags
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                let mut published = flags;
                if current & SUPERBLOCK_RECONFIGURE_ALLOWED == 0 {
                    published.insert(SuperBlockFlags::RDONLY);
                }
                Some(published.bits() & !SUPERBLOCK_RECONFIGURE_ALLOWED)
            });
        Ok(())
    }
}

impl Drop for SuperBlockFlagUpdate<'_> {
    fn drop(&mut self) {
        self.flags
            .0
            .fetch_and(!SUPERBLOCK_RECONFIGURE_ALLOWED, Ordering::Relaxed);
    }
}

bitflags::bitflags! {
    /// User-visible `statfs(2)` `f_flags` (`ST_*`) bits.
    ///
    /// This is an ABI output type. It must not be used to configure
    /// superblock or mount state; VFS derives it from [`SuperBlockFlags`] and
    /// [`crate::MountFlags`] when exporting `statfs`.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct StatFsFlags: u32 {
        /// Filesystem is read-only.
        const RDONLY = 0x1;
        /// Ignore set-user-ID and set-group-ID bits.
        const NOSUID = 0x2;
        /// Disallow access to device special files.
        const NODEV = 0x4;
        /// Disallow program execution.
        const NOEXEC = 0x8;
        /// `f_flags` support is implemented.
        const VALID = 0x20;
        /// Do not update file access times.
        const NOATIME = 0x400;
        /// Do not update directory access times.
        const NODIRATIME = 0x800;
        /// Update access time relative to mtime/ctime.
        const RELATIME = 0x1000;
        /// Do not follow symlinks.
        const NOSYMFOLLOW = 0x2000;
    }
}

/// Filesystem statistics returned by [`SuperBlockOperations::statfs`].
///
/// VFS derives user-visible `statfs(2)` flags from the containing mount and
/// superblock after obtaining these filesystem-owned values.
pub struct StatFs {
    /// Filesystem type identifier.
    pub fs_type: u32,
    /// Fundamental block size (bytes).
    pub block_size: u32,
    /// Total data blocks in the filesystem.
    pub blocks: u64,
    /// Free blocks in the filesystem.
    pub blocks_free: u64,
    /// Blocks available to unprivileged users.
    pub blocks_available: u64,

    /// Total file count.
    pub file_count: u64,
    /// Free file count.
    pub free_file_count: u64,

    /// Maximum filename length.
    pub name_length: u32,
    /// Fragment size (bytes).
    pub fragment_size: u32,
}

#[derive(Debug)]
enum SuperBlockLifecycle {
    Nascent,
    Available { active_mounts: usize },
    Dying,
    Dead,
}

impl SuperBlockLifecycle {
    fn try_acquire_mount(&mut self) -> bool {
        let Self::Available { active_mounts } = self else {
            return false;
        };
        *active_mounts = active_mounts
            .checked_add(1)
            .expect("active mount count must not overflow");
        true
    }

    fn release_unless_last(&mut self) -> bool {
        #[expect(
            clippy::panic,
            reason = "CG-021-no-panic-on-reachable-failure: Each release pairs with a successful \
                      try_acquire_mount, which succeeds only in Available and keeps the state \
                      there until the last release"
        )]
        let Self::Available { active_mounts } = self else {
            panic!("every active mount release must match an acquisition");
        };
        match *active_mounts {
            #[expect(
                clippy::panic,
                reason = "CG-021-no-panic-on-reachable-failure: Each release pairs with a \
                          successful try_acquire_mount, so an Available state being released \
                          holds at least one active mount"
            )]
            0 => panic!("every active mount release must match an acquisition"),
            1 => true,
            _ => {
                *active_mounts -= 1;
                false
            }
        }
    }

    fn begin_shutdown(&mut self) -> bool {
        if !self.release_unless_last() {
            return false;
        }
        *self = Self::Dying;
        true
    }

    fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    fn is_initializing_or_dying(&self) -> bool {
        matches!(self, Self::Nascent | Self::Dying)
    }
}

/// VFS superblock object.
///
/// A superblock owns one filesystem instance and the live inode set attached to
/// that instance. Inodes own their address spaces; superblock-wide writeback
/// reaches page cache state through those inodes, matching Linux's
/// `super_block` -> `inode` -> `address_space` layering. It also retains hashed
/// dentries until namespace eviction, matching Linux dcache lifetime semantics.
/// Cross-directory rename also uses the superblock's topology mutex,
/// corresponding to Linux `s_vfs_rename_mutex`; same-directory rename does not
/// take that mutex.
pub struct SuperBlock {
    /// Canonical filesystem type corresponding to Linux `s_type`.
    file_system_type: &'static FileSystemType,
    /// Canonical identity (`s_bdev`), reserved before driver open so concurrent
    /// mounts wait on the same nascent superblock without a registry-held callback.
    block_device: Option<Arc<block::BlockDevice>>,
    /// Open lifetime (`s_bdev_file`), installed after reservation and closed at
    /// logical shutdown even if dead superblock references remain.
    block_device_claim: Once<Arc<block::BlockDeviceClaim>>,
    /// Shared filesystem operation table corresponding to Linux `s_op`.
    ops: Once<&'static dyn SuperBlockOperations>,
    /// Default dentry operation table corresponding to Linux `s_d_op`.
    default_dentry_operations: Once<&'static dyn DentryOperations>,
    /// Filesystem magic corresponding to Linux `s_magic`.
    magic: Once<u32>,
    /// Filesystem-private mount state corresponding to Linux `s_fs_info`.
    private: Once<KBox<dyn Any + Send + Sync>>,
    root: Once<Dentry>,
    /// VFS-wide state corresponding to Linux `super_block::s_flags`.
    flags: AtomicSuperBlockFlags,
    /// Active mount references and shutdown state, corresponding to Linux
    /// `super_block::s_active` together with `SB_DYING` and `SB_DEAD`.
    lifecycle: Mutex<SuperBlockLifecycle>,
    /// Excludes write admission during reconfiguration and final shutdown.
    umount_lock: RwLock<()>,
    /// Owner user namespace corresponding to Linux `s_user_ns`: the user
    /// namespace of the process that performed the mount. Permission checks
    /// for inode ownership, `chown`, and identical-UID exemptions must
    /// evaluate IDs against this namespace, not against the caller's.
    user_ns: Once<alloc::sync::Arc<kcred::UserNamespace>>,
    /// Wakes `sget_dev` callers after nascent initialization or final shutdown.
    lifecycle_waiters: WaitQueue,
    dentry_cache: Mutex<HashMap<DentryKey, Dentry>>,
    block_size: Once<u64>,
    max_file_size: Once<u64>,
    timestamp_limits: Once<TimestampLimits>,
    rename_mutex: Mutex<()>,
    inodes: Mutex<Vec<Weak<VfsInode>>>,
    quota_info: Mutex<kquota::QuotaInfo<Arc<VfsInode>>>,
    writeback_errors: crate::WritebackErrors,
}

impl SuperBlock {
    /// Runs quota control with shutdown and reconfiguration excluded.
    ///
    /// Enabling and disabling quotas require exclusive admission. Other
    /// commands share admission with ordinary filesystem operations. Unsupported
    /// filesystems report ENOSYS before checking their quota class.
    pub fn quota_control<R>(
        &self,
        kind: kquota::QuotaType,
        is_exclusive: bool,
        control: impl FnOnce(&dyn crate::QuotaOperations) -> kerrno::KResult<R>,
    ) -> kerrno::KResult<R> {
        let run = || {
            if !self.lifecycle.lock().is_available() {
                return Err(kerrno::LinuxError::ENODEV.into());
            }
            let ops = self
                .ops()
                .quota_operations()
                .ok_or(kerrno::LinuxError::ENOSYS)?;
            if ops.supported_types(self) & (1 << kind as u8) == 0 {
                return Err(kerrno::LinuxError::EINVAL.into());
            }
            control(ops)
        };
        if is_exclusive {
            let _guard = self.umount_lock.write();
            run()
        } else {
            let _guard = self.umount_lock.read();
            run()
        }
    }

    /// Flushes data while exclusive quota lifecycle admission is held.
    ///
    /// Only quota lifecycle callbacks may use this method; acquiring shared
    /// shutdown admission again would deadlock with their exclusive admission.
    pub fn sync_for_quota(&self) -> VfsResult<()> {
        self.sync_fs_locked()
    }

    /// Locks the filesystem's canonical quota state.
    ///
    /// The guard may span quota-file I/O in task context. Callers must hold
    /// no spin/IRQ-disable/preemption-disable guard, and backing-file I/O must
    /// not reenter quota accounting or reacquire a caller-held filesystem lock.
    pub fn quota_info(&self) -> MutexGuard<'_, kquota::QuotaInfo<Arc<VfsInode>>> {
        self.quota_info.lock()
    }

    /// Filesystem-wide error generations observed independently by syncfs callers.
    pub const fn writeback_errors(&self) -> &crate::WritebackErrors {
        &self.writeback_errors
    }

    /// Returns the owning user namespace (Linux `s_user_ns`).
    ///
    /// Falls back to the initial namespace for superblocks published before
    /// the mount path installed the owner — an identity that matches the
    /// historical behavior of every in-tree filesystem mount.
    pub fn user_ns(&self) -> alloc::sync::Arc<kcred::UserNamespace> {
        self.user_ns
            .get()
            .cloned()
            .unwrap_or_else(kcred::initial_user_namespace)
    }

    /// Installs the owning user namespace exactly once, at mount time.
    ///
    /// Later mounts of an already-published superblock must not steal
    /// ownership: Linux derives `s_user_ns` from the first mount that created
    /// the superblock, and reconfiguration cannot change it.
    pub fn init_user_ns(&self, user_ns: alloc::sync::Arc<kcred::UserNamespace>) {
        self.user_ns.call_once(|| user_ns);
    }

    /// Returns whether any mount currently holds this superblock.
    pub fn has_active_mounts(&self) -> bool {
        matches!(
            *self.lifecycle.lock(),
            SuperBlockLifecycle::Available { active_mounts } if active_mounts > 0
        )
    }

    /// Returns the filesystem type name.
    pub const fn name(&self) -> &'static str {
        self.file_system_type.name()
    }

    /// Formats the filesystem-specific options currently in effect.
    pub fn show_options(&self) -> alloc::string::String {
        self.ops().show_options(self)
    }

    /// Returns the canonical filesystem type that constructed this superblock.
    pub const fn file_system_type(&self) -> &'static FileSystemType {
        self.file_system_type
    }

    /// Returns the canonical block device backing this superblock, if any.
    pub fn block_device(&self) -> Option<&Arc<block::BlockDevice>> {
        self.block_device.as_ref()
    }

    /// Returns the root dentry for this superblock.
    pub fn root_dir(&self) -> Dentry {
        self.root
            .get()
            .expect("a published superblock must have a root dentry")
            .clone()
    }

    /// Returns filesystem statistics for the root of this superblock.
    pub fn stat(&self) -> VfsResult<StatFs> {
        self.stat_dentry(&self.root_dir())
    }

    /// Returns filesystem statistics for a dentry on this superblock.
    pub fn stat_dentry(&self, dentry: &Dentry) -> VfsResult<StatFs> {
        self.ops().statfs(self, dentry)
    }

    /// Returns whether this superblock is read-only without issuing `statfs`.
    pub fn is_readonly(&self) -> bool {
        self.flags().contains(SuperBlockFlags::RDONLY)
    }

    /// Returns VFS superblock flags without issuing `statfs`.
    pub fn flags(&self) -> SuperBlockFlags {
        self.flags.load()
    }

    /// Rejects further VFS mutations after an unrecoverable filesystem failure.
    ///
    /// Preserves other flags and does not flush dirty state. The filesystem
    /// must prevent further internal writes, handle its failed transactions,
    /// and reject writable reconfiguration while the failure persists.
    pub fn mark_read_only(&self) {
        self.flags.mark_read_only();
    }

    /// Returns whether the superblock has finished initializing and has not
    /// started dying — a cached instance must not be handed out for a new
    /// mount while it is shutting down, or the mount retry loop can keep
    /// re-selecting the same unusable instance.
    pub fn is_available(&self) -> bool {
        self.lifecycle.lock().is_available()
    }

    /// Creates a superblock and initializes its root after allocation.
    ///
    /// The initializer receives the nascent superblock so the root inode can be
    /// obtained through [`Self::get_or_init_inode`]. The superblock is published
    /// to the global registry only after the initializer returns its root.
    pub fn new(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Dentry,
    ) -> Arc<Self> {
        Self::new_with_flags(
            file_system_type,
            ops,
            SuperBlockFlags::empty(),
            init_root_fn,
        )
    }

    /// Creates a superblock with initial VFS-wide flags and then initializes its root.
    pub fn new_with_flags(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        flags: SuperBlockFlags,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Dentry,
    ) -> Arc<Self> {
        match Self::try_new_with_flags(file_system_type, ops, flags, |super_block| {
            Ok::<_, core::convert::Infallible>(init_root_fn(super_block))
        }) {
            Ok(super_block) => super_block,
            Err(error) => match error {},
        }
    }

    /// Creates a superblock with a shared default dentry operation table.
    ///
    /// Dentries allocated on this superblock inherit `dentry_operations`,
    /// corresponding to Linux `set_default_d_op()` assigning `s_d_op` during
    /// `fill_super()`.
    pub fn new_with_dentry_operations(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        dentry_operations: &'static dyn DentryOperations,
        magic: u32,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Dentry,
    ) -> Arc<Self> {
        let super_block = Self::allocate(file_system_type, None, SuperBlockFlags::empty());
        super_block.magic.call_once(|| magic);
        match super_block.initialize_inner(
            ops,
            Some(dentry_operations),
            None,
            block_size,
            max_file_size,
            |super_block| Ok::<_, core::convert::Infallible>(init_root_fn(super_block)),
        ) {
            Ok(()) => {}
            Err(error) => match error {},
        }
        super_block.finish_initialization();
        super_block_registry().register(&super_block);
        super_block
    }

    /// Creates a superblock whose root initialization can fail.
    ///
    /// A failed initializer leaves neither a root dentry nor a global
    /// superblock-registry entry behind.
    ///
    /// # Errors
    ///
    /// Returns the root initializer's error without publishing the nascent
    /// superblock.
    pub fn try_new_with_flags<E>(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        flags: SuperBlockFlags,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Result<Dentry, E>,
    ) -> Result<Arc<Self>, E> {
        let super_block = Self::allocate(file_system_type, None, flags);
        super_block.initialize(ops, 1, MAX_LFS_FILESIZE, init_root_fn)?;
        super_block.finish_initialization();
        super_block_registry().register(&super_block);
        Ok(super_block)
    }

    /// Creates a superblock with distinct shared operations and prepared private state.
    ///
    /// The caller allocates the private owner with a policy appropriate to its
    /// context before entering this function. This function does not allocate
    /// another private owner. Root initialization retains its own context requirements.
    pub fn new_with_flags_and_private<T>(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        private: KBox<T>,
        flags: SuperBlockFlags,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Dentry,
    ) -> Arc<Self>
    where
        T: Any + Send + Sync + 'static,
    {
        match Self::try_new_with_flags_and_private(
            file_system_type,
            ops,
            private,
            flags,
            block_size,
            max_file_size,
            |super_block| Ok::<_, core::convert::Infallible>(init_root_fn(super_block)),
        ) {
            Ok(super_block) => super_block,
            Err(error) => match error {},
        }
    }

    /// Creates a superblock with distinct filesystem operations and private state.
    ///
    /// This is the object-model counterpart of Linux `fill_super()` installing
    /// static `s_op`, filesystem-owned `s_fs_info`, and generic `s_blocksize`
    /// and `s_maxbytes` fields on the same nascent superblock. Private ownership
    /// must be prepared using the caller's permitted allocation policy, as in
    /// [`Self::new_with_flags_and_private`]; this function does not reallocate it.
    ///
    /// # Errors
    ///
    /// Returns the root initializer's error without publishing the nascent
    /// superblock.
    pub fn try_new_with_flags_and_private<T, E>(
        file_system_type: &'static FileSystemType,
        ops: &'static dyn SuperBlockOperations,
        private: KBox<T>,
        flags: SuperBlockFlags,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Result<Dentry, E>,
    ) -> Result<Arc<Self>, E>
    where
        T: Any + Send + Sync + 'static,
    {
        let super_block = Self::allocate(file_system_type, None, flags);
        super_block.initialize_with_private(
            ops,
            private,
            block_size,
            max_file_size,
            init_root_fn,
        )?;
        super_block.finish_initialization();
        super_block_registry().register(&super_block);
        Ok(super_block)
    }

    /// Installs static operations and a root on a nascent superblock.
    ///
    /// This is the object-oriented `fill_super()` operation. Block-backed
    /// filesystems receive the identity reserved by [`get_tree_bdev`] and fill
    /// that object instead of allocating a second superblock.
    pub fn initialize<E>(
        self: &Arc<Self>,
        ops: &'static dyn SuperBlockOperations,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Result<Dentry, E>,
    ) -> Result<(), E> {
        self.initialize_inner(ops, None, None, block_size, max_file_size, init_root_fn)
    }

    /// Installs static operations, mount-private state, and a root on a
    /// nascent superblock. The private owner must already be allocated using a
    /// policy appropriate to the caller's context. Ownership is transferred
    /// without allocation; initializer failure retains it until superblock teardown.
    pub fn initialize_with_private<T, E>(
        self: &Arc<Self>,
        ops: &'static dyn SuperBlockOperations,
        private: KBox<T>,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Result<Dentry, E>,
    ) -> Result<(), E>
    where
        T: Any + Send + Sync + 'static,
    {
        self.initialize_inner(
            ops,
            None,
            Some(private),
            block_size,
            max_file_size,
            init_root_fn,
        )
    }

    fn initialize_inner<E>(
        self: &Arc<Self>,
        ops: &'static dyn SuperBlockOperations,
        default_dentry_operations: Option<&'static dyn DentryOperations>,
        private: Option<KBox<dyn Any + Send + Sync>>,
        block_size: u64,
        max_file_size: u64,
        init_root_fn: impl FnOnce(&Arc<Self>) -> Result<Dentry, E>,
    ) -> Result<(), E> {
        assert!(
            matches!(*self.lifecycle.lock(), SuperBlockLifecycle::Nascent),
            "only a nascent superblock can be initialized"
        );
        assert!(
            self.ops.get().is_none()
                && self.default_dentry_operations.get().is_none()
                && self.private.get().is_none()
                && self.root.get().is_none()
                && self.block_size.get().is_none()
                && self.max_file_size.get().is_none()
                && self.timestamp_limits.get().is_none(),
            "a superblock can only be initialized once"
        );
        assert!(
            block_size.is_power_of_two(),
            "a superblock block size must be a non-zero power of two"
        );
        self.ops.call_once(|| ops);
        if let Some(default_dentry_operations) = default_dentry_operations {
            self.default_dentry_operations
                .call_once(|| default_dentry_operations);
        }
        if let Some(private) = private {
            self.private.call_once(|| private);
        }
        self.block_size.call_once(|| block_size);
        self.max_file_size
            .call_once(|| max_file_size.min(MAX_LFS_FILESIZE));
        self.timestamp_limits
            .call_once(|| ops.timestamp_limits(self));
        let root = init_root_fn(self)?;
        Self::publish_root(self, root);
        Ok(())
    }

    fn allocate(
        file_system_type: &'static FileSystemType,
        block_device: Option<Arc<block::BlockDevice>>,
        flags: SuperBlockFlags,
    ) -> Arc<Self> {
        Arc::new(Self {
            file_system_type,
            block_device,
            block_device_claim: Once::new(),
            ops: Once::new(),
            default_dentry_operations: Once::new(),
            magic: Once::new(),
            private: Once::new(),
            root: Once::new(),
            flags: AtomicSuperBlockFlags::new(flags),
            lifecycle: Mutex::new(SuperBlockLifecycle::Nascent),
            umount_lock: RwLock::default(),
            user_ns: Once::new(),
            lifecycle_waiters: WaitQueue::new(),
            dentry_cache: Mutex::default(),
            block_size: Once::new(),
            max_file_size: Once::new(),
            timestamp_limits: Once::new(),
            rename_mutex: Mutex::default(),
            inodes: Mutex::default(),
            quota_info: Mutex::default(),
            writeback_errors: crate::WritebackErrors::new(),
        })
    }

    fn ops(&self) -> &'static dyn SuperBlockOperations {
        *self
            .ops
            .get()
            .expect("a published superblock must have filesystem operations")
    }

    pub(crate) fn default_dentry_operations(&self) -> Option<&'static dyn DentryOperations> {
        self.default_dentry_operations.get().copied()
    }

    /// Returns the filesystem magic installed during superblock initialization.
    pub fn magic(&self) -> u32 {
        self.magic.get().copied().unwrap_or_default()
    }

    /// Returns the filesystem block size in bytes.
    pub fn block_size(&self) -> u64 {
        *self
            .block_size
            .get()
            .expect("a published superblock must have a block size")
    }

    /// Returns this filesystem's mount-private state.
    ///
    /// This is the object-oriented counterpart of Linux helpers such as
    /// `EXT4_SB()`, which recover `s_fs_info` independently of the static
    /// superblock operation table.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] when `T` is not the private object
    /// installed by the filesystem's fill operation.
    pub fn private<T>(&self) -> VfsResult<&T>
    where
        T: Any + Send + Sync + 'static,
    {
        self.private
            .get()
            .map(|private| &**private)
            .ok_or(VfsError::InvalidInput)?
            .downcast_ref::<T>()
            .ok_or(VfsError::InvalidInput)
    }

    fn publish_root(super_block: &Arc<Self>, root: Dentry) {
        let root = super_block.root.call_once(|| root);
        root.bind_super_block(super_block);
    }

    fn finish_initialization(&self) {
        assert!(
            self.ops.get().is_some()
                && self.root.get().is_some()
                && self.block_size.get().is_some()
                && self.max_file_size.get().is_some()
                && self.timestamp_limits.get().is_some(),
            "fill_super must install operations, capabilities, and a root"
        );
        let mut lifecycle = self.lifecycle.lock();
        assert!(
            matches!(*lifecycle, SuperBlockLifecycle::Nascent),
            "only a nascent superblock can finish initialization"
        );
        *lifecycle = SuperBlockLifecycle::Available { active_mounts: 0 };
        drop(lifecycle);
        self.lifecycle_waiters.notify_all(false);
    }

    fn fail_initialization(&self) {
        let mut lifecycle = self.lifecycle.lock();
        assert!(
            matches!(*lifecycle, SuperBlockLifecycle::Nascent),
            "only a nascent superblock can fail initialization"
        );
        *lifecycle = SuperBlockLifecycle::Dead;
        drop(lifecycle);
    }

    fn release_block_device(&self) {
        if let Some(block_device) = self.block_device_claim.get() {
            block_device.release();
        }
    }

    fn wait_until_available_or_dead(&self) -> bool {
        loop {
            self.lifecycle_waiters
                .wait_until(|| !self.lifecycle.lock().is_initializing_or_dying());
            match &*self.lifecycle.lock() {
                SuperBlockLifecycle::Available { .. } => return true,
                SuperBlockLifecycle::Dead => return false,
                SuperBlockLifecycle::Nascent | SuperBlockLifecycle::Dying => {}
            }
        }
    }

    /// Looks up a live inode identity without invoking a filesystem loader.
    ///
    /// This is the superblock-owned counterpart of Linux `ilookup()`. It only
    /// finds hashed identities; pseudo or otherwise unhashed inodes are not
    /// returned.
    pub fn lookup_inode(self: &Arc<Self>, inode_number: u64) -> Option<Arc<VfsInode>> {
        node::lookup_inode(self, inode_number)
    }

    /// Returns the live inode identity or initializes it exactly once.
    ///
    /// The new inode is attached to this superblock before concurrent lookups
    /// can observe it. This entry is for hashed identities; Linux-style pseudo
    /// inodes constructed outside the hash must remain unhashed.
    pub fn get_or_init_inode(
        self: &Arc<Self>,
        inode_number: u64,
        init_inode_fn: impl FnOnce() -> Arc<VfsInode>,
    ) -> Arc<VfsInode> {
        match self.get_or_try_init_inode(inode_number, || {
            Ok::<_, core::convert::Infallible>(init_inode_fn())
        }) {
            Ok(inode) => inode,
            Err(error) => match error {},
        }
    }

    /// Returns the live inode identity or fallibly initializes it exactly once.
    ///
    /// This provides the identity and initialization semantics of Linux
    /// `iget_locked()` followed by `unlock_new_inode()`. Failed initialization
    /// removes the reservation so a later lookup can retry.
    /// Filesystems must use this entry consistently for every lookup of a
    /// hashed identity; Linux-style pseudo inodes constructed outside the hash
    /// must remain unhashed.
    ///
    /// # Errors
    ///
    /// Returns the inode initializer's error without publishing a new identity.
    ///
    /// # Panics
    ///
    /// Panics if the initializer returns a different inode number or an inode
    /// identity already owned by another superblock.
    pub fn get_or_try_init_inode<E>(
        self: &Arc<Self>,
        inode_number: u64,
        init_inode_fn: impl FnOnce() -> Result<Arc<VfsInode>, E>,
    ) -> Result<Arc<VfsInode>, E> {
        node::get_or_try_init_inode(self, inode_number, init_inode_fn)
    }

    /// Acquires the active superblock reference owned by one `VfsMount`.
    pub(crate) fn activate_mount(&self) {
        assert!(
            self.try_activate_mount(None)
                .expect("unchecked mount activation cannot reject flags"),
            "a dying or dead superblock must not acquire an active mount"
        );
    }

    /// Pins the superblock in the active state without a mount — the
    /// reference a namespace owner keeps where Linux holds an internal mount
    /// (the mqueue superblock in `ns->mq_mnt`). A pinned superblock survives
    /// the umount of every user mount and shuts down when the pin is
    /// released.
    ///
    /// Returns `false` when the superblock is not available; pair a `true`
    /// return with [`Self::unpin_active`].
    pub fn pin_active(&self) -> bool {
        self.try_activate_mount(None).unwrap_or(false)
    }

    /// Releases one [`Self::pin_active`] reference; the last release shuts
    /// the superblock down, like the final [`Self::deactivate_mount`].
    pub fn unpin_active(&self) {
        self.deactivate_mount();
    }

    /// Attempts to acquire one active mount reference.
    ///
    /// Activation is serialized with final shutdown so a mount either becomes
    /// active before the last old mount is released or observes the instance
    /// as unavailable and can repeat `get_tree`.
    pub(crate) fn try_activate_mount(
        &self,
        requested_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<bool> {
        let _umount_guard = self.umount_lock.write();
        let mut lifecycle = self.lifecycle.lock();
        if !lifecycle.is_available() {
            return Ok(false);
        }
        // The RO comparison is a block-device rule: Linux `get_tree_bdev()`
        // refuses a bdev superblock whose RO state differs from the request,
        // while nodev/keyed reuse never compares it (the mount's own flag and
        // the superblock flag govern writes independently, so a writable
        // superblock — Linux's shared sysfs instance, say — can back a
        // read-only mount via the per-mount `MNT_READONLY` flag, and writes
        // onto a read-only superblock reused by a writable request are
        // stopped by the path-level EROFS check).
        if self.block_device().is_some()
            && requested_flags
                .is_some_and(|requested| bdev_readonly_mismatch(self.flags(), requested))
        {
            return Err(VfsError::ResourceBusy);
        }
        Ok(lifecycle.try_acquire_mount())
    }

    /// Releases one active mount reference and shuts down the last active mount.
    ///
    /// This is the object-lifetime counterpart of Linux
    /// `cleanup_mnt() -> deactivate_super() -> generic_shutdown_super()`.
    /// Shutdown errors cannot be returned from `Drop`; they are logged, while
    /// topology detach remains committed as it does for Linux `umount(2)`.
    pub(crate) fn deactivate_mount(&self) {
        // Like Linux `deactivate_super()`, do not consume the final active
        // reference until final shutdown is serialized by `s_umount`.
        if !self.lifecycle.lock().release_unless_last() {
            return;
        }

        let _umount_guard = self.umount_lock.write();
        // A concurrent activation may have made this reference non-final while
        // the umount lock was being acquired.
        if !self.lifecycle.lock().begin_shutdown() {
            return;
        }

        let shutdown_result = self.shutdown();
        // Keep the Dying identity visible until the driver has closed. A
        // same-filesystem sget waits; driver callbacks run outside the registry.
        self.release_block_device();
        {
            let mut super_blocks = super_block_registry().super_blocks.lock();
            *self.lifecycle.lock() = SuperBlockLifecycle::Dead;
            super_blocks.unregister(self);
        }
        self.lifecycle_waiters.notify_all(false);
        if let Err(err) = shutdown_result {
            log::warn!(
                "failed to shut down {} after its last active mount: {err:?}",
                self.name()
            );
        }
    }

    /// Performs the filesystem-independent part of final active-mount shutdown.
    fn shutdown(&self) -> VfsResult<()> {
        // X-Kernel does not retain dirty inodes independently of dentries yet,
        // so write back before dropping dcache ownership. Eviction can publish
        // additional filesystem metadata, which requires the second sync.
        let writeback_result = self.sync_fs_locked();
        if let Some(root) = self.root.get()
            && let Ok(root) = root.as_dir()
        {
            root.forget();
        }
        let flush_result = self.sync_fs_locked();
        let release_result = self.ops().put_super(self);
        writeback_result.and(flush_result).and(release_result)
    }

    /// Keeps write admission stable through one ordinary VFS mutation.
    /// Reconfiguration and final shutdown hold the exclusive side.
    pub(crate) fn start_write(&self) -> VfsResult<RwLockReadGuard<'_, ()>> {
        let guard = self.lock_write_admission();
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        Ok(guard)
    }

    /// Waits for lifecycle admission without granting permission to mutate.
    /// The caller rechecks policy after reacquiring its MM serialization.
    pub(crate) fn lock_write_admission(&self) -> RwLockReadGuard<'_, ()> {
        self.umount_lock.read()
    }

    /// Nonblocking write admission for callers that already hold an MM lock.
    /// A conflicting lifecycle transition must be retried outside that MM lock.
    pub(crate) fn try_start_write(&self) -> VfsResult<RwLockReadGuard<'_, ()>> {
        let guard = self.umount_lock.try_read().ok_or(VfsError::WouldBlock)?;
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        Ok(guard)
    }

    fn prepare_readonly_remount(&self) -> VfsResult<Vec<Arc<VfsInode>>> {
        let inodes = self.live_inodes();
        node::wait_for_inode_evictions(self);
        if inodes
            .iter()
            .any(|inode| inode.link_count() == 0 || inode.write_count() != 0)
        {
            return Err(VfsError::from(kerrno::LinuxError::EBUSY));
        }
        Ok(inodes)
    }

    /// Applies a parsed filesystem-context transaction to this superblock.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] if the context is not a reconfigure
    /// transaction or targets another superblock, and EPERM if the caller is not
    /// privileged over the user namespace that owns this superblock. Filesystem-specific
    /// validation errors are returned without changing the superblock flags.
    /// A read-only transition returns EBUSY while writers or zero-link inodes remain.
    /// A writable transition fails if a read-only notification precedes commit
    /// acceptance. Later notifications preserve read-only state without turning
    /// successfully applied configuration into a failed remount.
    pub fn reconfigure(&self, context: &mut FsContext<'_>) -> VfsResult<()> {
        let _umount_guard = self.umount_lock.write();
        if context.purpose() != FsContextPurpose::Reconfigure
            || !core::ptr::eq(self, context.super_block()?)
        {
            return Err(VfsError::InvalidInput);
        }
        // Linux starts `reconfigure_super()` with
        // `if (!ns_capable(sb->s_user_ns, CAP_SYS_ADMIN)) return -EPERM;`.
        // A mount-namespace-local check is not enough: an unprivileged task can
        // always `unshare(CLONE_NEWUSER | CLONE_NEWNS)` and becomes
        // `CAP_SYS_ADMIN` in the new mount namespace, whose cloned tree still
        // exposes superblocks owned by the initial namespace. Reconfiguring
        // one of those is a superblock-wide change (a read-only remount fails
        // every writer of that filesystem), so ownership must be respected.
        // Checked here rather than at a syscall entry so both the `fsconfig`
        // and the legacy `mount(2)` `MS_REMOUNT` routes are covered at once.
        if !context
            .cred()
            .has_cap_in(&self.user_ns(), kcred::CAP_SYS_ADMIN)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        // Reject invalid caller policy before filesystem preparation. The
        // callback revalidates its final proposal at its own commit boundary.
        let owner = context.super_block()?;
        let flag_update = owner.flags.begin_reconfigure();
        let caller_flags = (flag_update.initial & !context.sb_flags_mask())
            | (context.sb_flags() & context.sb_flags_mask());
        if let Some(block_device) = self.block_device() {
            validate_block_device_flags(block_device, caller_flags)?;
        }
        // Pin the checked identities until the new policy has been published.
        let _inodes = if caller_flags.contains(SuperBlockFlags::RDONLY) && !self.is_readonly() {
            self.prepare_readonly_remount()?
        } else {
            Vec::new()
        };
        // The callback commits while its own configuration locks are held.
        // There must be no further fallible publication after it applies state.
        context.reconfigure(flag_update)
    }

    /// Retains a hashed dentry until it is explicitly evicted from the dcache.
    pub(crate) fn cache_dentry(&self, dentry: Dentry) {
        let key = dentry.key();
        let replaced = self.dentry_cache.lock().insert(key, dentry);
        drop(replaced);
    }

    /// Removes a dentry from the dcache without affecting external references.
    pub(crate) fn uncache_dentry(&self, dentry: &Dentry) {
        let key = dentry.key();
        let removed = self.dentry_cache.lock().remove(&key);
        drop(removed);
    }

    /// Detaches up to `max_entries` unused dentries for the cache shrinker.
    ///
    /// Linux `prune_dcache_sb`: select dentries the dcache alone retains
    /// (`is_shrinkable`), unhash them, and hand them back so the caller can drop
    /// them outside this lock. Dropping may run inode eviction (sleepable, and it
    /// takes inode/pagecache/filesystem locks), so it must not happen under the
    /// dcache lock. A reference that appears between selection and removal is
    /// re-cached rather than evicted, keeping an in-use dentry hashed.
    pub(crate) fn shrink_dentry_cache(&self, max_entries: usize) -> Vec<Dentry> {
        let mut victims = Vec::new();
        if max_entries == 0 {
            return victims;
        }
        let mut cache = self.dentry_cache.lock();
        let mut keys = Vec::new();
        for (key, dentry) in cache.iter() {
            if keys.len() >= max_entries {
                break;
            }
            if dentry.is_shrinkable() {
                keys.push(key.clone());
            }
        }
        for key in keys {
            if let Some(dentry) = cache.remove(&key) {
                if dentry.is_dcache_only() {
                    victims.push(dentry);
                } else {
                    cache.insert(key, dentry);
                }
            }
        }
        victims
    }

    /// Returns whether `dentry` is currently retained by the dcache.
    #[cfg(unittest)]
    pub(crate) fn is_dentry_cached(&self, dentry: &Dentry) -> bool {
        self.dentry_cache.lock().contains_key(&dentry.key())
    }

    pub(crate) fn move_cached_dentry(
        &self,
        old_key: &DentryKey,
        new_key: &DentryKey,
        source: &Dentry,
    ) {
        let mut cache = self.dentry_cache.lock();
        let removed = cache.remove(old_key);
        if let Some(target_slot) = cache.get_mut(new_key) {
            *target_slot = source.clone();
        }
        drop(cache);
        drop(removed);
    }

    pub(crate) fn exchange_cached_dentries(
        &self,
        old_key: &DentryKey,
        source: &Dentry,
        new_key: &DentryKey,
        target: &Dentry,
    ) {
        let mut cache = self.dentry_cache.lock();
        if cache.contains_key(old_key) && cache.contains_key(new_key) {
            *cache.get_mut(old_key).expect("checked cache entry") = target.clone();
            *cache.get_mut(new_key).expect("checked cache entry") = source.clone();
        } else {
            let old = cache.remove(old_key);
            let new = cache.remove(new_key);
            drop(cache);
            drop(old);
            drop(new);
        }
    }

    /// Returns this superblock's maximum regular-file size.
    pub fn max_file_size(&self) -> u64 {
        *self
            .max_file_size
            .get()
            .expect("a published superblock must have a maximum file size")
    }

    pub(crate) fn truncate_timestamp(&self, timestamp: SystemTime) -> SystemTime {
        self.timestamp_limits
            .get()
            .expect("an initialized superblock must publish timestamp limits")
            .truncate(timestamp)
    }

    /// Serializes directory-tree topology changes across different parents.
    pub(crate) fn lock_rename_topology(&self) -> MutexGuard<'_, ()> {
        self.rename_mutex.lock()
    }

    /// Tracks an inode attached to this superblock.
    pub(crate) fn register_inode(&self, inode: &Arc<VfsInode>) {
        let mut inodes = self.inodes.lock();
        inodes.retain(|existing| match existing.upgrade() {
            Some(existing) => !Arc::ptr_eq(&existing, inode),
            None => false,
        });
        inodes.push(Arc::downgrade(inode));
    }

    /// Visits live inode references without holding the inode registry lock.
    ///
    /// Used during serialized filesystem lifecycle changes. The callback may
    /// sleep and acquire filesystem locks; the snapshot keeps each inode alive.
    pub fn for_each_inode(
        &self,
        mut visit: impl FnMut(&Arc<VfsInode>) -> VfsResult<()>,
    ) -> VfsResult<()> {
        for inode in self.live_inodes() {
            visit(&inode)?;
        }
        Ok(())
    }

    /// Returns a snapshot of the live inodes attached to this superblock.
    ///
    /// The returned references may run inode eviction when dropped; callers
    /// must release them outside locks needed by filesystem eviction.
    pub fn live_inodes(&self) -> Vec<Arc<VfsInode>> {
        let mut live = Vec::new();
        self.inodes.lock().retain(|inode| match inode.upgrade() {
            Some(inode) => {
                live.push(inode);
                true
            }
            None => false,
        });
        live
    }

    /// Waits for inode evictions already in progress on this superblock.
    ///
    /// Callers must not hold locks needed by filesystem eviction. New
    /// evictions can still start after this method returns.
    pub fn wait_for_inode_evictions(&self) {
        node::wait_for_inode_evictions(self);
    }

    /// Writes and waits for inode page-cache data on this superblock.
    fn writeback_inodes(inodes: &[Arc<VfsInode>]) -> VfsResult<()> {
        let mut first_error = None;
        // Shutdown must drain every inode, including after another inode fails.
        // Completion workers may still own these inodes and mount state.
        for inode in inodes {
            if let Err(error) = inode.sync() {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Writes back filesystem-owned metadata for live inodes on this superblock.
    fn writeback_inode_metadata(&self, inodes: &[Arc<VfsInode>]) -> VfsResult<()> {
        let mut control = WritebackControl::all();
        let mut first_error = None;
        for inode in inodes {
            if let Err(error) = self.ops().write_inode(inode.as_ref(), &mut control) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Synchronizes inode page-cache state and then filesystem-owned state.
    ///
    /// The operation is serialized with reconfiguration and final shutdown by
    /// the superblock umount lock.
    pub fn sync_fs(&self) -> VfsResult<()> {
        let _umount_guard = self.umount_lock.read();
        if !self.lifecycle.lock().is_available() {
            return Ok(());
        }
        self.sync_fs_locked()
    }

    pub(crate) fn sync_fs_locked(&self) -> VfsResult<()> {
        let inodes = self.live_inodes();
        let data = Self::writeback_inodes(&inodes);
        let metadata = self.writeback_inode_metadata(&inodes);
        // Complete every stage even after an earlier error. Filesystem hooks
        // retain their own abort checks; the first failure stays authoritative.
        let filesystem = self.ops().sync_fs(self);
        data.and(metadata).and(filesystem)
    }

    /// Releases filesystem-owned inode state during final inode teardown.
    pub(crate) fn evict_inode(&self, inode: &VfsInode) -> VfsResult<()> {
        self.ops().evict_inode(inode)
    }
}

impl core::fmt::Debug for SuperBlock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SuperBlock")
            .field("name", &self.name())
            .finish()
    }
}

unittest::path_mod_test!(tests, "../ut-tests/super_block.rs");

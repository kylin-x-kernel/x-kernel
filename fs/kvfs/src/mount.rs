// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Mountpoints and location resolution for the VFS.
use alloc::{
    string::{String, ToString},
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    iter,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use hashbrown::HashMap;
use kcred::{Cred, NamespaceId, UserNamespace, initial_user_namespace};
use kerrno::LinuxError;
use klazy::Once;
use ktime_types::TimeSpan;

/// Mount idmapping context passed into inode namespace operations.
#[derive(Debug)]
pub struct MountIdmap;

use crate::{
    Dentry, DentryKey, DeviceId, FMode, FileAttr, FileOperations, FsContext, GetattrQueryFlags,
    GetattrRequestMask, InodeUpdateTime, Metadata, MetadataUpdate, Mutex, NodeFlags,
    NodePermission, NodeType, OpenFlags, Permission, RemovedEntry, RenameFlags, RenameOutcome,
    SetattrTime, StatFs, SuperBlock, SuperBlockFlags, Umode, VfsError, VfsFile, VfsFileBuilder,
    VfsInode, VfsResult, XattrName, nullfs, path::PathBuf,
};

bitflags::bitflags! {
    /// Per-mount flags, converted from the user-visible `MS_*` constants
    /// during the `mount(2)` syscall.
    ///
    /// See [`per_mount_flags`] in `posix/fs/src/mount.rs` for the mapping.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct MountFlags: u32 {
        /// Mount read-only.
        const RDONLY = 0x40;
        /// Ignore set-user-ID and set-group-ID bits on executables.
        const NOSUID = 0x01;
        /// Disallow access to device special files on this mount.
        const NODEV = 0x02;
        /// Disallow program execution from this mount.
        const NOEXEC = 0x04;
        /// Do not update file access times.
        const NOATIME = 0x08;
        /// Do not update directory access times.
        const NODIRATIME = 0x10;
        /// Update access time relative to mtime/ctime (the default).
        const RELATIME = 0x20;
        /// Do not follow symlinks on this mount.
        const NOSYMFOLLOW = 0x80;
    }
}

/// `struct vfsmount`.
///
/// Releasing the final object may synchronously run final superblock shutdown
/// and sleep. It must therefore happen in sleepable task context, without
/// holding a non-sleepable lock or a lock required by filesystem shutdown.
#[derive(Debug)]
pub(crate) struct VfsMount {
    mnt_root: Dentry,
    mnt_sb: Arc<SuperBlock>,
    mnt_flags: AtomicU32,
}

impl VfsMount {
    fn try_new(
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        requested_superblock_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<Option<Self>> {
        Ok(fs
            .try_activate_mount(requested_superblock_flags)?
            .then(|| Self {
                mnt_root: fs.root_dir(),
                mnt_sb: fs.clone(),
                mnt_flags: AtomicU32::new(flags.bits()),
            }))
    }

    fn clone_from_path(source: &Path) -> Self {
        let super_block = source.super_block().clone();
        super_block.activate_mount();
        Self {
            mnt_root: source.dentry.clone(),
            mnt_sb: super_block,
            mnt_flags: AtomicU32::new(source.mount().flags().bits()),
        }
    }

    // Mount flags neither publish nor guard other state, so relaxed ordering
    // is sufficient for both snapshots and replacements.
    fn flags(&self) -> MountFlags {
        MountFlags::from_bits_truncate(self.mnt_flags.load(Ordering::Relaxed))
    }

    fn set_flags(&self, flags: MountFlags) {
        self.mnt_flags.store(flags.bits(), Ordering::Relaxed);
    }
}

impl Drop for VfsMount {
    fn drop(&mut self) {
        self.mnt_sb.deactivate_mount();
    }
}

static INIT_MNT_NS: Once<Arc<MntNamespace>> = Once::new();
static MOUNT_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn new_initial_nullfs_superblock() -> Arc<SuperBlock> {
    nullfs::new_superblock()
}

/// `struct mnt_namespace`.
#[derive(Debug)]
pub struct MntNamespace {
    id: NamespaceId,
    user_ns: Arc<UserNamespace>,
    root: Arc<Mount>,
    mounts: Mutex<HashMap<u64, Arc<Mount>>>,
}

impl MntNamespace {
    /// Initializes the global initial mount namespace mount tree.
    pub fn init_mount_tree(root_fs: &Arc<SuperBlock>) -> Arc<Self> {
        Arc::clone(INIT_MNT_NS.call_once(|| {
            Self::build_initial_mount_tree(root_fs)
                .expect("initial mount namespace tree must be created")
        }))
    }

    /// Returns the global initial mount namespace.
    pub fn initial() -> VfsResult<Arc<Self>> {
        INIT_MNT_NS.get().cloned().ok_or(VfsError::InvalidInput)
    }

    /// Creates a mount namespace rooted at the given filesystem.
    pub fn new_root(root_fs: &Arc<SuperBlock>, user_ns: Arc<UserNamespace>) -> Arc<Self> {
        let root = Mount::new_root(root_fs);
        let namespace = Arc::new(Self {
            id: NamespaceId::new(),
            user_ns,
            root: root.clone(),
            mounts: Mutex::default(),
        });
        namespace.mounts.lock().insert(root.mount_id(), root);
        namespace
    }

    fn build_initial_mount_tree(root_fs: &Arc<SuperBlock>) -> VfsResult<Arc<Self>> {
        let namespace_root = new_initial_nullfs_superblock();
        let namespace = Self::new_root(&namespace_root, initial_user_namespace());
        namespace.attach_with_flags_and_devname(
            &namespace.root_path(),
            root_fs,
            MountFlags::RELATIME,
            None,
        )?;
        Ok(namespace)
    }

    /// Creates a private copy of this mount namespace and retargets paths into it.
    ///
    /// The cloned namespace receives new [`Mount`] objects that point at the same
    /// mounted filesystem roots as the source tree. Dentries and superblocks are
    /// shared with the source filesystem instances, matching Linux's mount-tree
    /// copy semantics.
    pub fn clone_with_root_and_pwd(&self, root: &Path, pwd: &Path) -> VfsResult<NamespaceClone> {
        self.clone_with_root_and_pwd_in(root, pwd, self.user_ns.clone())
    }

    /// Clones this mount namespace with `owner` as its owning user namespace.
    ///
    /// Linux gives a new mount namespace the caller's effective user namespace,
    /// which differs from the source namespace's owner when `CLONE_NEWUSER` and
    /// `CLONE_NEWNS` are combined.
    pub fn clone_with_root_and_pwd_in(
        &self,
        root: &Path,
        pwd: &Path,
        owner: Arc<UserNamespace>,
    ) -> VfsResult<NamespaceClone> {
        let _mounts_guard = self.mounts.lock();
        let mut mount_map = HashMap::new();
        let cloned_root = clone_mount_tree(&self.root, None, &mut mount_map);
        let namespace = Arc::new(Self {
            id: NamespaceId::new(),
            user_ns: owner,
            root: cloned_root,
            mounts: Mutex::default(),
        });
        {
            let mut mounts = namespace.mounts.lock();
            for mount in mount_map.values() {
                mounts.insert(mount.mount_id(), mount.clone());
            }
        }

        Ok(NamespaceClone {
            namespace,
            root: retarget_path(root, &mount_map)?,
            pwd: retarget_path(pwd, &mount_map)?,
        })
    }

    /// Returns this namespace's ID.
    pub fn id(&self) -> NamespaceId {
        self.id
    }

    /// Returns the user namespace that owns this mount namespace.
    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    /// Returns this namespace's root mount.
    pub fn root_mount(&self) -> &Arc<Mount> {
        &self.root
    }

    /// Returns this namespace's root path.
    pub fn root_path(&self) -> Path {
        self.root.root_path()
    }

    /// Returns the path seen as `/` by tasks attached to this namespace.
    ///
    /// The initial namespace keeps a non-user-visible structural root mount and
    /// layers the mutable root filesystem over it, matching Linux
    /// `init_mount_tree()`. Process `fs_struct` root and pwd should use this
    /// visible path, not the namespace's structural root path.
    pub fn visible_root_path(&self) -> Path {
        self.root_path().resolve_final_mount()
    }

    /// Mounts a filesystem at a resolved mountpoint without per-mount flags.
    pub fn attach(&self, mountpoint: &Path, fs: &Arc<SuperBlock>) -> VfsResult<Arc<Mount>> {
        self.attach_with_flags_and_devname(mountpoint, fs, MountFlags::empty(), None)
    }

    /// Mounts a filesystem with per-mount flags and device name at a resolved mountpoint.
    pub fn attach_with_flags_and_devname(
        &self,
        mountpoint: &Path,
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
    ) -> VfsResult<Arc<Mount>> {
        self.attach_with_requested_superblock_flags(mountpoint, fs, flags, devname, None)
    }

    fn attach_with_requested_superblock_flags(
        &self,
        mountpoint: &Path,
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
        requested_superblock_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<Arc<Mount>> {
        let mut mounts = self.mounts.lock();
        Self::adopt_propagated(&mut mounts, mountpoint.mount());
        Self::require_mount(&mounts, mountpoint.mount())?;
        let mount = mountpoint.mount_filesystem_with_requested_superblock_flags(
            fs,
            flags,
            devname,
            requested_superblock_flags,
        )?;
        mounts.insert(mount.mount_id(), mount.clone());
        Ok(mount)
    }

    /// Creates and attaches a filesystem selected by a filesystem context.
    ///
    /// Filesystem construction completes before the inode lock is
    /// acquired, so `get_tree` may perform blocking device I/O. If the
    /// selected superblock enters final shutdown before activation, lookup is
    /// repeated just as Linux retries after losing the `sget` race.
    pub fn mount_new(
        &self,
        mountpoint: &Path,
        mount_flags: MountFlags,
        context: &mut FsContext<'_>,
        lookup_root: &Path,
        lookup_pwd: &Path,
    ) -> VfsResult<Arc<Mount>> {
        loop {
            let super_block = context.get_tree(lookup_root, lookup_pwd)?;
            if !super_block.has_active_mounts() {
                // First mount of a newly created superblock fixes `s_user_ns`.
                // A pre-existing singleton (sysfs/cgroup2) keeps the owner
                // installed by its first mounter.
                super_block.init_user_ns(context.cred().user_ns_arc().clone());
            }
            let result = self.attach_with_requested_superblock_flags(
                mountpoint,
                &super_block,
                mount_flags,
                context.source(),
                Some(context.sb_flags()),
            );
            if matches!(&result, Err(VfsError::ResourceBusy)) && !super_block.is_available() {
                continue;
            }
            return result;
        }
    }

    /// Creates a detached mount for the new mount API (`fsmount`).
    ///
    /// The mount is not attached to any mountpoint yet;
    /// [`attach_detached_mount`](Self::attach_detached_mount) (`move_mount`)
    /// installs it later. Mirrors Linux `vfs_create_mount()`. The returned
    /// `Arc<Mount>` lets callers open the mount root (via `root_path`) before
    /// attachment, as `fsmount` fds require.
    pub fn create_detached_mount(
        &self,
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
        requested_superblock_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<Arc<Mount>> {
        let mount = Mount::try_new_detached(fs, flags, devname, requested_superblock_flags)?
            .ok_or(VfsError::ResourceBusy)?;
        Ok(mount.into_arc_at(None))
    }

    /// Attaches a detached mount at `mountpoint` for the new mount API
    /// (`move_mount`). The caller must hold mount privilege.
    pub fn move_detached_mount(
        &self,
        mount: Arc<Mount>,
        source: &Path,
        mountpoint: &Path,
    ) -> VfsResult<Arc<Mount>> {
        let mut mounts = self.mounts.lock();
        Self::require_mount(&mounts, mountpoint.mount())?;
        Self::registered_mount_at(&mounts, source)?;
        // `do_move_mount` compares `d_is_dir()` of both ends before it walks the
        // destination's ancestors, and answers EINVAL (not ENOTDIR) when they
        // disagree; the ELOOP ancestry walk comes later. Keeping that order means
        // a mismatched target that also lies in the moved mount's subtree reports
        // EINVAL, as Linux does, rather than ELOOP.
        if mount.root_path().dentry().as_dir().is_ok() != mountpoint.dentry().as_dir().is_ok() {
            return Err(VfsError::InvalidInput);
        }
        // Moving a mount under itself would make the parent chain a cycle, and
        // every walk from the root would then never terminate.
        if mountpoint.mount().is_in_subtree_of(&mount) {
            return Err(VfsError::FilesystemLoop);
        }
        // Re-validate the source edge under the lock before touching it: the
        // stack may have changed since the caller resolved the path.
        source.detach_only()?;
        let mount = mountpoint.graft_tree_arc(mount)?;
        for m in mount.collect_subtree() {
            mounts.insert(m.mount_id(), m.clone());
        }
        Ok(mount)
    }

    pub fn attach_detached_mount(
        &self,
        mount: Arc<Mount>,
        mountpoint: &Path,
    ) -> VfsResult<Arc<Mount>> {
        let mut mounts = self.mounts.lock();
        Self::require_mount(&mounts, mountpoint.mount())?;
        let mount = mountpoint.graft_tree_arc(mount)?;
        // Register the whole subtree: a single fsmount mount, or an open_tree
        // clone whose children must gain strong namespace references here.
        for m in mount.collect_subtree() {
            mounts.insert(m.mount_id(), m.clone());
        }
        Ok(mount)
    }

    /// Creates a non-recursive bind mount of `source` at `mountpoint`.
    ///
    /// The new mount shares the source dentry and superblock and inherits the
    /// source mount's per-mount flags.
    pub fn attach_bind(&self, source: &Path, mountpoint: &Path) -> VfsResult<Arc<Mount>> {
        let mut mounts = self.mounts.lock();
        Self::adopt_propagated(&mut mounts, source.mount());
        Self::adopt_propagated(&mut mounts, mountpoint.mount());
        Self::require_mount(&mounts, source.mount())?;
        Self::require_mount(&mounts, mountpoint.mount())?;
        let mount = mountpoint.mount_bind(source)?;
        mounts.insert(mount.mount_id(), mount.clone());
        Ok(mount)
    }

    /// Recursive bind mount (`MS_BIND | MS_REC`): clones the whole source
    /// mount subtree, not just the top mount.
    ///
    /// Each cloned child is re-grafted at the same mountpoint dentry but under
    /// its cloned parent, so the new tree mirrors the source's submounts.
    /// `collect_subtree` yields parents before children, which lets the clone
    /// map resolve a child's parent as it is processed.
    pub fn attach_bind_recursive(&self, source: &Path, mountpoint: &Path) -> VfsResult<Arc<Mount>> {
        let mut mounts = self.mounts.lock();
        Self::adopt_propagated(&mut mounts, source.mount());
        Self::adopt_propagated(&mut mounts, mountpoint.mount());
        Self::require_mount(&mounts, source.mount())?;
        Self::require_mount(&mounts, mountpoint.mount())?;
        let new_root = mountpoint.mount_bind(source)?;
        mounts.insert(new_root.mount_id(), new_root.clone());

        let subtree = source.mount().collect_subtree_under(&source.dentry)?;
        let mut clone_map: HashMap<u64, Arc<Mount>> = HashMap::new();
        clone_map.insert(source.mount().mount_id(), new_root.clone());
        for child in subtree.iter().skip(1) {
            let location = child.location().ok_or(VfsError::InvalidInput)?;
            // Only clone submounts at or below the bind source. `collect_subtree`
            // walks the whole host mount, so a subdirectory bind would otherwise
            // clone sibling submounts located elsewhere in that mount; those land
            // outside the new root, are unreachable, and make unmount permanently
            // EBUSY. Linux copy_tree clones only the subtree under the source.
            if !Self::is_reachable_from(&location, source) {
                continue;
            }
            let new_parent = clone_map
                .get(&location.mount().mount_id())
                .ok_or(VfsError::InvalidInput)?;
            let new_location = Path::new(new_parent.clone(), location.dentry.clone());
            let new_child = new_location.mount_bind(&child.root_path())?;
            mounts.insert(new_child.mount_id(), new_child.clone());
            clone_map.insert(child.mount_id(), new_child);
        }
        Ok(new_root)
    }

    /// Moves a mount (and its subtree) from `source` to `target` (`MS_MOVE`).
    ///
    /// The source must be the root of a registered mount. The mount is
    /// detached from its old parent (restoring whatever it covered) and
    /// re-grafted at the target, keeping its identity and submounts.
    ///
    /// The whole detach + re-graft runs under the namespace registry lock and
    /// the touched inodes' inode-exclusive locks (CG-015), so a concurrent
    /// mount/umount can never observe a detached-but-not-reattached mount, and a
    /// failing move leaves the tree unchanged.
    pub fn move_mount_to(&self, source: &Path, target: &Path) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        let mnt = Self::registered_mount_at(&mounts, source)?.clone();
        let parent_path = mnt.location().ok_or(VfsError::InvalidInput)?;

        // Linux `do_move_mount()` checks the directory/non-directory match
        // (EINVAL) before the ancestry test, so do the same: validate the type
        // before detaching, so a failing move never leaves the source unmounted.
        if mnt.mnt.mnt_root.as_dir().is_ok() != target.is_dir() {
            return Err(VfsError::InvalidInput);
        }
        // Linux `do_move_mount()` then rejects a target inside the moved subtree
        // (`mount_is_ancestor`) with ELOOP: grafting there would make the mount
        // its own ancestor and loop path rendering forever. Check before any
        // tree surgery.
        if Self::is_reachable_from(target, source) {
            return Err(VfsError::FilesystemLoop);
        }

        // Serialize the surgery on every touched inode in the same total order
        // as pivot_root/rename (ancestor before descendant, then a stable
        // pointer tiebreak), holding the locks across both detach and graft.
        let mut targets: Vec<(Arc<VfsInode>, Vec<usize>)> = Vec::new();
        let mut push_target = |path: &Path| {
            let inode = path.inode();
            if !targets.iter().any(|(held, _)| Arc::ptr_eq(held, &inode)) {
                targets.push((inode, path.dentry.inode_lock_key()));
            }
        };
        push_target(&parent_path);
        push_target(target);
        targets.sort_by(|left, right| left.1.cmp(&right.1));
        let _guards: Vec<_> = targets
            .iter()
            .map(|(inode, _)| inode.lock_inode_exclusive())
            .collect();

        // Re-validate the source edge under the locks: the mount stack may have
        // changed between resolving the paths and acquiring these locks.
        if !parent_path
            .mnt
            .child_mount_at(&parent_path.dentry)
            .is_some_and(|mounted| Arc::ptr_eq(&mounted, &mnt))
        {
            return Err(VfsError::InvalidInput);
        }

        // Detach from the old parent (restoring whatever it covered), then graft
        // at the target. This mirrors `graft_tree_arc` without re-acquiring the
        // target inode lock already held above.
        mount_edge_detach(&parent_path.mnt, &parent_path.dentry, &mnt);
        *mnt.mnt_location.lock() = Some(target.clone());
        if let Some(old) = target.mnt.install_child_mount(&target.dentry, &mnt) {
            *mnt.covers.lock() = Some(old);
        }
        Ok(())
    }

    /// Remounts `target` with independent superblock and per-mount flags.
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is the root path of
    /// a mount registered in this namespace.
    pub fn remount(
        &self,
        target: &Path,
        context: &mut FsContext<'_>,
        mount_flags: MountFlags,
    ) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        let mount = Self::registered_mount_at(&mounts, target)?;
        mount.super_block().reconfigure(context)?;
        mount.set_flags(mount_flags);
        Ok(())
    }

    /// Replaces only the per-mount flags of the mount rooted at `target`.
    pub fn reconfigure_mount(&self, target: &Path, flags: MountFlags) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        let mount = Self::registered_mount_at(&mounts, target)?;
        mount.set_flags(flags);
        Ok(())
    }

    /// Applies `mount_setattr(2)` attribute changes to the mount at `target`.
    ///
    /// `attr_set`/`attr_clr` are already translated to per-mount [`MountFlags`].
    /// With `recursive`, the change is applied to every mount in the subtree.
    pub fn set_mount_attributes(
        &self,
        target: &Path,
        attr_set: MountFlags,
        attr_clr: MountFlags,
        recursive: bool,
    ) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        let mount = Self::registered_mount_at(&mounts, target)?.clone();
        Self::apply_mount_attributes(&mount, attr_set, attr_clr, recursive);
        Ok(())
    }

    /// Applies attribute changes to a specific mount (e.g. one referenced by an
    /// `open_tree` fd via `mount_setattr` `AT_EMPTY_PATH`), not by path. The
    /// mount may still be detached (an `fsmount` result not yet attached), so no
    /// namespace-registration check is performed.
    pub fn set_mount_attributes_on(
        &self,
        mount: &Arc<Mount>,
        attr_set: MountFlags,
        attr_clr: MountFlags,
        recursive: bool,
    ) -> VfsResult<()> {
        Self::apply_mount_attributes(mount, attr_set, attr_clr, recursive);
        Ok(())
    }

    fn apply_mount_attributes(
        mount: &Arc<Mount>,
        attr_set: MountFlags,
        attr_clr: MountFlags,
        recursive: bool,
    ) {
        let apply = |m: &Mount| m.set_flags((m.flags() & !attr_clr) | attr_set);
        apply(mount);
        if recursive {
            for sub in mount.collect_subtree().iter().skip(1) {
                apply(sub);
            }
        }
    }

    /// Clones the mount subtree at `source` into a detached tree (`open_tree`
    /// with `OPEN_TREE_CLONE`).
    ///
    /// The returned root is not attached to the namespace; the caller keeps the
    /// whole subtree alive (e.g. in an `open_tree` fd) until `move_mount`
    /// installs it. Children are re-grafted under their cloned parents.
    pub fn clone_mount_tree(&self, source: &Path) -> VfsResult<(Arc<Mount>, Vec<Arc<Mount>>)> {
        self.clone_mount_tree_recursive(source, true)
    }

    /// Clones the mount at `source`, optionally with its subtree.
    ///
    /// `open_tree` without `AT_RECURSIVE` clones only the named mount
    /// (`__do_loopback` uses `clone_mnt`), and with it the whole tree
    /// (`copy_tree`). Cloning the subtree unconditionally made a non-recursive
    /// request bring along mounts the caller did not ask for.
    pub fn clone_mount_tree_recursive(
        &self,
        source: &Path,
        recursive: bool,
    ) -> VfsResult<(Arc<Mount>, Vec<Arc<Mount>>)> {
        let mounts = self.mounts.lock();
        Self::require_mount(&mounts, source.mount())?;
        let new_root = Arc::new(Mount::clone_mnt(source));
        if !recursive {
            return Ok((new_root, Vec::new()));
        }
        let mut kept = vec![new_root.clone()];
        let mut clone_map: HashMap<u64, Arc<Mount>> = HashMap::new();
        clone_map.insert(source.mount().mount_id(), new_root.clone());
        let subtree = source.mount().collect_subtree_under(&source.dentry)?;
        // Clone every collected mount first, so a child can find the clone of its
        // parent regardless of the order `collect_subtree_under` produced them.
        let mut ordered: Vec<(Arc<Mount>, Path)> = Vec::new();
        for child in subtree.iter().skip(1) {
            let location = child.location().ok_or(VfsError::InvalidInput)?;
            let new_parent = clone_map
                .get(&location.mount().mount_id())
                .ok_or(VfsError::InvalidInput)?;
            let new_location = Path::new(new_parent.clone(), location.dentry.clone());
            let new_child = Arc::new(Mount::clone_mnt(&child.root_path()));
            *new_child.mnt_location.lock() = Some(new_location.clone());
            clone_map.insert(child.mount_id(), new_child.clone());
            ordered.push((new_child.clone(), new_location));
            kept.push(new_child);
        }
        // Install bottom-up. `collect_subtree_under` yields a mountpoint's stack
        // top first and each covered layer after it, while `install_child_mount`
        // replaces whatever already sits at the mountpoint and returns it. In
        // collection order the bottom layer would end up on top, so walk
        // backwards: the deepest layer installs first and every higher layer
        // records the clone it now covers, reproducing the stack.
        for (new_child, new_location) in ordered.into_iter().rev() {
            if let Some(covered) = new_location
                .mnt
                .install_child_mount(&new_location.dentry, &new_child)
            {
                *new_child.covers.lock() = Some(covered);
            }
        }
        Ok((new_root, kept))
    }

    /// Requires `mount` to be registered in this namespace (`check_mnt`).
    ///
    /// `mount_setattr` can be handed a mount through a descriptor, so the mount
    /// is not necessarily one this namespace knows; Linux's `check_mnt` refuses
    /// to change a mount that belongs to another namespace. A detached mount
    /// (an `fsmount` result) is not registered yet and is not checked.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] when the mount is unknown here.
    pub fn require_registered_mount(&self, mount: &Arc<Mount>) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        Self::require_mount(&mounts, mount)
    }

    /// Makes the mount rooted at `target` private.
    ///
    /// Detaches `target` and its subtree from every propagation peer group so
    /// later mounts on either side no longer cross namespaces. Namespace clones
    /// are linked as peers by default (bring-up model); this restores isolation.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is the root of a
    /// mount registered in this namespace.
    pub fn make_mount_private(&self, target: &Path) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        Self::registered_mount_at(&mounts, target)?;
        for mount in target.mount().collect_subtree() {
            mount.unlink_peers();
            mount.set_slave(false);
        }
        Ok(())
    }

    /// Makes the mount rooted at `target` a slave.
    ///
    /// Re-attaches `target` and its subtree to their clone-source propagation
    /// groups (bring-up bidirectional model: a slave receives mount events from
    /// its master). Namespace clones are already peers by default, so this is
    /// idempotent for them; it restores propagation after `make_mount_private`.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is the root of a
    /// mount registered in this namespace.
    pub fn make_mount_slave(&self, target: &Path) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        Self::registered_mount_at(&mounts, target)?;
        for mount in target.mount().collect_subtree() {
            mount.establish_propagation();
            mount.set_slave(true);
        }
        Ok(())
    }

    /// Makes the mount rooted at `target` shared.
    ///
    /// Re-attaches `target` and its subtree to their clone-source propagation
    /// groups (bring-up bidirectional model). Namespace clones are already peers
    /// by default, so this is idempotent for them; it restores propagation after
    /// `make_mount_private`. Accepting `MS_SHARED` also lets systemd remount the
    /// namespace root shared after `pivot_root` without rejection.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is the root of a
    /// mount registered in this namespace.
    pub fn make_mount_shared(&self, target: &Path) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        Self::registered_mount_at(&mounts, target)?;
        for mount in target.mount().collect_subtree() {
            mount.establish_propagation();
            mount.set_slave(false);
        }
        Ok(())
    }

    /// Applies a propagation request to a mount that need not be registered.
    ///
    /// `mount_setattr` accepts `AT_EMPTY_PATH` on a mount fd, which names a
    /// detached mount (`fsmount`/`open_tree` clone). Linux's `do_mount_setattr`
    /// changes propagation on such a mount too, and it becomes observable once
    /// `move_mount` attaches it, so requiring namespace registration here would
    /// reject a legal request. KVFS models no shared propagation groups, so
    /// every one of the four policies is a validated idempotent operation; this
    /// entry point only checks that `target` is a mount root.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is a mount root.
    pub fn set_mount_propagation(&self, target: &Path) -> VfsResult<()> {
        if !target.is_mount_root() {
            return Err(VfsError::InvalidInput);
        }
        Ok(())
    }

    /// Makes the mount rooted at `target` unbindable.
    ///
    /// KVFS does not yet model shared propagation groups, so an unbindable
    /// mount is behaviorally identical to a private mount. This operation only
    /// validates the target and is idempotent.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::InvalidInput`] unless `target` is the root of a
    /// mount registered in this namespace.
    pub fn make_mount_unbindable(&self, target: &Path) -> VfsResult<()> {
        self.make_mount_private(target)
    }

    fn registered_mount_at<'a>(
        mounts: &HashMap<u64, Arc<Mount>>,
        target: &'a Path,
    ) -> VfsResult<&'a Arc<Mount>> {
        if !target.is_mount_root() {
            return Err(VfsError::InvalidInput);
        }

        let mount = target.mount();
        Self::require_mount(mounts, mount)?;
        Ok(mount)
    }

    /// Linux `is_path_reachable(path_mnt, path.dentry, from)`: whether `path`
    /// lies at or below `from`, walking across mount boundaries. Equality is
    /// reachable, matching `is_subdir(dentry, dentry)`.
    fn is_reachable_from(path: &Path, from: &Path) -> bool {
        let mut current = path.clone();
        loop {
            if current.ptr_eq(from) {
                return true;
            }
            match current.parent() {
                Some(parent) => current = parent,
                None => return false,
            }
        }
    }

    /// Registers a mount that path lookup reached in this namespace but that
    /// was attached while the caller sat in another namespace.
    ///
    /// Bring-up approximation of Linux shared-subtree propagation, which KVFS
    /// lacks: Android init mounts `/data` and friends in one of its two mount
    /// namespaces (bootstrap/default) and relies on `MS_SHARED` propagation to
    /// make them first-class mounts in the other. Without this, every bind or
    /// mount whose source or target lives on such a mount fails with EINVAL
    /// (`mount none /data/data /data/user/0 bind rec`). Only mounts with no
    /// registry entry are adopted; an id registered to a different mount is
    /// still rejected by [`Self::require_mount`].
    fn adopt_propagated(mounts: &mut HashMap<u64, Arc<Mount>>, mount: &Arc<Mount>) {
        mounts
            .entry(mount.mount_id())
            .or_insert_with(|| mount.clone());
    }

    fn require_mount(mounts: &HashMap<u64, Arc<Mount>>, mount: &Arc<Mount>) -> VfsResult<()> {
        let registered = mounts.get(&mount.mount_id());
        if registered.is_some_and(|registered| Arc::ptr_eq(registered, mount)) {
            return Ok(());
        }
        // Bring-up diagnostic: Android's `/data` bind mounts fail here.
        log::warn!(
            "kvfs: require_mount miss: id={} registered_id={} same_arc={} ns_mounts={} root={:?}",
            mount.mount_id(),
            registered.is_some(),
            registered.is_some_and(|r| Arc::ptr_eq(r, mount)),
            mounts.len(),
            mount
                .root_path()
                .absolute_path()
                .ok()
                .map(|p| alloc::format!("{p}")),
        );
        Err(VfsError::InvalidInput)
    }

    /// Returns whether a mount other than `path`'s own is attached at or below
    /// `path` in this namespace.
    ///
    /// Recursive bind consults this to decide whether cloning a single mount
    /// would flatten a source subtree. It walks the namespace's registered
    /// mounts and tests each mountpoint against `path`, rather than only the
    /// source mount's direct children.
    pub fn has_mount_under(&self, path: &Path) -> bool {
        let source = path.mount();
        let mounts = self.mounts.lock();
        mounts.values().any(|mount| {
            !Arc::ptr_eq(mount, source)
                && mount
                    .location()
                    .is_some_and(|loc| Self::is_reachable_from(&loc, path))
        })
    }

    /// Unmounts one visible mount from this namespace.
    pub fn detach(&self, path: &Path) -> VfsResult<()> {
        let mut mounts = self.mounts.lock();
        let removed = Self::registered_mount_at(&mounts, path)?.clone();
        path.unmount()?;
        mounts.remove(&removed.mount_id());
        drop(mounts);
        Ok(())
    }

    /// Unmounts a visible mount tree from this namespace.
    pub fn detach_tree(&self, path: &Path) -> VfsResult<()> {
        let mut mounts = self.mounts.lock();
        let root = Self::registered_mount_at(&mounts, path)?.clone();
        let removed = root.collect_subtree();
        for mount in &removed {
            Self::require_mount(&mounts, mount)?;
        }

        path.detach_mount_subtree(&removed)?;
        for mount in &removed {
            mounts.remove(&mount.mount_id());
        }
        drop(mounts);
        Ok(())
    }

    /// Pivots the namespace root to `new_root` and relocates the previous root
    /// mount at `put_old` (Linux `pivot_root(2)`).
    ///
    /// Requirements mirror Linux `do_pivot_root()`:
    /// - `new_root` must be the root of a mount registered in this namespace
    ///   and must not be the current visible root mount (`new_mnt == root_mnt`
    ///   is a loop, `EBUSY`);
    /// - `put_old` must be a directory reachable from `new_root`
    ///   (`is_path_reachable(old_mnt, old.dentry, &new)`) and must not live in
    ///   the current root's filesystem (`old_mnt == root_mnt`, `EBUSY`).
    ///   `put_old` may coincide with `new_root` itself — OCI runtimes pivot
    ///   with `pivot_root(".", ".")`, leaving the old root covering the new
    ///   root until they `umount2(MNT_DETACH)` it;
    /// - both paths must resolve inside this namespace.
    ///
    /// After the call, `/` resolves to `new_root`'s filesystem and the previous
    /// root mount is attached at `put_old` (OCI runtimes then detach it with
    /// `umount2(MNT_DETACH)`). The caller is expected to retarget its
    /// `FsStruct` root/pwd afterwards (the syscall adapter does this), matching
    /// Linux `chroot_fs_refs`.
    ///
    /// # Errors
    ///
    /// Returns [`VfsError::ResourceBusy`] when `new_root` or `put_old` lies on
    /// the current root filesystem (Linux `EBUSY`, "loop, on the same file
    /// system"), [`VfsError::InvalidInput`] for other namespace-degenerate
    /// pivots (no stacked visible root, `new_root` equal to the visible root,
    /// `put_old` unreachable from `new_root`), and [`VfsError::NotADirectory`]
    /// when `put_old` is not a directory.
    pub fn pivot_root(
        &self,
        new_root: &Path,
        put_old: &Path,
        current_root: &Path,
    ) -> VfsResult<()> {
        let mounts = self.mounts.lock();
        let new_mnt = Self::registered_mount_at(&mounts, new_root)?.clone();
        // Linux resolves `pivot_root(2)` against the caller's root, which may
        // differ from the namespace root after `chroot(2)`.
        let old_mnt = current_root.clone().resolve_final_mount().mnt.clone();
        let root_mount = self.root.clone();

        // The caller's root must overmount the structural root: a bare root
        // mount has nothing to pivot away from.
        if Arc::ptr_eq(&old_mnt, &root_mount) {
            return Err(VfsError::InvalidInput);
        }
        // The surgery below rearranges the namespace root stack, so it requires
        // the caller's visible root to be the namespace's visible root. A
        // caller root moved by `chroot(2)` is not supported yet; reject it
        // instead of rearranging an unrelated mount.
        if !Arc::ptr_eq(&old_mnt, &self.root_path().resolve_final_mount().mnt) {
            return Err(VfsError::InvalidInput);
        }
        // Linux: `new_mnt == root_mnt || old_mnt == root_mnt` -> EBUSY ("loop,
        // on the same file system").
        if Arc::ptr_eq(&new_mnt, &old_mnt) || Arc::ptr_eq(put_old.mount(), &old_mnt) {
            return Err(VfsError::ResourceBusy);
        }
        if !put_old.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        // Linux: `is_path_reachable(old_mnt, old.dentry, &new)`. `put_old`
        // must lie inside `new_root`'s subtree; equality is allowed.
        if !Self::is_reachable_from(put_old, new_root) {
            return Err(VfsError::InvalidInput);
        }

        // Serialize against concurrent mount-tree mutation on every inode the
        // surgery touches. Take the locks in the same total order as the rename
        // path (an ancestor before its descendant, then a stable pointer
        // tiebreak), so a concurrent multi-inode acquisition cannot ABBA against
        // this surgery. Inodes are never taken twice because
        // `lock_inode_exclusive` is a non-reentrant write lock.
        let new_parent_path = new_mnt.location().ok_or(VfsError::InvalidInput)?;
        // Linux `root_parent`/`root_mp`: the old root's own parent mount and
        // mountpoint, where `new_mnt` takes over. The visible root may sit
        // anywhere in the stack over the structural root, not only at the
        // direct child position.
        let old_parent_path = old_mnt.location().ok_or(VfsError::InvalidInput)?;
        let mut targets: Vec<(Arc<VfsInode>, Vec<usize>)> = Vec::new();
        let mut push_target = |path: &Path| {
            let inode = path.inode();
            if !targets.iter().any(|(held, _)| Arc::ptr_eq(held, &inode)) {
                targets.push((inode, path.dentry.inode_lock_key()));
            }
        };
        push_target(&old_parent_path);
        push_target(&new_parent_path);
        push_target(put_old);
        targets.sort_by(|left, right| left.1.cmp(&right.1));
        let _guards: Vec<_> = targets
            .iter()
            .map(|(inode, _)| inode.lock_inode_exclusive())
            .collect();

        // Re-validate under the locks: the mount stacks read while resolving the
        // paths may have changed before these inode locks were acquired. The
        // surgery below assumes the old visible root is attached exactly at its
        // own parent mountpoint, so verify it and fail instead of asserting
        // inside the critical section.
        let (old_parent_mount, old_parent_dentry) =
            (old_parent_path.mnt.clone(), old_parent_path.dentry.clone());
        if !old_parent_mount
            .child_mount_at(&old_parent_dentry)
            .is_some_and(|mounted| Arc::ptr_eq(&mounted, &old_mnt))
        {
            return Err(VfsError::InvalidInput);
        }

        // 1. Detach `new_mnt` from its old parent, restoring whatever mount it
        //    covered at its original location.
        let (new_parent_mount, new_parent_dentry) =
            (new_parent_path.mnt.clone(), new_parent_path.dentry.clone());
        mount_edge_detach(&new_parent_mount, &new_parent_dentry, &new_mnt);

        // 2. Stack `new_mnt` over the old visible root at the old root's own
        //    mountpoint (`attach_mnt(new_mnt, root_parent, root_mp)`),
        //    temporarily holding the old root in its `covers` slot. The
        //    re-validation above guarantees this returns the old visible root.
        *new_mnt.covers.lock() = old_parent_mount.install_child_mount(&old_parent_dentry, &new_mnt);
        *new_mnt.mnt_location.lock() = Some(old_parent_path);

        // 3. Take the old visible root out of the stack. The chain it covered
        //    at the root (usually empty) stays covered under `new_mnt`,
        //    matching Linux's stack-preserving move.
        let chain_below = old_mnt.covers.lock().take();
        old_mnt.detach();
        if let Some(chain) = chain_below {
            *new_mnt.covers.lock() = Some(chain);
        }

        // 4. Attach the old root at `put_old`, preserving any mount stacked
        //    there (it becomes `old_mnt`'s covered layer).
        if let Some(covered) = put_old.mnt.install_child_mount(&put_old.dentry, &old_mnt) {
            *old_mnt.covers.lock() = Some(covered);
        }
        *old_mnt.mnt_location.lock() = Some(put_old.clone());

        drop(mounts);
        Ok(())
    }
}

/// Removes `mount` from `parent`'s child set at `dentry`, restoring whatever
/// mount it covered there, and clears the mount's location pointer.
///
/// Infallible: callers hold the namespace registry lock and the affected inode
/// inode-exclusive locks (see [`MntNamespace::pivot_root`]).
fn mount_edge_detach(parent: &Mount, dentry: &Dentry, mount: &Arc<Mount>) {
    match mount.covers.lock().take() {
        Some(covered) => {
            parent.install_child_mount(dentry, &covered);
        }
        None => parent.remove_child_mount(dentry),
    }
    mount.detach();
}

/// Result of cloning a mount namespace and retargeting filesystem context paths.
#[derive(Debug)]
pub struct NamespaceClone {
    /// The cloned mount namespace.
    pub namespace: Arc<MntNamespace>,
    /// The old filesystem root path retargeted into the cloned namespace.
    pub root: Path,
    /// The old current working directory path retargeted into the cloned namespace.
    pub pwd: Path,
}

/// `struct mount`.
#[derive(Debug)]
pub struct Mount {
    mnt: VfsMount,
    mnt_location: Mutex<Option<Path>>,
    mnt_mounts: Mutex<HashMap<DentryKey, Weak<Self>>>,
    mnt_id: u64,
    /// Mount that this one covers (for overmount).
    ///
    /// When a new mount is created at a location that already has a mount,
    /// the old mount is stored here so it can be restored on unmount.
    covers: Mutex<Option<Arc<Self>>>,
    mnt_devname: Option<String>,
    /// Shared-propagation peers: mounts linked through `make_mount_shared` /
    /// `make_mount_slave`. A new child mount installed on this mount is
    /// propagated to every peer so a mount added after `unshare` remains
    /// visible in the cloned namespace (Linux shared/slave propagation,
    /// bring-up bidirectional model). Private by default: peers are only
    /// established when userspace requests shared/slave propagation.
    mnt_peers: Mutex<Vec<Weak<Self>>>,
    /// The mount this one was cloned from (namespace clone source). Linux
    /// `copy_tree` records the master so a later `MS_SLAVE`/`MS_SHARED` can
    /// attach this mount to the source's propagation group.
    mnt_master: Mutex<Weak<Self>>,
    /// `MS_SLAVE`: this mount receives mount events from its peer group but
    /// never propagates its own (Linux one-way master -> slave propagation).
    /// Android's zygote marks every app namespace slave before mounting the
    /// per-app data isolation tmpfs; propagating those back would hide every
    /// later app's data directories.
    mnt_is_slave: core::sync::atomic::AtomicBool,
}

impl Mount {
    /// Creates a root mount with per-mount flags and device name.
    pub fn new_root_with_flags_and_devname(
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
    ) -> Arc<Self> {
        Arc::new(Self::new_detached(fs, flags, devname))
    }

    fn new_detached(fs: &Arc<SuperBlock>, flags: MountFlags, devname: Option<&str>) -> Self {
        Self::try_new_detached(fs, flags, devname, None)
            .expect("unchecked mount activation cannot reject flags")
            .expect("a dying or dead superblock cannot be mounted")
    }

    fn try_new_detached(
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
        requested_superblock_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<Option<Self>> {
        let Some(mnt) = VfsMount::try_new(fs, flags, requested_superblock_flags)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            mnt,
            mnt_location: Mutex::default(),
            mnt_mounts: Mutex::default(),
            mnt_id: MOUNT_ID_COUNTER.fetch_add(1, Ordering::Relaxed),
            covers: Mutex::default(),
            mnt_devname: devname.map(|s| s.to_string()),
            mnt_peers: Mutex::default(),
            mnt_is_slave: core::sync::atomic::AtomicBool::new(false),
            mnt_master: Mutex::default(),
        }))
    }

    fn clone_mnt(source: &Path) -> Self {
        // Linux `clone_mnt`: a copy of a slave mount is itself a slave of the
        // same master (`CL_SLAVE`), never a peer that sends events back.
        let is_slave = source.mount().mnt_is_slave.load(Ordering::Acquire);
        Self {
            mnt: VfsMount::clone_from_path(source),
            mnt_location: Mutex::default(),
            mnt_mounts: Mutex::default(),
            mnt_id: MOUNT_ID_COUNTER.fetch_add(1, Ordering::Relaxed),
            covers: Mutex::default(),
            mnt_devname: source.mount().mnt_devname.clone(),
            mnt_peers: Mutex::default(),
            mnt_is_slave: core::sync::atomic::AtomicBool::new(is_slave),
            mnt_master: Mutex::default(),
        }
    }

    fn into_arc_at(mut self, location_in_parent: Option<Path>) -> Arc<Self> {
        self.mnt_location = Mutex::new(location_in_parent);
        Arc::new(self)
    }

    /// Creates a root mount for a filesystem.
    pub fn new_root(fs: &Arc<SuperBlock>) -> Arc<Self> {
        Self::new_root_with_flags_and_devname(fs, MountFlags::empty(), None)
    }

    /// Creates a root mount with per-mount flags.
    pub fn new_root_with_flags(fs: &Arc<SuperBlock>, flags: MountFlags) -> Arc<Self> {
        Self::new_root_with_flags_and_devname(fs, flags, None)
    }

    /// Return a `Path` representing the mount root.
    pub fn root_path(self: &Arc<Self>) -> Path {
        Path::new(self.clone(), self.mnt.mnt_root.clone())
    }

    /// Returns the superblock mounted at this mount object.
    pub fn super_block(&self) -> &Arc<SuperBlock> {
        &self.mnt.mnt_sb
    }

    /// Returns the VFS-wide flags for this mount's superblock.
    pub fn super_block_flags(&self) -> SuperBlockFlags {
        self.super_block().flags()
    }

    /// Returns the filesystem type name for this mount.
    pub fn filesystem_name(&self) -> &str {
        self.super_block().name()
    }

    /// Returns filesystem statistics for this mount.
    pub fn filesystem_stat(&self) -> VfsResult<StatFs> {
        self.super_block().stat_dentry(&self.mnt.mnt_root)
    }

    /// Allocates an opened pseudo file on this mount.
    pub fn alloc_file_pseudo(
        self: &Arc<Self>,
        inode: Arc<VfsInode>,
        name: &str,
        flags: FMode,
        open_flags: OpenFlags,
        f_op: Arc<dyn FileOperations>,
        cred: Arc<Cred>,
    ) -> VfsResult<Arc<VfsFile>> {
        let dentry = Dentry::new_file_from_inode(inode, None, name.to_string());
        dentry.bind_super_block(self.super_block());
        let path = Path::new(self.clone(), dentry);
        let mut file = VfsFileBuilder::from_path_state(path, flags, open_flags, f_op, cred);
        file.mark_opened()?;
        // Linux file_init_path accounting for opens built outside do_dentry_open.
        if flags.contains(FMode::READ) && !flags.contains(FMode::WRITE) {
            file.inode()?.acquire_read_access();
        }
        file.finish()
    }

    /// Returns the path in the parent mount.
    pub fn location(&self) -> Option<Path> {
        self.mnt_location.lock().clone()
    }

    /// Returns whether this mount has no parent mount.
    pub fn is_root(&self) -> bool {
        self.mnt_location.lock().is_none()
    }

    /// Returns the mount namespace identity assigned to this mount object.
    pub fn mount_id(self: &Arc<Self>) -> u64 {
        self.mnt_id
    }

    /// Returns the device name for this mount, if set.
    pub fn devname(&self) -> Option<&str> {
        self.mnt_devname.as_deref()
    }

    /// Returns the device identity exposed by mounted inode metadata.
    /// Block-backed filesystems use their canonical backing device number.
    /// Anonymous mounts retain a major-zero identity.
    pub fn device_id(self: &Arc<Self>) -> u64 {
        self.super_block().block_device().map_or_else(
            || crate::DeviceId::new(0, self.mnt_id as u32).0,
            |device| device.device_number().0,
        )
    }

    /// Returns this mount's flags.
    pub fn flags(&self) -> MountFlags {
        self.mnt.flags()
    }

    fn set_flags(&self, flags: MountFlags) {
        self.mnt.set_flags(flags);
    }

    /// Returns whether this mountpoint is mounted read-only.
    pub fn is_readonly(&self) -> bool {
        self.flags().contains(MountFlags::RDONLY)
    }

    /// Returns a snapshot of direct child mounts currently attached here.
    pub fn children(self: &Arc<Self>) -> Vec<Arc<Self>> {
        self.mnt_mounts
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn covered_mount(&self) -> Option<Arc<Self>> {
        self.covers.lock().clone()
    }

    /// Whether `self` is `root` or lies anywhere in its subtree.
    ///
    /// Walks parent links upward, so a mount that covers `root` or sits under
    /// it answers true; a cycle in the parent chain cannot exist here because
    /// this check is what prevents one from being created.
    pub fn is_in_subtree_of(self: &Arc<Self>, root: &Arc<Self>) -> bool {
        let mut current = Some(self.clone());
        while let Some(mount) = current {
            if Arc::ptr_eq(&mount, root) {
                return true;
            }
            current = mount.location().map(|location| location.mount().clone());
        }
        false
    }

    fn collect_subtree(self: &Arc<Self>) -> Vec<Arc<Self>> {
        let mut mounts = vec![self.clone()];
        let mut index = 0;
        while index < mounts.len() {
            let mount = mounts[index].clone();
            for child in mount.children() {
                let mut layer = Some(child);
                while let Some(mount) = layer {
                    layer = mount.covered_mount();
                    mounts.push(mount);
                }
            }
            index += 1;
        }
        mounts
    }

    /// Collects this mount plus the submounts at or under `dentry`, parents
    /// before children.
    ///
    /// A recursive bind or `open_tree` clone of a subdirectory must clone only
    /// the mounts beneath that directory, not the whole containing mount: the
    /// latter re-clones unrelated subtrees and, when the destination lives
    /// under the source, the clone's own previously-grafted tree, growing the
    /// namespace without bound. Linux `copy_tree` roots the clone at the source
    /// path for the same reason. Only the top mount's direct children need the
    /// ancestry test; deeper descendants lie under `dentry` by construction.
    fn collect_subtree_under(self: &Arc<Self>, dentry: &Dentry) -> VfsResult<Vec<Arc<Self>>> {
        let mut mounts = vec![self.clone()];
        let mut index = 0;
        while index < mounts.len() {
            let mount = mounts[index].clone();
            for child in mount.children() {
                if index == 0 {
                    let location = child.location().ok_or(VfsError::InvalidInput)?;
                    if !dentry.is_ancestor_of(&location.dentry)? {
                        continue;
                    }
                }
                let mut layer = Some(child);
                while let Some(mount) = layer {
                    layer = mount.covered_mount();
                    mounts.push(mount);
                }
            }
            index += 1;
        }
        Ok(mounts)
    }

    fn child_mount_at(&self, dentry: &Dentry) -> Option<Arc<Self>> {
        let key = dentry.key();
        let mut mounts = self.mnt_mounts.lock();
        let mount = mounts.get(&key).and_then(Weak::upgrade);
        if mount.is_none() {
            mounts.remove(&key);
        }
        mount
    }

    fn install_child_mount(&self, mountpoint: &Dentry, mount: &Arc<Self>) -> Option<Arc<Self>> {
        self.mnt_mounts
            .lock()
            .insert(mountpoint.key(), Arc::downgrade(mount))
            .and_then(|old| old.upgrade())
    }

    fn remove_child_mount(&self, mountpoint: &Dentry) {
        self.mnt_mounts.lock().remove(&mountpoint.key());
    }

    /// Links two mounts as shared-propagation peers (bidirectional, idempotent).
    fn link_peer(self: &Arc<Self>, other: &Arc<Self>) {
        if Arc::ptr_eq(self, other) {
            return;
        }
        {
            let mut peers = self.mnt_peers.lock();
            if peers
                .iter()
                .any(|w| w.upgrade().is_some_and(|m| Arc::ptr_eq(&m, other)))
            {
                return;
            }
            peers.push(Arc::downgrade(other));
        }
        let mut other_peers = other.mnt_peers.lock();
        if !other_peers
            .iter()
            .any(|w| w.upgrade().is_some_and(|m| Arc::ptr_eq(&m, self)))
        {
            other_peers.push(Arc::downgrade(self));
        }
    }

    /// Attaches this mount to its clone source's propagation group (MS_SLAVE /
    /// MS_SHARED). Private mounts without a living master stay private.
    fn establish_propagation(self: &Arc<Self>) {
        let master = self.mnt_master.lock().upgrade();
        if let Some(master) = master {
            self.link_peer(&master);
        }
    }

    fn set_slave(&self, slave: bool) {
        self.mnt_is_slave.store(slave, Ordering::Release);
    }

    /// Removes this mount from every peer group (make-private).
    fn unlink_peers(self: &Arc<Self>) {
        let peers: Vec<Arc<Self>> = self
            .mnt_peers
            .lock()
            .drain(..)
            .filter_map(|w| w.upgrade())
            .collect();
        for peer in peers {
            peer.mnt_peers
                .lock()
                .retain(|w| w.upgrade().is_some_and(|m| !Arc::ptr_eq(&m, self)));
        }
    }

    /// Propagates a newly installed child mount to every peer mount so the
    /// mountpoint is visible in cloned namespaces. The same child mount object
    /// is shared (bring-up model); each peer indexes it under the mountpoint
    /// dentry key, which is identical across namespace clones.
    fn propagate_child_mount(self: &Arc<Self>, mountpoint: &Dentry, child: &Arc<Self>) {
        // A slave keeps its own mounts private (one-way propagation).
        if self.mnt_is_slave.load(Ordering::Acquire) {
            return;
        }
        let peers: Vec<Arc<Self>> = self
            .mnt_peers
            .lock()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        for peer in peers {
            if Arc::ptr_eq(&peer, self) {
                continue;
            }
            peer.install_child_mount(mountpoint, child);
        }
    }

    fn detach(&self) {
        self.mnt_location.lock().take();
    }
}

/// A created entry together with the directory it was created in.
///
/// The parent identity and the entry name are captured inside the creating
/// operation, from the parent the operation itself used, because the created
/// dentry's own location is mutable afterwards: a concurrent rename could
/// otherwise make a later `path.parent()`/`path.name()` describe a different
/// directory and name than the creation touched.
#[derive(Clone, Debug)]
pub struct CreatedEntry {
    /// The created entry.
    pub path: Path,
    /// The name the entry was created under.
    pub name: alloc::string::String,
    /// Pinned inode of the directory that received the entry.
    pub parent: Arc<VfsInode>,
}

/// A resolved location within a mountpoint.
#[derive(Clone, Debug)]
pub struct Path {
    mnt: Arc<Mount>,
    dentry: Dentry,
}

/// A pathname rendered relative to a process root.
#[derive(Debug, Eq, PartialEq)]
pub enum RenderedPath {
    /// The location is reachable below the requested root.
    Reachable(PathBuf),
    /// The location is outside the requested root.
    Unreachable(PathBuf),
}

impl Path {
    /// Create a `struct path` from a mount and dentry.
    pub fn new(mnt: Arc<Mount>, dentry: Dentry) -> Self {
        Self { mnt, dentry }
    }

    pub(crate) fn with_dentry(&self, dentry: Dentry) -> Self {
        Self::new(self.mnt.clone(), dentry)
    }

    /// Returns the mount containing this path.
    pub fn mount(&self) -> &Arc<Mount> {
        &self.mnt
    }

    /// Returns `true` if this path's dentry is its mount's root dentry.
    ///
    /// This is the Linux `path_mounted` / `STATX_ATTR_MOUNT_ROOT` condition
    /// (`dentry == mnt_root`), independent of whether the mount is currently
    /// the topmost one at its mountpoint: a mount root captured through an
    /// fd/cwd before an overmount still reports `true`.
    pub fn dentry_is_mount_root(&self) -> bool {
        self.dentry.ptr_eq(&self.mnt.mnt.mnt_root)
    }

    /// Returns `true` if this path is the root of the mount currently
    /// attached at its mountpoint.
    ///
    /// Unlike [`Self::dentry_is_mount_root`], this also requires the mount to
    /// be the parent's topmost child mount, so a covered (overmounted) mount
    /// root reports `false`. Mount/umount and mount-stacking validation need
    /// this "currently attached" semantics, not the statx attribute.
    pub fn is_mount_root(&self) -> bool {
        if !self.dentry_is_mount_root() {
            return false;
        }

        self.mnt.location().is_none_or(|parent_path| {
            parent_path
                .mnt
                .child_mount_at(&parent_path.dentry)
                .is_some_and(|mount| Arc::ptr_eq(&mount, &self.mnt))
        })
    }

    /// Returns the superblock containing this location.
    pub(crate) fn super_block(&self) -> &Arc<SuperBlock> {
        self.mnt.super_block()
    }

    /// Returns filesystem statistics for this path.
    pub fn filesystem_stat(&self) -> VfsResult<StatFs> {
        self.super_block().stat_dentry(&self.dentry)
    }

    /// Reads filesystem-specific file attributes for this path.
    pub fn fileattr_get(&self) -> VfsResult<FileAttr> {
        self.inode().fileattr_get()
    }

    /// Changes filesystem-specific file attributes for this path.
    pub fn fileattr_set(&self, mut attributes: FileAttr, cred: &Cred) -> VfsResult<()> {
        use linux_raw_sys::general::{
            FS_APPEND_FL, FS_DAX_FL, FS_EXTENT_FL, FS_IMMUTABLE_FL, FS_NOATIME_FL, FS_NODUMP_FL,
            FS_PROJINHERIT_FL, FS_SYNC_FL, FS_VERITY_FL,
        };

        const COMMON: u32 = FS_SYNC_FL
            | FS_IMMUTABLE_FL
            | FS_APPEND_FL
            | FS_NODUMP_FL
            | FS_NOATIME_FL
            | FS_DAX_FL
            | FS_PROJINHERIT_FL
            | FS_VERITY_FL;

        let _write_guard = self.lock_writable_mount()?;
        let inode = self.inode();
        // Immutability is an exec-security input; serialize the flag change
        // with sampling and with privilege revocation.
        let _inode_guard = inode.lock_inode_exclusive();
        let inode_ns = self.dentry.user_namespace();
        let metadata = inode.metadata();
        if cred.fsuid() != metadata.uid
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &inode_ns,
                &metadata,
                kcred::CAP_FOWNER,
            )
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let _data_guard = inode.lock_data();
        let old = inode.fileattr_get()?;
        if attributes.flags_valid {
            attributes.project_id = old.project_id;
        } else {
            attributes.flags =
                (attributes.flags & !FS_VERITY_FL) | (old.flags & (!COMMON | FS_VERITY_FL));
        }
        if (old.flags ^ attributes.flags) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0
            && !cred.has_cap(kcred::CAP_LINUX_IMMUTABLE)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        if attributes.project_id != old.project_id && attributes.project_id == u32::MAX {
            return Err(VfsError::InvalidInput);
        }
        let needs_mapping_flush = inode.node_type() == NodeType::RegularFile
            && ((attributes.flags & !old.flags) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0
                || (attributes.flags ^ old.flags) & FS_EXTENT_FL != 0);
        if needs_mapping_flush {
            inode
                .address_space()
                .with_quiesced_mappings(|| inode.fileattr_set(attributes))
        } else {
            inode.fileattr_set(attributes)
        }
    }

    /// Synchronizes the filesystem containing this path.
    pub fn sync_filesystem(&self) -> VfsResult<()> {
        self.super_block().sync_fs()
    }

    /// Returns the maximum regular-file size allowed on this path.
    pub fn max_file_size(&self) -> u64 {
        self.super_block().max_file_size()
    }

    /// Returns this path's inode identity.
    pub fn inode(&self) -> Arc<VfsInode> {
        self.dentry.vfs_inode()
    }

    /// Returns a stable key for this path's inode identity.
    pub fn inode_key(&self) -> usize {
        Arc::as_ptr(&self.inode()) as usize
    }

    /// Returns a weak reference to this path's inode identity.
    pub fn weak_inode(&self) -> Weak<VfsInode> {
        Arc::downgrade(&self.inode())
    }

    /// Returns this path's node type.
    pub fn node_type(&self) -> NodeType {
        self.inode().node_type()
    }

    /// Returns whether this path names a directory.
    pub fn is_dir(&self) -> bool {
        self.node_type() == NodeType::Directory
    }

    /// Returns whether this path names a regular file.
    pub fn is_regular_file(&self) -> bool {
        self.node_type() == NodeType::RegularFile
    }

    /// Returns whether this path names a non-directory file.
    pub fn is_file(&self) -> bool {
        !self.is_dir()
    }

    /// Returns whether this path names a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.node_type() == NodeType::Symlink
    }

    /// Attempt to downcast this path's inode-private state.
    pub fn downcast_node<T: core::any::Any + Send + Sync>(&self) -> VfsResult<Arc<T>> {
        self.inode().downcast()
    }

    /// Returns the underlying directory entry.
    pub fn dentry(&self) -> &Dentry {
        &self.dentry
    }

    /// Returns a cached child inode or inserts a filesystem-created child.
    pub fn cached_child_inode_or_insert_with(
        &self,
        name: &str,
        create: impl FnOnce(&Dentry, String) -> Dentry,
    ) -> u64 {
        if let Some(entry) = self
            .dentry
            .lookup_cache(name)
            .filter(Dentry::is_really_positive)
        {
            return entry.inode();
        }

        let name = name.to_string();
        let entry = create(&self.dentry, name.clone());
        self.dentry
            .insert_cache(name, entry.clone())
            .filter(Dentry::is_really_positive)
            .unwrap_or(entry)
            .inode()
    }

    /// Returns metadata for the inode referenced by this location.
    pub fn metadata(&self) -> Metadata {
        self.dentry.vfs_inode().metadata()
    }

    /// Checks access to this location's inode.
    pub fn permission(&self, permission: Permission, cred: &Cred) -> VfsResult<()> {
        self.inode().permission(permission, cred)
    }

    /// Returns a snapshot of this location's name within its parent directory.
    pub fn name(&self) -> String {
        self.dentry.name_snapshot()
    }

    /// Returns the parent location, if any.
    pub fn parent(&self) -> Option<Self> {
        if !self.dentry.ptr_eq(&self.mnt.mnt.mnt_root) {
            return Some(self.with_dentry(self.dentry.parent()?));
        }
        self.mnt.location()?.parent()
    }

    /// Returns `true` if this is the root of a mount tree.
    pub fn is_root(&self) -> bool {
        self.mnt.is_root() && self.dentry.is_root_of_mount()
    }

    /// Build the absolute path for this location.
    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        if !self.dentry.ptr_eq(&self.mnt.mnt.mnt_root)
            && let Some(dynamic_name) = self.dentry.dynamic_name()?
        {
            return Ok(PathBuf::from(dynamic_name));
        }

        let (_, components) = self.render_components(None)?;
        Ok(Self::components_to_path(&components))
    }

    /// Renders this location relative to `root` with mount-aware reachability.
    pub fn render_from(&self, root: &Self) -> VfsResult<RenderedPath> {
        let (is_reachable, components) = self.render_components(Some(root))?;
        let path = Self::components_to_path(&components);
        Ok(if is_reachable {
            RenderedPath::Reachable(path)
        } else {
            RenderedPath::Unreachable(path)
        })
    }

    /// Builds this location's path below `root`.
    ///
    /// Returns [`VfsError::NotFound`] when the location is outside `root`.
    pub fn path_below(&self, root: &Self) -> VfsResult<PathBuf> {
        match self.render_from(root)? {
            RenderedPath::Reachable(path) => Ok(path),
            RenderedPath::Unreachable(_) => Err(VfsError::NotFound),
        }
    }

    fn render_components(&self, root: Option<&Self>) -> VfsResult<(bool, Vec<String>)> {
        let mut components = Vec::new();
        let mut current = self.clone();
        loop {
            if root.is_some_and(|root| current.ptr_eq(root)) {
                return Ok((true, components));
            }

            if !current.dentry.ptr_eq(&current.mnt.mnt.mnt_root) {
                components.push(current.name());
                let Some(parent) = current.dentry.parent() else {
                    return Ok((root.is_none(), components));
                };
                current = current.with_dentry(parent);
                continue;
            }

            let Some(mountpoint) = current.mnt.location() else {
                return Ok((root.is_none(), components));
            };
            // Continue from the mountpoint itself (Linux `prepend_path`): the
            // mountpoint may be the root of another mount (a bind mount of a
            // directory onto itself, or a mount moved onto `/`), whose root
            // dentry name is not a path component — the loop top then hops to
            // that mount's own location instead of pushing the name.
            current = mountpoint;
        }
    }

    fn components_to_path(components: &[String]) -> PathBuf {
        iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect()
    }

    /// Returns a display pathname for this location.
    pub fn display_path(&self) -> VfsResult<String> {
        Ok(self.absolute_path()?.to_string())
    }

    /// Returns `true` if this location references the same entry.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mnt, &other.mnt) && self.dentry.ptr_eq(&other.dentry)
    }

    /// Returns `true` if both locations point at the same VFS inode identity.
    pub fn is_same_inode(&self, other: &Self) -> bool {
        self.dentry.is_same_inode(&other.dentry)
    }

    /// Returns whether this path's mount is read-only.
    pub fn is_mount_readonly(&self) -> bool {
        self.mnt.is_readonly()
    }

    /// Returns whether this path is effectively read-only.
    pub fn is_effectively_readonly(&self) -> bool {
        self.is_mount_readonly() || self.super_block().is_readonly()
    }

    /// Ensures this path's mount allows modification.
    pub fn check_writable_mount(&self) -> VfsResult<()> {
        if self.is_effectively_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        Ok(())
    }

    pub(crate) fn lock_writable_mount(&self) -> VfsResult<crate::RwLockReadGuard<'_, ()>> {
        let guard = self.super_block().start_write()?;
        self.check_writable_mount()?;
        Ok(guard)
    }

    pub(crate) fn touch_atime(&self) {
        let Ok(_write_guard) = self.lock_writable_mount() else {
            return;
        };

        let mount_flags = self.mnt.flags();
        let super_block_flags = self.super_block().flags();
        if self.inode().flags().contains(crate::NodeFlags::NO_ATIME)
            || mount_flags.contains(MountFlags::NOATIME)
            || super_block_flags.contains(SuperBlockFlags::NOATIME)
            || (self.inode().node_type() == NodeType::Directory
                && (mount_flags.contains(MountFlags::NODIRATIME)
                    || super_block_flags.contains(SuperBlockFlags::NODIRATIME)))
        {
            return;
        }

        let inode = self.inode();
        let now = inode.current_time();
        let times = inode.times();
        if mount_flags.contains(MountFlags::RELATIME)
            && times.modified_at < times.accessed_at
            && times.changed_at < times.accessed_at
            && now
                .duration_since(times.accessed_at)
                .unwrap_or(TimeSpan::ZERO)
                < TimeSpan::from_secs(24 * 60 * 60)
        {
            return;
        }
        if times.accessed_at == now {
            return;
        }

        // Linux treats atime persistence as best effort so a read that already
        // completed is never converted into an update-time failure.
        let _ = inode.update_time(self.dentry(), now, InodeUpdateTime::Access);
    }

    pub(crate) fn update_cmtime(&self) -> VfsResult<()> {
        if self.is_effectively_readonly() {
            return Ok(());
        }

        let inode = self.inode();
        let now = inode.current_time();
        inode.update_time(self.dentry(), now, InodeUpdateTime::ChangeAndModification)
    }

    /// Computes the mode bits Linux leaves after changing a node's owner.
    ///
    /// `chown_common()` excludes directories from the set-ID cleanup. For
    /// other node types it always clears set-UID and asks
    /// `setattr_should_drop_sgid()` whether set-GID must also go: set-GID is
    /// dropped when group-execute is set or when the pre-chown GID is not a
    /// member group and the caller lacks effective `CAP_FSETID`.
    ///
    /// When that cleanup actually changes a bit, Linux generates an
    /// `ATTR_MODE` update. `setattr_prepare()` then clears set-GID if the
    /// caller is not in the *new* GID and lacks `CAP_FSETID`; `setattr_copy()`
    /// repeats that check against the updated inode. Apply the same condition
    /// only on a generated mode change: a GID-only chown that leaves both
    /// set-ID bits untouched does not pass through the mode path.
    fn chown_mode(
        mode: Umode,
        old_uid: u32,
        old_gid: u32,
        new_gid: Option<crate::kid::Kgid>,
        cred: &Cred,
        _caller_ns: &Arc<kcred::UserNamespace>,
    ) -> NodePermission {
        let permission = mode.permission();
        if mode.node_type() == NodeType::Directory {
            return permission;
        }

        let mut result = permission;
        result.remove(NodePermission::SET_UID);
        if permission.contains(NodePermission::SET_GID) {
            let old_group_ok =
                crate::permission::capable_wrt_inode_ids(cred, old_uid, old_gid, kcred::CAP_FSETID)
                    || cred.in_group(old_gid);
            if permission.contains(NodePermission::GROUP_EXEC) || !old_group_ok {
                result.remove(NodePermission::SET_GID);
            }
        }
        if result.bits() != permission.bits()
            && new_gid.is_some_and(|gid| {
                !crate::permission::capable_wrt_inode_ids(
                    cred,
                    old_uid,
                    gid.as_raw(),
                    kcred::CAP_FSETID,
                ) && !cred.in_group(gid.as_raw())
            })
        {
            result.remove(NodePermission::SET_GID);
        }
        result
    }

    /// Changes this inode's owner after applying Linux chown/chgrp authorization.
    ///
    /// The `uid`/`gid` arguments are interpreted in the caller's user
    /// namespace and stored as global values (`Kuid`/`Kgid` projection).
    /// Unmapped IDs fail with `EINVAL` instead of being stored raw. The
    /// `CAP_CHOWN` override uses Linux `capable_wrt_inode_uidgid`: it is
    /// evaluated in the caller's user namespace and requires the inode IDs to
    /// be mapped there.
    pub fn chown(&self, uid: Option<u32>, gid: Option<u32>, cred: &Cred) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        let inode = self.inode();
        // Linux `chown_common()` samples, authorizes and commits under the
        // inode lock. Taking the inode lock before the snapshot keeps a
        // concurrent chown from losing the other's fields or authorizing
        // against an owner/mode that is already stale.
        let _inode_guard = inode.lock_inode_exclusive();
        let metadata = self.metadata();
        let inode_ns = self.dentry.user_namespace();
        let caller_ns = cred.user_ns_arc().clone();

        let uid_kuid = uid.map(|uid| crate::kid::Kuid::from_inside(uid, &caller_ns));
        let gid_kgid = gid.map(|gid| crate::kid::Kgid::from_inside(gid, &caller_ns));
        if uid_kuid.is_some_and(crate::kid::Kuid::is_invalid)
            || gid_kgid.is_some_and(crate::kid::Kgid::is_invalid)
        {
            return Err(VfsError::from(kerrno::LinuxError::EINVAL));
        }
        inode.check_mutable()?;

        // Stored IDs are global values; compare the caller's filesystem ID
        // through the same projection so identity checks stay valid for
        // callers inside a child namespace.
        let fsuid_global = crate::kid::Kuid::from_raw(cred.fsuid());
        let is_owner = fsuid_global.as_raw() == metadata.uid;
        let can_chown = crate::permission::capable_wrt_inode_uidgid(
            cred,
            &inode_ns,
            &metadata,
            kcred::CAP_CHOWN,
        );

        if uid.is_some_and(|_| {
            !can_chown && (!is_owner || uid_kuid != Some(crate::kid::Kuid::from_raw(metadata.uid)))
        }) {
            return Err(VfsError::OperationNotPermitted);
        }
        let new_gid_in_group = gid_kgid.is_some_and(|gid| cred.in_group(gid.as_raw()));
        if gid.is_some_and(|_| {
            !can_chown
                && (!is_owner
                    || (gid_kgid != Some(crate::kid::Kgid::from_raw(metadata.gid))
                        && !new_gid_in_group))
        }) {
            return Err(VfsError::OperationNotPermitted);
        }

        let new_gid = gid_kgid.map_or(metadata.gid, crate::kid::Kgid::as_raw);
        let mode = Self::chown_mode(
            metadata.mode,
            metadata.uid,
            metadata.gid,
            gid_kgid,
            cred,
            &caller_ns,
        );
        // Linux `chown_common()` turns the set-ID cleanup into an `ATTR_MODE`
        // update, and `setattr_prepare()` authorizes that generated mode change
        // through inode ownership or effective `CAP_FOWNER` — not through
        // `CAP_CHOWN`/`CAP_FSETID`. `chown(-1, -1)` therefore remains a
        // successful no-op for an unrelated caller unless it would actually
        // clear a set-ID bit.
        if mode.bits() != metadata.mode.permission().bits()
            && fsuid_global.as_raw() != metadata.uid
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &inode_ns,
                &metadata,
                kcred::CAP_FOWNER,
            )
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let stored_uid = match uid_kuid {
            Some(kuid) => kuid.as_raw(),
            None => metadata.uid,
        };
        // Linux `setattr_prepare()` handles `ATTR_KILL_PRIV` before the
        // metadata commit, so a failed capability removal leaves the owner and
        // mode untouched. The reverse failure is not transactional and leaves
        // the capability removed with the old metadata, as Linux does.
        if metadata.mode.node_type() != NodeType::Directory {
            self.kill_file_caps_locked()?;
        }
        self.dentry.update_metadata_locked(MetadataUpdate {
            owner: Some((stored_uid, new_gid)),
            mode: Some(mode),
            ..Default::default()
        })
    }

    /// Changes this inode's permission bits after applying Linux chmod authorization.
    pub fn chmod(&self, mut mode: NodePermission, cred: &Cred) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        let inode = self.inode();
        // Mode and owner are part of the exec security sample; a concurrent
        // chmod must not interleave with it or with a revocation.
        let _inode_guard = inode.lock_inode_exclusive();
        let metadata = self.metadata();
        let inode_ns = self.dentry.user_namespace();
        if cred.fsuid() != metadata.uid
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &inode_ns,
                &metadata,
                kcred::CAP_FOWNER,
            )
        {
            return Err(VfsError::OperationNotPermitted);
        }
        if mode.contains(NodePermission::SET_GID)
            && !cred.in_group(metadata.gid)
            && !crate::permission::capable_wrt_inode_uidgid(
                cred,
                &inode_ns,
                &metadata,
                kcred::CAP_FSETID,
            )
        {
            mode.remove(NodePermission::SET_GID);
        }
        self.dentry.update_metadata_locked(MetadataUpdate {
            mode: Some(mode),
            ..Default::default()
        })
    }

    /// Removes privileges a content write would otherwise carry over.
    ///
    /// Mirrors Linux `should_remove_suid()` and `setattr_should_drop_sgid()`:
    /// set-UID is always killed, and set-GID is killed when group-execute marks
    /// it as a privilege or when the writer is outside the file's group. A
    /// caller holding effective `CAP_FSETID` keeps both. The
    /// `security.capability` attribute is then dropped unconditionally, so
    /// changing a file's content cannot leave it with a file capability set
    /// that its new content never earned (Linux
    /// `security_inode_killpriv()`).
    ///
    /// The caller must hold the writable-mount lock.
    pub fn file_remove_privs(&self, cred: &Cred) -> VfsResult<()> {
        let inode = self.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        self.file_remove_privs_locked(cred)
    }

    /// Revokes a content write's inherited privileges while the caller holds
    /// [`VfsInode::lock_inode_exclusive`] and the writable-mount lock.
    pub(crate) fn file_remove_privs_locked(&self, cred: &Cred) -> VfsResult<()> {
        self.file_remove_privs_locked_inode(&self.inode(), cred)
    }

    /// Revokes a content write's inherited privileges on `inode`.
    ///
    /// - `inode`: target inode; the caller already holds the inode handle.
    /// - `cred`: writing task's credential, used for the set-GID decision.
    ///
    /// Returns: nothing; a write with nothing to revoke returns immediately.
    ///
    /// Errors: immutable targets and metadata-update failures propagate.
    ///
    /// Locking: caller must hold the inode lock (exclusive) and the writable
    /// mount lock. Does not take the inode handle from the path again.
    pub(crate) fn file_remove_privs_locked_inode(
        &self,
        inode: &VfsInode,
        cred: &Cred,
    ) -> VfsResult<()> {
        // Linux rejects an immutable target before `notify_change()`; doing it
        // here keeps a doomed write, truncate or copy from stripping
        // `security.capability` first.
        inode.check_mutable()?;
        // Linux `S_NOSEC` fast path: with no set-ID bit to clear and no
        // attribute store to consult, a content write must not touch
        // filesystem metadata at all.
        if inode.node_type() != NodeType::RegularFile {
            return Ok(());
        }
        let Some((permission, has_attributes)) = inode.write_privileges_to_check() else {
            return Ok(());
        };
        let strips_uid = permission.contains(NodePermission::SET_UID);
        let gid = if permission.contains(NodePermission::SET_GID) {
            inode.owner().1
        } else {
            0
        };
        // `strip_write_privileges()` drops set-GID for a group-execute mark
        // and for a writer outside the file's group, so both must keep the
        // fast path from skipping the metadata update.
        let strips_gid = permission.contains(NodePermission::SET_GID)
            && (permission.contains(NodePermission::GROUP_EXEC) || !cred.in_group(gid));
        if !strips_uid && !strips_gid && !has_attributes {
            return Ok(());
        }
        let mode = Self::strip_write_privileges(permission, gid, cred);
        if mode.bits() != permission.bits() {
            self.inode()
                .remove_setid_bits_locked(self.dentry(), permission & !mode)?;
        }
        if has_attributes {
            self.kill_file_caps_locked()?;
        }
        Ok(())
    }

    /// Returns the permission bits a content write must leave behind.
    ///
    /// Linux `should_remove_suid()`: set-UID is always killed; set-GID only
    /// when group-execute is set, because without it the bit is the
    /// mandatory-locking mark. Effective `CAP_FSETID` preserves both.
    fn strip_write_privileges(mode: NodePermission, gid: u32, cred: &Cred) -> NodePermission {
        let mut mode = mode;
        if !cred.has_cap(kcred::CAP_FSETID) {
            mode.remove(NodePermission::SET_UID);
            // Linux drops set-GID when group-execute marks it as a privilege,
            // or when the writer is not a member of the file's group
            // (`setattr_should_drop_sgid`).
            if mode.contains(NodePermission::GROUP_EXEC) || !cred.in_group(gid) {
                mode.remove(NodePermission::SET_GID);
            }
        }
        mode
    }

    /// Drops the file-capability attribute, ignoring one that is absent.
    ///
    /// A filesystem without extended-attribute support has no attribute to
    /// drop, which Linux's `security_inode_killpriv()` also reports as success.
    ///
    /// The caller must hold the writable-mount lock.
    fn kill_file_caps_locked(&self) -> VfsResult<()> {
        use crate::FileCapabilityState;

        let name = XattrName::new(kcred::SECURITY_CAPABILITY_XATTR.as_bytes().to_vec())?;
        let inode = self.inode();
        // Lookup, removal and cache updates form a small protocol: a cached
        // absence is only published while no other capability operation
        // intervened, so a concurrent `setxattr` can never be masked by a
        // stale `Absent`.
        for _ in 0..4 {
            let observed = inode.file_capability_snapshot();
            if inode.file_capability_state_of(observed) == FileCapabilityState::Absent {
                return Ok(());
            }
            if !inode.has_extended_attributes() {
                if inode.try_mark_file_capability(observed, FileCapabilityState::Absent) {
                    return Ok(());
                }
                continue;
            }
            match self.get_xattr_unchecked(&name) {
                // `remove_xattr_unchecked` bumps the generation and caches
                // absence itself. A concurrent remover may have won the race;
                // an already-absent attribute is success, not an error.
                Ok(_) => match self.remove_xattr_unchecked(&name) {
                    Err(error)
                        if error == VfsError::from(LinuxError::ENODATA)
                            || error == VfsError::OperationNotSupported =>
                    {
                        return Ok(());
                    }
                    // `remove_xattr_unchecked()` publishes the absence through
                    // the snapshot CAS taken before the backend removal.
                    result => return result,
                },
                Err(error)
                    if error == VfsError::from(LinuxError::ENODATA)
                        || error == VfsError::OperationNotSupported =>
                {
                    if inode.try_mark_file_capability(observed, FileCapabilityState::Absent) {
                        return Ok(());
                    }
                    // Overtaken by a concurrent capability operation; re-read
                    // instead of caching an absence that is no longer true.
                }
                Err(error) => return Err(error),
            }
        }
        // The generation kept changing: take the conservative slow path and
        // remove the attribute without trusting the cache. An absent or
        // unsupported attribute is still success, as in the fast paths above.
        match self.remove_xattr_unchecked(&name) {
            Err(error)
                if error == VfsError::from(LinuxError::ENODATA)
                    || error == VfsError::OperationNotSupported =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Changes this inode's timestamps after applying Linux utimens authorization.
    ///
    /// One wall-clock sample resolves every `Current` request and the derived
    /// ctime, so a "set to now" update publishes identical mtime and ctime.
    /// The inode and data locks are held across the update, matching
    /// fileattr publication order. The data lock also matches the order used
    /// by `fallocate` and buffered writes, so a concurrent buffered write
    /// cannot interleave its timestamp publication with this update.
    ///
    /// Locking: acquires mount write admission, then namespace and data locks.
    pub fn set_times(
        &self,
        atime: Option<SetattrTime>,
        mtime: Option<SetattrTime>,
        cred: &Cred,
    ) -> VfsResult<()> {
        if atime.is_none() && mtime.is_none() {
            return Ok(());
        }

        let _write_guard = self.lock_writable_mount()?;
        self.inode().set_times(self.dentry(), atime, mtime, cred)
    }

    /// Returns metadata without security checks.
    pub fn getattr_nosec(
        &self,
        request_mask: GetattrRequestMask,
        query_flags: GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        self.inode().getattr(self, request_mask, query_flags)
    }

    /// Returns this path's `(device, inode)` identity without a filesystem
    /// round-trip.
    ///
    /// Only the two fields a watch is keyed by are meaningful here: everything
    /// else in the returned metadata is the inode's *cached* copy, which a
    /// backend may leave stale until the next `getattr` (network filesystems
    /// in particular). Callers that need an authoritative `nlink` -- the
    /// retirement decision -- must use [`Mount::getattr`].
    pub(crate) fn identity(&self) -> Metadata {
        let mut metadata = self.dentry.vfs_inode().metadata();
        metadata.device = self.mnt.device_id();
        metadata
    }

    /// Returns VFS metadata for this path.
    pub fn getattr(&self) -> VfsResult<Metadata> {
        let mut metadata =
            self.getattr_nosec(GetattrRequestMask::empty(), GetattrQueryFlags::empty())?;
        metadata.device = self.mnt.device_id();
        Ok(metadata)
    }

    /// Returns `true` if this path is a mountpoint directory.
    pub fn is_mountpoint(&self) -> bool {
        self.dentry.as_dir().is_ok() && self.mnt.child_mount_at(&self.dentry).is_some()
    }

    fn check_not_mountpoint(&self) -> VfsResult<()> {
        if self.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }

    fn may_modify_directory(&self, cred: &Cred) -> VfsResult<()> {
        self.permission(Permission::MAY_WRITE | Permission::MAY_EXEC, cred)
    }

    pub(crate) fn vfs_create(
        &self,
        candidate: &Dentry,
        mode: Umode,
        umask: NodePermission,
        exclusive: bool,
        cred: &Cred,
    ) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        self.may_modify_directory(cred)?;
        let dir_inode = self.inode();
        let mode = dir_inode.prepare_create_mode(
            mode,
            umask,
            NodePermission::all(),
            NodeType::RegularFile,
            cred,
        );
        dir_inode.create_with_mode(candidate, mode, exclusive, cred)
    }

    pub(crate) fn vfs_mknod(
        &self,
        candidate: &Dentry,
        mode: Umode,
        device: DeviceId,
        umask: NodePermission,
        cred: &Cred,
    ) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        self.may_modify_directory(cred)?;
        let node_type = mode.node_type();
        if matches!(node_type, NodeType::CharacterDevice | NodeType::BlockDevice) {
            // The DAC capability check above stays; the device controller's
            // per-device policy (if any) is consulted for the creation access
            // kind exactly like Linux's device cgroup mknod hook.
            crate::node::check_device_access(
                device,
                crate::node::DeviceAccess::MKNOD
                    | match node_type {
                        NodeType::CharacterDevice => crate::node::DeviceAccess::TYPE_CHAR,
                        _ => crate::node::DeviceAccess::TYPE_BLOCK,
                    },
            )?;
            if !cred.has_cap(kcred::CAP_MKNOD) {
                return Err(VfsError::OperationNotPermitted);
            }
        }
        let dir_inode = self.inode();
        let mode = dir_inode.prepare_create_mode(mode, umask, mode.permission(), node_type, cred);
        dir_inode.mknod_with_mode(candidate, mode, device, cred)
    }

    pub(crate) fn vfs_mkdir(
        &self,
        candidate: &Dentry,
        permission: NodePermission,
        umask: NodePermission,
        cred: &Cred,
    ) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        self.may_modify_directory(cred)?;
        let dir_inode = self.inode();
        let allowed_permission =
            NodePermission::all() & !(NodePermission::SET_UID | NodePermission::SET_GID);
        let mode = dir_inode.prepare_create_mode(
            Umode::new(NodeType::Directory, permission),
            umask,
            allowed_permission,
            NodeType::Directory,
            cred,
        );
        dir_inode.mkdir(candidate, mode, cred)
    }

    pub(crate) fn vfs_symlink(
        &self,
        candidate: &Dentry,
        target: &str,
        cred: &Cred,
    ) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        self.may_modify_directory(cred)?;
        let dir_inode = self.inode();
        dir_inode.symlink(candidate, target, cred)
    }

    pub(crate) fn vfs_link(&self, candidate: &Dentry, source: &Self, cred: &Cred) -> VfsResult<()> {
        if !Arc::ptr_eq(&self.mnt, &source.mnt) {
            return Err(VfsError::CrossesDevices);
        }
        let _write_guard = self.lock_writable_mount()?;
        self.may_modify_directory(cred)?;
        if source.is_dir() {
            return Err(VfsError::OperationNotPermitted);
        }
        let source_inode = source.inode();
        let _source_guard = source_inode.lock_inode_exclusive();
        if source_inode
            .flags()
            .intersects(crate::NodeFlags::IMMUTABLE | crate::NodeFlags::APPEND_ONLY)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        self.inode().link(candidate, &source.dentry)
    }

    fn check_sticky(&self, victim: &Self, cred: &Cred) -> VfsResult<()> {
        if self.inode().flags().contains(crate::NodeFlags::APPEND_ONLY)
            || victim
                .inode()
                .flags()
                .intersects(crate::NodeFlags::IMMUTABLE | crate::NodeFlags::APPEND_ONLY)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        let dir = self.metadata();
        if !dir.mode.permission().contains(NodePermission::STICKY) {
            return Ok(());
        }

        // Linux `__check_sticky()` exempts the victim owner, the directory
        // owner, and `CAP_FOWNER` held in the directory inode's user namespace
        // (`capable_wrt_inode_uidgid`), not in the initial namespace.
        let dir_ns = self.dentry.user_namespace();
        if crate::permission::capable_wrt_inode_uidgid(cred, &dir_ns, &dir, kcred::CAP_FOWNER)
            || cred.fsuid() == dir.uid
            || cred.fsuid() == victim.metadata().uid
        {
            Ok(())
        } else {
            Err(VfsError::OperationNotPermitted)
        }
    }

    /// Creates a regular file under this directory path.
    ///
    /// The final lookup and authorization are serialized by the parent
    /// directory inode lock, and the filesystem receives an exclusive
    /// create request.
    pub fn create(&self, name: &str, permission: NodePermission, cred: &Cred) -> VfsResult<Self> {
        let mode = Umode::new(NodeType::RegularFile, permission);
        self.dentry
            .as_dir()?
            .create_exclusive_with(name, |candidate| {
                self.vfs_create(candidate, mode, NodePermission::empty(), true, cred)
            })
            .map(|entry| self.with_dentry(entry))
    }

    /// Creates a directory under this directory path.
    pub fn mkdir(&self, name: &str, permission: NodePermission, cred: &Cred) -> VfsResult<Self> {
        self.dentry
            .as_dir()?
            .create_exclusive_with(name, |candidate| {
                self.vfs_mkdir(candidate, permission, NodePermission::empty(), cred)
            })
            .map(|entry| self.with_dentry(entry))
    }

    /// Creates a non-regular filesystem node under this directory path.
    ///
    /// Character and block device creation requires effective `CAP_MKNOD`.
    /// The existence check takes precedence over create-only authorization
    /// failures.
    pub fn mknod(
        &self,
        name: &str,
        node_type: NodeType,
        permission: NodePermission,
        device: DeviceId,
        cred: &Cred,
    ) -> VfsResult<Self> {
        let mode = Umode::new(node_type, permission);
        self.dentry
            .as_dir()?
            .create_exclusive_with(name, |candidate| {
                self.vfs_mknod(candidate, mode, device, NodePermission::empty(), cred)
            })
            .map(|entry| self.with_dentry(entry))
    }

    /// Creates a hard link to an existing path.
    pub fn link(&self, name: &str, source: &Self, cred: &Cred) -> VfsResult<Self> {
        self.dentry
            .as_dir()?
            .create_exclusive_with(name, |candidate| self.vfs_link(candidate, source, cred))
            .map(|entry| self.with_dentry(entry))
    }

    /// Creates a symbolic link under this directory path.
    pub fn symlink(&self, name: &str, target: &str, cred: &Cred) -> VfsResult<Self> {
        self.dentry
            .as_dir()?
            .create_exclusive_with(name, |candidate| self.vfs_symlink(candidate, target, cred))
            .map(|entry| self.with_dentry(entry))
    }

    /// Rename an entry within the same mountpoint.
    pub fn rename(
        &self,
        old_name: &str,
        new_dir: &Self,
        new_name: &str,
        flags: RenameFlags,
        cred: &Cred,
    ) -> VfsResult<()> {
        self.rename_tracked(old_name, new_dir, new_name, flags, cred)
            .map(|_| ())
    }

    /// Renames like `Mount::rename` and reports what moved and was replaced.
    ///
    /// The identities are captured under the inode lock the rename holds,
    /// from the very dentries it operates on, so they cannot describe a
    /// different object than the one that moved.
    pub fn rename_tracked(
        &self,
        old_name: &str,
        new_dir: &Self,
        new_name: &str,
        flags: RenameFlags,
        cred: &Cred,
    ) -> VfsResult<RenameOutcome> {
        if !Arc::ptr_eq(&self.mnt, &new_dir.mnt) {
            return Err(VfsError::CrossesDevices);
        }
        let _write_guard = self.lock_writable_mount()?;

        // The identities the event sources need are captured here, inside the
        // callback the rename runs under its inode lock, from the very
        // dentries being moved and replaced. A path lookup afterwards could
        // describe a different object entirely. Only the replacement link
        // count needs a backend metadata query.
        let mut moved = false;
        let mut source_meta = None;
        let mut replaced_meta = None;
        let mut replaced_nlink = None;
        self.dentry.as_dir()?.rename_with(
            old_name,
            new_dir.dentry.as_dir()?,
            new_name,
            flags,
            |source, target| {
                // The callback only runs when the rename really moves an
                // entry: kvfs returns early, without calling it, for a rename
                // between two links of one inode.
                moved = true;
                self.may_modify_directory(cred)?;
                if !self.ptr_eq(new_dir) {
                    new_dir.may_modify_directory(cred)?;
                }

                let old_path = self.with_dentry(source.clone());
                self.check_sticky(&old_path, cred)?;
                old_path.check_not_mountpoint()?;
                // The source's type is all the move halves need, and the
                // cached copy has it; the replaced target's `nlink` drives a
                // retirement decision, so it is read authoritatively.
                source_meta = Some(old_path.inode());
                if target.is_really_positive() {
                    let new_path = new_dir.with_dentry(target.clone());
                    new_dir.check_sticky(&new_path, cred)?;
                    new_path.check_not_mountpoint()?;
                    replaced_meta = Some(new_path.inode());
                    replaced_nlink = Some(
                        new_path
                            .getattr()
                            .map_or_else(|_| new_path.identity().nlink, |meta| meta.nlink),
                    );
                }
                Ok(())
            },
        )?;
        Ok(RenameOutcome {
            moved,
            source: source_meta,
            replaced: replaced_meta,
            replaced_nlink,
        })
    }

    /// Remove a non-directory entry.
    pub fn unlink(&self, name: &str, cred: &Cred) -> VfsResult<()> {
        self.unlink_with_pathname(name, false, cred)
    }

    pub(crate) fn unlink_with_pathname(
        &self,
        name: &str,
        has_trailing_slash: bool,
        cred: &Cred,
    ) -> VfsResult<()> {
        self.unlink_with_pathname_tracked(name, has_trailing_slash, cred)
            .map(|_| ())
    }

    /// Unlinks like `Mount::unlink_with_pathname` and reports the victim.
    pub(crate) fn unlink_with_pathname_tracked(
        &self,
        name: &str,
        has_trailing_slash: bool,
        cred: &Cred,
    ) -> VfsResult<Option<RemovedEntry>> {
        let _write_guard = self.lock_writable_mount()?;
        // Captured under the inode lock, from the dentry the removal
        // actually unlinks -- the event identity must describe that object,
        // not whatever a separate lookup saw before the lock was taken.
        let mut removed = None;
        self.dentry.as_dir()?.unlink_with(name, |victim| {
            if has_trailing_slash {
                return Err(VfsError::NotADirectory);
            }
            self.may_modify_directory(cred)?;
            let victim_path = self.with_dentry(victim.clone());
            self.check_sticky(&victim_path, cred)?;
            victim_path.check_not_mountpoint()?;
            // Pre-unlink `nlink`: the FS decrements it when the unlink below
            // runs, and the retired-or-survives decision is about that move.
            // This one field must be authoritative, so it comes from `getattr`
            // -- a backend (9p) may leave the cached copy stale -- and a
            // failure means no retirement decision is taken at all rather than
            // a wrong one. Parent and victim references pin the event objects
            // independently of the mount used to reach them.
            removed = Some(RemovedEntry {
                parent: self.inode(),
                name: alloc::string::String::from(name),
                // Authoritative when the backend answers, cached otherwise:
                // a removal whose link count cannot be decided would leave the
                // watch pinned to a dead object forever, which is worse than
                // acting on a possibly stale count.
                victim_nlink: Some(
                    victim_path
                        .getattr()
                        .map_or_else(|_| victim_path.identity().nlink, |meta| meta.nlink),
                ),
                victim_dentry: victim.clone(),
            });
            Ok(())
        })?;
        Ok(removed)
    }

    /// Remove a directory entry.
    pub fn rmdir(&self, name: &str, cred: &Cred) -> VfsResult<()> {
        self.rmdir_tracked(name, cred).map(|_| ())
    }

    /// Removes a directory like `Mount::rmdir` and reports the victim.
    pub fn rmdir_tracked(&self, name: &str, cred: &Cred) -> VfsResult<Option<RemovedEntry>> {
        let _write_guard = self.lock_writable_mount()?;
        let mut removed = None;
        self.dentry.as_dir()?.rmdir_with(name, |victim| {
            self.may_modify_directory(cred)?;
            let victim_path = self.with_dentry(victim.clone());
            self.check_sticky(&victim_path, cred)?;
            victim_path.check_not_mountpoint()?;
            removed = Some(RemovedEntry {
                parent: self.inode(),
                name: alloc::string::String::from(name),
                // Authoritative when the backend answers, cached otherwise:
                // a removal whose link count cannot be decided would leave the
                // watch pinned to a dead object forever, which is worse than
                // acting on a possibly stale count.
                victim_nlink: Some(
                    victim_path
                        .getattr()
                        .map_or_else(|_| victim_path.identity().nlink, |meta| meta.nlink),
                ),
                victim_dentry: victim.clone(),
            });
            Ok(())
        })?;
        Ok(removed)
    }

    /// Mount a filesystem at this path.
    fn mount_filesystem_with_requested_superblock_flags(
        &self,
        fs: &Arc<SuperBlock>,
        flags: MountFlags,
        devname: Option<&str>,
        requested_superblock_flags: Option<SuperBlockFlags>,
    ) -> VfsResult<Arc<Mount>> {
        // A second mount of the same superblock at its own root cannot make
        // any new filesystem state visible, but stacking it would hide every
        // child mount attached below the existing mount. Keep the existing
        // mount when it is at least as restrictive as the request; otherwise
        // let the new mount replace it so stricter flags take effect. A
        // request for looser flags is left to MS_REMOUNT rather than silently
        // weakening the live mount. A bind mount of a subdirectory is not the
        // superblock root, so it is always replaced by a full-filesystem mount.
        if requested_superblock_flags.is_none_or(|flags| flags.is_empty())
            && self.is_mount_root()
            && Arc::ptr_eq(self.mount().super_block(), fs)
            && self.mount().root_path().dentry.ptr_eq(&fs.root_dir())
            && self.mount().flags().contains(flags)
        {
            return Ok(self.mount().clone());
        }
        let mount = Mount::try_new_detached(fs, flags, devname, requested_superblock_flags)?
            .ok_or(VfsError::ResourceBusy)?;
        self.graft_tree(mount)
    }

    fn mount_bind(&self, source: &Path) -> VfsResult<Arc<Mount>> {
        self.graft_tree(Mount::clone_mnt(source))
    }

    fn graft_tree(&self, mount: Mount) -> VfsResult<Arc<Mount>> {
        let mountpoint = self.lock_mount();
        let inode = mountpoint.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        if mount.mnt.mnt_root.as_dir().is_ok() != mountpoint.is_dir() {
            // Linux `graft_tree()` returns `ENOTDIR` for either direction of
            // a directory/non-directory mismatch.
            return Err(VfsError::NotADirectory);
        }
        let result = mount.into_arc_at(Some(mountpoint.clone()));
        if let Some(old) = mountpoint
            .mnt
            .install_child_mount(&mountpoint.dentry, &result)
        {
            *result.covers.lock() = Some(old);
        }
        mountpoint
            .mnt
            .propagate_child_mount(&mountpoint.dentry, &result);
        Ok(result)
    }

    /// Attaches an already-shared detached mount (new mount API `move_mount`).
    ///
    /// Unlike [`graft_tree`](Self::graft_tree), the mount is already an
    /// `Arc<Mount>` (it was exposed through an `fsmount` fd), so only its
    /// location is recorded rather than re-wrapping it.
    fn graft_tree_arc(&self, mount: Arc<Mount>) -> VfsResult<Arc<Mount>> {
        let mountpoint = self.lock_mount();
        let inode = mountpoint.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        if mount.mnt.mnt_root.as_dir().is_ok() != mountpoint.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        *mount.mnt_location.lock() = Some(mountpoint.clone());
        if let Some(old) = mountpoint
            .mnt
            .install_child_mount(&mountpoint.dentry, &mount)
        {
            *mount.covers.lock() = Some(old);
        }
        mountpoint
            .mnt
            .propagate_child_mount(&mountpoint.dentry, &mount);
        Ok(mount)
    }

    /// Normalizes a mount target to the mountpoint dentry in its parent mount.
    ///
    /// Linux `lock_mount()`: a target that resolves to a mount root (the walk
    /// crossed into the topmost mount at that directory) must be attached at
    /// the underlying mountpoint dentry in the parent mount, so the new mount
    /// covers the existing one as a sibling instead of nesting under its root.
    /// Recording the location in the parent mount is also what lets path
    /// rendering recover the mountpoint name: a mount root's own name is empty,
    /// so an overmount recorded against the covered root would render without
    /// the mountpoint component (e.g. `/block/vda2` instead of `/dev/block/vda2`).
    fn lock_mount(&self) -> Path {
        let mut path = self.clone();
        while path.dentry.ptr_eq(&path.mnt.mnt.mnt_root) {
            match path.mnt.location() {
                Some(location) => path = location,
                None => break,
            }
        }
        path
    }

    /// Unmount the filesystem rooted at this path.
    fn unmount(&self) -> VfsResult<()> {
        if !self.dentry.ptr_eq(&self.mnt.mnt.mnt_root) {
            return Err(VfsError::InvalidInput);
        }
        let parent_path = self.mnt.location().ok_or(VfsError::InvalidInput)?;
        let inode = parent_path.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        if !parent_path
            .mnt
            .child_mount_at(&parent_path.dentry)
            .is_some_and(|mount| Arc::ptr_eq(&mount, &self.mnt))
        {
            return Err(VfsError::InvalidInput);
        }
        if !self.mnt.mnt_mounts.lock().is_empty() {
            return Err(VfsError::ResourceBusy);
        }

        let covered = self.mnt.covers.lock().take();
        match covered {
            Some(ref mount) => {
                parent_path
                    .mnt
                    .install_child_mount(&parent_path.dentry, mount);
            }
            None => {
                parent_path.mnt.remove_child_mount(&parent_path.dentry);
            }
        }
        self.mnt.detach();
        Ok(())
    }

    /// Recursively unmount this filesystem and all children.
    #[cfg(unittest)]
    fn unmount_tree(&self) -> VfsResult<()> {
        let mounts = self.mnt.collect_subtree();
        self.detach_mount_subtree(&mounts)
    }

    /// Detaches one mount from its parent, keeping its own subtree attached.
    ///
    /// `move_mount` moves the whole subtree with the mount, so the children must
    /// stay linked to their parent through `mnt_mounts`; only the edge to the
    /// old parent is removed. `unmount` cannot serve here because it refuses a
    /// mount that still has children (`ResourceBusy`), and `detach_mount_subtree`
    /// takes the children down instead of moving them.
    fn detach_only(&self) -> VfsResult<()> {
        if !self.dentry.ptr_eq(&self.mnt.mnt.mnt_root) {
            return Err(VfsError::InvalidInput);
        }
        let parent_path = self.mnt.location().ok_or(VfsError::InvalidInput)?;
        let inode = parent_path.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        if !parent_path
            .mnt
            .child_mount_at(&parent_path.dentry)
            .is_some_and(|mount| Arc::ptr_eq(&mount, &self.mnt))
        {
            return Err(VfsError::InvalidInput);
        }
        let covered = self.mnt.covers.lock().take();
        match covered {
            Some(ref mount) => {
                parent_path
                    .mnt
                    .install_child_mount(&parent_path.dentry, mount);
            }
            None => {
                parent_path.mnt.remove_child_mount(&parent_path.dentry);
            }
        }
        self.mnt.detach();
        Ok(())
    }

    fn detach_mount_subtree(&self, mounts: &[Arc<Mount>]) -> VfsResult<()> {
        if !self.dentry.ptr_eq(&self.mnt.mnt.mnt_root) {
            return Err(VfsError::InvalidInput);
        }
        if !mounts
            .first()
            .is_some_and(|root| Arc::ptr_eq(root, &self.mnt))
        {
            return Err(VfsError::InvalidInput);
        }

        let parent_path = self.mnt.location().ok_or(VfsError::InvalidInput)?;
        let inode = parent_path.inode();
        let _inode_guard = inode.lock_inode_exclusive();
        if !parent_path
            .mnt
            .child_mount_at(&parent_path.dentry)
            .is_some_and(|mount| Arc::ptr_eq(&mount, &self.mnt))
        {
            return Err(VfsError::InvalidInput);
        }

        let covered = self.mnt.covers.lock().take();
        match covered {
            Some(ref mount) => {
                parent_path
                    .mnt
                    .install_child_mount(&parent_path.dentry, mount);
            }
            None => parent_path.mnt.remove_child_mount(&parent_path.dentry),
        }

        // All fallible checks complete before this commit phase. The namespace
        // entry point also validates registry membership for every layer. The
        // remaining operations are infallible, so an overmount cannot be
        // restored halfway and leave stale registry entries.
        for mount in mounts {
            mount.mnt_mounts.lock().clear();
            mount.covers.lock().take();
            mount.detach();
        }
        Ok(())
    }

    /// Changes a regular file length through the VFS truncate path.
    pub fn truncate(&self, len: u64, cred: &Cred) -> VfsResult<()> {
        self.permission(Permission::MAY_WRITE, cred)?;
        // Linux do_truncate for a path-based truncate: take write access and
        // break leases before changing the size. The open path publishes its
        // write count before breaking leases under the same inode lock state
        // mutex, so a lease either sees this truncate or breaks for it.
        let inode = self.inode();
        inode.acquire_write_access();
        let result = inode
            .break_leases(true, false)
            .and_then(|()| self.truncate_opened(len, cred));
        inode.release_write_access();
        result
    }

    /// Changes a regular file length, revoking privileges a content change
    /// would otherwise leave behind.
    ///
    /// Linux `do_truncate()` reaches `notify_change()` with
    /// `ATTR_KILL_SUID`/`ATTR_KILL_SGID`/`ATTR_KILL_PRIV`, so truncation drops
    /// set-ID bits and the file capability attribute exactly like a write. The
    /// caller must hold the writable-mount lock.
    pub(crate) fn truncate_opened(&self, len: u64, cred: &Cred) -> VfsResult<()> {
        let _write_guard = self.lock_writable_mount()?;
        if self.is_dir() {
            return Err(VfsError::IsADirectory);
        }
        if !self.is_regular_file() {
            // Only regular files have a truncatable size. Linux returns EINVAL
            // for pipes, sockets, devices and other special files, so refuse
            // the length change at the common truncate boundary instead of
            // letting a resident metadata update publish a fake `i_size`.
            return Err(VfsError::InvalidInput);
        }

        let inode = self.inode();
        if len > self.max_file_size() {
            return Err(VfsError::FileTooLarge);
        }
        let _inode_guard = inode.lock_inode_exclusive();
        // Linux `setattr_prepare()` removes inherited privileges before the
        // filesystem commits `ATTR_SIZE`, so a failed capability removal must
        // leave the old length in place. The reverse failure (privileges gone,
        // length unchanged) is the safe direction and is not rolled back.
        if inode
            .flags()
            .intersects(NodeFlags::IMMUTABLE | NodeFlags::APPEND_ONLY)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        self.file_remove_privs_locked(cred)?;
        if !inode.flags().contains(NodeFlags::NON_CACHEABLE) {
            inode.set_len(len)?;
        } else {
            self.dentry.update_metadata_locked(MetadataUpdate {
                size: Some(len),
                ..Default::default()
            })?;
        }
        inode.bump_content_generation();
        Ok(())
    }

    /// Resolves overmounts visible from this path, returning the path bound to
    /// the topmost covering mount.
    ///
    /// `umount` acts on the mounted path, so it resolves this before detaching;
    /// `pivot_root` deliberately keeps the unresolved path for the relocated
    /// filesystem root.
    pub fn resolve_final_mount(self) -> Self {
        let mut path = self;
        while let Some(mountpoint) = path.mnt.child_mount_at(&path.dentry) {
            let entry = mountpoint.mnt.mnt_root.clone();
            path = Self::new(mountpoint, entry);
        }
        path
    }
}

fn clone_mount_tree(
    source: &Arc<Mount>,
    location_in_parent: Option<Path>,
    mount_map: &mut HashMap<usize, Arc<Mount>>,
) -> Arc<Mount> {
    let cloned = Mount::clone_mnt(&source.root_path()).into_arc_at(location_in_parent);
    mount_map.insert(Arc::as_ptr(source) as usize, cloned.clone());
    // Bring-up propagation model: a namespace clone stays a peer of its source
    // so mounts added after `unshare` remain visible in the clone (Android init
    // mounts /data after SetupMountNamespaces). Linux defaults clones to private
    // and relies on MS_SHARED/MS_SLAVE; KVFS links peers eagerly and honours
    // make_mount_private() to detach. The clone source is also recorded as the
    // propagation master for MS_SLAVE/MS_SHARED re-attachment.
    *cloned.mnt_master.lock() = Arc::downgrade(source);
    source.link_peer(&cloned);

    if let Some(covered) = source.covered_mount() {
        let location = cloned.location();
        let cloned_covered = clone_mount_tree(&covered, location, mount_map);
        *cloned.covers.lock() = Some(cloned_covered);
    }

    for child in source.children() {
        let mountpoint = child
            .location()
            .expect("child mount must have mountpoint")
            .dentry;
        let location = Path::new(cloned.clone(), mountpoint.clone());
        let cloned_child = clone_mount_tree(&child, Some(location), mount_map);
        cloned.install_child_mount(&mountpoint, &cloned_child);
    }

    cloned
}

fn retarget_path(path: &Path, mount_map: &HashMap<usize, Arc<Mount>>) -> VfsResult<Path> {
    let key = Arc::as_ptr(path.mount()) as usize;
    let mount = mount_map.get(&key).ok_or(VfsError::InvalidInput)?;
    Ok(Path::new(mount.clone(), path.dentry.clone()))
}

unittest::path_mod_test!(tests, "../ut-tests/mount.rs");

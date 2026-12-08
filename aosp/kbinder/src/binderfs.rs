// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! binderfs VFS projection (filesystem type `binder`).
//!
//! Android's `init.rc` runs `mount binder binder /dev/binderfs stats=global`
//! and then symlinks `/dev/binderfs/binder → /dev/binder` (and `hwbinder`,
//! `vndbinder`). Because init overmounts `/dev` with a tmpfs, the boot-time
//! devfs binder nodes are hidden; the binderfs mount is what makes the binder
//! devices reachable in the second stage. This module registers the `binder`
//! filesystem type and, on mount, projects `binder-control` plus the default
//! `binder` / `hwbinder` / `vndbinder` character devices, each backed by the
//! same [`crate::device::BinderDevice`] adapter the devfs nodes use.
//!
//! # Bring-up scope
//!
//! The three default devices reuse binder contexts 0/1/2 (the `World` context
//! manager slots), so a context manager registered through `/dev/binder` is the
//! same one the legacy devfs node would have served. `binder-control` is a
//! stub: `BINDER_CTL_ADD` dynamic device creation is deferred (Android init
//! uses only the default devices). The `stats=` mount option is accepted and
//! its mode recorded as a no-op; per-context stats are a later refinement.

use alloc::{borrow::Cow, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use kalloc_types::KBox;
use kvfs::{
    Dentry, DeviceFileOps, DeviceId, FileSystemType, FsContext, FsContextOperations, NodeFlags,
    NodePermission, NodeType, Path, SimpleDir, SimpleDirLookup, SimpleDirOps, SimpleFs,
    SimpleFsNode, SuperBlock, SuperBlockFlags, VfsError, VfsFile, VfsInode, VfsResult, cdev_add,
    get_tree_nodev,
};

use crate::device::BinderDevice;

/// Linux `BINDERFS_MAGIC`.
const BINDERFS_MAGIC: u32 = 0x6269_6e64;

/// Dedicated character major for binderfs devices (control + three contexts).
/// A private major avoids colliding with the misc-major devfs binder nodes and
/// the goldfish/ashmem/dm/loop misc minors.
const BINDERFS_MAJOR: u32 = 511;
const CONTROL: DeviceId = DeviceId::new(BINDERFS_MAJOR, 0);
const BINDER: DeviceId = DeviceId::new(BINDERFS_MAJOR, 1);
const HWBINDER: DeviceId = DeviceId::new(BINDERFS_MAJOR, 2);
const VNDBINDER: DeviceId = DeviceId::new(BINDERFS_MAJOR, 3);

/// Guards the one-time character-device registration shared by every mount.
static REGISTERED: AtomicBool = AtomicBool::new(false);

/// `binder-control` bring-up stub. `BINDER_CTL_ADD` (dynamic context creation)
/// is not implemented; Android init only opens the default devices, so an
/// unsupported-ioctl answer is sufficient for bring-up.
struct BinderControl;

impl DeviceFileOps for BinderControl {
    fn ioctl(
        &self,
        _file: &VfsFile,
        _cred: &kcred::Cred,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Err(VfsError::NotATty)
    }
}

/// Registers the binderfs character devices exactly once. Idempotent and
/// re-entrancy-safe: it is invoked from [`BinderDevice::new`] (which the devfs
/// binder nodes call at boot), and the devices it creates call back into the
/// same guard, which then short-circuits.
pub fn ensure_registered() {
    if REGISTERED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Fatal boot: the private binderfs major is \
                  reserved for this one-time registration; a collision means a duplicate major \
                  assignment with no recovery"
    )]
    {
        kvfs::register_filesystem(&FILE_SYSTEM_TYPE)
            .expect("binder filesystem type must register once");
        cdev_add(CONTROL, 1, Arc::new(BinderControl)).expect("binder-control cdev must register");
        cdev_add(BINDER, 1, Arc::new(BinderDevice::new(0))).expect("binder cdev must register");
        cdev_add(HWBINDER, 1, Arc::new(BinderDevice::new(1))).expect("hwbinder cdev must register");
        cdev_add(VNDBINDER, 1, Arc::new(BinderDevice::new(2)))
            .expect("vndbinder cdev must register");
    }
}

/// Builds a character-device inode bound to a registered binderfs device.
fn char_inode(fs: &Arc<SimpleFs>, id: DeviceId) -> Arc<VfsInode> {
    let node = SimpleFsNode::new(
        fs.clone(),
        NodeType::CharacterDevice,
        NodePermission::from_bits_truncate(0o666),
    );
    node.set_rdev(id);
    let init = node.inode_init();
    VfsInode::new_special(Arc::new(node), NodeFlags::NON_CACHEABLE, init)
}

/// The binderfs root directory: `binder-control` + the three default devices.
struct BinderfsDir {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for BinderfsDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names = ["binder-control", "binder", "hwbinder", "vndbinder"];
        Ok(KBox::new(names.into_iter().map(Cow::Borrowed))?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let id = match name {
            "binder-control" => CONTROL,
            "binder" => BINDER,
            "hwbinder" => HWBINDER,
            "vndbinder" => VNDBINDER,
            _ => return Err(VfsError::NotFound),
        };
        Ok(lookup.file_from_inode(name, char_inode(&self.fs, id)))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// Parses binderfs mount options. `stats=global|on|off` is accepted (the mode
/// is a bring-up no-op); empty options are accepted. Other tokens are
/// tolerated so init's mount does not abort on an unknown knob.
fn parse_mount_options(data: Option<&[u8]>) -> VfsResult<()> {
    let Some(data) = data else {
        return Ok(());
    };
    // The mount data is a NUL-terminated string inside a possibly larger
    // (page-sized) buffer; only the bytes before the first NUL are the options.
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let text = core::str::from_utf8(&data[..end]).map_err(|_| VfsError::InvalidInput)?;
    for token in text.split(',').filter(|t| !t.is_empty()) {
        if let Some(value) = token.strip_prefix("stats=")
            && !matches!(value, "global" | "on" | "off")
        {
            return Err(VfsError::InvalidInput);
        }
    }
    Ok(())
}

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &Path,
    _lookup_pwd: &Path,
) -> VfsResult<Arc<SuperBlock>> {
    parse_mount_options(context.data())?;
    ensure_registered();
    get_tree_nodev(context, |file_system_type, flags| {
        new_binderfs_with_type(file_system_type, flags)
    })
}

/// Creates a binderfs superblock (used by tests and boot mounting helpers).
pub fn new_binderfs(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    ensure_registered();
    new_binderfs_with_type(&FILE_SYSTEM_TYPE, flags)
}

fn new_binderfs_with_type(
    file_system_type: &'static FileSystemType,
    flags: SuperBlockFlags,
) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(file_system_type, BINDERFS_MAGIC, flags, |fs| {
        SimpleDir::new_maker(fs.clone(), Arc::new(BinderfsDir { fs: fs.clone() }))
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered binderfs filesystem type (nodev; init mounts it as `binder`).
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev("binder", init_fs_context);

/// Registers the binderfs type and devices. Idempotent; called from device
/// registration at boot (and available to a linker init entry).
pub fn register() {
    ensure_registered();
}

unittest::path_mod_test!(binderfs_tests, "../ut-tests/binderfs.rs");

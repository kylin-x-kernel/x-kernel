// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::sync::Arc;

use kcgroup::{Cgroup, CgroupNamespace};
use kvfs::{
    FileSystemType, FsContext, FsContextOperations, SimpleFs, SuperBlock, SuperBlockFlags,
    VfsResult, get_tree_nodev,
};

const CGROUP2_SUPER_MAGIC: u32 = 0x6367_7270;

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &kvfs::Path,
    _lookup_pwd: &kvfs::Path,
) -> VfsResult<Arc<SuperBlock>> {
    let root = kprocess::current_user_process().cgroup_ns()?.root();
    get_tree_nodev(context, |file_system_type, flags| {
        new_with_type(file_system_type, root, flags, false)
    })
}

static OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&OPERATIONS);
    Ok(())
}

/// cgroup v1 compatibility mount: same unified hierarchy, v1 control surface.
fn get_tree_v1(
    context: &mut FsContext<'_>,
    _lookup_root: &kvfs::Path,
    _lookup_pwd: &kvfs::Path,
) -> VfsResult<Arc<SuperBlock>> {
    let root = kprocess::current_user_process().cgroup_ns()?.root();
    get_tree_nodev(context, |file_system_type, flags| {
        new_with_type(file_system_type, root, flags, true)
    })
}

static V1_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree_v1);

fn init_context_v1(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&V1_OPERATIONS);
    Ok(())
}

/// Registered cgroup v2 filesystem type.
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev_userns("cgroup2", init_context);

/// `cgroup` mount alias (cgroup v1 compatibility surface).
///
/// Android's libprocessgroup mounts the legacy v1 controllers (`cpu`/`cpuctl`,
/// `blkio`, `memory`) through the `cgroup` type name, and OCI/runc containers
/// also name their controller mount `cgroup`. Both resolve to the unified
/// hierarchy projected with the v1 control surface (`tasks` + v1-named knobs).
static V1_COMPAT_FILE_SYSTEM_TYPE: FileSystemType =
    FileSystemType::nodev("cgroup", init_context_v1);

/// `cpuset` mount alias (cgroup v1 compatibility surface).
///
/// libprocessgroup mounts the cpuset controller through the dedicated `cpuset`
/// type name (Linux exposes a separate v1 cpuset filesystem). It resolves to the
/// same unified hierarchy with the v1 control surface.
static V1_CPUSET_FILE_SYSTEM_TYPE: FileSystemType =
    FileSystemType::nodev("cpuset", init_context_v1);

#[macros::register_init]
fn init_fs() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE)
        .expect("cgroup2 filesystem type must register once");
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&V1_COMPAT_FILE_SYSTEM_TYPE)
        .expect("cgroup compatibility filesystem type must register once");
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&V1_CPUSET_FILE_SYSTEM_TYPE)
        .expect("cpuset compatibility filesystem type must register once");
}

/// Creates a cgroup v2 superblock over `root`.
///
/// Requires sleepable task context with IRQs/preemption enabled, outside
/// non-sleepable RCU and without locks needed by reclaim, I/O or filesystem
/// callbacks. Returns `NoMemory` if private-owner allocation fails. Nested
/// allocations retain their existing behavior.
pub fn new_cgroup2fs(root: Arc<Cgroup>, flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    new_with_type(&FILE_SYSTEM_TYPE, root, flags, false)
}

/// Creates a cgroup v2 superblock over the system's initial hierarchy.
///
/// This constructor requires the reclaim-safe task context of `new_cgroup2fs`.
/// It is valid during late boot, before a current user process
/// exists. Ordinary user mounts use [`FILE_SYSTEM_TYPE`] and select the
/// calling process's cgroup namespace view instead.
pub fn new_initial_cgroup2fs(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    new_cgroup2fs(CgroupNamespace::initial().root(), flags)
}

/// Test-only constructor for a cgroup v1 compatibility superblock.
#[cfg(unittest)]
pub(crate) fn new_v1_compat_for_test(
    root: Arc<Cgroup>,
    flags: SuperBlockFlags,
) -> VfsResult<Arc<SuperBlock>> {
    new_with_type(&V1_COMPAT_FILE_SYSTEM_TYPE, root, flags, true)
}

fn new_with_type(
    file_system_type: &'static FileSystemType,
    root: Arc<Cgroup>,
    flags: SuperBlockFlags,
    v1_compat: bool,
) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(file_system_type, CGROUP2_SUPER_MAGIC, flags, move |fs| {
        let state = crate::state::CgroupFsState::new(&fs, root.clone(), v1_compat);
        fs.set_private(state.clone());
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: The root materialization closure \
                      holds a strong filesystem reference, so the stored Weak can upgrade"
        )]
        let root = state
            .node(root.clone())
            .expect("cgroup2 root node must be materialized");
        let inode = root.directory();
        Arc::new(move || inode.clone())
    })
}

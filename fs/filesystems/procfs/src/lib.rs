// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

#![no_std]

extern crate alloc;

mod basic_nodes;
mod boot_id;
mod cpu_text_error;
mod device_nodes;
mod irq_nodes;
mod mem_nodes;
mod name;
#[cfg(feature = "net")]
mod net_nodes;
#[cfg(feature = "psi")]
mod pressure_nodes;
mod root;
mod sysctl_nodes;
#[cfg(feature = "sysrq")]
mod sysrq_nodes;
mod task_nodes;
mod trace_nodes;

use alloc::sync::Arc;

use kvfs::{
    FileSystemType, FsContext, FsContextOperations, SimpleFs, SuperBlock, SuperBlockFlags,
    VfsResult, get_tree_nodev,
};

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &kvfs::Path,
    _lookup_pwd: &kvfs::Path,
) -> VfsResult<Arc<SuperBlock>> {
    // A procfs instance shows the PID namespace of its mounting process, so a
    // container mounting `/proc` gets its own view instead of the host's.
    let observer_ns =
        kprocess::try_current_user_process().map(|process| process.active_pid_namespace());
    get_tree_nodev(context, |file_system_type, flags| {
        new_procfs_with_type_in(file_system_type, flags, observer_ns)
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered proc filesystem type.
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev_userns("proc", init_fs_context);

#[macros::register_init]
fn init_proc_fs() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("proc filesystem type must register once");
}

/// Creates a procfs superblock for process information.
///
/// Requires sleepable task context with IRQs/preemption enabled, outside
/// non-sleepable RCU and without locks needed by reclaim, I/O or filesystem
/// callbacks. Returns `NoMemory` if private-owner allocation fails. Nested
/// allocations retain their existing behavior.
pub fn new_procfs(superblock_flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    new_procfs_with_type_in(&FILE_SYSTEM_TYPE, superblock_flags, None)
}

fn new_procfs_with_type_in(
    file_system_type: &'static FileSystemType,
    superblock_flags: SuperBlockFlags,
    observer_ns: Option<alloc::sync::Arc<kprocess::PidNamespace>>,
) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(file_system_type, 0x9fa0, superblock_flags, move |fs| {
        root::builder_for(observer_ns)(fs)
    })
}

unittest::path_mod_test!(tests, "../ut-tests/lib.rs");

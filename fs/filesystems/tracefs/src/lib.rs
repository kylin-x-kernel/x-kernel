// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Minimal `tracefs` virtual filesystem (Android atrace bring-up).
//!
//! Android's `android.hardware.atrace@1.0-service` mounts `tracefs` at
//! `/sys/kernel/tracing` (falling back to `/sys/kernel/debug/tracing`) and then
//! `CHECK`s that the `events` directory exists:
//!
//! ```text
//! Check failed: stat(tracefs_event_root_.c_str(), &st) == 0
//!   — tracefs must be mounted at either /sys/kernel/tracing or
//!     /sys/kernel/debug/tracing
//! ```
//!
//! Without a registered `tracefs` type the `mount(2)` fails `ENODEV` and atrace
//! aborts; `cutils-trace` likewise cannot open `trace_marker`. This crate
//! registers the type and projects a static, Linux-shaped tree so both succeed.
//!
//! # Bring-up scope
//!
//! The tree is synthetic: control files read Linux-shaped defaults and accept
//! writes as no-ops, `trace_marker` accepts writes and reads empty, and `trace`
//! reads an empty ring-buffer header. No ftrace event recording is performed.
//! This is enough to satisfy atrace's mount/stat/open contract and let the HAL
//! register; real tracing is a later subsystem.
//!
//! # Mountpoint
//!
//! The mountpoint directories (`/sys/kernel/tracing`, `/sys/kernel/debug`,
//! `/sys/kernel/debug/tracing`) are projected by sysfs (see
//! `fs/filesystems/sysfs`), mirroring how `fs/selinux` is pre-created for
//! selinuxfs. atrace performs the mount itself; the kernel only registers the
//! type and provides the mountpoint.

#![no_std]

extern crate alloc;

use alloc::{sync::Arc, vec::Vec};

use kvfs::{
    CommandFile, DirMapping, FileSystemType, FsContext, FsContextOperations, Path, SimpleDir,
    SimpleFile, SimpleFileOperation, SimpleFs, SuperBlock, SuperBlockFlags, VfsResult,
    get_tree_nodev,
};

/// Linux `TRACEFS_MAGIC`.
const TRACEFS_MAGIC: u32 = 0x7472_6163;

/// A control file that reads a fixed default and accepts writes as no-ops.
///
/// Linux tracer control files (`tracing_on`, `current_tracer`, `set_event`,
/// `events/enable`, …) accept writes; bring-up records nothing but must not
/// reject the write, or atrace/init abort on the resulting error.
fn control_file(fs: Arc<SimpleFs>, default: &'static str) -> Arc<SimpleFile> {
    SimpleFile::new_regular(
        fs,
        CommandFile::new(move |req| match req {
            SimpleFileOperation::Read => Ok(Some(default.as_bytes().to_vec())),
            SimpleFileOperation::Write { .. } => Ok(None),
        }),
    )
}

/// A read-only file that reads a fixed default and rejects writes.
fn read_only_file(fs: Arc<SimpleFs>, content: &'static str) -> Arc<SimpleFile> {
    SimpleFile::new_regular(
        fs,
        CommandFile::new(move |req| match req {
            SimpleFileOperation::Read => Ok(Some(content.as_bytes().to_vec())),
            SimpleFileOperation::Write { .. } => Err(kvfs::VfsError::InvalidInput),
        }),
    )
}

/// `trace_marker`: accepts writes (no-op) and reads empty.
fn marker_file(fs: Arc<SimpleFs>) -> Arc<SimpleFile> {
    SimpleFile::new_regular(
        fs,
        CommandFile::new(|req| match req {
            SimpleFileOperation::Read => Ok(Some(Vec::new())),
            SimpleFileOperation::Write { .. } => Ok(None),
        }),
    )
}

/// Builds the `events/` subtree. atrace only `stat`s the directory itself, but
/// the standard `enable`/`header_*` files and a couple of subsystem directories
/// are projected so enumeration does not immediately fail.
fn events_dir(fs: Arc<SimpleFs>) -> kvfs::DirMaker {
    let mut events = DirMapping::new();
    events.add("enable", control_file(fs.clone(), "0\n"));
    events.add("header_page", read_only_file(fs.clone(), "commit: 0\n"));
    events.add("header_event", read_only_file(fs.clone(), "commit: 0\n"));
    for subsystem in ["ftrace", "sched"] {
        let mut sub = DirMapping::new();
        sub.add("enable", control_file(fs.clone(), "0\n"));
        events.add(subsystem, SimpleDir::new_maker(fs.clone(), Arc::new(sub)));
    }
    SimpleDir::new_maker(fs, Arc::new(events))
}

/// Builds the tracefs root tree.
fn root_dir(fs: Arc<SimpleFs>) -> kvfs::DirMaker {
    let mut root = DirMapping::new();
    root.add("events", events_dir(fs.clone()));
    root.add("trace_marker", marker_file(fs.clone()));
    // An empty ring buffer: the trace pipe reads a header then no records.
    root.add("trace", control_file(fs.clone(), ""));
    root.add(
        "trace_clock",
        read_only_file(
            fs.clone(),
            "[local] global counter uptime perf mono mono_raw boot\n",
        ),
    );
    root.add("tracing_on", control_file(fs.clone(), "1\n"));
    root.add("current_tracer", control_file(fs.clone(), "nop\n"));
    root.add("available_tracers", read_only_file(fs.clone(), "nop\n"));
    root.add("set_event", control_file(fs.clone(), ""));
    root.add("set_event_pid", control_file(fs.clone(), ""));
    root.add("trace_options", control_file(fs.clone(), "print-parent\n"));
    root.add("tracing_thresh", control_file(fs.clone(), "0\n"));
    root.add("buffer_size_kb", control_file(fs.clone(), "0\n"));
    root.add("README", read_only_file(fs.clone(), "tracefs bring-up\n"));
    let mut per_cpu = DirMapping::new();
    per_cpu.add("cpu0", {
        let mut cpu = DirMapping::new();
        cpu.add("trace", control_file(fs.clone(), ""));
        cpu.add("buffer_size_kb", control_file(fs.clone(), "0\n"));
        SimpleDir::new_maker(fs.clone(), Arc::new(cpu))
    });
    root.add(
        "per_cpu",
        SimpleDir::new_maker(fs.clone(), Arc::new(per_cpu)),
    );
    SimpleDir::new_maker(fs, Arc::new(root))
}

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &Path,
    _lookup_pwd: &Path,
) -> VfsResult<Arc<SuperBlock>> {
    get_tree_nodev(context, |file_system_type, flags| {
        SimpleFs::new_with_superblock_flags(file_system_type, TRACEFS_MAGIC, flags, root_dir)
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered tracefs filesystem type (nodev; atrace/init mounts it).
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev("tracefs", init_fs_context);

/// Creates a tracefs superblock (used by tests).
pub fn new_tracefs(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(&FILE_SYSTEM_TYPE, TRACEFS_MAGIC, flags, root_dir)
}

#[macros::register_init]
fn init_tracefs() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("tracefs type must register once");
}

unittest::path_mod_test!(tests, "../ut-tests/tracefs.rs");

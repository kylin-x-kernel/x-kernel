// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! cgroup v1 bring-up tests: mount, mkdir, tasks/cgroup.procs, controller files.

use alloc::vec::Vec;

use kvfs::{Filename, Mount, NodePermission, Path, SuperBlockFlags, VfsError};
use unittest::{assert_eq, def_test};

const O_RDWR: u32 = 2;

fn root_path() -> Path {
    let sb = crate::new_cgroupfs(SuperBlockFlags::empty()).unwrap();
    Mount::new_root(&sb).root_path()
}

fn open_rw(root: &Path, name: &str) -> alloc::sync::Arc<kvfs::VfsFile> {
    Filename::new(name)
        .open_with_flags_at(
            root,
            root,
            O_RDWR,
            NodePermission::default(),
            NodePermission::default(),
            kcred::initial_cred(),
        )
        .unwrap()
}

fn read_file(root: &Path, name: &str) -> Vec<u8> {
    let file = open_rw(root, name);
    let mut bytes = [0; 128];
    let count = file.read(&mut bytes).unwrap();
    bytes[..count].to_vec()
}

#[def_test]
fn root_exposes_core_and_controller_files() {
    let root = root_path();
    assert_eq!(read_file(&root, "cpuset.cpus"), b"0-3\n");
    assert_eq!(read_file(&root, "freezer.state"), b"THAWED\n");
    assert_eq!(read_file(&root, "notify_on_release"), b"0\n");
}

#[def_test]
fn tasks_write_then_read_roundtrips_pid() {
    let root = root_path();
    let tasks = open_rw(&root, "tasks");
    assert_eq!(tasks.write(b"123\n"), Ok(4));
    assert_eq!(read_file(&root, "tasks"), b"123\n");
}

#[def_test]
fn tasks_rejects_non_numeric() {
    let root = root_path();
    let tasks = open_rw(&root, "tasks");
    assert_eq!(tasks.write(b"abc"), Err(VfsError::InvalidInput));
}

#[def_test]
fn mkdir_creates_child_with_files() {
    let root = root_path();
    Filename::new("top")
        .mkdir_at(
            &root,
            &root,
            NodePermission::from_bits_truncate(0o755),
            NodePermission::default(),
            &kcred::initial_cred(),
        )
        .unwrap();
    assert_eq!(read_file(&root, "top/cpuset.mems"), b"0\n");
    let tasks = open_rw(&root, "top/tasks");
    assert_eq!(tasks.write(b"7\n"), Ok(2));
    assert_eq!(read_file(&root, "top/tasks"), b"7\n");
}

#[def_test]
fn controller_write_is_accepted_noop() {
    let root = root_path();
    let cpus = open_rw(&root, "cpuset.cpus");
    assert_eq!(cpus.write(b"0-1\n"), Ok(4));
}
// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! tracefs bring-up tests: the atrace mount/stat/open contract.
//!
//! atrace `CHECK`s `stat(<root>/events) == 0` and cutils-trace opens
//! `trace_marker`; these tests exercise the same paths through the VFS.

use alloc::{sync::Arc, vec};

use kvfs::{
    Filename, LookupFlags, LookupIntent, Mount, NodePermission, Path, SuperBlockFlags, VfsFile,
};
use unittest::{assert, assert_eq, def_test};

const O_RDONLY: u32 = 0;
const O_RDWR: u32 = 2;

fn open(root: &Path, name: &str, flags: u32) -> Arc<VfsFile> {
    Filename::new(name)
        .open_with_flags_at(
            root,
            root,
            flags,
            NodePermission::default(),
            NodePermission::default(),
            kcred::initial_cred(),
        )
        .unwrap()
}

fn read_all(file: &Arc<VfsFile>) -> alloc::vec::Vec<u8> {
    let mut out = vec::Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

#[def_test]
fn events_directory_exists_for_atrace_stat() {
    let sb = crate::new_tracefs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    // atrace: CHECK(stat(tracefs_event_root_) == 0).
    let events = Filename::new("events")
        .lookup_at(
            &root,
            &root,
            LookupIntent::Stat,
            LookupFlags::empty(),
            &kcred::initial_cred(),
        )
        .unwrap();
    assert!(events.inode().is_dir());
    // The standard events control files are present too.
    let _enable = open(&root, "events/enable", O_RDWR);
}

#[def_test]
fn trace_marker_accepts_writes_and_reads_empty() {
    let sb = crate::new_tracefs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let marker = open(&root, "trace_marker", O_RDWR);
    // cutils-trace opens trace_marker O_WRONLY|O_APPEND and writes a record;
    // the write must be accepted (bring-up records nothing) and read empty.
    assert!(marker.write(b"atrace-record").is_ok());
    assert_eq!(read_all(&marker), b"");
}

#[def_test]
fn tracing_on_reads_default_and_accepts_write() {
    let sb = crate::new_tracefs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let on = open(&root, "tracing_on", O_RDWR);
    assert_eq!(read_all(&on), b"1\n");
    assert_eq!(on.write(b"0\n"), Ok(2));
}

#[def_test]
fn trace_and_clock_are_readable() {
    let sb = crate::new_tracefs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let trace = open(&root, "trace", O_RDONLY);
    assert_eq!(read_all(&trace), b"");
    let clock = open(&root, "trace_clock", O_RDONLY);
    assert!(read_all(&clock).starts_with(b"[local]"));
}
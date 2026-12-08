// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! selinuxfs node-model and request-handling tests.

use alloc::{collections::BTreeMap, string::ToString};

use kerrno::KError;
use unittest::{assert, assert_eq, def_test};

use crate::{
    policy::Policy,
    selinuxfs::{self, ROOT, STATUS_LEN},
    test_common::mini,
};

fn ino_of(p: &Policy, dir: u64, name: &str) -> u64 {
    selinuxfs::children(dir, p)
        .unwrap()
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap()
        .1
}

fn read(ino: u64, p: &Policy) -> kerrno::KResult<alloc::vec::Vec<u8>> {
    selinuxfs::read(ino, p, false, &BTreeMap::new(), &[0u8; STATUS_LEN])
}

#[def_test]
fn root_mode_and_children() {
    let p = mini();
    assert_eq!(selinuxfs::mode(ROOT, &p), Some(0o040555));
    let names: alloc::vec::Vec<_> = selinuxfs::children(ROOT, &p)
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    for want in [
        "enforce",
        "class",
        "booleans",
        "initial_contexts",
        "policy_capabilities",
        "avc",
    ] {
        assert!(names.iter().any(|n| n == want));
    }
}

#[def_test]
fn fixed_node_reads() {
    let p = mini();
    assert_eq!(
        read(ino_of(&p, ROOT, "enforce"), &p).unwrap(),
        b"0".to_vec()
    );
    assert_eq!(
        read(ino_of(&p, ROOT, "policyvers"), &p).unwrap(),
        b"33".to_vec()
    );
    assert_eq!(read(ino_of(&p, ROOT, "mls"), &p).unwrap(), b"1".to_vec());
    // Transaction files read empty until written.
    assert!(read(ino_of(&p, ROOT, "access"), &p).unwrap().is_empty());
}

#[def_test]
fn class_index_and_perm_nodes() {
    let p = mini();
    let class_dir = ino_of(&p, ROOT, "class");
    let process_dir = ino_of(&p, class_dir, "process");
    let index = ino_of(&p, process_dir, "index");
    assert_eq!(read(index, &p).unwrap(), b"2".to_vec());
    let perms_dir = ino_of(&p, process_dir, "perms");
    let transition = ino_of(&p, perms_dir, "transition");
    assert_eq!(read(transition, &p).unwrap(), b"2".to_vec());
}

#[def_test]
fn boolean_node_read_defaults() {
    let p = mini();
    let bools_dir = ino_of(&p, ROOT, "booleans");
    let test_bool = ino_of(&p, bools_dir, "test_bool");
    assert_eq!(read(test_bool, &p).unwrap(), b"1 1".to_vec());
}

#[def_test]
fn transact_context_canonicalizes() {
    let p = mini();
    assert_eq!(
        selinuxfs::transact("context", b"u:r:init:s0-s0", &p, 0).unwrap(),
        b"u:r:init:s0\0".to_vec()
    );
}

#[def_test]
fn transact_access_reports_denied_when_ungranted() {
    let p = mini();
    // No process-class allow rule in MINI: nothing granted, all requested audited.
    let out = selinuxfs::transact("access", b"u:r:init:s0 u:r:shell:s0 2", &p, 7).unwrap();
    let s = alloc::string::String::from_utf8_lossy(&out);
    assert!(s.starts_with("00000000 ffffffff 0 ffffffff 7 0"));
}

#[def_test]
fn transact_access_reports_granted_mask() {
    let p = mini();
    let file = p.class_index("file").unwrap();
    // MINI grants domain -> test_exec file (read execute) = 0x0a.
    let req = alloc::format!("u:r:init:s0 u:object_r:test_exec:s0 {file} 10");
    let out = selinuxfs::transact("access", req.as_bytes(), &p, 7).unwrap();
    let s = alloc::string::String::from_utf8_lossy(&out);
    assert!(s.starts_with("0000000a 0000000a 0 00000000 7 0"));
}

#[def_test]
fn transact_create_computes_transition() {
    let p = mini();
    assert_eq!(
        selinuxfs::transact("create", b"u:r:init:s0 u:object_r:logd_exec:s0 2", &p, 0).unwrap(),
        b"u:r:logd:s0\0".to_vec()
    );
}

#[def_test]
fn transact_rejects_bad_request() {
    let p = mini();
    assert_eq!(
        selinuxfs::transact("context", b"u:r:nope:s0", &p, 0),
        Err(KError::InvalidInput)
    );
    assert_eq!(
        selinuxfs::transact("bogus", b"", &p, 0),
        Err(KError::InvalidInput)
    );
}

#[def_test]
fn decode_name_and_int_arg() {
    assert_eq!(
        selinuxfs::decode_name("%5Buserfaultfd%5D").unwrap(),
        "[userfaultfd]"
    );
    assert_eq!(selinuxfs::decode_name("a+b").unwrap(), "a b");
    assert_eq!(selinuxfs::decode_name("%zz"), Err(KError::InvalidInput));
    assert_eq!(selinuxfs::int_arg(b"1\0").unwrap(), 1);
    assert_eq!(selinuxfs::int_arg(b" 0\n").unwrap(), 0);
    assert_eq!(selinuxfs::int_arg(b"x"), Err(KError::InvalidInput));
}

#[def_test]
fn file_label_from_xattr() {
    assert_eq!(
        selinuxfs::file_context_from_xattr(Some(b"u:object_r:system_file:s0\0")),
        "u:object_r:system_file:s0"
    );
    assert_eq!(
        selinuxfs::file_context_from_xattr(None),
        crate::UNLABELED.to_string()
    );
    assert_eq!(
        selinuxfs::file_context_from_xattr(Some(b"")),
        crate::UNLABELED.to_string()
    );
    assert_eq!(
        selinuxfs::file_context_from_xattr(Some(b"\0")),
        crate::UNLABELED.to_string()
    );
}

#[def_test]
fn lookup_and_parent() {
    let p = mini();
    let class_dir = ino_of(&p, ROOT, "class");
    assert_eq!(selinuxfs::parent(class_dir), ROOT);
    let process_dir = ino_of(&p, class_dir, "process");
    assert_eq!(selinuxfs::parent(process_dir), class_dir);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Context store tests: process/thread state, attr reads, socket labels,
//! fork inheritance, exec reset, exit cleanup.

use unittest::{assert, assert_eq, def_test};

use crate::{
    context::{CURRENT, ContextStore, EXEC, FSCREATE, PREV, SOCKCREATE},
    sid::{SID_NONE, SidTable},
};

fn fixture() -> (SidTable, ContextStore, u32, u32, u32) {
    let mut s = SidTable::new();
    let init = s.intern("u:r:init:s0");
    let kernel = s.intern("u:r:kernel:s0");
    let shell = s.intern("u:r:shell:s0");
    let mut store = ContextStore::new();
    store.init_process(1, init, kernel);
    store.init_thread(1);
    (s, store, init, kernel, shell)
}

#[def_test]
fn process_current_and_prev() {
    let (_s, store, init, kernel, _shell) = fixture();
    assert_eq!(store.process(1).unwrap().current(), init);
    assert_eq!(store.process(1).unwrap().prev(), kernel);
    assert!(store.process(99).is_none());
}

#[def_test]
fn attr_read_current_prev_and_unset() {
    let (s, store, _init, _kernel, _shell) = fixture();
    assert_eq!(
        store.attr_read(&s, 1, 1, CURRENT),
        b"u:r:init:s0\0".to_vec()
    );
    assert_eq!(store.attr_read(&s, 1, 1, PREV), b"u:r:kernel:s0\0".to_vec());
    assert!(store.attr_read(&s, 1, 1, EXEC).is_empty());
}

#[def_test]
fn socket_sid_defaults_to_process_then_sockcreate() {
    let (_s, store, init, _kernel, shell) = fixture();
    assert_eq!(store.socket_sid(1, 1), init);
    store.thread(1).unwrap().set(SOCKCREATE, shell);
    assert_eq!(store.socket_sid(1, 1), shell);
}

#[def_test]
fn fork_copies_process_and_thread() {
    let (_s, mut store, init, _kernel, shell) = fixture();
    store.thread(1).unwrap().set(SOCKCREATE, shell);
    store.fork_process(1, 2);
    store.fork_thread(1, 3);
    assert_eq!(store.process(2).unwrap().current(), init);
    assert_eq!(store.thread(3).unwrap().get(SOCKCREATE), shell);
}

#[def_test]
fn reset_creation_clears_file_key_socket_but_not_exec() {
    let (_s, store, _init, kernel, shell) = fixture();
    let t = store.thread(1).unwrap();
    t.set(FSCREATE, shell);
    t.set(EXEC, kernel);
    t.set(SOCKCREATE, shell);
    t.reset_creation();
    assert_eq!(t.get(FSCREATE), SID_NONE);
    assert_eq!(t.get(SOCKCREATE), SID_NONE);
    assert_eq!(t.get(EXEC), kernel);
}

#[def_test]
fn exit_clears_state() {
    let (_s, mut store, _init, _kernel, _shell) = fixture();
    store.fork_process(1, 2);
    store.fork_thread(1, 3);
    store.exit_process(2);
    store.exit_thread(3);
    assert!(store.process(2).is_none());
    assert!(store.thread(3).is_none());
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `rseq(2)` registration-state tests (pure registry logic, no current thread).

use unittest::{assert, assert_eq, def_test};

use super::*;

const AREA: usize = 0x1000;

#[def_test]
fn register_then_unregister() {
    let tid = 9001;
    assert_eq!(register(tid, AREA, RSEQ_BASE_SIZE, 0x1234).unwrap(), 0);
    let state = registered_state(tid).unwrap();
    assert_eq!(state.ptr, AREA);
    assert_eq!(state.sig, 0x1234);
    assert_eq!(unregister(tid, AREA, RSEQ_BASE_SIZE, 0x1234).unwrap(), 0);
    assert!(registered_state(tid).is_none());
}

#[def_test]
fn re_register_same_area_refreshes_signature() {
    let tid = 9002;
    register(tid, AREA, RSEQ_BASE_SIZE, 1).unwrap();
    register(tid, AREA, RSEQ_BASE_SIZE, 2).unwrap();
    assert_eq!(registered_state(tid).unwrap().sig, 2);
    remove(tid);
}

#[def_test]
fn different_area_is_busy() {
    let tid = 9003;
    register(tid, AREA, RSEQ_BASE_SIZE, 1).unwrap();
    assert_eq!(
        register(tid, AREA + 0x1000, RSEQ_BASE_SIZE, 1),
        Err(KError::ResourceBusy)
    );
    remove(tid);
}

#[def_test]
fn unregister_mismatch_is_refused() {
    let tid = 9004;
    register(tid, AREA, RSEQ_BASE_SIZE, 1).unwrap();
    assert_eq!(
        unregister(tid, AREA, RSEQ_BASE_SIZE, 2),
        Err(KError::InvalidInput)
    );
    assert_eq!(
        unregister(tid, AREA + 0x1000, RSEQ_BASE_SIZE, 1),
        Err(KError::InvalidInput)
    );
    remove(tid);
}

#[def_test]
fn area_validation() {
    assert_eq!(validate_area(0, RSEQ_BASE_SIZE), Err(KError::InvalidInput));
    // Misaligned (not a multiple of 32).
    assert_eq!(
        validate_area(AREA + 8, RSEQ_BASE_SIZE),
        Err(KError::InvalidInput)
    );
    // Too small / too large.
    assert_eq!(validate_area(AREA, 16), Err(KError::InvalidInput));
    assert_eq!(
        validate_area(AREA, RSEQ_MAX_SIZE + 1),
        Err(KError::InvalidInput)
    );
    assert!(validate_area(AREA, RSEQ_BASE_SIZE).is_ok());
    assert!(validate_area(AREA, RSEQ_MAX_SIZE).is_ok());
}

#[def_test]
fn remove_drops_registration() {
    let tid = 9005;
    register(tid, AREA, RSEQ_BASE_SIZE, 1).unwrap();
    remove(tid);
    assert!(registered_state(tid).is_none());
}

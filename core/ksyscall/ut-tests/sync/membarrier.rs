// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `membarrier(2)` command/flag validation tests.

use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn query_advertises_expedited_commands() {
    let mask = sys_membarrier(MEMBARRIER_CMD_QUERY, 0, 0).unwrap();
    assert!(mask & MEMBARRIER_CMD_PRIVATE_EXPEDITED as isize != 0);
    assert!(mask & MEMBARRIER_CMD_GLOBAL_EXPEDITED as isize != 0);
    assert!(mask & MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ as isize != 0);
    assert!(mask & MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED as isize != 0);
    // SYNC_CORE and deprecated GLOBAL are not advertised.
    assert_eq!(mask & (1 << 5), 0);
    assert_eq!(mask & MEMBARRIER_CMD_GLOBAL as isize, 0);
}

#[def_test]
fn expedited_commands_succeed() {
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0).unwrap(),
        0
    );
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_GLOBAL_EXPEDITED, 0, 0).unwrap(),
        0
    );
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ, 0, 0).unwrap(),
        0
    );
}

#[def_test]
fn registration_commands_succeed() {
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED, 0, 0).unwrap(),
        0
    );
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED, 0, 0).unwrap(),
        0
    );
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ, 0, 0).unwrap(),
        0
    );
}

#[def_test]
fn deprecated_global_is_refused() {
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_GLOBAL, 0, 0),
        Err(KError::InvalidInput)
    );
}

#[def_test]
fn unknown_command_is_refused() {
    assert_eq!(sys_membarrier(1 << 20, 0, 0), Err(KError::InvalidInput));
}

#[def_test]
fn non_zero_flags_refused_on_non_rseq() {
    assert_eq!(
        sys_membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED, MEMBARRIER_CMD_FLAG_CPU, 0),
        Err(KError::InvalidInput)
    );
}

#[def_test]
fn rseq_negative_cpu_id_is_refused() {
    assert_eq!(
        sys_membarrier(
            MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ,
            MEMBARRIER_CMD_FLAG_CPU,
            -1
        ),
        Err(KError::InvalidInput)
    );
}

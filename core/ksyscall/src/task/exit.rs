// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process and thread exit syscalls.
//!
//! This module implements process and thread termination operations including:
//! - Process exit (exit, exit_group, etc.)
//! - Exit code handling
//! - Process cleanup and resource release

use kerrno::KResult;
use posix_process::do_exit;

unittest::path_mod_test!(pub(super) mod exit_tail, "../../ut-tests/task/tests/exit_tail.rs");

pub(crate) fn sys_exit(exit_code: i32) -> KResult<isize> {
    do_exit(exit_code << 8, false);
    Ok(0)
}

pub(crate) fn sys_exit_group(exit_code: i32) -> KResult<isize> {
    // G43: dump the per-pid recent-logd ring at process exit so the reason a
    // system_server exits (boot logic / SIGABRT cascade / Watchdog shutdown) is
    // captured even when the fatal record misses the socket hooks.
    crate::g57cap::dump_ring(kprocess::current_user_pid() as usize);
    do_exit(exit_code << 8, true);
    Ok(0)
}

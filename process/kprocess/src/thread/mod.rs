// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

mod core;
mod cpu_time;
mod current;
pub(crate) mod ptrace_state;
mod restart;
mod seccomp;
mod task_ext;

pub use core::{
    CurrentThread, NiceValue, PagefaultGuard, PreparedUserClone, SchedulerParameters, Thread,
};

pub(crate) use cpu_time::{PrevCputime, TaskCputime, ThreadGroupCputimer};
pub use current::{
    CurrentFiles, current_files, current_fs_context, current_thread_cpu_clock, current_user_mm_id,
    current_user_pid, current_user_ppid, current_user_process, current_user_process_address_space,
    current_user_process_fs_context, current_user_thread, current_user_tid, try_current_user_ids,
    try_current_user_process, with_current_user_thread,
};
pub use ptrace_state::{REG_ORIG_RAX, REG_RIP, REG_RSP, SIGINFO_SLOTS, USER_REGS_SLOTS};
pub use seccomp::SeccompContext;
pub use task_ext::AsThread;

unittest::path_mod_test!(pub(crate) mod commit_probe, "../../ut-tests/commit_probe.rs");

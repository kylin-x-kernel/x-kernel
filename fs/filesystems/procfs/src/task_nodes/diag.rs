// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Task wait-point and kernel-stack diagnostic files.
//!
//! Linux exposes three per-task diagnostics that debuggerd reads when it
//! dumps a native backtrace (`debuggerd -b <pid>`):
//!
//! - `wchan`: the kernel symbol a blocked task is waiting in (`0` when the
//!   task is not blocked). World-readable, sampled per read.
//! - `stack`: the symbolized kernel stack, one `[<addr>] sym+0xoff/0xsize`
//!   line per frame. Owner-read with a ptrace-attach gate, sampled per open.
//! - `syscall`: the current syscall number, arguments, user SP and user PC
//!   (`running` when the task executes in user mode). Owner-read with a
//!   ptrace-read gate, sampled per open.
//!
//! The wait point and stack come from [`ktask::diag`]; symbol names come from
//! the compact embedded symbol table ([`backtrace::lookup_symbol`]). Without
//! that table the files degrade gracefully: `wchan` reports `0` and `stack`
//! prints raw addresses.

use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use kprocess::AsThread;
use ktask::{KtaskRef, TaskState, WeakKtaskRef};
use kvfs::{NodePermission, SimpleFile, SimpleFs, VfsError, VfsResult};

use super::root::{procfs_inode_owner, upgrade_task};

unittest::path_mod_test!(tests, "../../ut-tests/task_nodes_diag.rs");

/// Builds `/proc/<pid>/wchan` and `/proc/<pid>/task/<tid>/wchan`.
///
/// Linux prints the wait symbol with no trailing newline, and `0` when the
/// task is running or no wait point resolves; debuggerd treats `0` as "not
/// waiting in the kernel".
pub(super) fn wchan_file(fs: Arc<SimpleFs>, task_weak: WeakKtaskRef) -> Arc<SimpleFile> {
    SimpleFile::new_regular(fs, move || {
        let task = upgrade_task(&task_weak)?;
        Ok(match ktask::diag::wchan(&task) {
            Some(name) => name.into_bytes(),
            None => b"0".to_vec(),
        })
    })
}

/// Builds `/proc/<pid>/stack` and `/proc/<pid>/task/<tid>/stack`.
///
/// The content is one open-time snapshot, like Linux's seq_file sample: a
/// stack walked across two reads could splice frames of different schedules.
pub(super) fn stack_file(fs: Arc<SimpleFs>, task_weak: WeakKtaskRef) -> Arc<SimpleFile> {
    let (uid, gid) = procfs_inode_owner(&task_weak);
    SimpleFile::new_snapshot_with_owner(fs, NodePermission::OWNER_READ, uid, gid, move || {
        let task = upgrade_task(&task_weak)?;
        check_diag_access(&task, DiagAccess::Attach)?;
        Ok(render_stack(&task))
    })
}

/// Builds `/proc/<pid>/syscall` and `/proc/<pid>/task/<tid>/syscall`.
pub(super) fn syscall_file(fs: Arc<SimpleFs>, task_weak: WeakKtaskRef) -> Arc<SimpleFile> {
    let (uid, gid) = procfs_inode_owner(&task_weak);
    SimpleFile::new_snapshot_with_owner(fs, NodePermission::OWNER_READ, uid, gid, move || {
        let task = upgrade_task(&task_weak)?;
        check_diag_access(&task, DiagAccess::Read)?;
        Ok(render_syscall(&task).into_bytes())
    })
}

/// Which ptrace gate a diagnostic file applies.
#[derive(Clone, Copy)]
enum DiagAccess {
    /// `PTRACE_MODE_ATTACH_REALCREDS`: Linux gates `/proc/<tid>/stack` on
    /// attach-level access because a kernel stack reveals more than state.
    Attach,
    /// `PTRACE_MODE_READ_FSCREDS`: the ordinary inspection gate.
    Read,
}

/// Applies the ptrace-style gate shared by `stack` and `syscall`.
///
/// A kernel-thread target has no user credentials to compare against, so
/// inspection is refused rather than silently opened. A kernel-thread reader
/// (no user thread either) is trusted kernel context, as in the `auxv` path.
fn check_diag_access(task: &KtaskRef, access: DiagAccess) -> VfsResult<()> {
    let Some(target) = task.try_as_thread() else {
        return Err(VfsError::PermissionDenied);
    };
    if let Some(caller) = ktask::current().try_as_thread() {
        let result = match access {
            DiagAccess::Attach => kprocess::ptrace::check_attach_real_creds_access(caller, target),
            DiagAccess::Read => kprocess::ptrace::check_read_fs_creds_access(caller, target),
        };
        result.map_err(|_| VfsError::PermissionDenied)?;
    }
    Ok(())
}

/// Renders the Linux `/proc/<tid>/stack` frame lines.
///
/// A task running on another CPU has no stable stack to walk; Linux reports
/// an empty file there, and so does this renderer.
fn render_stack(task: &KtaskRef) -> Vec<u8> {
    let Some(backtrace) = ktask::diag::kernel_backtrace(task) else {
        return Vec::new();
    };
    let mut out = String::new();
    for frame in backtrace.raw_frames().unwrap_or(&[]) {
        // Report the call site, not the return address, so the symbol offset
        // names the calling instruction (same convention as the snapshot
        // dump and host-side symbolication).
        let ip = frame.adjust_ip();
        match backtrace::lookup_symbol(ip) {
            Some(symbol) => out.push_str(&format!(
                "[<{ip:#018x}] {}+{:#x}/{:#x}\n",
                symbol.demangled_name(),
                symbol.offset,
                symbol.size
            )),
            None => out.push_str(&format!("[<{ip:#018x}] {ip:#x}\n")),
        }
    }
    out.into_bytes()
}

/// Renders the Linux `/proc/<tid>/syscall` line.
///
/// Format: `nr arg0..arg5 sp pc` (hex arguments), `running` for a task in
/// user mode, and `-1 0x0 0x0` for a blocked task with no recorded entry.
fn render_syscall(task: &KtaskRef) -> String {
    if let Some(site) = task.inner().syscall_site() {
        let mut line = site.sysno.to_string();
        for arg in site.args {
            line.push_str(&format!(" {arg:#x}"));
        }
        line.push_str(&format!(" {:#x} {:#x}\n", site.sp, site.pc));
        line
    } else if matches!(task.inner().state(), TaskState::Running | TaskState::Ready) {
        String::from("running\n")
    } else {
        String::from("-1 0x0 0x0\n")
    }
}

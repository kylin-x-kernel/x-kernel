// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Cross-process descriptor access for subsystems that pass files between tasks.
//!
//! The Android Binder driver translates `TYPE_FD` objects by looking up a
//! descriptor in the sender's table and installing the same open file into the
//! receiver's table. `kfd::FdTable` is reachable only through a task; this module
//! exposes process-level helpers that resolve the target's thread-group leader
//! and borrow its [`kresources::TaskFiles`], mirroring `pidfd_getfd`.
//!
//! # Invariants
//!
//! - The leader's own binding is used (threads may hold different tables); there
//!   is deliberately no fallback to another live thread, as in `pidfd_getfd`.
//! - The target must be live and its leader's process identity must still match
//!   `target`; otherwise `ESRCH`.
//! - The fd-table lock is taken inside `TaskFiles`, after any caller-held binder
//!   lock (lock order binder → fd tables). These helpers never take the binder
//!   lock.
//! - Installation reuses the SCM_RIGHTS ownership semantics: a new descriptor
//!   referencing the same `Arc<VfsFile>`. On a later transaction failure the
//!   caller rolls back with [`close_fd_in_process`].

use alloc::sync::Arc;

use kerrno::{KError, KResult};
use kvfs::VfsFile;

use crate::{AsThread, Process, lookup};

/// Borrows the target process leader's descriptor table.
fn with_process_files<R>(
    target: &Arc<Process>,
    f: impl FnOnce(&kresources::TaskFiles) -> R,
) -> KResult<R> {
    if target.is_exited() {
        return Err(KError::NoSuchProcess);
    }
    let task = lookup::task(target.pid())?;
    let Some(thread) = task.try_as_thread() else {
        return Err(KError::NoSuchProcess);
    };
    if !Arc::ptr_eq(thread.process(), target) {
        return Err(KError::NoSuchProcess);
    }
    Ok(f(thread.files()))
}

/// Looks up `fd` in `target`'s descriptor table, returning the open file.
///
/// # Errors
///
/// `ESRCH` if `target` has exited or its leader identity changed;
/// `EBADF` if `fd` is absent.
pub fn lookup_fd_in_process(target: &Arc<Process>, fd: i32) -> KResult<Arc<VfsFile>> {
    with_process_files(target, |files| files.get_file(fd))?
}

/// Installs `file` into `target`'s descriptor table (close-on-exec per `cloexec`),
/// returning the new descriptor number.
///
/// # Errors
///
/// `ESRCH` if `target` is gone; `EMFILE`/`ENFILE` when no descriptor is free
/// below the target's soft limit and table capacity.
pub fn install_fd_in_process(
    target: &Arc<Process>,
    file: Arc<VfsFile>,
    cloexec: bool,
) -> KResult<i32> {
    let max_nofile = target.resources()?.max_nofile();
    with_process_files(target, |files| files.add_file(max_nofile, file, cloexec))?
}

/// Closes `fd` in `target`'s descriptor table (rollback half of installation).
///
/// # Errors
///
/// `ESRCH` if `target` is gone; propagates the descriptor's VFS close error.
pub fn close_fd_in_process(target: &Arc<Process>, fd: i32) -> KResult<()> {
    with_process_files(target, |files| files.close_file(fd))?
}

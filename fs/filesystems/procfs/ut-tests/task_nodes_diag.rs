// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/proc/<pid>/{wchan,stack,syscall}` and the per-thread equivalents.

use alloc::{string::String, sync::Arc, vec::Vec};

use kcpu_id_map::KCpuMaskExt;
use kprocess::AsThread;
use unittest::{assert, assert_eq, def_test};

static DIAG_TEST_FS_TYPE: kvfs::FileSystemType =
    kvfs::FileSystemType::internal("procfs-diag-test");

fn diag_test_root() -> kvfs::Path {
    let fs = kvfs::SimpleFs::new_with(&DIAG_TEST_FS_TYPE, 0x9fa1, |fs| {
        kvfs::SimpleDir::new_maker(
            fs.clone(),
            Arc::new(crate::task_nodes::root::ProcFsHandler::new(fs, None)),
        )
    })
    .unwrap();
    kvfs::Mount::new_root(&fs).root_path()
}

fn open_diag(root: &kvfs::Path, name: String) -> kvfs::VfsResult<Arc<kvfs::VfsFile>> {
    kvfs::Filename::new(name).open_with_flags_at(
        root,
        root,
        0,
        kvfs::NodePermission::empty(),
        kvfs::NodePermission::empty(),
        kcred::initial_cred(),
    )
}

fn read_all(file: &kvfs::VfsFile) -> kvfs::VfsResult<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64];
    for _ in 0..256 {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            return String::from_utf8(bytes).map_err(|_| kvfs::VfsError::InvalidData);
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    Err(kvfs::VfsError::BadState)
}

/// The running fixture task reports `0` wchan, `running` syscall, and a live
/// kernel stack through both the process and the per-thread directory.
#[def_test(user)]
fn test_running_task_diag_files_render_linux_shapes() {
    let task = ktask::current();
    let thread = task.as_thread();
    let pid = thread.process().pid();
    let tid = thread.tid();
    let root = diag_test_root();

    for base in [
        alloc::format!("/{pid}"),
        alloc::format!("/{pid}/task/{tid}"),
    ] {
        let wchan = read_all(&open_diag(&root, alloc::format!("{base}/wchan")).unwrap()).unwrap();
        assert_eq!(wchan, "0");

        let syscall =
            read_all(&open_diag(&root, alloc::format!("{base}/syscall")).unwrap()).unwrap();
        assert_eq!(syscall, "running\n");

        let stack = read_all(&open_diag(&root, alloc::format!("{base}/stack")).unwrap()).unwrap();
        // The live stack always unwinds at least the read path itself.
        assert!(!stack.is_empty(), "self stack must not be empty");
        for line in stack.lines() {
            assert!(line.starts_with("[<"), "bad stack line: {line}");
        }
    }
}

/// `render_syscall` formats a recorded entry site as `nr arg0..arg5 sp pc`.
#[def_test(user)]
fn test_render_syscall_formats_recorded_entry_site() {
    let task = ktask::current();
    task.inner().record_syscall_site(
        63,
        [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        0x7fff_ff00_0000,
        0x4000_1000,
    );
    let text = super::render_syscall(&task);
    task.inner().clear_syscall_site();
    assert_eq!(
        text,
        "63 0x10 0x20 0x30 0x40 0x50 0x60 0x7fffff000000 0x40001000\n"
    );
}

/// A blocked task's saved kernel stack renders as frame lines, and its
/// syscall rendering uses the `-1` placeholder (the wait is kernel-side, no
/// syscall entry was recorded). Uses a pinned kthread — the same stable
/// blocked-target shape as the scheduler tests — and calls the renderers
/// directly; the VFS wiring and gates are covered by the tests above.
#[def_test]
fn test_blocked_task_stack_and_syscall_placeholder() {
    use core::sync::atomic::{AtomicBool, Ordering};

    let queue = Arc::new(ktask::WaitQueue::new());
    let released = Arc::new(AtomicBool::new(false));
    let worker = {
        let queue = queue.clone();
        let released = released.clone();
        let task = ktask::prepare_task(ktask::TaskInner::new_pidless_kthread_with_entry(
            ktask::PreparedTaskEntry::new_nowait(move || {
                queue.wait_until(|| released.load(Ordering::Acquire));
            })
            .expect("test entry preparation"),
            String::from("procfs-diag-blocked"),
            kbuild_config::TASK_STACK_SIZE,
        ));
        // Pin to this CPU so "blocked" also means "fully switched out here",
        // giving the stack query a stable saved context to walk.
        task.set_cpumask(ktask::KCpuMask::one_shot_logical(
            khal::percpu::this_cpu_id(),
        ));
        task
    };
    ktask::activate_task(&worker);

    // Bound the wait so a regression fails the test instead of hanging QEMU.
    let mut stable = false;
    for _ in 0..1_000_000 {
        let state = worker.state();
        if state.is_blocked() && ktask::diag::kernel_backtrace(&worker).is_some() {
            stable = true;
            break;
        }
        core::assert!(state != ktask::TaskState::Exited, "worker exited early");
        ktask::yield_now();
    }
    assert!(stable, "worker never reached a stable blocked state");

    let stack = String::from_utf8(super::render_stack(&worker)).unwrap();
    assert!(!stack.is_empty(), "blocked task stack must not be empty");
    for line in stack.lines() {
        assert!(line.starts_with("[<"), "bad stack line: {line}");
    }

    // wchan resolves to a wait symbol or degrades to "0"; never empty.
    let wchan = ktask::diag::wchan(&worker).unwrap_or_else(|| String::from("0"));
    assert!(!wchan.is_empty());

    assert_eq!(super::render_syscall(&worker), "-1 0x0 0x0\n");

    released.store(true, Ordering::Release);
    queue.notify_all(true);
    assert_eq!(worker.join(), 0);
}

/// Installs `next` on the current thread, restoring the original on drop.
struct ScopedReaderCred {
    reader: kprocess::CurrentThread,
    original: Arc<kcred::Cred>,
}

impl ScopedReaderCred {
    fn install(next: kcred::Cred) -> Self {
        let reader = kprocess::current_user_thread();
        let original = reader.real_cred();
        reader.commit_creds(next);
        Self { reader, original }
    }
}

impl Drop for ScopedReaderCred {
    fn drop(&mut self) {
        self.reader.commit_creds(self.original.prepare());
    }
}

/// A root-credential target in a separate process, for cross-process gates.
fn other_process_root_target() -> kvfs::VfsResult<kprocess::PublishedUserTask> {
    let prepared = {
        let _restore = ScopedReaderCred::install(kcred::Cred::root());
        let reader = kprocess::current_user_thread();
        reader.prepare_process_fork(kprocess::ProcessForkConfig {
            parent: kprocess::ForkParent::Caller,
            address_space: kprocess::ForkAddressSpace::Shared,
            fs: kprocess::ForkFs::Shared,
            signal_actions: kprocess::ForkSignalActions::Shared,
            fd_table: kprocess::ForkFdTable::Shared,
            namespace_flags: Default::default(),
            exit_signal: None,
            cgroup_target: None,
        })?
    };
    let (thread, identity) = prepared.into_parts();
    kprocess::publish_user_task(ktask::TaskInner::new_user(
        ktask::PreparedTaskEntry::new_nowait(|| {}).expect("test entry preparation"),
        String::from("procfs-diag-target"),
        identity,
        thread,
    ))
}

/// `stack`/`syscall` apply a ptrace gate; an unprivileged cross-process reader
/// is refused at open, while the world-readable `wchan` stays accessible.
#[def_test(user, serial)]
fn test_stack_and_syscall_gate_cross_process_readers() {
    let target = other_process_root_target().unwrap();
    let pid = target.task().as_thread().process().pid();
    let root = diag_test_root();

    let _reader = ScopedReaderCred::install(kcred::Cred::new(71, 81));
    assert!(matches!(
        open_diag(&root, alloc::format!("/{pid}/stack")),
        Err(kvfs::VfsError::PermissionDenied)
    ));
    assert!(matches!(
        open_diag(&root, alloc::format!("/{pid}/syscall")),
        Err(kvfs::VfsError::PermissionDenied)
    ));
    // wchan has no ptrace gate (Linux makes it world-readable).
    let wchan = read_all(&open_diag(&root, alloc::format!("/{pid}/wchan")).unwrap()).unwrap();
    assert_eq!(wchan, "0");
}

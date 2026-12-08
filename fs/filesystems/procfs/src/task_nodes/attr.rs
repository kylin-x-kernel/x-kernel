// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/proc/<pid>/attr/{current,prev,exec,fscreate,keycreate,sockcreate}`.
//!
//! These nodes forward to the SELinux personality's context side tables
//! (`kselinux::attr_read` / `attr_write`). Permissive milestone: reads report
//! the tracked context, writes update it (a `current` write is a dyntransition);
//! no access is denied. The nodes exist only with the `aosp-selinux` feature.

use alloc::{borrow::Cow, sync::Arc};

use kalloc_types::KBox;
use kprocess::AsThread;
use ktask::{KtaskRef, WeakKtaskRef};
use kvfs::{
    CommandFile, Dentry, SimpleDir, SimpleDirLookup, SimpleDirOps, SimpleFile, SimpleFileOperation,
    SimpleFs, VfsError, VfsResult,
};

/// The six attr files, in `kselinux::context::ATTRS` order.
const ATTR_NAMES: [&str; 6] = [
    "current",
    "prev",
    "exec",
    "fscreate",
    "keycreate",
    "sockcreate",
];

fn attr_index(name: &str) -> Option<usize> {
    ATTR_NAMES.iter().position(|n| *n == name)
}

/// The `/proc/<pid>/attr` directory for one task.
pub(crate) struct ProcAttrDir {
    pub task: WeakKtaskRef,
    pub fs: Arc<SimpleFs>,
}

impl SimpleDirOps for ProcAttrDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        Ok(KBox::new(ATTR_NAMES.into_iter().map(Cow::Borrowed))?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let which = attr_index(name).ok_or(VfsError::NotFound)?;
        let task = self.task.upgrade().ok_or(VfsError::NotFound)?;
        let pid = task.as_thread().process().pid();
        let tid = task.as_thread().task_number().root_nr();
        lookup.file(
            name,
            SimpleFile::new_regular(
                self.fs.clone(),
                CommandFile::new(move |req| match req {
                    SimpleFileOperation::Read => Ok(Some(kselinux::attr_read(pid, tid, which))),
                    SimpleFileOperation::Write { data, .. } => {
                        let caller = kprocess::current_user_tid();
                        kselinux::attr_write(pid, tid, which, data, caller)?;
                        Ok(None)
                    }
                }),
            ),
        )
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// Materializes the `attr` directory entry under a task dir.
pub(crate) fn make_attr_dir(
    lookup: SimpleDirLookup<'_>,
    name: &str,
    fs: Arc<SimpleFs>,
    task: &KtaskRef,
) -> Dentry {
    lookup.dir(
        name,
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(ProcAttrDir {
                task: KtaskRef::downgrade(task),
                fs,
            }),
        ),
    )
}

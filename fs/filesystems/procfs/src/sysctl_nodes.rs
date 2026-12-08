// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Generic `/proc/sys` sysctl storage for Android init bring-up.
//!
//! Android's second-stage `init` runs a long list of `write` actions against
//! `/proc/sys` (see AOSP `system/core/rootdir/init.rc` and the
//! `SetKptrRestrictAction` / `SetPerfEventParanoidAction` builtins). A missing
//! node makes the action abort with `InitFatalReboot`, so the kernel must
//! publish every path init touches and accept the written value.
//!
//! This module provides two pieces:
//!
//! * [`StoredSysctl`]: a writable regular file whose value lives in a global
//!   per-path store. Reads report the stored value (or a Linux-faithful default
//!   before the first write); writes trim one trailing newline and store the
//!   value under the caller's root-euid gate, mirroring `proc_sys_call_handler`.
//! * [`SysctlFallback`]: a dynamic directory side chained after the static
//!   `/proc/sys/<dir>` mapping. Any name the static table does not know resolves
//!   to a fresh [`StoredSysctl`] node, so an init write to an unanticipated
//!   sysctl succeeds (stores the value) instead of aborting on `ENOENT`.
//!
//! # Bring-up limitation
//!
//! The stored value is reported back faithfully, but most knobs are not yet
//! wired to the subsystem that would enforce them (`kptr_restrict` → pointer
//! hashing, `perf_event_paranoid` → perf access, `mmap_min_addr` → mmap
//! admission, …). That enforcement belongs to the owning subsystem, not procfs;
//! publishing the node and accepting the write is what unblocks init here.

use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use kalloc_types::KBox;
use ksync::Mutex;
use kvfs::{
    Dentry, DirMaker, DirMapping, NodePermission, SimpleDir, SimpleDirLookup, SimpleDirOps,
    SimpleFile, SimpleFileOps, SimpleFs, VfsError, VfsFile, VfsResult,
};

ksync::static_lock! {
    /// Written sysctl values keyed by full path (e.g. `kernel/kptr_restrict`).
    static SYSCTL_VALUES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
}

/// Reads the stored value for `path`, if any.
fn stored(path: &str) -> Option<String> {
    SYSCTL_VALUES.lock().get(path).cloned()
}

/// Stores `value` for `path`.
fn store(path: &str, value: String) {
    SYSCTL_VALUES.lock().insert(path.to_string(), value);
}

/// One writable sysctl file backed by the global per-path store.
struct StoredSysctl {
    /// Full path key, e.g. `kernel/kptr_restrict`.
    path: String,
    /// Value reported before the first write (Linux default, no newline).
    default: &'static str,
}

impl StoredSysctl {
    fn new(path: String, default: &'static str) -> Self {
        Self { path, default }
    }
}

impl SimpleFileOps for StoredSysctl {
    fn read_all(&self) -> VfsResult<Cow<'_, [u8]>> {
        let value = stored(&self.path).unwrap_or_else(|| self.default.to_string());
        Ok(Cow::Owned(format!("{value}\n").into_bytes()))
    }

    fn write(&self, _file: &VfsFile, data: &[u8], _offset: u64) -> VfsResult<usize> {
        // Linux `test_perm()` gates sysctl writes on the global root euid.
        if !kprocess::current_cred().has_root_euid() {
            return Err(VfsError::OperationNotPermitted);
        }
        let text = core::str::from_utf8(data).map_err(|_| VfsError::InvalidInput)?;
        // `proc_sys_call_handler` strips one trailing newline; keep the rest
        // verbatim so multi-field knobs (e.g. `printk`) round-trip.
        let value = text.strip_suffix('\n').unwrap_or(text);
        store(&self.path, value.to_string());
        Ok(data.len())
    }
}

/// Builds a 0644 stored-sysctl file node.
fn stored_file(fs: &Arc<SimpleFs>, path: String, default: &'static str) -> Arc<SimpleFile> {
    SimpleFile::new_regular_with_permission(
        fs.clone(),
        NodePermission::from_bits_truncate(0o644),
        StoredSysctl::new(path, default),
    )
}

/// Dynamic fallback side for one `/proc/sys/<prefix>` directory.
///
/// Resolves any name the static mapping does not know to a stored-sysctl node,
/// so unanticipated init writes succeed instead of aborting on `ENOENT`.
struct SysctlFallback {
    prefix: String,
    fs: Arc<SimpleFs>,
}

impl SysctlFallback {
    fn new(fs: Arc<SimpleFs>, prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            fs,
        }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{}", self.prefix, name)
    }
}

impl SimpleDirOps for SysctlFallback {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let prefix = format!("{}/", self.prefix);
        let names: Vec<Cow<'a, str>> = SYSCTL_VALUES
            .lock()
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix))
            .map(|name| Cow::Owned(name.to_string()))
            .collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        // Auto-create a stored node for any unknown name. The value lives in the
        // global store keyed by path, so reads/writes stay consistent across the
        // fresh inodes each lookup produces.
        let file = stored_file(&self.fs, self.path(name), "0");
        lookup.file(name, file)
    }

    fn supports_dentry_cache(&self) -> bool {
        // Each lookup materializes a fresh inode; do not let the VFS alias them.
        false
    }
}

/// Wraps a static `/proc/sys/<prefix>` mapping with the dynamic fallback and
/// seeds Linux-faithful defaults for the knobs Android init is known to write.
///
/// `defaults` entries become static stored-sysctl nodes (so reads report the
/// right value before the first write); everything else resolves through the
/// fallback with a `0` default.
pub(crate) fn sysctl_dir(
    fs: Arc<SimpleFs>,
    prefix: &str,
    mut static_dir: DirMapping,
    defaults: &[(&'static str, &'static str)],
) -> DirMaker {
    for (name, default) in defaults {
        static_dir.add(*name, stored_file(&fs, format!("{prefix}/{name}"), default));
    }
    let chained = static_dir.chain(SysctlFallback::new(fs.clone(), prefix));
    SimpleDir::new_maker(fs, Arc::new(chained))
}

unittest::path_mod_test!(tests, "../ut-tests/sysctl_nodes.rs");

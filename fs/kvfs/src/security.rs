// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux access hooks (permissive default, enforcing-capable).
//!
//! These are the VFS call sites `aosp/kselinux/WIRING.md` §2 asks for. The
//! personality installs a sink through [`register_access_sink`]; until then
//! every hook is a no-op (one `Acquire` load), so non-Android kernels carry no
//! SELinux cost on the permission/xattr paths. `kvfs` does not depend on
//! `kselinux` (that would cycle through the selinuxfs adapter); the sink
//! inversion mirrors `ktask::psi`.
//!
//! # Context resolution and lock order
//!
//! The hook resolves a subject identity from the current task and an object
//! label from the inode-label cache, then hands both to the sink, which returns
//! the access decision (`true` = allow). The call sites deny with `EACCES`
//! ([`VfsError::PermissionDenied`]) when the sink returns `false`; the sink only
//! does so in enforcing mode with a loaded policy, so the permissive default
//! never denies.
//!
//! Lock order: caller inode/data locks -> [`INODE_LABELS`] -> personality state
//! (inside the sink). The personality never takes VFS locks, so the order is
//! acyclic. Hooks run in sleepable task context (the permission/xattr paths);
//! they must not be called from IRQ/softirq context.
//!
//! The object-label cache is populated by [`set_inode_label`] /
//! [`note_selinux_label`], which the xattr paths call when a `security.selinux`
//! value is read or written, and cleared on inode eviction. An inode with no
//! cached label is reported as unlabeled.
//!
//! # Permission-mask contract
//!
//! The hooks pass the Linux `MAY_*` access mask (`MAY_EXEC = 1`, `MAY_WRITE = 2`,
//! `MAY_READ = 4`, matching [`Permission`]). The personality translates those
//! into the loaded policy's class permission bits before evaluating `allow`
//! rules; `kvfs` stays policy-agnostic.
//!
//! [`VfsError::PermissionDenied`]: crate::VfsError::PermissionDenied

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use klazy::{Lazy, Once};
use ksync::Mutex;

use crate::{NodeType, Permission, VfsInode, XattrName};

/// Access-decision consumer installed by the SELinux personality.
///
/// Receives the object class, requested permission mask, the subject's root
/// pid/tid and the object's cached label (`None` = unlabeled). Returns `true`
/// to allow, `false` to deny (enforcing). Implementations may take the
/// personality lock but must not take VFS inode/data locks.
pub type AccessSink = fn(
    class: &str,
    perms: u32,
    subject_pid: u32,
    subject_tid: u32,
    object_label: Option<&str>,
) -> bool;

static ACCESS_SINK: Once<AccessSink> = Once::new();

/// Cached `security.selinux` labels keyed by inode number, populated outside the
/// inode/data locks via [`set_inode_label`].
static INODE_LABELS: Lazy<Mutex<BTreeMap<u64, Arc<str>>>> =
    Lazy::new(|| Mutex::new(BTreeMap::new()));

/// Registers the SELinux access-decision consumer. Later calls are ignored.
pub fn register_access_sink(sink: AccessSink) {
    ACCESS_SINK.call_once(|| sink);
}

/// Returns the registered sink, or `None` while the personality is absent.
#[inline]
fn sink() -> Option<AccessSink> {
    ACCESS_SINK.get().copied()
}

/// Whether a SELinux personality sink is installed. The label-cache publish and
/// eviction paths use this to stay free of cost on non-Android kernels.
#[inline]
pub fn is_active() -> bool {
    sink().is_some()
}

/// Initial-label provider installed by the SELinux personality.
///
/// Returns the context an inode carries before any `security.selinux` xattr is
/// stored (Linux initializes every inode with its initial SID at creation, so
/// `getxattr(security.selinux)` never reports `ENODATA` while SELinux is active).
pub type InitialLabelSink = fn() -> &'static str;

static INITIAL_LABEL: Once<InitialLabelSink> = Once::new();

/// Registers the initial-label provider. Later calls are ignored.
pub fn register_initial_label_sink(sink: InitialLabelSink) {
    INITIAL_LABEL.call_once(|| sink);
}

/// The initial `security.selinux` value for an inode with no stored label,
/// NUL-terminated as the xattr API returns it.
///
/// Returns `None` when no personality is active, so non-Android kernels keep the
/// filesystem's `ENODATA` for an absent attribute. With a personality installed
/// but no provider registered, the unlabeled initial context is used.
pub fn initial_selinux_label() -> Option<Vec<u8>> {
    if !is_active() {
        return None;
    }
    let context = INITIAL_LABEL
        .get()
        .map(|provider| provider())
        .unwrap_or("u:object_r:unlabeled:s0");
    let mut value = Vec::from(context.as_bytes());
    value.push(0);
    Some(value)
}

/// Publishes (or clears, with `None`) an inode's SELinux label for the hooks.
///
/// Keyed by inode number. [`INODE_LABELS`] is a leaf lock (it never takes VFS or
/// personality locks), so this is safe to call while holding the inode/data
/// locks, as the xattr set/remove paths do. Labels are cleared on inode eviction.
///
/// Note: the key is the bare inode number, so two live inodes on different
/// superblocks that share a number alias in the cache. That is acceptable for
/// the permissive bring-up (a stale label only matters once enforcing); a
/// production cache should key on (superblock, inode).
pub fn set_inode_label(ino: u64, label: Option<&str>) {
    let mut map = INODE_LABELS.lock();
    match label {
        Some(l) => {
            map.insert(ino, Arc::from(l));
        }
        None => {
            map.remove(&ino);
        }
    }
}

/// Publishes a `security.selinux` label from raw xattr bytes, or clears it.
///
/// `value` is the attribute value as stored/read (a context, possibly
/// NUL-terminated); `None` clears the cached label (attribute removed). A value
/// that is not valid UTF-8 leaves the cache unchanged rather than publishing a
/// corrupt label. No-op when no personality is installed, so non-Android kernels
/// pay nothing on the xattr/eviction paths.
pub fn note_selinux_label(ino: u64, value: Option<&[u8]>) {
    if !is_active() {
        return;
    }
    match value {
        None => set_inode_label(ino, None),
        Some(bytes) => {
            if let Ok(text) = core::str::from_utf8(bytes) {
                set_inode_label(ino, Some(text.trim_end_matches('\0')));
            }
        }
    }
}

/// The cached label of an inode, if published.
fn inode_label(ino: u64) -> Option<Arc<str>> {
    INODE_LABELS.lock().get(&ino).cloned()
}

/// The current task's root (pid, tid). Bring-up uses the task's root number for
/// both; for a thread-group leader tid == pid, so the personality's per-process
/// context lookup matches. Non-leader threads report their tid, which the
/// personality treats as unlabeled until contexts are embedded in cred/task and
/// the real process pid is passed (see `aosp/kselinux/WIRING.md`). Returns
/// (0, 0) with no current task.
fn current_ids() -> (u32, u32) {
    ktask::current_may_uninit()
        .and_then(|t| t.task_number())
        .map(|h| {
            let nr = h.root_nr();
            (nr, nr)
        })
        .unwrap_or((0, 0))
}

/// The object class name for an inode, as the SELinux policy names it.
fn class_of(inode: &VfsInode) -> &'static str {
    match inode.node_type() {
        NodeType::Directory => "dir",
        _ => "file",
    }
}

/// Records an inode/namei access decision; returns the sink's allow/deny.
///
/// `permission` is the Linux `MAY_*` mask; the personality translates it into
/// policy class bits. The caller denies with `EACCES` on `false`.
#[inline]
pub(crate) fn inode_access(inode: &VfsInode, permission: Permission) -> bool {
    match sink() {
        Some(record) => {
            let (pid, tid) = current_ids();
            let label = inode_label(inode.inode());
            record(
                class_of(inode),
                u32::from(permission.bits()),
                pid,
                tid,
                label.as_deref(),
            )
        }
        None => true,
    }
}

/// Records an xattr read/write decision; returns the sink's allow/deny.
///
/// The requested access is the Linux `MAY_READ`/`MAY_WRITE` bit on the inode's
/// object class, with the inode's cached label. The caller denies with `EACCES`
/// on `false`.
#[inline]
pub(crate) fn xattr_access(inode: &VfsInode, name: &XattrName, write: bool) -> bool {
    match sink() {
        Some(record) => {
            let _ = name;
            let (pid, tid) = current_ids();
            let label = inode_label(inode.inode());
            let perms = if write {
                u32::from(Permission::MAY_WRITE.bits())
            } else {
                u32::from(Permission::MAY_READ.bits())
            };
            record(class_of(inode), perms, pid, tid, label.as_deref())
        }
        None => true,
    }
}

unittest::path_mod_test!(tests, "../ut-tests/security.rs");

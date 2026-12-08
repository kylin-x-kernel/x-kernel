// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux personality scaffold: `selinuxfs`, process/thread/socket security
//! contexts, exec-time domain transitions, and file labels from xattrs.
//!
//! # Status
//!
//! Analysis/scaffold only. Not a workspace member, not compiled. The first
//! milestone is **permissive** (contexts and transitions are tracked, no access
//! is denied), matching zeroemu's approach. Enforcing is a later milestone.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/selinux.rs` and
//! `src/kernel/selinux/policy.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). The CIL parser
//! scaffold lives in the sibling `policy.rs`.
//!
//! # Target crate
//!
//! New `security/kselinux` plus an LSM hook framework. Hooks must be wired into
//! `kvfs` (xattr/namei/inode), `kprocess` (exec/cred), `knet` (socket), and the
//! future `kbinder` (transaction security context). SELinux must not own VFS or
//! process state; it consumes their validated boundaries.
//!
//! # Contract highlights
//!
//! - `/sys/fs/selinux` exposes `enforce`, `policy`, `load`, `context`, `access`,
//!   `booleans`, `class`, `status`, `policyvers`, `avc/cache_stats`, etc.
//! - Contexts are interned as SIDs; threads/sockets carry integer SIDs.
//! - `/proc/<pid>/attr/{current,prev,exec,fscreate,keycreate,sockcreate}`.
//! - File labels come from `security.selinux` xattrs; unlabeled files get the
//!   initial unlabeled SID.
//! - Exec transitions follow the image's CIL policy (`type_transition`).
//! - Permissive mode reports `enforce=0` and never denies; enforcing requires
//!   AVC + full class/perm coverage.
//!
//! # Implementation TODO
//!
//! - [ ] LSM hook framework in `kvfs`/`kprocess`/`knet`/`kbinder`.
//! - [ ] SID interning and context storage.
//! - [ ] selinuxfs nodes and policy load interface.
//! - [ ] CIL policy parsing (see `policy.rs`).
//! - [ ] Exec domain transitions and file labeling.
//! - [ ] AVC cache and enforcing mode.
//! - [ ] Binder `BR_TRANSACTION_SEC_CTX` and property-service access checks.

use core::sync::atomic::{AtomicU32, Ordering};

/// `/proc/<pid>/attr` files. `current`/`prev` are per process in zeroemu;
/// Linux keeps them per thread but changes them for the whole process.
pub const ATTRS: [&str; 6] = [
    "current",
    "prev",
    "exec",
    "fscreate",
    "keycreate",
    "sockcreate",
];

/// Index of `exec` in [`ATTRS`].
pub const EXEC: usize = 2;
/// Index of `fscreate` in [`ATTRS`].
pub const FSCREATE: usize = 3;
/// Index of `sockcreate` in [`ATTRS`].
pub const SOCKCREATE: usize = 5;

/// The unlabeled initial context used when a file has no `security.selinux`.
pub const UNLABELED: &str = "u:object_r:unlabeled:s0";
/// The context handed to servicemanager for a caller with no label yet.
pub const SECCTX_UNLABELED: &[u8] = b"u:r:kernel:s0\0";

/// A process's current and previous (pre-exec) security context, as SIDs.
pub struct ProcSec {
    pub current: AtomicU32,
    pub prev: AtomicU32,
}

impl ProcSec {
    /// The current SID.
    pub fn current(&self) -> u32 {
        self.current.load(Ordering::Relaxed)
    }
}

/// A thread's next-exec / file / key / socket creation contexts (0 = default).
pub struct ThreadSec {
    pub exec: AtomicU32,
    pub fscreate: AtomicU32,
    pub keycreate: AtomicU32,
    pub sockcreate: AtomicU32,
}

impl ThreadSec {
    /// Copy the creating thread's attributes on clone/fork.
    pub fn inherit(&self, from: &ThreadSec) {
        self.exec
            .store(from.exec.load(Ordering::Relaxed), Ordering::Relaxed);
        self.fscreate
            .store(from.fscreate.load(Ordering::Relaxed), Ordering::Relaxed);
        self.keycreate
            .store(from.keycreate.load(Ordering::Relaxed), Ordering::Relaxed);
        self.sockcreate
            .store(from.sockcreate.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// Whether the kernel is enforcing. Permissive milestone keeps this false.
pub struct SelinuxState {
    pub enforcing: AtomicU32,
    pub policy_loaded: AtomicU32,
}

/// selinuxfs node names that Android's libselinux expects.
pub const SELINUXFS_NODES: [&str; 12] = [
    "enforce",
    "policy",
    "load",
    "context",
    "access",
    "booleans",
    "class",
    "status",
    "policyvers",
    "avc/cache_stats",
    "checkreqprot",
    "mls",
];

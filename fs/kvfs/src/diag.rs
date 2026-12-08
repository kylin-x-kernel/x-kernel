// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Live VFS object counters for byte-heap leak isolation (diagnostic).
//!
//! A long Android boot grows the kernel byte heap while page-cache data stays
//! small. These relaxed-atomic counters track the live population of the core
//! VFS objects (dentries, inodes, open file descriptions) so a periodic snapshot
//! can attribute heap growth to a growing VFS population versus churn elsewhere.
//!
//! Two relaxed atomics per object lifecycle event, no lock; the snapshot is only
//! printed by a diagnostic consumer.

use core::sync::atomic::{AtomicI64, Ordering};

static DENTRY_LIVE: AtomicI64 = AtomicI64::new(0);
static INODE_LIVE: AtomicI64 = AtomicI64::new(0);
static FILE_LIVE: AtomicI64 = AtomicI64::new(0);

/// Records one dentry allocation.
pub(crate) fn dentry_alloc() {
    DENTRY_LIVE.fetch_add(1, Ordering::Relaxed);
}

/// Records one dentry drop.
pub(crate) fn dentry_drop() {
    DENTRY_LIVE.fetch_sub(1, Ordering::Relaxed);
}

/// Records one inode allocation.
pub(crate) fn inode_alloc() {
    INODE_LIVE.fetch_add(1, Ordering::Relaxed);
}

/// Records one inode drop.
pub(crate) fn inode_drop() {
    INODE_LIVE.fetch_sub(1, Ordering::Relaxed);
}

/// Records one open file description allocation.
pub(crate) fn file_alloc() {
    FILE_LIVE.fetch_add(1, Ordering::Relaxed);
}

/// Records one open file description drop.
pub(crate) fn file_drop() {
    FILE_LIVE.fetch_sub(1, Ordering::Relaxed);
}

/// Live VMA views registered across inode address spaces.
pub fn live_views() -> i64 {
    crate::address_space::live_view_count()
}

/// Live VFS object population: (dentries, inodes, open files).
pub fn live_counts() -> (i64, i64, i64) {
    (
        DENTRY_LIVE.load(Ordering::Relaxed),
        INODE_LIVE.load(Ordering::Relaxed),
        FILE_LIVE.load(Ordering::Relaxed),
    )
}

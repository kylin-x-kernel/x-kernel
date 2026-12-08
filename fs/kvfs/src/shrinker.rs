// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Byte-heap pressure reclaim of the VFS dentry/inode cache.
//!
//! The superblock dcache retains hashed dentries until explicit namespace
//! eviction, and each positive dentry pins its inode (which in turn pins its
//! pagecache index and filesystem-private inode data). Under a long read-heavy
//! workload (Android package scan, `dex2oat`) this metadata grows without bound
//! even while the page allocator stays above its watermarks, exhausting the
//! kernel byte heap. Linux reclaims it through `super_cache_scan` ->
//! `prune_dcache_sb`: evict unused dentries so their inode's last reference
//! drops and the inode is reclaimed.
//!
//! [`shrink_dcache`] is that prune pass. The pressure layer (`kpsi`) drives it
//! when `kalloc` available bytes fall below a low watermark, independent of the
//! page-watermark reclaim in [`pagecache::reclaim`]. It runs in sleepable task
//! context (the `kpsid` worker) because dropping the final inode reference runs
//! inode eviction, which takes filesystem and pagecache locks and may sleep.
//!
//! # Reclaim safety
//!
//! Only dentries the dcache alone retains are selected (no open file, path,
//! mount root or live child pins them). A positive dentry's inode is reclaimed
//! only when final teardown cannot lose data:
//!
//! - negative dentries carry no inode;
//! - unlinked inodes (`link_count == 0`) are truncated correctly by eviction;
//! - linked inodes must have clean pagecache (`nr_dirty == 0`), because final
//!   teardown discards dirty pages;
//! - clean resident data is reclaimable only with a backing block device to
//!   refault from — tmpfs/ramfs store file content in the pages themselves.
//!
//! The pass also skips nodev superblocks entirely: tmpfs/ramfs (`/dev`), procfs
//! and sysfs hold boot-critical socket/device identities and property state
//! whose dentries must persist for the namespace to keep resolving. The
//! unbounded growth under a read-heavy boot is the block-backed ext4/erofs read
//! cache, which is what this pass reclaims.
//!
//! Inodes that fail these checks are re-cached, leaving them for writeback or
//! normal close. Filesystems participate through the existing inode eviction
//! path (`SuperBlockOperations::evict_inode`), so kext4 releases its private
//! inode state and pagecache index without a separate shrinker.

use crate::{Dentry, super_block_registry};

/// Approximate kernel-heap bytes freed per evicted dentry+inode pair.
///
/// Translates a byte target into a bounded entry count and reports progress;
/// the real reclaim is the object frees, not this estimate.
const EST_BYTES_PER_ENTRY: u64 = 2048;

/// Upper bound on entries selected in one pass, bounding shrinker latency.
const MAX_ENTRIES_PER_PASS: u64 = 65536;

/// Evicts unused dentries and their reclaimable inodes toward `target_bytes`.
///
/// Returns the estimated bytes reclaimed. Sleepable task context; no superblock
/// dcache lock is held while an inode is evicted.
pub fn shrink_dcache(target_bytes: u64) -> u64 {
    let max_entries = (target_bytes / EST_BYTES_PER_ENTRY).clamp(1, MAX_ENTRIES_PER_PASS) as usize;
    let mut remaining = max_entries;
    let mut evicted: u64 = 0;
    for super_block in super_block_registry().live_super_blocks() {
        if remaining == 0 {
            break;
        }
        // Only shrink block-backed filesystems (ext4/erofs read cache), which
        // are the unbounded growth source under a read-heavy boot. Nodev
        // filesystems (tmpfs/ramfs on /dev, procfs, sysfs) hold boot-critical
        // state whose inodes are either data-in-pages or live socket/device
        // identities (property_service, /dev/__properties__); their dentries
        // must persist for the namespace to keep resolving, so leave them.
        if super_block.block_device().is_none() {
            continue;
        }
        let victims = super_block.shrink_dentry_cache(remaining);
        let selected = victims.len();
        for dentry in victims {
            if inode_is_reclaimable(&dentry) {
                // Dropping the dcache's last reference may evict the inode;
                // this runs outside the dcache lock in sleepable context.
                drop(dentry);
                evicted += 1;
            } else {
                super_block.cache_dentry(dentry);
            }
        }
        remaining = remaining.saturating_sub(selected);
    }
    evicted * EST_BYTES_PER_ENTRY
}

/// Returns whether dropping this dentry's inode reference can reclaim it safely.
fn inode_is_reclaimable(dentry: &Dentry) -> bool {
    if dentry.is_really_negative() {
        return true;
    }
    let inode = dentry.vfs_inode();
    if inode.link_count() == 0 {
        return true;
    }
    let mapping = inode.address_space();
    if mapping.nr_dirty() != 0 {
        return false;
    }
    if mapping.nrpages() > 0 {
        let has_backing = inode
            .super_block()
            .is_ok_and(|super_block| super_block.block_device().is_some());
        if !has_backing {
            return false;
        }
    }
    true
}

unittest::path_mod_test!(tests, "../ut-tests/shrinker.rs");

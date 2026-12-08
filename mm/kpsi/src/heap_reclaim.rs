// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Byte-heap pressure reclaim, independent of the page watermarks.
//!
//! [`crate::reclaim::check`] reclaims page-cache *data* when free pages fall
//! below the zone watermarks. The kernel byte allocator (`kalloc`'s `balloc`)
//! can still exhaust while pages remain free: VFS dentry/inode metadata and
//! pagecache folio/index metadata are byte-heap objects, not reclaimable pages.
//! A long read/write-heavy boot (Android package scan, `dex2oat`, system_server)
//! grows that metadata until a small byte allocation OOMs even with hundreds of
//! MiB of free pages.
//!
//! This hook closes that gap. When `kalloc` available bytes drop below a low
//! fraction of the heap it:
//!
//! - drives the VFS dcache shrinker ([`kvfs::shrinker`]) to evict unused
//!   dentries and their reclaimable inodes;
//! - forces a bounded clean-folio reclaim ([`pagecache::reclaim::reclaim_force`])
//!   that bypasses the second-chance reference grace, so a continuously-accessed
//!   boot working set cannot stay resident forever;
//! - under severe pressure, writes back dirty filesystem data
//!   ([`kvfs::sync_filesystems`]) so the next pass can reclaim those folios too.
//!
//! The time spent is billed as a Memory stall, like the page-watermark pass. It
//! runs from the `kpsid` worker in sleepable task context, which inode eviction
//! and writeback require.
//!
//! # Scope
//!
//! This reclaims *cache* metadata (unused dentries, idle clean folios). It does
//! not reclaim the resident working set a running system_server pins through
//! mappings and open files; that memory is in use, not cache.

use core::sync::atomic::Ordering;

use crate::reclaim;

/// Available-byte low watermark as a fraction of the heap (1/4 = 25%).
///
/// Below this the byte heap is under pressure regardless of page watermarks.
const LOW_WATERMARK_DIVISOR: u64 = 4;

/// Available-byte severe watermark as a fraction of the heap (1/8 = 12.5%).
///
/// Below this the pass also writes back dirty data to unlock dirty folios.
const SEVERE_WATERMARK_DIVISOR: u64 = 8;

/// Available-byte restore target as a fraction of the heap (1/2 = 50%).
const TARGET_WATERMARK_DIVISOR: u64 = 2;

/// Base page size for converting a byte target into a page-reclaim target.
const PAGE_SIZE: u64 = 4096;

/// Upper bound on clean folios reclaimed in one byte-pressure pass (128 MiB).
const MAX_RECLAIM_PAGES: u64 = 32768;

/// One byte-heap pressure pass: shrink VFS caches when the byte allocator is low.
///
/// No-op before the allocator is ready or while available bytes are above the
/// low watermark. Each reclaim step is bounded so a single pass cannot stall the
/// worker indefinitely.
pub fn check() {
    if !kalloc::is_page_allocator_ready() {
        return;
    }
    let allocator = kalloc::global_allocator();
    let available = allocator.available_bytes() as u64;
    let heap_bytes = (allocator.used_bytes() as u64).saturating_add(available);
    if available >= heap_bytes / LOW_WATERMARK_DIVISOR {
        return;
    }
    let _stall = ktask::stall_guard(ktask::StallResource::Memory);
    let severe = available < heap_bytes / SEVERE_WATERMARK_DIVISOR;
    // Dirty folios are unreclaimable; under severe pressure flush them so the
    // forced reclaim below (and the next pass) can return their metadata.
    if severe {
        let _ = kvfs::sync_filesystems();
    }
    let target = (heap_bytes / TARGET_WATERMARK_DIVISOR).saturating_sub(available);
    let dcache_reclaimed = kvfs::shrinker::shrink_dcache(target);
    let page_target = (target / PAGE_SIZE).clamp(1, MAX_RECLAIM_PAGES);
    let pages_reclaimed = pagecache::reclaim::reclaim_force(page_target);
    reclaim::stats().scanned.fetch_add(
        dcache_reclaimed
            .saturating_add(pages_reclaimed.saturating_mul(PAGE_SIZE))
            .saturating_add(1),
        Ordering::Relaxed,
    );
}

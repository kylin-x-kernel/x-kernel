// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The reclaim provider over the kernel's allocator and page cache.
//!
//! `kpsi` owns the watermark math and the decision to reclaim; the page counts
//! and the actual eviction belong to `kalloc` and `pagecache`. This module is
//! only the adapter between them.

use crate::reclaim::ReclaimProvider;

/// Reclaim capabilities backed by the global page allocator and page cache.
///
/// Before the page allocator is ready every count is zero, which makes
/// [`crate::reclaim::check`] a no-op rather than a division by an empty machine.
pub struct MmReclaim;

impl ReclaimProvider for MmReclaim {
    fn ram_pages(&self) -> u64 {
        if !kalloc::is_page_allocator_ready() {
            return 0;
        }
        kalloc::global_allocator().total_pages() as u64
    }

    fn free_pages(&self) -> u64 {
        if !kalloc::is_page_allocator_ready() {
            return 0;
        }
        kalloc::global_allocator().available_pages() as u64
    }

    fn reclaim(&self, target_pages: u64) -> u64 {
        // A memory stall is the time this task spends reclaiming, which is what
        // `lmkd` reads as memory pressure. The guard ends on every return path.
        let _stall = ktask::stall_guard(ktask::StallResource::Memory);
        pagecache::reclaim::reclaim(target_pages)
    }
}

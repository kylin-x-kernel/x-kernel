// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Linear-map byte-address adapter for the physical buddy allocator.

use memaddr::VirtAddr;

use crate::{AllocError, AllocResult, BaseAllocator, PageAllocator, buddy_alloc::BuddyAllocator};

/// Page allocator preserving the caller-facing linear-map address interface.
///
/// The inner buddy performs all alignment, splitting and merging on physical
/// addresses. Conversion happens only at this adapter's API boundary.
/// Resident metadata must be available before the first region is registered.
pub struct BuddyPageAllocator<const PAGE_SIZE: usize> {
    inner: BuddyAllocator<PAGE_SIZE>,
}

impl<const PAGE_SIZE: usize> BuddyPageAllocator<PAGE_SIZE> {
    /// Creates empty inventory that uses the boot-published PageMeta table.
    pub const fn new() -> Self {
        Self {
            inner: BuddyAllocator::new(),
        }
    }
}

impl<const PAGE_SIZE: usize> BaseAllocator for BuddyPageAllocator<PAGE_SIZE> {
    fn init_region(&mut self, start: usize, size: usize) {
        self.inner.reset();
        #[expect(
            clippy::expect_used,
            reason = "CG-021-no-panic-on-reachable-failure: BaseAllocator initialization requires \
                      exclusive mapped RAM and published metadata; the infallible trait cannot \
                      report invalid boot inventory"
        )]
        self.add_region(start, size)
            .expect("buddy allocator init failed");
    }

    fn add_region(&mut self, start: usize, size: usize) -> AllocResult {
        let end = start.checked_add(size).ok_or(AllocError::InvalidInput)?;
        if size == 0 {
            return Err(AllocError::InvalidInput);
        }
        let physical = kaddr_layout::v2p(start);
        let last_physical = physical
            .checked_add(size - 1)
            .ok_or(AllocError::InvalidInput)?;
        if kaddr_layout::p2v(physical) != start || kaddr_layout::v2p(end - 1) != last_physical {
            return Err(AllocError::InvalidInput);
        }
        // SAFETY: BaseAllocator callers supply exclusive, stable writable
        // backing. The adapter validates its linear mapping; the inner buddy
        // validates physical geometry, metadata coverage and ownership state.
        unsafe { self.inner.add_region(physical, size, VirtAddr::from(start)) }
    }
}

impl<const PAGE_SIZE: usize> PageAllocator for BuddyPageAllocator<PAGE_SIZE> {
    const PAGE_SIZE: usize = PAGE_SIZE;

    fn allocate_pages(&mut self, num_pages: usize, align_pow2: usize) -> AllocResult<usize> {
        self.inner
            .allocate_pages(num_pages, align_pow2)
            .map(kaddr_layout::p2v)
    }

    fn deallocate_pages(&mut self, base: usize, num_pages: usize) {
        self.inner
            .deallocate_pages(kaddr_layout::v2p(base), num_pages);
    }

    fn allocate_pages_at(
        &mut self,
        base: usize,
        num_pages: usize,
        align_pow2: usize,
    ) -> AllocResult<usize> {
        self.inner
            .allocate_pages_at(kaddr_layout::v2p(base), num_pages, align_pow2)
            .map(kaddr_layout::p2v)
    }

    fn total_pages(&self) -> usize {
        self.inner.total_pages()
    }

    fn used_pages(&self) -> usize {
        self.inner.used_pages()
    }

    fn available_pages(&self) -> usize {
        self.inner.available_pages()
    }
}

impl<const PAGE_SIZE: usize> Default for BuddyPageAllocator<PAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

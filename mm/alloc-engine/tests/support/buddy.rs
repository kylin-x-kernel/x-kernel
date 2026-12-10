// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! One boot-like global PageMeta table per host test process.

use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    ptr::NonNull,
    sync::{
        Once,
        atomic::{AtomicUsize, Ordering},
    },
};

use alloc_engine::{AllocResult, BuddyAllocator};
use memaddr::{PhysAddrRange, VirtAddr};

pub(super) const PAGE: usize = 4096;
const PHYSICAL_BASE: usize = 1 << 32;
const COVERAGE_BYTES: usize = 1 << 30;
static INITIALIZE: Once = Once::new();
static NEXT_PHYSICAL: AtomicUsize = AtomicUsize::new(PHYSICAL_BASE);
static INVENTORY_END: AtomicUsize = AtomicUsize::new(0);

fn initialize_metadata() {
    INITIALIZE.call_once(|| {
        let mut free = [PhysAddrRange::from_start_size(
            PHYSICAL_BASE.into(),
            COVERAGE_BYTES,
        )];
        let map = |range: PhysAddrRange| {
            let layout = Layout::from_size_align(range.size(), PAGE).unwrap();
            // SAFETY: the backend requests complete nonzero metadata storage;
            // this allocation stays resident for the test process lifetime.
            Ok(NonNull::new(unsafe { alloc_zeroed(layout) }).unwrap())
        };
        // SAFETY: this process exclusively owns the synthetic physical range.
        // The mapping closure supplies resident writable metadata backing.
        let table = unsafe { page_meta::init(&mut free, map) }.unwrap();
        INVENTORY_END.store(free[0].end.as_usize(), Ordering::Relaxed);
        // SAFETY: Once serializes publication. The dedicated metadata backing
        // is intentionally never freed during this test process.
        unsafe { page_meta::publish(table) }.unwrap();
    });
}

pub(super) struct TestMemory {
    pointer: NonNull<u8>,
    layout: Layout,
    physical: usize,
    pages: usize,
}

impl TestMemory {
    pub(super) fn new(pages: usize) -> Self {
        initialize_metadata();
        let alignment = pages.next_power_of_two() * PAGE;
        let previous = NEXT_PHYSICAL
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                let start = next.checked_add(alignment - 1)? & !(alignment - 1);
                let end = start.checked_add(pages * PAGE)?;
                (end <= INVENTORY_END.load(Ordering::Relaxed)).then_some(end)
            })
            .unwrap();
        let physical = (previous + alignment - 1) & !(alignment - 1);
        let layout = Layout::from_size_align((pages + 1) * PAGE, alignment).unwrap();
        // SAFETY: this unique nonzero backing outlives every allocator using it.
        let pointer = NonNull::new(unsafe { alloc_zeroed(layout) }).unwrap();
        Self {
            pointer,
            layout,
            physical,
            pages,
        }
    }

    pub(super) fn base(&self) -> usize {
        self.physical
    }

    pub(super) fn size(&self) -> usize {
        self.pages * PAGE
    }

    pub(super) fn mapping(&self) -> VirtAddr {
        VirtAddr::from(self.pointer.as_ptr().wrapping_add(PAGE) as usize)
    }

    pub(super) fn mapping_at(&self, physical: usize) -> VirtAddr {
        VirtAddr::from(
            self.mapping()
                .as_usize()
                .wrapping_add(physical.wrapping_sub(self.physical)),
        )
    }

    pub(super) fn register(&self, buddy: &mut BuddyAllocator<PAGE>) -> AllocResult {
        self.register_range(buddy, self.base(), self.size())
    }

    pub(super) fn register_range(
        &self,
        buddy: &mut BuddyAllocator<PAGE>,
        physical: usize,
        size: usize,
    ) -> AllocResult {
        // SAFETY: fixtures reserve disjoint physical identities in the global
        // table and retain their corresponding writable mapping through teardown.
        unsafe { buddy.add_region(physical, size, self.mapping_at(physical)) }
    }

    pub(super) fn initialize(&self, buddy: &mut BuddyAllocator<PAGE>) -> AllocResult {
        // SAFETY: this fixture owns the same stable mapping required by
        // registration and outlives allocator reset and replacement inventory.
        unsafe { buddy.init_region(self.base(), self.size(), self.mapping()) }
    }

    pub(super) fn allocator(&self) -> BuddyAllocator<PAGE> {
        let mut buddy = BuddyAllocator::new();
        self.register(&mut buddy).unwrap();
        buddy
    }
}

impl Drop for TestMemory {
    fn drop(&mut self) {
        // SAFETY: tests retire every allocator and page borrower first, then
        // release exactly the original payload allocation. Global metadata stays.
        unsafe { dealloc(self.pointer.as_ptr(), self.layout) };
    }
}

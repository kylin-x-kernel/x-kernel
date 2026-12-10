// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc_engine::PageAllocator;
use memaddr::PAGE_SIZE_4K as PAGE;
use unittest::def_test;

#[def_test]
fn global_buddy_tracks_only_free_heads_in_resident_metadata() {
    // Holding palloc throughout prevents another CPU from reusing the freed
    // half before its marker and the fixed-address allocation are checked.
    let mut palloc = super::GLOBAL_ALLOCATOR.palloc.lock();
    let before = palloc.available_pages();
    let base = palloc.allocate_pages(32, 32 * PAGE).unwrap();
    for page in 0..32 {
        assert!(!page_meta::lookup(kaddr_layout::v2p(base + page * PAGE) / PAGE)
            .unwrap().is_buddy_free_head());
    }
    palloc.deallocate_pages(base, 16);
    assert!(page_meta::lookup(kaddr_layout::v2p(base) / PAGE)
        .unwrap().is_buddy_free_head());
    for page in 1..32 {
        assert!(!page_meta::lookup(kaddr_layout::v2p(base + page * PAGE) / PAGE)
            .unwrap().is_buddy_free_head());
    }
    assert_eq!(palloc.allocate_pages_at(base, 16, 16 * PAGE), Ok(base));
    assert!(!page_meta::lookup(kaddr_layout::v2p(base) / PAGE)
        .unwrap().is_buddy_free_head());
    palloc.deallocate_pages(base, 16);
    palloc.deallocate_pages(base + 16 * PAGE, 16);
    assert_eq!(palloc.available_pages(), before);
}

#[def_test]
fn physical_inventory_does_not_reserve_a_second_bitmap() {
    let table = page_meta::global_table().unwrap();
    // Boot reserves a single contiguous metadata backing allocation. Counting
    // its permanent descriptors checks capacity independently of live usage.
    let palloc = super::GLOBAL_ALLOCATOR.palloc.lock();
    let covered = table.covered_pages();
    let storage_pages = (covered * core::mem::size_of::<page_meta::PageMeta>()).div_ceil(PAGE);
    assert_eq!(palloc.total_pages(), covered - storage_pages);
}

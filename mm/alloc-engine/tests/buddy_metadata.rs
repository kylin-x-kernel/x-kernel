// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Physical buddy transitions against the process-global PageMeta table.

use alloc_engine::{AllocError, BuddyAllocator};

#[path = "support/buddy.rs"]
mod support;
use support::{PAGE, TestMemory as Backing};

impl Backing {
    fn is_head(&self, physical: usize) -> bool {
        page_meta::lookup(physical / PAGE)
            .unwrap()
            .is_buddy_free_head()
    }

    fn assert_clear(&self) {
        for physical in (self.base()..self.base() + self.size()).step_by(PAGE) {
            assert!(!self.is_head(physical));
        }
    }

    /// # Safety
    /// Do not perform any further node operation before reset/drop; retirement
    /// may access only the independent resident metadata, never this payload.
    unsafe fn poison_headers(&self) {
        // SAFETY: the caller retires all node access, and this initialized
        // payload is disjoint from the fixture's resident metadata suffix.
        unsafe { self.mapping().as_mut_ptr().write_bytes(0xa5, self.size()) };
    }

    fn assert_poison_preserved(&self) {
        // SAFETY: poison_headers initialized this live fixture's complete payload.
        let bytes = unsafe { core::slice::from_raw_parts(self.mapping().as_ptr(), self.size()) };
        assert!(bytes.iter().all(|byte| *byte == 0xa5));
    }
}

#[test]
fn external_metadata_keeps_the_entire_large_region_available() {
    let backing = Backing::new(512);
    let mut allocator = BuddyAllocator::new();
    backing.initialize(&mut allocator).unwrap();
    assert_eq!(allocator.total_pages(), 512);
    assert_eq!(allocator.available_pages(), 512);
    assert_eq!(allocator.allocate_pages(512, PAGE), Ok(backing.base()));
    backing.assert_clear();
    allocator.deallocate_pages(backing.base(), 512);
    assert_eq!(allocator.available_pages(), 512);
    assert!(backing.is_head(backing.base()));
    for page in 1..512 {
        assert!(!backing.is_head(backing.base() + page * PAGE));
    }
}

#[test]
fn fixed_address_splits_and_mixed_order_returns_fully_coalesce() {
    let backing = Backing::new(512);
    let mut allocator = backing.allocator();
    let fixed = backing.base() + 128 * PAGE;
    assert_eq!(allocator.allocate_pages_at(fixed, 8, PAGE), Ok(fixed));
    let mut live = vec![(fixed, 8)];
    for pages in [1, 2, 4, 16, 32, 64] {
        let addr = allocator.allocate_pages(pages, PAGE).unwrap();
        assert!(!backing.is_head(addr));
        for &(other, other_pages) in &live {
            assert!(addr + pages * PAGE <= other || other + other_pages * PAGE <= addr);
        }
        live.push((addr, pages));
    }
    live.reverse();
    for (addr, pages) in live {
        allocator.deallocate_pages(addr, pages);
    }
    assert_eq!(allocator.available_pages(), 512);
    assert_eq!(allocator.allocate_pages(512, PAGE), Ok(backing.base()));
    backing.assert_clear();
    allocator.deallocate_pages(backing.base(), 512);
}

#[test]
fn foreign_free_headers_do_not_certify_this_inventory() {
    let backing = Backing::new(512);
    let foreign = Backing::new(1);
    let mut outer = backing.allocator();
    let live = backing.base() + 2 * PAGE;
    let neighbor = live + PAGE;
    outer.allocate_pages_at(live, 1, PAGE).unwrap();
    outer.allocate_pages_at(neighbor, 1, PAGE).unwrap();
    let foreign_allocator = foreign.allocator();
    // SAFETY: the source is an initialized free page in a disjoint inventory;
    // the destination is exclusively allocated payload. Copying a real node
    // must not certify its destination as a free head in the global table.
    unsafe {
        core::ptr::copy_nonoverlapping(
            foreign.mapping().as_ptr(),
            backing.mapping_at(live).as_mut_ptr(),
            PAGE,
        );
    }
    drop(foreign_allocator);
    assert!(!backing.is_head(live));
    outer.deallocate_pages(neighbor, 1);
    assert_eq!(outer.available_pages(), 511);
    assert!(outer.allocate_pages_at(live, 2, PAGE).is_err());
    outer.deallocate_pages(live, 1);
    assert_eq!(outer.allocate_pages(512, PAGE), Ok(backing.base()));
    outer.deallocate_pages(backing.base(), 512);
}

#[test]
fn reset_and_drop_clear_metadata_without_touching_retired_payload() {
    let backing = Backing::new(512);
    let mut allocator = backing.allocator();
    allocator
        .allocate_pages_at(backing.base() + 5 * PAGE, 1, PAGE)
        .unwrap();
    // SAFETY: reset follows immediately and must not read any free-node payload.
    unsafe { backing.poison_headers() };
    allocator.reset();
    backing.assert_clear();
    backing.assert_poison_preserved();

    backing.register(&mut allocator).unwrap();
    assert_eq!(allocator.allocate_pages(512, PAGE), Ok(backing.base()));
    allocator.deallocate_pages(backing.base(), 512);
    // SAFETY: drop follows immediately, with only resident metadata accessible.
    unsafe { backing.poison_headers() };
    drop(allocator);
    backing.assert_clear();
    backing.assert_poison_preserved();

    let mut replacement = backing.allocator();
    assert_eq!(replacement.allocate_pages(512, PAGE), Ok(backing.base()));
    replacement.deallocate_pages(backing.base(), 512);
}

#[test]
fn registration_failures_leave_external_metadata_unchanged() {
    let backing = Backing::new(512);
    let mut allocator = BuddyAllocator::<PAGE>::new();
    assert_eq!(
        backing.register_range(&mut allocator, backing.base() + 1, PAGE),
        Err(AllocError::InvalidInput)
    );
    // SAFETY: the same owned mapping is offered under a synthetic identity
    // outside global coverage, which must reject it before any write.
    assert_eq!(
        unsafe { allocator.add_region(1 << 48, PAGE, backing.mapping()) },
        Err(AllocError::InvalidInput)
    );
    assert_eq!(allocator.total_pages(), 0);
    backing.assert_clear();

    let mut existing = BuddyAllocator::new();
    backing
        .register_range(&mut existing, backing.base() + 511 * PAGE, PAGE)
        .unwrap();
    // SAFETY: this is a read-only snapshot of live fixture storage. No slice
    // borrow survives the copy or the subsequent registration attempt.
    let payload_before =
        unsafe { core::slice::from_raw_parts(backing.mapping().as_ptr(), backing.size()) }.to_vec();
    let before: Vec<_> = (0..512)
        .map(|page| backing.is_head(backing.base() + page * PAGE))
        .collect();
    assert_eq!(
        backing.register(&mut allocator),
        Err(AllocError::InvalidInput)
    );
    assert_eq!(allocator.total_pages(), 0);
    assert_eq!(
        before,
        (0..512)
            .map(|page| backing.is_head(backing.base() + page * PAGE))
            .collect::<Vec<_>>()
    );
    // SAFETY: the fixture remains live; the rejected call must not touch even
    // the prefix preceding the conflicting final descriptor.
    let payload_after =
        unsafe { core::slice::from_raw_parts(backing.mapping().as_ptr(), backing.size()) };
    assert_eq!(payload_after, payload_before);
    existing.reset();
    backing.assert_clear();
    backing.register(&mut allocator).unwrap();
    assert_eq!(allocator.total_pages(), 512);
}

#[test]
fn physical_alignment_is_independent_of_the_mapping_address() {
    let backing = Backing::new(64);
    assert!(backing.base().is_multiple_of(64 * PAGE));
    assert!(!backing.mapping().as_usize().is_multiple_of(64 * PAGE));
    let mut allocator = backing.allocator();
    assert_eq!(allocator.allocate_pages(64, 64 * PAGE), Ok(backing.base()));
    allocator.deallocate_pages(backing.base(), 64);
    assert_eq!(
        allocator.allocate_pages_at(backing.base() + 16 * PAGE, 16, 16 * PAGE),
        Ok(backing.base() + 16 * PAGE)
    );
}

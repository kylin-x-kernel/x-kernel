// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use core::{alloc::Layout, ptr::NonNull};

use unittest::def_test;

use super::*;

struct Backing {
    pointer: NonNull<u8>,
    layout: Layout,
}

impl Backing {
    fn new(size_class: SizeClass) -> Self {
        let bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        let layout = Layout::from_size_align(bytes, bytes).unwrap();
        // SAFETY: nonzero aligned backing remains owned by this fixture until
        // the nested slab and all its borrowed objects have been retired.
        let pointer = NonNull::new(unsafe { alloc::alloc::alloc(layout) }).unwrap();
        Self { pointer, layout }
    }

    fn add_to(&self, heap: &mut SlabHeap, size_class: SizeClass) {
        // SAFETY: the fixture is registered once, owns exclusive aligned
        // backing, and outlives the heap and every returned object.
        unsafe {
            heap.add_slab(
                size_class,
                self.pointer.as_ptr() as usize,
                self.layout.size(),
            )
        }
        .unwrap();
    }
}

impl Drop for Backing {
    fn drop(&mut self) {
        // SAFETY: the nested heap and its objects retire before this fixture;
        // the original pointer/layout pair owns the complete allocation.
        unsafe { alloc::alloc::dealloc(self.pointer.as_ptr(), self.layout) };
    }
}

#[def_test]
fn test_slab_needs_explicit_backing() {
    let mut heap = SlabHeap::new();
    let layout = Layout::from_size_align(64, 64).unwrap();
    assert_eq!(heap.allocate(layout), Err(AllocError::NoMemory));
    assert_eq!(heap.total_bytes(), 0);
    assert_eq!(heap.backing_bytes(), 0);
}

#[def_test]
fn test_slab_reuses_slots_and_detaches_pages_for_every_class() {
    for size_class in SizeClass::ALL {
        let backing = Backing::new(size_class);
        let mut heap = SlabHeap::new();
        backing.add_to(&mut heap, size_class);
        let layout = Layout::from_size_align(size_class.size(), size_class.size()).unwrap();
        let first = heap.allocate(layout).unwrap();
        assert!(first.is_multiple_of(size_class.size()));
        assert!(heap.take_empty_slab().is_none());
        // SAFETY: first is this heap's live object of the declared class.
        unsafe { heap.deallocate(first, size_class) };
        assert_eq!(heap.allocate(layout).unwrap(), first);
        // SAFETY: the reallocated slot is exclusively returned exactly once.
        unsafe { heap.deallocate(first, size_class) };
        let slab = heap.take_empty_slab().unwrap();
        assert_eq!(slab.start.as_usize(), backing.pointer.as_ptr() as usize);
        assert_eq!(slab.size(), backing.layout.size());
        assert_eq!(heap.total_bytes(), 0);
        assert_eq!(heap.used_bytes(), 0);
        assert!(heap.take_empty_slab().is_none());
    }
}

#[def_test]
fn test_full_slab_becomes_non_full_on_free() {
    let size_class = SizeClass::Bytes256;
    let backing = Backing::new(size_class);
    let mut heap = SlabHeap::new();
    backing.add_to(&mut heap, size_class);
    let layout = Layout::from_size_align(256, 256).unwrap();
    let capacity = heap.total_bytes() / 256;
    let mut objects = alloc::vec::Vec::new();
    for _ in 0..capacity {
        objects.push(heap.allocate(layout).unwrap());
    }
    assert_eq!(heap.allocate(layout), Err(AllocError::NoMemory));
    let returned = objects.pop().unwrap();
    // SAFETY: the last live slot is exclusively returned once.
    unsafe { heap.deallocate(returned, size_class) };
    assert_eq!(heap.allocate(layout).unwrap(), returned);
    objects.push(returned);
    for object in objects {
        // SAFETY: every remaining object is live and returned exactly once.
        unsafe { heap.deallocate(object, size_class) };
    }
    assert!(heap.take_empty_slab().is_some());
}

#[def_test]
fn test_non_slab_layout_is_left_to_the_page_allocator() {
    let mut heap = SlabHeap::new();
    let large = Layout::from_size_align(8192, 4096).unwrap();
    let aligned = Layout::from_size_align(32, 8192).unwrap();
    assert_eq!(heap.allocate(large), Err(AllocError::InvalidInput));
    assert_eq!(heap.allocate(aligned), Err(AllocError::InvalidInput));
}

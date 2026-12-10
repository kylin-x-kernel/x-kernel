// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use std::{alloc::Layout, ptr::NonNull};

use alloc_engine::{AllocError, SLAB_PAGE_SIZE, SizeClass, SlabHeap};

struct Backing {
    pointer: NonNull<u8>,
    layout: Layout,
}

impl Backing {
    fn new(size_class: SizeClass) -> Self {
        let bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        let layout = Layout::from_size_align(bytes, bytes).unwrap();
        // SAFETY: layout is nonzero and aligned. The fixture retains exclusive
        // storage until the nested heap and its objects have been retired.
        let pointer = NonNull::new(unsafe { std::alloc::alloc(layout) }).unwrap();
        Self { pointer, layout }
    }

    fn add_to(&self, heap: &mut SlabHeap, size_class: SizeClass) {
        // SAFETY: each fixture is registered only once, supplies exclusive
        // complete-block-aligned storage, and outlives the nested heap.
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
        // SAFETY: tests retire objects and the nested heap before this fixture;
        // the original pointer/layout pair still owns the complete allocation.
        unsafe { std::alloc::dealloc(self.pointer.as_ptr(), self.layout) };
    }
}

#[test]
fn empty_cache_requests_pages_and_rejects_non_slab_layouts() {
    let mut heap = SlabHeap::new();
    assert_eq!(
        heap.allocate(Layout::from_size_align(64, 64).unwrap()),
        Err(AllocError::NoMemory)
    );
    assert_eq!(
        heap.allocate(Layout::from_size_align(4096, 4096).unwrap()),
        Err(AllocError::InvalidInput)
    );
    assert_eq!(
        heap.allocate(Layout::from_size_align(1, 8192).unwrap()),
        Err(AllocError::InvalidInput)
    );
    assert_eq!(heap.backing_bytes(), 0);
    assert!(heap.take_empty_slab().is_none());
}

#[test]
fn every_class_reuses_objects_and_returns_its_complete_backing() {
    for size_class in SizeClass::ALL {
        let backing = Backing::new(size_class);
        let mut heap = SlabHeap::new();
        backing.add_to(&mut heap, size_class);
        let layout = Layout::from_size_align(size_class.size(), size_class.size()).unwrap();
        let first = heap.allocate(layout).unwrap();
        assert!(first.is_multiple_of(size_class.size()));
        assert!(first > backing.pointer.as_ptr() as usize);
        assert!(heap.take_empty_slab().is_none());
        // SAFETY: first is the only borrowed object of this heap and class.
        unsafe { heap.deallocate(first, size_class) };
        assert_eq!(heap.allocate(layout).unwrap(), first);
        // SAFETY: the reallocated first slot is exclusively returned once.
        unsafe { heap.deallocate(first, size_class) };
        let detached = heap.take_empty_slab().unwrap();
        assert_eq!(detached.start.as_usize(), backing.pointer.as_ptr() as usize);
        assert_eq!(detached.size(), backing.layout.size());
        assert_eq!(
            detached.end.as_usize(),
            backing.pointer.as_ptr() as usize + backing.layout.size()
        );
        assert!(heap.take_empty_slab().is_none());
        assert_eq!(heap.total_bytes(), 0);
        assert_eq!(heap.used_bytes(), 0);
        assert_eq!(heap.backing_bytes(), 0);
        assert_eq!(heap.allocate(layout), Err(AllocError::NoMemory));
    }
}

#[test]
fn full_slab_reenters_non_full_without_touching_live_payloads() {
    let size_class = SizeClass::Bytes64;
    let backing = Backing::new(size_class);
    let mut heap = SlabHeap::new();
    backing.add_to(&mut heap, size_class);
    let layout = Layout::from_size_align(64, 64).unwrap();
    let capacity = heap.total_bytes() / 64;
    let mut objects = Vec::new();
    for index in 0..capacity {
        let object = heap.allocate(layout).unwrap();
        // SAFETY: this freshly allocated slot is exclusively owned and writable.
        unsafe { (object as *mut u64).write(index as u64) };
        objects.push(object);
    }
    assert_eq!(heap.available_bytes(), 0);
    assert_eq!(heap.allocate(layout), Err(AllocError::NoMemory));
    let returned = objects.pop().unwrap();
    // SAFETY: this live slot is removed from objects and returned once.
    unsafe { heap.deallocate(returned, size_class) };
    assert_eq!(heap.allocate(layout).unwrap(), returned);
    for (index, &object) in objects.iter().enumerate() {
        // SAFETY: each remaining object is still borrowed and initialized above.
        assert_eq!(unsafe { (object as *const u64).read() }, index as u64);
    }
    objects.push(returned);
    for object in objects {
        // SAFETY: each live object of this class is returned exactly once.
        unsafe { heap.deallocate(object, size_class) };
    }
    assert!(heap.take_empty_slab().is_some());
}

#[test]
fn borrowed_cache_objects_pin_their_slab_until_all_are_returned() {
    let size_class = SizeClass::Bytes32;
    let backing = Backing::new(size_class);
    let mut heap = SlabHeap::new();
    backing.add_to(&mut heap, size_class);
    let layout = Layout::from_size_align(32, 32).unwrap();
    let caller = heap.allocate(layout).unwrap();
    let cached = heap.allocate(layout).unwrap();
    // SAFETY: the caller returns its live object, while cached remains borrowed.
    unsafe { heap.deallocate(caller, size_class) };
    assert_eq!(heap.used_bytes(), 32);
    assert!(heap.take_empty_slab().is_none());
    // SAFETY: draining the cache returns the final outstanding object.
    unsafe { heap.deallocate(cached, size_class) };
    assert!(heap.take_empty_slab().is_some());
}

#[test]
fn removing_one_empty_slab_preserves_other_non_full_slabs() {
    let size_class = SizeClass::Bytes2048;
    let first = Backing::new(size_class);
    let second = Backing::new(size_class);
    let mut heap = SlabHeap::new();
    first.add_to(&mut heap, size_class);
    second.add_to(&mut heap, size_class);
    let layout = Layout::from_size_align(2048, 2048).unwrap();
    let live = heap.allocate(layout).unwrap();
    let detached = heap.take_empty_slab().unwrap();
    assert_eq!(detached.start.as_usize(), first.pointer.as_ptr() as usize);
    assert!(heap.take_empty_slab().is_none());
    // SAFETY: the second slab's only live object is returned once.
    unsafe { heap.deallocate(live, size_class) };
    assert_eq!(
        heap.take_empty_slab().unwrap().start.as_usize(),
        second.pointer.as_ptr() as usize
    );
}

#[test]
fn rejected_registration_does_not_modify_backing() {
    let size_class = SizeClass::Bytes64;
    let backing = Backing::new(size_class);
    let mut heap = SlabHeap::new();
    // SAFETY: the fixture exclusively owns every byte of the live allocation.
    unsafe {
        backing
            .pointer
            .as_ptr()
            .write_bytes(0xa5, backing.layout.size())
    };
    // SAFETY: this shorter range is within the exclusive fixture. Invalid size
    // must be rejected before any registration writes or retained membership.
    let result = unsafe {
        heap.add_slab(
            size_class,
            backing.pointer.as_ptr() as usize,
            backing.layout.size() / 2,
        )
    };
    assert_eq!(result, Err(AllocError::InvalidInput));
    // SAFETY: registration rejected the range and retained no references.
    assert!(
        unsafe { std::slice::from_raw_parts(backing.pointer.as_ptr(), backing.layout.size()) }
            .iter()
            .all(|&byte| byte == 0xa5)
    );
}

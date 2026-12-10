// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use core::{alloc::Layout, ptr::NonNull};

use unittest::def_test;

use super::SlabByteAllocator;
use crate::{ByteAllocator, SLAB_PAGE_SIZE, SizeClass};

#[def_test]
fn test_slab_allocate_deallocate_and_return_backing() {
    let bytes = SLAB_PAGE_SIZE;
    let backing_layout = Layout::from_size_align(bytes, bytes).unwrap();
    // SAFETY: the valid nonzero layout supplies aligned exclusive backing.
    let backing = NonNull::new(unsafe { alloc::alloc::alloc(backing_layout) }).unwrap();
    let mut allocator = SlabByteAllocator::new();
    // SAFETY: this fresh page remains mapped and exclusively owned until the
    // allocator detaches it after all objects have returned below.
    unsafe { allocator.add_slab(SizeClass::Bytes32, backing.as_ptr() as usize, bytes) }.unwrap();
    let capacity = allocator.total_bytes();
    assert_eq!(capacity, allocator.available_bytes());
    assert!(capacity < bytes);
    let layout = Layout::from_size_align(32, 8).unwrap();
    let pointer = allocator.allocate(layout).unwrap();
    assert_eq!(allocator.used_bytes(), 32);
    assert!(allocator.take_empty_slab().is_none());
    allocator.deallocate(pointer, layout);
    assert_eq!(allocator.used_bytes(), 0);
    let slab = allocator.take_empty_slab().unwrap();
    assert_eq!(slab.start.as_usize(), backing.as_ptr() as usize);
    assert_eq!(allocator.total_bytes(), 0);
    // SAFETY: the detached backing has no outstanding objects or list links and
    // is returned using its original allocation layout.
    unsafe { alloc::alloc::dealloc(backing.as_ptr(), backing_layout) };
}

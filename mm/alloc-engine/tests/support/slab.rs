// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host page-supply adapter used by allocator tests and benchmarks.

use std::{alloc::Layout, ptr::NonNull};

use alloc_engine::{
    AllocError, AllocResult, ByteAllocator, SLAB_PAGE_SIZE, SizeClass, SlabByteAllocator,
};

pub(crate) struct PageBackedSlab {
    slab: SlabByteAllocator,
    large_bytes: usize,
}

impl PageBackedSlab {
    pub(crate) fn new() -> Self {
        Self {
            slab: SlabByteAllocator::new(),
            large_bytes: 0,
        }
    }

    fn reclaim(&mut self) {
        while let Some(slab) = self.slab.take_empty_slab() {
            let bytes = slab.size();
            let layout = Layout::from_size_align(bytes, bytes).unwrap();
            // SAFETY: detachment ended every object and list reference. This
            // adapter allocated the block with exactly this system layout.
            unsafe { std::alloc::dealloc(slab.start.as_mut_ptr(), layout) };
        }
    }
}

impl ByteAllocator for PageBackedSlab {
    fn allocate(&mut self, layout: Layout) -> AllocResult<NonNull<u8>> {
        let Some(size_class) = SizeClass::from_layout(layout) else {
            let backing = Layout::from_size_align(layout.size().max(1), layout.align()).unwrap();
            // SAFETY: backing has nonzero size and valid alignment. This adapter
            // retains the matching layout until the caller returns the object.
            let pointer =
                NonNull::new(unsafe { std::alloc::alloc(backing) }).ok_or(AllocError::NoMemory)?;
            self.large_bytes += backing.size();
            return Ok(pointer);
        };
        match self.slab.allocate(layout) {
            Ok(pointer) => return Ok(pointer),
            Err(AllocError::NoMemory) => {}
            Err(error) => return Err(error),
        }
        let bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        let backing = Layout::from_size_align(bytes, bytes).unwrap();
        // SAFETY: backing has nonzero size and valid complete-block alignment.
        let base =
            NonNull::new(unsafe { std::alloc::alloc(backing) }).ok_or(AllocError::NoMemory)?;
        // SAFETY: the fresh exclusive system allocation is aligned for the
        // complete slab block and remains live until reclaim detaches it.
        if let Err(error) = unsafe {
            self.slab
                .add_slab(size_class, base.as_ptr() as usize, bytes)
        } {
            // SAFETY: registration failed without retaining the allocation.
            unsafe { std::alloc::dealloc(base.as_ptr(), backing) };
            return Err(error);
        }
        self.slab.allocate(layout)
    }

    fn deallocate(&mut self, pointer: NonNull<u8>, layout: Layout) {
        if SizeClass::from_layout(layout).is_some() {
            self.slab.deallocate(pointer, layout);
            self.reclaim();
        } else {
            let backing = Layout::from_size_align(layout.size().max(1), layout.align()).unwrap();
            self.large_bytes -= backing.size();
            // SAFETY: ByteAllocator returns the live system allocation with its
            // original layout after all accesses and exactly once.
            unsafe { std::alloc::dealloc(pointer.as_ptr(), backing) };
        }
    }

    fn total_bytes(&self) -> usize {
        self.slab.total_bytes() + self.large_bytes
    }

    fn used_bytes(&self) -> usize {
        self.slab.used_bytes() + self.large_bytes
    }

    fn available_bytes(&self) -> usize {
        self.slab.available_bytes()
    }
}

impl Drop for PageBackedSlab {
    fn drop(&mut self) {
        self.reclaim();
    }
}

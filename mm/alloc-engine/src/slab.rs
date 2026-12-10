// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Byte-allocation adapter for caller-supplied slab pages.

use core::{alloc::Layout, ptr::NonNull};

use memaddr::VirtAddrRange;

use crate::{AllocError, AllocResult, ByteAllocator, SizeClass, SlabHeap};

/// Small-object allocator with explicit page supply and empty-slab reclamation.
///
/// This allocator owns slab/object bookkeeping, not a private page allocator.
/// Unsupported layouts must be served by the caller's page-allocation path.
pub struct SlabByteAllocator {
    heap: SlabHeap,
}

impl SlabByteAllocator {
    /// Creates empty object caches without allocating backing.
    pub const fn new() -> Self {
        Self {
            heap: SlabHeap::new(),
        }
    }

    /// Registers backing for one size class.
    ///
    /// # Errors
    /// Returns the size, alignment or address-range error from [`SlabHeap::add_slab`].
    ///
    /// # Safety
    /// The caller must satisfy [`SlabHeap::add_slab`]'s exclusive backing,
    /// mapping, lifetime and synchronization requirements.
    pub unsafe fn add_slab(
        &mut self,
        size_class: SizeClass,
        base: usize,
        bytes: usize,
    ) -> AllocResult {
        // SAFETY: the caller supplies the backing and lifetime contract of
        // the underlying heap; exclusive self access serializes registration.
        unsafe { self.heap.add_slab(size_class, base, bytes) }
    }

    /// Detaches one empty slab whose backing can be returned to the page allocator.
    ///
    /// Returns the complete virtual range under [`SlabHeap::take_empty_slab`]'s
    /// detachment and alignment contract.
    pub fn take_empty_slab(&mut self) -> Option<VirtAddrRange> {
        self.heap.take_empty_slab()
    }

    /// Returns resident backing bytes including slab metadata.
    pub fn backing_bytes(&self) -> usize {
        self.heap.backing_bytes()
    }
}

impl Default for SlabByteAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl ByteAllocator for SlabByteAllocator {
    fn allocate(&mut self, layout: Layout) -> AllocResult<NonNull<u8>> {
        let address = self.heap.allocate(layout)?;
        NonNull::new(address as *mut u8).ok_or(AllocError::InvalidInput)
    }

    fn deallocate(&mut self, ptr: NonNull<u8>, layout: Layout) {
        let Some(size_class) = SizeClass::from_layout(layout) else {
            debug_assert!(false, "slab allocation must have a supported layout");
            return;
        };
        // SAFETY: ByteAllocator requires the original allocation pointer and
        // layout, with exclusive ownership returned to this same allocator.
        unsafe { self.heap.deallocate(ptr.as_ptr() as usize, size_class) };
    }

    fn total_bytes(&self) -> usize {
        self.heap.total_bytes()
    }

    fn used_bytes(&self) -> usize {
        self.heap.used_bytes()
    }

    fn available_bytes(&self) -> usize {
        self.heap.available_bytes()
    }
}

#[cfg(feature = "slab")]
unittest::path_mod_test!(pub(crate) mod tests_slab, "../ut-tests/slab/tests_slab.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Object caches over caller-supplied slab pages.
//!
//! Each slab owns one aligned page block and a fixed-size object freelist.
//! Non-full lists select slabs without scanning objects or managing a private
//! page inventory. The caller supplies backing and reclaims detached empty slabs.

use core::{alloc::Layout, cell::Cell, ptr::NonNull};

use intrusive_collections::{LinkedList, LinkedListAtomicLink, UnsafeRef, intrusive_adapter};
use memaddr::VirtAddrRange;

use crate::{AllocError, AllocResult, SIZE_CLASS_COUNT, SizeClass};

/// Base-page size of backing registered with [`SlabHeap`].
pub const SLAB_PAGE_SIZE: usize = 4096;

struct SlabHeader {
    non_full_links: LinkedListAtomicLink,
    empty_links: LinkedListAtomicLink,
    size_class: SizeClass,
    free_head: Cell<usize>,
    capacity: usize,
    in_use: Cell<usize>,
}

// Handles borrow page-resident headers; list ownership never releases backing.
intrusive_adapter!(NonFullSlab = UnsafeRef<SlabHeader>: SlabHeader {
    non_full_links => LinkedListAtomicLink
});
intrusive_adapter!(EmptySlab = UnsafeRef<SlabHeader>: SlabHeader {
    empty_links => LinkedListAtomicLink
});

/// Fixed-size object caches whose backing is supplied by a page allocator.
///
/// Non-full slabs have available objects; full slabs need no list membership.
/// Empty slabs belong to both lists until reused or detached. Objects lent to a
/// CPU cache remain in use here until that cache returns them.
///
/// Operations require exclusive access and neither allocate metadata nor sleep.
/// Drop discards bookkeeping without releasing or accessing backing. The caller
/// must retire objects and detach backing before destroying its storage.
pub struct SlabHeap {
    non_full_slabs: [LinkedList<NonFullSlab>; SIZE_CLASS_COUNT],
    empty_slabs: LinkedList<EmptySlab>,
    capacity_bytes: usize,
    allocated_bytes: usize,
    backing_bytes: usize,
}

impl SlabHeap {
    /// Creates empty caches without reserving backing pages.
    pub const fn new() -> Self {
        Self {
            non_full_slabs: [const { LinkedList::new(NonFullSlab::NEW) }; SIZE_CLASS_COUNT],
            empty_slabs: LinkedList::new(EmptySlab::NEW),
            capacity_bytes: 0,
            allocated_bytes: 0,
            backing_bytes: 0,
        }
    }

    /// Registers a page block dedicated to one object size class.
    ///
    /// `bytes` must equal `size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE`,
    /// and `base` must be aligned to that complete size:
    ///
    /// | Object size class (bytes) | Required `bytes` and `base` alignment |
    /// | --- | --- |
    /// | 8, 16, 32, 64, 128, 256 | 4096 (1 page) |
    /// | 512, 1024 | 8192 (2 pages) |
    /// | 2048 | 16384 (4 pages) |
    ///
    /// A private header occupies the beginning; the remaining aligned slots
    /// become objects of this class.
    ///
    /// # Errors
    /// Returns [`AllocError::InvalidInput`] for an invalid size, alignment or
    /// overflowing address range. On failure no backing bytes are modified.
    ///
    /// # Safety
    /// The caller exclusively owns writable backing at `base..base + bytes`,
    /// within one allocation. It must not overlap another slab or live object.
    /// Keep it mapped and valid until detached, or until the heap and every
    /// outstanding object have been retired. Serialize all heap operations.
    pub unsafe fn add_slab(
        &mut self,
        size_class: SizeClass,
        base: usize,
        bytes: usize,
    ) -> AllocResult {
        let expected_bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        if base == 0
            || bytes != expected_bytes
            || !base.is_multiple_of(expected_bytes)
            || base.checked_add(bytes).is_none()
        {
            return Err(AllocError::InvalidInput);
        }
        let object_size = size_class.size();
        let object_offset = size_of::<SlabHeader>().div_ceil(object_size) * object_size;
        let capacity = (bytes - object_offset) / object_size;
        let mut free_head = 0;
        for index in (0..capacity).rev() {
            let object = base + object_offset + index * object_size;
            // SAFETY: validated geometry places this aligned word in an
            // exclusively owned object slot, beyond the slab header.
            unsafe { (object as *mut usize).write(free_head) };
            free_head = object;
        }
        let header = base as *mut SlabHeader;
        // SAFETY: page-block alignment satisfies SlabHeader alignment, and
        // the caller supplies exclusive writable backing for the whole header.
        unsafe {
            header.write(SlabHeader {
                non_full_links: LinkedListAtomicLink::new(),
                empty_links: LinkedListAtomicLink::new(),
                size_class,
                free_head: Cell::new(free_head),
                capacity,
                in_use: Cell::new(0),
            });
        }
        // SAFETY: initialized stable backing outlives its list memberships.
        // This non-owning handle uses only the header's unused non-full link.
        let non_full = unsafe { UnsafeRef::from_raw(header) };
        self.non_full_slabs[size_class.index()].push_front(non_full);
        // SAFETY: the distinct empty link is initialized and unlinked, and the
        // caller retains backing until both memberships have been detached.
        let empty = unsafe { UnsafeRef::from_raw(header) };
        self.empty_slabs.push_back(empty);
        self.capacity_bytes += capacity * object_size;
        self.backing_bytes += bytes;
        Ok(())
    }

    /// Borrows an object from the smallest class satisfying `layout`.
    ///
    /// # Errors
    /// Returns [`AllocError::InvalidInput`] if no size class supports the layout,
    /// or [`AllocError::NoMemory`] if that class needs another slab. The caller
    /// can supply a slab with [`Self::add_slab`] and retry.
    pub fn allocate(&mut self, layout: Layout) -> AllocResult<usize> {
        let size_class = SizeClass::from_layout(layout).ok_or(AllocError::InvalidInput)?;
        let pointer = self.non_full_slabs[size_class.index()]
            .iter()
            .next()
            .map(NonNull::from)
            .ok_or(AllocError::NoMemory)?;
        // SAFETY: non-full membership certifies a stable live header. Cells
        // permit state updates through list-held shared references; exclusive
        // heap access serializes both state cells and intrusive links.
        let header = unsafe { pointer.as_ref() };
        if header.in_use.get() == 0 {
            // SAFETY: every zero-use slab is also on this heap's empty list;
            // exclusive access keeps its backing and membership stable.
            unsafe { self.empty_slabs.cursor_mut_from_ptr(header).remove() };
        }
        let object = header.free_head.get();
        debug_assert_ne!(object, 0);
        // SAFETY: non-full membership certifies a free, initialized slot whose
        // first word holds its next link. No user or CPU cache owns this slot.
        header
            .free_head
            .set(unsafe { (object as *const usize).read() });
        header.in_use.set(header.in_use.get() + 1);
        self.allocated_bytes += size_class.size();
        if header.free_head.get() == 0 {
            // SAFETY: this header is on this class's non-full list. The final
            // available slot was borrowed, so remove it until an object returns.
            unsafe {
                self.non_full_slabs[size_class.index()]
                    .cursor_mut_from_ptr(header)
                    .remove()
            };
        }
        Ok(object)
    }

    /// Returns one object to its owning slab.
    ///
    /// # Safety
    /// `object` must be a live object allocated by this heap from `size_class`,
    /// with all accesses ended. It must not remain in any CPU cache. Return it
    /// exactly once, while backing and mappings remain valid.
    pub unsafe fn deallocate(&mut self, object: usize, size_class: SizeClass) {
        let bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        let base = object & !(bytes - 1);
        // SAFETY: the caller supplies a live object of this class. Its backing
        // was registered with complete-block alignment, so masking recovers its
        // stable header. Exclusive heap access serializes all header updates.
        let header = unsafe { &*(base as *const SlabHeader) };
        debug_assert_eq!(header.size_class, size_class);
        debug_assert!(header.in_use.get() > 0);
        let is_full = header.free_head.get() == 0;
        // SAFETY: ownership of this aligned object has returned exclusively to
        // the heap, and each class provides at least one writable machine word.
        unsafe { (object as *mut usize).write(header.free_head.get()) };
        header.free_head.set(object);
        header.in_use.set(header.in_use.get() - 1);
        self.allocated_bytes -= size_class.size();
        let is_empty = header.in_use.get() == 0;
        if is_full {
            // SAFETY: full slabs have no non-full membership. This header has
            // just gained a free object and remains in live backing.
            let node = unsafe { UnsafeRef::from_raw(header) };
            self.non_full_slabs[size_class.index()].push_front(node);
        }
        if is_empty {
            // SAFETY: the last borrowed object was returned, so this slab has
            // no existing empty membership. The distinct non-full links remain
            // owned by its class until reuse or detachment.
            let node = unsafe { UnsafeRef::from_raw(header) };
            self.empty_slabs.push_back(node);
        }
    }

    /// Detaches one completely unused slab for return to the page allocator.
    ///
    /// Objects held by CPU caches count as borrowed and prevent detachment.
    /// The returned virtual range spans the complete registered page block;
    /// its start is aligned to its size, a multiple of [`SLAB_PAGE_SIZE`].
    /// After this returns, the heap retains no references into the range, and
    /// the caller may return the block to its page allocator.
    pub fn take_empty_slab(&mut self) -> Option<VirtAddrRange> {
        let node = self.empty_slabs.pop_front()?;
        let header = &*node;
        debug_assert_eq!(header.in_use.get(), 0);
        let size_class = header.size_class;
        let bytes = size_class.slab_pages(SLAB_PAGE_SIZE) * SLAB_PAGE_SIZE;
        // SAFETY: every empty slab is also on its own class's non-full list;
        // removal ends the last heap membership before backing is returned.
        unsafe {
            self.non_full_slabs[size_class.index()]
                .cursor_mut_from_ptr(header)
                .remove()
        };
        self.capacity_bytes -= header.capacity * size_class.size();
        self.backing_bytes -= bytes;
        let base = header as *const SlabHeader as usize;
        Some(VirtAddrRange::from_start_size(base.into(), bytes))
    }

    /// Returns total object capacity, excluding headers and alignment padding.
    pub fn total_bytes(&self) -> usize {
        self.capacity_bytes
    }

    /// Returns class-rounded bytes borrowed by callers and CPU caches.
    pub fn used_bytes(&self) -> usize {
        self.allocated_bytes
    }

    /// Returns bytes available in registered object slots, without a list scan.
    pub fn available_bytes(&self) -> usize {
        self.capacity_bytes - self.allocated_bytes
    }

    /// Returns resident backing bytes, including headers and alignment padding.
    pub fn backing_bytes(&self) -> usize {
        self.backing_bytes
    }
}

// SAFETY: all header/link mutations require &mut SlabHeap, and no header
// reference escapes an operation. Moving exclusive ownership transfers every
// non-owning list handle together; backing addresses remain stable and valid.
unsafe impl Send for SlabHeap {}

impl Drop for SlabHeap {
    fn drop(&mut self) {
        // Backing lifetime belongs to the caller. Discard non-owning handles
        // without walking headers or writing into already retired pages.
        for list in &mut self.non_full_slabs {
            list.fast_clear();
        }
        self.empty_slabs.fast_clear();
    }
}

impl Default for SlabHeap {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(tests, "../ut-tests/slab_heap/tests.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Buddy page allocator.
//!
//! Manages contiguous physical memory regions using the binary buddy algorithm.
//! Free chunks carry intrusive links; out-of-band metadata certifies free
//! chunk heads in PageMeta before their mapped headers are read. Coalescing
//! probes one buddy per order and unlinks it directly, independent of list length.

use intrusive_collections::{LinkedList, LinkedListAtomicLink, UnsafeRef, intrusive_adapter};
use memaddr::{PAGE_SIZE_4K, VirtAddr};
use page_meta::{PageMeta, ReferenceState};

use crate::{AllocError, AllocResult};

/// Maximum buddy order. With 4 KiB pages this gives 2^20 × 4 KiB = 4 GiB blocks.
const MAX_ORDER: usize = 20;

/// Up to 64 separate memory regions can be registered.
const MAX_REGIONS: usize = 64;

const fn order_pages(order: usize) -> usize {
    1 << order
}

const fn order_size<const PAGE_SIZE: usize>(order: usize) -> usize {
    order_pages(order) * PAGE_SIZE
}

/// Initialized only while the chunk belongs to a free list.
struct FreeNode {
    link: LinkedListAtomicLink,
    order: usize,
}

// `UnsafeRef` owns nothing: it only lets a list link a chunk whose storage is
// owned by the caller of this allocator and never freed through the list.
intrusive_adapter!(FreeNodeAdapter = UnsafeRef<FreeNode>: FreeNode { link => LinkedListAtomicLink });

/// One physical inventory range and its writable free-node mapping.
struct Region<const PAGE_SIZE: usize> {
    physical_start: usize,
    mapped_start: VirtAddr,
    total_pages: usize,
    free_pages: usize,
    free_lists: [LinkedList<FreeNodeAdapter>; MAX_ORDER + 1],
}

impl<const PAGE_SIZE: usize> Drop for Region<PAGE_SIZE> {
    fn drop(&mut self) {
        // Global metadata remains resident. Retirement must not read or write
        // page contents, which callers may already have retired.
        for page in 0..self.total_pages {
            let meta = Self::page_meta(self.physical_start + page * PAGE_SIZE);
            if meta.is_buddy_free_head() {
                // SAFETY: exclusive teardown ends this region's inventory;
                // only heads still owned by this region are cleared.
                unsafe { meta.set_buddy_free_head(false) };
            }
        }
        // Free chunks belong to the caller's memory, not to this Region, so
        // retiring a region must not write into them. `LinkedList::drop` clears
        // by walking each list and storing an unlink marker into every node;
        // once the caller reuses or re-registers that memory, those stores land
        // on blocks another allocator has published, leaving a metadata-certified
        // free head whose link reads as unlinked. A later removal then follows
        // the marker as if it were a node pointer. `fast_clear` drops only the
        // list headers, which is all a retiring Region may touch.
        for list in &mut self.free_lists {
            list.fast_clear();
        }
    }
}

impl<const PAGE_SIZE: usize> Region<PAGE_SIZE> {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: registration validates complete coverage; \
                  boot-published metadata remains resident for the kernel lifetime"
    )]
    fn page_meta(physical: usize) -> &'static PageMeta {
        page_meta::lookup(physical / PAGE_SIZE_4K)
            .expect("registered physical page must have resident metadata")
    }

    fn node(&self, physical: usize) -> *mut FreeNode {
        self.mapped_start
            .as_mut_ptr()
            .wrapping_add(physical - self.physical_start)
            .cast()
    }

    fn physical_address(&self, node: *const FreeNode) -> usize {
        self.physical_start + (node as usize - self.mapped_start.as_usize())
    }

    fn contains(&self, addr: usize) -> bool {
        addr >= self.physical_start && addr < self.physical_start + self.total_pages * PAGE_SIZE
    }

    fn is_free(&self, addr: usize, order: usize) -> bool {
        if !self.contains(addr)
            || !addr.is_multiple_of(PAGE_SIZE)
            || !Self::page_meta(addr).is_buddy_free_head()
        {
            return false;
        }
        // SAFETY: The out-of-band free-head bit certifies an initialized FreeNode
        // still owned by this region. No allocated page contents are inspected.
        unsafe { (*self.node(addr)).order == order }
    }

    fn push_free(&mut self, addr: usize, order: usize) {
        debug_assert!(order <= MAX_ORDER);
        debug_assert!(addr.is_multiple_of(order_size::<PAGE_SIZE>(order)));
        debug_assert!(self.contains(addr));
        debug_assert!(
            addr + order_size::<PAGE_SIZE>(order)
                <= self.physical_start + self.total_pages * PAGE_SIZE
        );
        debug_assert!(!Self::page_meta(addr).is_buddy_free_head());
        // SAFETY: The allocator exclusively owns this aligned, free chunk.
        // add_region validates that one page holds a FreeNode. The freshly
        // initialized node stays at this address until removed from this list,
        // so the `UnsafeRef` never dangles and owns no storage.
        unsafe {
            self.node(addr).write(FreeNode {
                link: LinkedListAtomicLink::new(),
                order,
            });
        }
        // SAFETY: The node was initialized above in the exclusively owned free
        // chunk, and remains at this address until it is removed from the list.
        let node = unsafe { UnsafeRef::from_raw(self.node(addr)) };
        self.free_lists[order].push_front(node);
        // SAFETY: exclusive region access owns this unreferenced free block;
        // its node has been initialized and linked before publishing the flag.
        unsafe { Self::page_meta(addr).set_buddy_free_head(true) };
        self.free_pages += order_pages(order);
    }

    /// Unlink a known free chunk without searching its order's list.
    fn remove_free(&mut self, addr: usize, order: usize) {
        debug_assert!(self.is_free(addr, order));
        // SAFETY: Callers obtained this address from this order's list or from
        // is_free, which validates free-head membership and node order. Exclusive
        // Region access keeps the initialized node on that list until removal.
        let removed = unsafe {
            self.free_lists[order]
                .cursor_mut_from_ptr(self.node(addr))
                .remove()
        };
        debug_assert!(removed.is_some());
        // SAFETY: the owned free node has been removed under exclusive access;
        // clear its membership before handing any part to another owner.
        unsafe { Self::page_meta(addr).set_buddy_free_head(false) };
        self.free_pages -= order_pages(order);
    }

    fn pop_free(&mut self, order: usize) -> Option<usize> {
        let node = self.free_lists[order].pop_front()?;
        let addr = self.physical_address(UnsafeRef::into_raw(node));
        // SAFETY: the owned free node has been removed under exclusive access;
        // clear its membership before handing any part to another owner.
        unsafe { Self::page_meta(addr).set_buddy_free_head(false) };
        self.free_pages -= order_pages(order);
        Some(addr)
    }

    fn alloc_order(&mut self, order: usize) -> Option<usize> {
        let src_order = (order..=MAX_ORDER).find(|&i| !self.free_lists[i].is_empty())?;
        let addr = self.pop_free(src_order)?;
        self.split_towards(addr, src_order, addr, order);
        Some(addr)
    }

    /// Return each unselected half once; the target half remains allocated.
    fn split_towards(
        &mut self,
        mut addr: usize,
        mut src_order: usize,
        target: usize,
        order: usize,
    ) {
        while src_order > order {
            src_order -= 1;
            let right = addr + order_size::<PAGE_SIZE>(src_order);
            if target >= right {
                self.push_free(addr, src_order);
                addr = right;
            } else {
                self.push_free(right, src_order);
            }
        }
        debug_assert_eq!(addr, target);
    }

    fn alloc_at(&mut self, target: usize, order: usize) -> Option<usize> {
        if !self.contains(target) || !target.is_multiple_of(order_size::<PAGE_SIZE>(order)) {
            return None;
        }
        for src_order in order..=MAX_ORDER {
            let addr = target & !(order_size::<PAGE_SIZE>(src_order) - 1);
            if self.is_free(addr, src_order) {
                self.remove_free(addr, src_order);
                self.split_towards(addr, src_order, target, order);
                return Some(target);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// BuddyAllocator
// ---------------------------------------------------------------------------

/// A binary-buddy allocator whose inventory and allocation results use physical addresses.
///
/// `PAGE_SIZE` must be a power of two, at least [`PAGE_SIZE_4K`].
/// Virtual mappings are used only to access free-list nodes.
pub struct BuddyAllocator<const PAGE_SIZE: usize> {
    regions: [Option<Region<PAGE_SIZE>>; MAX_REGIONS],
    region_count: usize,
}

impl<const PAGE_SIZE: usize> BuddyAllocator<PAGE_SIZE> {
    // ------------------------------------------------------------------
    // Construction
    // ------------------------------------------------------------------

    /// Create an uninitialised allocator.
    pub const fn new() -> Self {
        Self {
            regions: [const { None }; MAX_REGIONS],
            region_count: 0,
        }
    }
}

impl<const PAGE_SIZE: usize> Default for BuddyAllocator<PAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const PAGE_SIZE: usize> BuddyAllocator<PAGE_SIZE> {
    // ------------------------------------------------------------------
    // Region management
    // ------------------------------------------------------------------

    /// Replaces inventory with a physical region covered by global PageMeta.
    ///
    /// # Safety
    /// The caller must satisfy [`Self::add_region`]'s ownership, mapping and
    /// lifetime contract. Reset retires all previous registrations first.
    pub unsafe fn init_region(
        &mut self,
        physical_start: usize,
        size: usize,
        mapped_start: VirtAddr,
    ) -> AllocResult {
        self.reset();
        // SAFETY: the caller supplies the same exclusive mapping and backing
        // lifetime required for registration.
        unsafe { self.add_region(physical_start, size, mapped_start) }
    }

    /// Registers physical pages without reserving any inventory for metadata.
    ///
    /// `physical_start` and all allocation results are physical byte addresses.
    /// `mapped_start` is used only to access page-resident free-list nodes.
    /// Metadata coverage and clear, unreferenced state are checked before writes.
    /// Trailing bytes below one complete `PAGE_SIZE` page are ignored.
    ///
    /// # Errors
    /// Rejects invalid geometry or mapping bounds, overlapping registrations,
    /// missing/permanent/referenced metadata, or an already-set buddy-head flag.
    /// Returns `NotInitialized` before the global metadata table is published.
    ///
    /// # Safety
    /// The caller exclusively owns the physical pages and their writable,
    /// contiguous `mapped_start..mapped_start + size` mapping in one allocation.
    /// The mapping must describe exactly these physical pages and remain valid
    /// until reset/drop and all borrowed pages retire. Only this allocator may
    /// change their buddy-head flags while registered. Serialize all operations.
    pub unsafe fn add_region(
        &mut self,
        physical_start: usize,
        size: usize,
        mapped_start: VirtAddr,
    ) -> AllocResult {
        if self.region_count >= MAX_REGIONS {
            return Err(AllocError::NoMemory);
        }
        if !PAGE_SIZE.is_power_of_two()
            || PAGE_SIZE < PAGE_SIZE_4K
            || size < PAGE_SIZE
            || !physical_start.is_multiple_of(PAGE_SIZE)
            || mapped_start.as_usize() == 0
            || !mapped_start
                .as_usize()
                .is_multiple_of(align_of::<FreeNode>())
        {
            return Err(AllocError::InvalidInput);
        }
        let heap_size = size - size % PAGE_SIZE;
        let physical_end = physical_start
            .checked_add(heap_size)
            .ok_or(AllocError::InvalidInput)?;
        let mapped_end = mapped_start
            .as_usize()
            .checked_add(heap_size)
            .ok_or(AllocError::InvalidInput)?;
        for region in self.regions[..self.region_count].iter().flatten() {
            let bytes = region.total_pages * PAGE_SIZE;
            if (physical_start < region.physical_start + bytes
                && region.physical_start < physical_end)
                || (mapped_start.as_usize() < region.mapped_start.as_usize() + bytes
                    && region.mapped_start.as_usize() < mapped_end)
            {
                return Err(AllocError::MemoryOverlap);
            }
        }
        if page_meta::global_table().is_none() {
            return Err(AllocError::NotInitialized);
        }
        for physical in (physical_start..physical_end).step_by(PAGE_SIZE_4K) {
            let meta =
                page_meta::lookup(physical / PAGE_SIZE_4K).ok_or(AllocError::InvalidInput)?;
            if meta.is_buddy_free_head() || meta.reference_state() != ReferenceState::Unreferenced {
                return Err(AllocError::InvalidInput);
            }
        }
        let total_pages = heap_size / PAGE_SIZE;
        let mut region = Region {
            physical_start,
            mapped_start,
            total_pages,
            free_pages: 0,
            free_lists: [const { LinkedList::new(FreeNodeAdapter::NEW) }; MAX_ORDER + 1],
        };

        // Break the region into maximal-order buddy chunks.
        let mut offset = 0usize;
        while offset < total_pages {
            let mut order = MAX_ORDER;
            loop {
                let chunk_pages = 1 << order;
                let addr = physical_start + offset * PAGE_SIZE;
                if chunk_pages <= total_pages - offset
                    && addr.is_multiple_of(order_size::<PAGE_SIZE>(order))
                {
                    break;
                }
                if order == 0 {
                    break;
                }
                order -= 1;
            }
            let addr = physical_start + offset * PAGE_SIZE;
            region.push_free(addr, order);
            offset += 1 << order;
        }

        self.regions[self.region_count] = Some(region);
        self.region_count += 1;
        Ok(())
    }

    /// Reset the allocator (discard all regions).
    pub fn reset(&mut self) {
        for i in 0..self.region_count {
            self.regions[i] = None;
        }
        self.region_count = 0;
    }

    // ------------------------------------------------------------------
    // Page allocation
    // ------------------------------------------------------------------

    /// Allocate `count` contiguous pages.
    ///
    /// `align_pow2` must be at least `PAGE_SIZE` and a power of two.
    pub fn allocate_pages(&mut self, count: usize, align_pow2: usize) -> AllocResult<usize> {
        if count == 0 {
            return Err(AllocError::InvalidInput);
        }
        let align = if align_pow2 == 0 {
            PAGE_SIZE
        } else {
            align_pow2
        };
        if !align.is_power_of_two() || align < PAGE_SIZE {
            return Err(AllocError::InvalidInput);
        }

        let order = count.next_power_of_two().trailing_zeros() as usize;
        if order > MAX_ORDER {
            return Err(AllocError::InvalidInput);
        }

        // align_pages determines how alignment constrains the search.
        let align_pages = align / PAGE_SIZE;

        for i in 0..self.region_count {
            let region = self.regions[i].as_mut().unwrap();
            if let Some(addr) = Self::alloc_aligned::<PAGE_SIZE>(region, order, align_pages) {
                return Ok(addr);
            }
        }

        Err(AllocError::NoMemory)
    }

    fn alloc_aligned<const PS: usize>(
        region: &mut Region<PS>,
        order: usize,
        align_pages: usize,
    ) -> Option<usize> {
        if align_pages <= order_pages(order) {
            // Simple case: the chunk itself is large enough for alignment.
            // The buddy allocator naturally returns properly aligned chunks.
            return region.alloc_order(order);
        }

        // Large-alignment allocation retains the existing search policy.
        // Once selected, a node is removed through the same head-bit/list update.
        for src_order in order..=MAX_ORDER {
            let addr = region.free_lists[src_order]
                .iter()
                .map(|node| region.physical_address(node))
                .find(|addr| addr.is_multiple_of(align_pages * PS));
            if let Some(addr) = addr {
                region.remove_free(addr, src_order);
                region.split_towards(addr, src_order, addr, order);
                return Some(addr);
            }
        }
        None
    }

    /// Free `count` pages at `addr`.
    pub fn deallocate_pages(&mut self, addr: usize, count: usize) {
        if count == 0 {
            return;
        }
        let order = count.next_power_of_two().trailing_zeros() as usize;
        let region = self.find_region_mut(addr);
        let Some(region) = region else {
            return;
        };

        let mut cur_order = order;
        let mut cur_addr = addr;

        // Try to merge with buddy repeatedly.
        while cur_order < MAX_ORDER {
            let buddy = cur_addr ^ order_size::<PAGE_SIZE>(cur_order);
            if !region.is_free(buddy, cur_order) {
                break;
            }
            region.remove_free(buddy, cur_order);
            cur_addr = cur_addr.min(buddy);
            cur_order += 1;
        }

        region.push_free(cur_addr, cur_order);
    }

    /// Allocate pages at a specific address.
    pub fn allocate_pages_at(
        &mut self,
        base: usize,
        count: usize,
        align_pow2: usize,
    ) -> AllocResult<usize> {
        if count == 0 {
            return Err(AllocError::InvalidInput);
        }
        let align = if align_pow2 == 0 {
            PAGE_SIZE
        } else {
            align_pow2
        };
        if !base.is_multiple_of(align) {
            return Err(AllocError::InvalidInput);
        }

        let order = count.next_power_of_two().trailing_zeros() as usize;
        if order > MAX_ORDER {
            return Err(AllocError::InvalidInput);
        }

        for i in 0..self.region_count {
            let region = self.regions[i].as_mut().unwrap();
            if let Some(addr) = region.alloc_at(base, order) {
                return Ok(addr);
            }
        }

        Err(AllocError::NoMemory)
    }

    // ------------------------------------------------------------------
    // Statistics
    // ------------------------------------------------------------------

    /// Total number of registered physical pages; metadata consumes no inventory.
    pub fn total_pages(&self) -> usize {
        let mut total = 0;
        for i in 0..self.region_count {
            total += self.regions[i].as_ref().unwrap().total_pages;
        }
        total
    }

    /// Number of free pages.
    pub fn free_pages(&self) -> usize {
        let mut free = 0;
        for i in 0..self.region_count {
            free += self.regions[i].as_ref().unwrap().free_pages;
        }
        free
    }

    /// Number of allocated pages.
    pub fn used_pages(&self) -> usize {
        self.total_pages().saturating_sub(self.free_pages())
    }

    /// Number of available (free) pages.
    pub fn available_pages(&self) -> usize {
        self.free_pages()
    }

    /// Allocatable physical bytes across all registered regions.
    pub fn managed_bytes(&self) -> usize {
        self.total_pages() * PAGE_SIZE
    }

    /// Allocated bytes.
    pub fn allocated_bytes(&self) -> usize {
        self.used_pages() * PAGE_SIZE
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn find_region_mut(&mut self, addr: usize) -> Option<&mut Region<PAGE_SIZE>> {
        for i in 0..self.region_count {
            if self.regions[i].as_ref().unwrap().contains(addr) {
                return self.regions[i].as_mut();
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Utility: split a byte range into maximal-order buddy chunks
// ---------------------------------------------------------------------------

/// Split a page-aligned byte range into maximal buddy chunks.
///
/// Each yielded `(addr, order)` pair satisfies:
/// - `addr` is aligned to `(1 << order) * PAGE_SIZE`
/// - the chunk spans exactly `(1 << order)` pages
///
/// This is useful for decomposing arbitrary page-aligned, page-multiple
/// ranges (including non-power-of-two sizes) into chunks the buddy
/// allocator can accept via `deallocate_pages`.
///
/// Returns `None` immediately when `size == 0`.
pub fn split_to_chunks<const PAGE_SIZE: usize>(
    addr: usize,
    size: usize,
) -> impl Iterator<Item = (usize, usize)> {
    assert!(
        addr.is_multiple_of(PAGE_SIZE),
        "split_to_chunks: addr {:#x} not PAGE_SIZE-aligned",
        addr,
    );
    assert!(
        size.is_multiple_of(PAGE_SIZE),
        "split_to_chunks: size {:#x} not a PAGE_SIZE multiple",
        size,
    );

    let mut addr = addr;
    let mut size = size;

    core::iter::from_fn(move || {
        if size == 0 {
            return None;
        }

        // Largest order whose chunk size the address is naturally aligned to.
        let max_ord =
            (addr.trailing_zeros() as usize).saturating_sub(PAGE_SIZE.trailing_zeros() as usize);

        // Largest order whose chunk size does not exceed the remaining size.
        let pages = size / PAGE_SIZE;
        let max_by_size = (usize::BITS as usize).saturating_sub(pages.leading_zeros() as usize + 1);

        let order = max_ord.min(max_by_size);
        let chunk_bytes = (1usize << order) * PAGE_SIZE;
        let chunk_addr = addr;

        addr += chunk_bytes;
        size -= chunk_bytes;

        Some((chunk_addr, order))
    })
}

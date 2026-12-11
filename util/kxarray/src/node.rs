// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Downward-only radix storage. Published nodes have immutable heights.

use core::{
    mem::offset_of,
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
};

use kalloc_types::KBox;
use krcu::{CallbackNode, PreparedCallback};

pub(super) const RADIX_BITS: u32 = 6;

/// Value-entry tag width: Linux `xa_mk_value` reserves bit 0 as the tag and
/// keeps `BITS_PER_LONG - 1` value bits (measured include/linux/xarray.h:
/// `xa_mk_value((v << 1) | 1)`, `xa_is_value(entry & 1)`,
/// BITS_PER_XA_VALUE = BITS_PER_LONG - 1). Same form here.
pub(super) const VALUE_BITS: u32 = usize::BITS - 1;

/// Encodes a value as a tagged slot pointer (leaf-level use only; the tree
/// walk never descends through a value).
pub(super) const fn mk_value(value: usize) -> *mut () {
    // Integer-to-pointer cast is const-legal; the reverse direction below is
    // not, so `is_value`/`to_value` stay runtime functions.
    ((value << 1) | 1) as *mut ()
}

/// # Safety
/// `ptr` must be a tagged slot (`is_value`); untagged pointers are not
/// values and their bits carry no value meaning.
pub(super) unsafe fn to_value(ptr: *mut ()) -> usize {
    debug_assert!(is_value(ptr), "to_value requires a tagged value pointer");
    (ptr as usize) >> 1
}

/// The value channel keeps its FULL 63-bit window: the reserved-entry
/// sentinel lives in Linux's classic internal encoding
/// (`xa_mk_internal(v) = (v << 2) | 2`, the pre-`~0UL` form), NOT in the
/// value top encoding. Tag space (include/linux/xarray.h `xa_is_*`):
/// owner pointers have bits 0..1 clear (so real allocations must carry
/// `align >= 4` — Linux's entry-alignment requirement stated at the
/// insert boundary), values have bit 0 set, internals have bits 0..1 =
/// `10`. v7.2 moved `XA_ZERO_ENTRY` onto the value top encoding
/// (`~0UL`) and its ida works around the collision with raw `xas_load`
/// reads; keeping the internal encoding here preserves the full value
/// window for every consumer instead.
pub(super) const VALUE_MAX: usize = (1usize << VALUE_BITS) - 1;

pub(super) const fn zero_entry() -> *mut () {
    // xa_mk_internal(0): the reservation placeholder, bits 0..1 = `10`.
    2 as *mut ()
}

pub(super) fn is_zero_entry(ptr: *mut ()) -> bool {
    ptr.addr() & 3 == 2
}

/// Non-owner tagged pointer (value or internal): never dereference.
pub(super) fn is_tagged(ptr: *mut ()) -> bool {
    ptr.addr() & 3 != 0
}

pub(super) fn is_value(ptr: *mut ()) -> bool {
    (ptr.addr()) & 1 != 0
}
pub(super) const FANOUT: usize = 1 << RADIX_BITS;
pub(super) const MAX_HEIGHT: u32 = usize::BITS.div_ceil(RADIX_BITS);

pub(super) struct Node {
    pub(super) height: u32,
    pub(super) slots: [AtomicPtr<()>; FANOUT],
    // Atomic storage permits shared node references, not independent updates:
    // writers serialize each slot change and its count as one transaction.
    occupied: AtomicUsize,
    /// One bit per slot: the slot's subtree can yield an index. At the leaf
    /// level a bit means the slot is empty; at inner levels it means the slot
    /// is empty (growable) or its child carries any bit. The counterpart of
    /// Linux `XA_FREE_MARK` bookkeeping (include/linux/xarray.h `struct
    /// xa_node` marks). Written only by `XArray::refresh_marks` under the
    /// writer lock; no production read path consumes it yet (metadata tier).
    marks: AtomicU64,
    /// Single user-mark bit field (Linux carries up to `XA_MAX_MARKS` in
    /// `xa_node.marks[]`; kida's chunk freedom needs exactly one — the
    /// margin note stands until a second consumer appears). Inner levels
    /// aggregate: bit set iff the child's user field has any bit. Leaf
    /// bits are set/cleared by the mark API only, never by slot traffic.
    user_marks: AtomicU64,
    callback: CallbackNode,
}

impl Node {
    pub(super) fn empty() -> Self {
        Self {
            height: 0,
            slots: [const { AtomicPtr::new(core::ptr::null_mut()) }; FANOUT],
            occupied: AtomicUsize::new(0),
            marks: AtomicU64::new(0),
            user_marks: AtomicU64::new(0),
            callback: CallbackNode::new(release),
        }
    }

    pub(super) fn covers(&self, index: usize) -> bool {
        self.height == MAX_HEIGHT || (index >> (self.height * RADIX_BITS)) == 0
    }

    pub(super) fn slot(&self, index: usize) -> &AtomicPtr<()> {
        &self.slots[Self::slot_index_at(index, self.height)]
    }

    /// Which slot of a node at `height` addresses `index` (the one bit of
    /// key-to-slot arithmetic the cursor and mark ops share).
    pub(super) const fn slot_index_at(index: usize, height: u32) -> usize {
        (index >> ((height - 1) * RADIX_BITS)) & (FANOUT - 1)
    }

    pub(super) fn slot_index(&self, index: usize) -> usize {
        Self::slot_index_at(index, self.height)
    }

    // Caller holds writer exclusion or owns an unpublished node. Slot is empty.
    pub(super) fn insert_slot(&self, index: usize, value: *mut ()) {
        debug_assert!(self.slot(index).load(Ordering::Relaxed).is_null());
        self.slot(index).store(value, Ordering::Release);
        self.occupied
            .store(self.occupied.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    // Caller holds writer exclusion; each nonempty slot owns exactly one entry.
    pub(super) fn remove_slot(&self, index: usize) -> *mut () {
        let old = self
            .slot(index)
            .swap(core::ptr::null_mut(), Ordering::AcqRel);
        debug_assert!(!old.is_null());
        self.occupied
            .store(self.occupied.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        old
    }

    pub(super) fn is_empty(&self) -> bool {
        self.occupied.load(Ordering::Relaxed) == 0
    }

    /// Lock-free readers pair with writer stores through Acquire/Release:
    /// mark updates ride no slot write, so the atomic order on the bitmap
    /// itself is the only visibility channel (writer holds the lock; an RCU
    /// reader must eventually see settled bits without racing on tearing).
    pub(super) fn marks(&self) -> u64 {
        self.marks.load(Ordering::Acquire)
    }

    pub(super) fn set_marks(&self, marks: u64) {
        self.marks.store(marks, Ordering::Release);
    }

    pub(super) fn user_marks(&self) -> u64 {
        self.user_marks.load(Ordering::Acquire)
    }

    pub(super) fn set_user_marks(&self, marks: u64) {
        self.user_marks.store(marks, Ordering::Release);
    }

    /// Expected inner-level user marks: set where an attached child carries
    /// any user bit (xas mark propagation). Auditor-only: production paths
    /// maintain the aggregate directly. Caller holds writer exclusion.
    #[cfg(any(test, unittest))]
    pub(super) fn expected_inner_user_marks(&self) -> u64 {
        debug_assert!(self.height > 1);
        let mut mask = 0u64;
        for (s, slot) in self.slots.iter().enumerate() {
            let raw = slot.load(Ordering::Relaxed);
            if raw.is_null() || is_value(raw) {
                continue;
            }
            // SAFETY: writer exclusion retains every attached child node.
            let child = unsafe { &*(raw.cast::<Node>()) };
            if child.user_marks() != 0 {
                mask |= 1u64 << s;
            }
        }
        mask
    }

    /// Expected leaf-level marks: every empty slot is allocatable.
    /// Caller holds writer exclusion.
    pub(super) fn expected_leaf_marks(&self) -> u64 {
        debug_assert_eq!(self.height, 1);
        let mut mask = 0u64;
        for slot in 0..FANOUT {
            if self.slots[slot].load(Ordering::Relaxed).is_null() {
                mask |= 1u64 << slot;
            }
        }
        mask
    }

    /// Expected inner-level marks: an empty slot grows on demand; an attached
    /// child contributes when its own subtree can yield an index.
    /// Caller holds writer exclusion and a live child reference.
    pub(super) fn expected_inner_marks(&self) -> u64 {
        debug_assert!(self.height > 1);
        let mut mask = 0u64;
        for slot in 0..FANOUT {
            let raw = self.slots[slot].load(Ordering::Relaxed);
            if raw.is_null() {
                mask |= 1u64 << slot;
            } else {
                debug_assert!(
                    !is_value(raw),
                    "value entries live only at leaf level (Linux same)"
                );
                // SAFETY: writer exclusion retains every attached child node.
                let child = unsafe { &*(raw.cast::<Node>()) };
                if child.marks() != 0 {
                    mask |= 1u64 << slot;
                }
            }
        }
        mask
    }

    /// # Safety
    /// `raw` transfers one empty node detached under writer exclusion. Preflight
    /// succeeded; submit unlocked in the same admitted task context. No writer
    /// may reuse the node, and its callback has never been submitted before.
    pub(super) unsafe fn retire(raw: *mut Self) {
        // SAFETY: field projection retains the enclosing allocation provenance;
        // it does not create an exclusive reference while old readers exist.
        let callback = unsafe { &raw mut (*raw).callback };
        // SAFETY: the field of a live node allocation cannot be null.
        let callback = unsafe { NonNull::new_unchecked(callback) };
        // SAFETY: stable unique callback, raw node retained until grace period;
        // rejected submission deliberately retains storage still used by readers.
        let prepared = unsafe { PreparedCallback::new(callback, retain_rejected) };
        // SAFETY: caller supplies withdrawal, preflight and submission context.
        let is_accepted = unsafe { prepared.submit() }.is_ok();
        // As with payload retirement, rejection after withdrawal violates the
        // admitted context/permanent-service contract. Cancellation retains this
        // node: reporting the violation must not free storage readers can use.
        assert!(is_accepted, "admitted XArray node retirement was rejected");
    }
}

/// # Safety
/// The pointer is the callback field of a rejected detached node. The node must
/// remain allocated: no completed grace period protects its destruction yet.
unsafe fn retain_rejected(_callback: *mut CallbackNode) {}

/// # Safety
/// `callback` is the raw field projection of a detached empty Node, invoked once
/// after its grace period. No executor accesses this callback after invocation.
unsafe fn release(callback: *mut CallbackNode) {
    // SAFETY: recover the allocation from its actual field offset and provenance.
    let raw = unsafe { callback.byte_sub(offset_of!(Node, callback)) }.cast::<Node>();
    // SAFETY: all old readers ended; this callback owns exactly this allocation.
    // Shallow Drop never follows child or payload pointers.
    drop(unsafe { KBox::from_raw(raw) });
}

pub(super) fn height_for(index: usize) -> u32 {
    (usize::BITS - index.leading_zeros())
        .max(1)
        .div_ceil(RADIX_BITS)
}

/// Owns only unpublished allocations, never a borrowed part of the live tree.
pub(super) struct PreparedNodes {
    nodes: [Option<KBox<Node>>; 2 * MAX_HEIGHT as usize],
    pub(super) len: usize,
}

impl PreparedNodes {
    pub(super) fn new() -> Self {
        Self {
            nodes: [const { None }; 2 * MAX_HEIGHT as usize],
            len: 0,
        }
    }

    pub(super) fn prepare(
        &mut self,
        needed: usize,
        allocator: &mut impl crate::Allocator,
    ) -> kerrno::KResult {
        while self.len < needed {
            self.nodes[self.len] = Some(allocator.allocate(Node::empty())?);
            self.len += 1;
        }
        Ok(())
    }

    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: writer serialization preserves the \
                  prepared capacity calculated by nodes_needed"
    )]
    pub(super) fn take(&mut self, height: u32) -> *mut Node {
        self.len -= 1;
        let mut node = self.nodes[self.len]
            .take()
            .expect("prepared radix path capacity");
        node.height = height;
        // Fresh at any height: leaf slots are all empty, inner slots all
        // growable — every bit starts free (Linux xas_alloc free-mark init).
        node.set_marks(u64::MAX);
        KBox::into_raw(node)
    }
}

#[cfg(test)]
#[path = "../tests/host/pruning.rs"]
mod tests_pruning;

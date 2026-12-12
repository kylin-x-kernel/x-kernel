// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! This crate's tree node: the [`kradix`] index header, this crate's entry
//! encoding, and the retirement hook that frees a detached node after a grace
//! period.
//!
//! The split is the layering rule for this tier: `kradix` owns arithmetic and
//! shape (which slot a key addresses, how many slots are occupied, what the two
//! mark words aggregate to), this module owns everything that says what a slot
//! POINTER means. Two decisions live here and nowhere below:
//!
//! - **entry encoding.** Linux `xa_mk_value` reserves bit 0 as the value tag and
//!   keeps `BITS_PER_LONG - 1` value bits; `xa_mk_internal` reserves bits 0..1 =
//!   `10` for sentinels such as `XA_ZERO_ENTRY`. A radix mechanism has no
//!   opinion about that, so `kradix::Node` stores `AtomicPtr<()>` and never
//!   interprets one; every test below is this crate's rule about its own slots.
//! - **reclamation.** Each node embeds the `krcu` callback that releases it, so
//!   withdrawing a level allocates nothing extra. The index tier stays free of
//!   that vocabulary: `prune_after_remove` hands raw pointers back and this
//!   module decides when they die.
//!
//! The header-first layout that lets one address serve both types is pinned by
//! the compile-time assertion below, not by convention.

use core::{mem::offset_of, ptr::NonNull};

use kalloc_types::KBox;
// The index mechanism's own names, re-exported so this crate's traversals and
// fixtures spell them once (`use crate::node::…`) instead of reaching past the
// container into the tier below.
pub(crate) use kradix::{FANOUT, MAX_HEIGHT, RADIX_BITS};
use krcu::{CallbackNode, PreparedCallback};

/// Which of the node's two mark words tracks allocatable ground (Linux
/// `XA_FREE_MARK`, the mark `__xa_alloc` searches).
pub(super) const FREE_MARK: kradix::Mark = kradix::Mark::ZERO;

/// Which mark word carries the caller-visible marks (Linux's `XA_MARK_0`; this
/// crate has exactly one user field, which is what `kida`'s chunk freedom needs).
pub(super) const USER_MARK: kradix::Mark = kradix::Mark::ONE;

/// Value-entry tag width (measured against `include/linux/xarray.h`:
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

/// True for a slot value that addresses a lower node: the certification
/// `kradix::Node::child_mask` asks the container for, and the reason the mark
/// refresh cannot be fooled by an encoding bug at an inner level.
fn addresses_node(ptr: *mut ()) -> bool {
    !ptr.is_null() && !is_tagged(ptr)
}

/// One node: the index header first, then this crate's retirement hook.
///
/// `#[repr(C)]` plus the assertion below is what makes a slot pointer usable as
/// both `*mut kradix::Node` (during a descent) and `*mut Node` (when the
/// container has to reach the callback).
#[repr(C)]
pub(super) struct Node {
    radix: kradix::Node,
    callback: CallbackNode,
}

// The one address, two types, only holds while the header is the first field.
const _: () = assert!(offset_of!(Node, radix) == 0);

impl core::ops::Deref for Node {
    type Target = kradix::Node;

    fn deref(&self) -> &Self::Target {
        &self.radix
    }
}

impl Node {
    pub(super) fn empty() -> Self {
        Self {
            radix: kradix::Node::new(),
            callback: CallbackNode::new(release),
        }
    }

    /// # Safety
    /// `raw` is the header address of one node this crate allocated and has
    /// just detached under writer exclusion. Preflight succeeded; submit unlocked
    /// in the same admitted task context. No writer may reuse the node, and its
    /// callback has never been submitted before.
    pub(super) unsafe fn retire(raw: *mut kradix::Node) {
        // SAFETY: the layout assertion above makes this the address of the
        // enclosing node allocation, whose provenance the header pointer keeps.
        let raw = raw.cast::<Self>();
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

/// Recompute one node's free-mark word from occupancy: a leaf is allocatable
/// where a slot is empty, an inner level where a slot is empty (a subtree that
/// can still be built) or addresses a child that can itself yield an index.
///
/// # Safety
/// The caller holds writer exclusion and every child slot is a live node.
pub(super) unsafe fn expected_free_bits(node: &kradix::Node) -> u64 {
    // SAFETY: the caller's writer exclusion is the protection this read needs.
    let empty = unsafe { node.empty_slot_mask() };
    if node.height() == 1 {
        return empty;
    }
    // SAFETY: writer exclusion retains every attached child node, and
    // `addresses_node` refuses to read a tagged entry as one.
    empty | unsafe { node.child_mask(FREE_MARK, addresses_node) }
}

/// Which inner-level slots address a child that carries any user mark. One-way
/// evidence for the auditor: a parent bit may also be a collapsed hole, so this
/// never says which bits SHOULD be set (Linux `xas_collapse` keeps the pruned
/// child's marks exactly as a surviving hole does).
///
/// # Safety
/// The caller holds writer exclusion and every child slot is a live node.
pub(super) unsafe fn marked_children(node: &kradix::Node) -> u64 {
    debug_assert!(node.height() > 1);
    // SAFETY: writer exclusion retains every attached child node, and
    // `addresses_node` refuses to read a tagged entry as one.
    unsafe { node.child_mask(USER_MARK, addresses_node) }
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
                  prepared capacity calculated by the growth budget"
    )]
    pub(super) fn take(&mut self, height: u32) -> *mut kradix::Node {
        self.len -= 1;
        let mut node = self.nodes[self.len]
            .take()
            .expect("prepared radix path capacity");
        node.radix.set_height(height);
        // Fresh at any height: leaf slots are all empty, inner slots all
        // growable — every free bit starts set (Linux xas_alloc free-mark init).
        node.radix.set_mask(FREE_MARK, u64::MAX);
        // The layout assertion makes the header the allocation's address; ownership
        // transfers to the tree with the pointer.
        KBox::into_raw(node).cast::<kradix::Node>()
    }
}

#[cfg(test)]
#[path = "../tests/host/pruning.rs"]
mod tests_pruning;

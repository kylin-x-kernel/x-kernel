// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The radix node shape: published heights, one atomic per slot, two mark words.
//!
//! This module knows the index and nothing else. It answers where a key lands
//! (`slot_index_at`, `covers`, `height_for`), records which slots are occupied
//! (`insert_slot`, `remove_slot`, `is_empty`) and stores/aggregates two
//! 64-bit mark words per node (`mask`, `set_mask`, `empty_slot_mask`,
//! `child_mask`). Linux anchor: `include/linux/radix-tree.h`'s `struct
//! radix_tree_node` (slots + `tags[]`) and `include/linux/xarray.h`'s
//! `struct xa_node` (slots + marks) — the mark WORDS are node shape, what a set
//! bit MEANS is the container's business and never appears here.
//!
//! What this type deliberately does not know:
//! - **what a slot addresses.** Slots are `AtomicPtr<()>`; the only pointer this
//!   module follows is a slot that a caller has said holds a lower node, and
//!   only through `child_mask`. Payload types, entry tags and any encoding of a
//!   leaf slot belong to the container.
//! - **when storage dies.** There is no reclamation hook, no callback field and
//!   no allocator here. A detached node is handed to the container as a raw
//!   pointer, and freeing it immediately or after a grace period is the
//!   container's policy. This is the boundary that keeps the index tier usable
//!   without the lifecycle tier (see `docs/design.md`).
//!
//! # Embedding contract
//!
//! A container embeds [`Node`] as the FIRST field of a `#[repr(C)]` struct, so
//! the pointer in a slot is both `*mut kradix::Node` and, for the container, the
//! address of its own node type. The layout is a machine-checked invariant at
//! the container (`const _: () = assert!(offset_of!(Self::field, radix) == 0)`),
//! not a convention: heights and slot addresses are read through bare pointers
//! during a lock-free descent, so a moved header would silently corrupt every
//! walk.

use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

/// Key bits consumed per level (Linux `RADIX_TREE_MAP_SHIFT` is 6 on 64-bit;
/// the same width keeps one `u64` per mark word exactly one bit per slot).
pub const RADIX_BITS: u32 = 6;

/// Slots per node.
pub const FANOUT: usize = 1 << RADIX_BITS;

/// Tallest tree a `usize` key needs, so every per-node workspace is bounded by
/// the key width rather than by the entry count.
pub const MAX_HEIGHT: u32 = usize::BITS.div_ceil(RADIX_BITS);

/// Which of a node's mark words an operation addresses. The mechanism stores,
/// aggregates and scans both words; naming them (free mark, user mark, a tag
/// per consumer) is the container's choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mark(usize);

impl Mark {
    /// Mark words per node.
    pub const COUNT: usize = 2;
    /// The second mark word of a node.
    pub const ONE: Mark = Mark(1);
    /// The first mark word of a node.
    pub const ZERO: Mark = Mark(0);
}

/// One radix level: a fixed fanout of atomic slots plus the bookkeeping that
/// makes a lock-free descent and a mark scan possible.
///
/// `height` is immutable once the node is reachable: a reader that has stepped
/// onto a node must not see the level it is computing change under it (Linux
/// states the same rule for `xa_node::height` by only ever raising or lowering
/// the root).
///
/// Atomic storage permits shared *references*, not independent updates: the
/// container serializes each slot change together with its occupancy count and
/// mark refresh as one transaction under its own writer exclusion.
pub struct Node {
    height: u32,
    slots: [AtomicPtr<()>; FANOUT],
    occupied: AtomicUsize,
    marks: [AtomicU64; Mark::COUNT],
}

impl Node {
    /// A fresh leaf-shaped node: no slots occupied, no mark bit set. The
    /// container decides what its mark words start at, because a starting
    /// value is a statement about what the bits mean.
    pub const fn new() -> Self {
        Self {
            height: 0,
            slots: [const { AtomicPtr::new(core::ptr::null_mut()) }; FANOUT],
            occupied: AtomicUsize::new(0),
            marks: [const { AtomicU64::new(0) }; Mark::COUNT],
        }
    }

    /// This node's level (`1` is a leaf).
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Sets the level of an UNPUBLISHED node. Exclusive access is the whole
    /// point: only a node no reader can reach may have its height written,
    /// because a reader computes the slot shift from the height it read, so a
    /// published height change would silently retitle the whole subtree.
    pub fn set_height(&mut self, height: u32) {
        debug_assert!(
            (1..=MAX_HEIGHT).contains(&height),
            "radix level must be within the key width"
        );
        self.height = height;
    }

    /// True when this node's level can address `index` at all.
    pub fn covers(&self, index: usize) -> bool {
        self.height == MAX_HEIGHT || (index >> (self.height * RADIX_BITS)) == 0
    }

    /// Which slot of a node at `height` addresses `index` — the whole of the
    /// key-to-slot arithmetic, shared by the descent, the leaf write and the
    /// mark aggregation so no two paths can disagree about it.
    pub const fn slot_index_at(index: usize, height: u32) -> usize {
        (index >> ((height - 1) * RADIX_BITS)) & (FANOUT - 1)
    }

    /// This node's slot for `index`.
    pub fn slot_index(&self, index: usize) -> usize {
        Self::slot_index_at(index, self.height)
    }

    /// The slot cell addressing `index` in this node.
    pub fn slot(&self, index: usize) -> &AtomicPtr<()> {
        &self.slots[self.slot_index(index)]
    }

    /// Every slot cell, in slot order (a container that scans or audits the
    /// whole level needs them; the top level of a wide-key tree uses only the
    /// first `1 << (usize::BITS - shift)` of them, per `height`).
    pub fn slots(&self) -> &[AtomicPtr<()>; FANOUT] {
        &self.slots
    }

    /// How many slots are occupied.
    pub fn occupied(&self) -> usize {
        self.occupied.load(Ordering::Relaxed)
    }

    /// True when nothing is stored here (the condition that lets a prune take
    /// this level out of the tree).
    pub fn is_empty(&self) -> bool {
        self.occupied() == 0
    }

    /// Publish a payload or a lower node into an empty slot.
    ///
    /// The `Release` store is what makes the pointed-to object's prior
    /// initialization visible to a reader that reaches it through this slot.
    ///
    /// # Safety
    /// The caller holds this tree's writer exclusion (or owns the node
    /// exclusively), the slot is empty, and `value` is a pointer the container
    /// will keep valid for as long as the slot can be reached.
    pub unsafe fn insert_slot(&self, index: usize, value: *mut ()) {
        let slot = self.slot(index);
        debug_assert!(slot.load(Ordering::Relaxed).is_null());
        slot.store(value, Ordering::Release);
        self.occupied
            .store(self.occupied.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// Empty the slot addressing `index` and return what it held.
    ///
    /// # Safety
    /// The caller holds this tree's writer exclusion and the slot is occupied.
    pub unsafe fn remove_slot(&self, index: usize) -> *mut () {
        let slot = self.slot(index);
        let old = slot.swap(core::ptr::null_mut(), Ordering::AcqRel);
        debug_assert!(!old.is_null());
        self.occupied
            .store(self.occupied.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        old
    }

    /// Read one mark word.
    ///
    /// Mark updates ride no slot write, so the atomic order on the word itself
    /// is the only visibility channel: a lock-free reader pairs `Acquire` here
    /// with the writer's `Release` and cannot see a bit whose node data is
    /// still invisible.
    pub fn mask(&self, mark: Mark) -> u64 {
        self.marks[mark.0].load(Ordering::Acquire)
    }

    /// Replace one mark word.
    pub fn set_mask(&self, mark: Mark, bits: u64) {
        self.marks[mark.0].store(bits, Ordering::Release);
    }

    /// Which slots of this node are empty.
    ///
    /// # Safety
    /// The caller holds this tree's writer exclusion, or owns the node
    /// exclusively. The loads are `Relaxed`: occupancy is decided by the
    /// container's exclusion, not by a reader's view.
    pub unsafe fn empty_slot_mask(&self) -> u64 {
        let mut bits = 0u64;
        for (slot, cell) in self.slots.iter().enumerate() {
            if cell.load(Ordering::Relaxed).is_null() {
                bits |= 1u64 << slot;
            }
        }
        bits
    }

    /// Which slots address a lower node whose own `mark` word is non-empty.
    /// This is the aggregation step every mark refresh needs; whether an
    /// aggregated bit should be set (two-way) or merely survive (one-way) is a
    /// question about the mark's meaning, so the container decides it.
    ///
    /// `is_node` says which non-null slots address a lower node at all: a
    /// container that encodes something else in a slot pointer supplies that
    /// test, so this module never dereferences a pointer it was told is not a
    /// node. Skipping instead of dereferencing is deliberate — it keeps an
    /// encoding bug from turning into a wild read during a metadata refresh.
    ///
    /// # Safety
    /// The caller holds this tree's writer exclusion (or an RCU scope that
    /// protects the descent), and `is_node` returns true only for slots whose
    /// value addresses a live lower node whose header starts at that address
    /// (the embedding contract above).
    pub unsafe fn child_mask(&self, mark: Mark, mut is_node: impl FnMut(*mut ()) -> bool) -> u64 {
        let mut bits = 0u64;
        for (slot, cell) in self.slots.iter().enumerate() {
            let raw = cell.load(Ordering::Relaxed);
            if raw.is_null() || !is_node(raw) {
                continue;
            }
            // SAFETY: `is_node` certified this slot as a child, and the
            // caller's protection retains it; the embedding contract makes the
            // slot address a `Node`.
            let child = unsafe { &*raw.cast::<Node>() };
            if child.mask(mark) != 0 {
                bits |= 1u64 << slot;
            }
        }
        bits
    }
}

// `Send`/`Sync` are earned from these fields rather than asserted: adding a
// non-atomic field to the header must fail to build instead of silently sharing
// mutable state across CPUs.
const _: () = {
    const fn _earned_send_sync<T: Send + Sync>() {}
    _earned_send_sync::<Node>();
};

impl Default for Node {
    fn default() -> Self {
        Self::new()
    }
}

/// Tallest level needed to address `index` (Linux `xas_alloc`'s height
/// calculation: one level per `RADIX_BITS` key bits, minimum 1). Written as an
/// explicit floor rather than `max(1)` because a `const fn` may not call
/// `Ord::max` on this toolchain, and the mechanism tier keeps no feature gates.
pub const fn height_for(index: usize) -> u32 {
    let levels = (usize::BITS - index.leading_zeros()).div_ceil(RADIX_BITS);
    if levels == 0 { 1 } else { levels }
}

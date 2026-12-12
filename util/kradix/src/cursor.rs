// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Single-key descent over a [`Node`] tree: the mechanism that Linux calls
//! `struct xa_state` and the `xas_*` machine in `lib/xarray.c`.
//!
//! One cursor records one key's descent: the path from the root, where the walk
//! stopped, and the operations that follow from that stop (growth budget, growth,
//! leaf slot write, empty-spine pruning). Key-to-slot addressing lives in exactly
//! one place from here on, so no two traversals can disagree about it.
//!
//! What stays OUTSIDE this tier, on purpose:
//! - **mark semantics.** A refresh that decides *which* bits a level should
//!   carry is the container's rule, so the cursor supplies the spine
//!   ([`Cursor::spine`]) and the structural inputs ([`Node::empty_slot_mask`],
//!   [`Node::child_mask`]) and the container recomputes its own words.
//! - **allocation and reclamation.** Nodes come from a container closure
//!   ([`Cursor::grow`]'s `supply`) and detached nodes leave through the return
//!   value; what freeing one costs (immediately, or after a grace period) is
//!   never visible here.
//! - **whole-tree walks.** A container's auditor must not share the
//!   implementation's traversal, or it cannot falsify it.
//!
//! # Protection contract (every method here)
//!
//! The cursor forms shared references to tree nodes. Its caller must hold
//! whatever keeps them alive for the cursor's whole lifetime — the tree's writer
//! exclusion, an RCU read scope, or exclusive quiescent ownership. That is the
//! same contract the container's own entry points already state; the cursor adds
//! no protection of its own and cannot.

use core::{
    marker::PhantomData,
    sync::atomic::{AtomicPtr, Ordering},
};

use crate::node::{FANOUT, MAX_HEIGHT, Mark, Node, RADIX_BITS, height_for};

/// Where the descent of [`Cursor::walk`] stopped. The variants mirror
/// `xas_load`'s documented stop cases (absent, too-short tree, path gap, leaf
/// slot).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    /// The root slot is empty.
    NoRoot,
    /// A root exists but does not cover the key (a taller root is needed).
    /// Carries the live root's height.
    TooShort {
        /// Height of the root that exists.
        root_height: u32,
    },
    /// An inner node's slot toward the key is empty. Carries the height of
    /// the node above the gap.
    Gap {
        /// Height of the node whose slot toward the key is empty.
        above: u32,
    },
    /// The leaf slot for the key was reached (possibly empty).
    Leaf,
}

/// One recorded descent of one key.
pub struct Cursor<'a> {
    root: &'a AtomicPtr<Node>,
    index: usize,
    path: [*mut Node; MAX_HEIGHT as usize],
    depth: usize,
    stop: Stop,
    // The AtomicPtr borrow keeps the cursor's references tied to the tree.
    _marker: PhantomData<&'a AtomicPtr<Node>>,
}

impl<'a> Cursor<'a> {
    /// Descend toward `index`, recording the path and where the walk stopped.
    /// Reads only (Linux `xas_load`).
    ///
    /// # Safety
    /// Caller protection retains every traversed node for `'a`.
    pub unsafe fn walk(root: &'a AtomicPtr<Node>, index: usize) -> Self {
        let mut cursor = Self {
            root,
            index,
            path: [core::ptr::null_mut::<Node>(); MAX_HEIGHT as usize],
            depth: 0,
            stop: Stop::NoRoot,
            _marker: PhantomData,
        };
        let mut raw: *mut () = root.load(Ordering::Acquire).cast();
        if raw.is_null() {
            return cursor;
        }
        loop {
            // SAFETY: caller protection retains each reached node; only
            // shared references are ever formed from it.
            let node = unsafe { &*raw.cast::<Node>() };
            debug_assert!(
                cursor.depth < MAX_HEIGHT as usize,
                "descent longer than the radix bound"
            );
            if cursor.depth == 0 && !node.covers(index) {
                cursor.stop = Stop::TooShort {
                    root_height: node.height(),
                };
                return cursor;
            }
            if cursor.depth > 0 {
                // Path invariant: children are exactly one radix level
                // shorter than their parent. Height is immutable after
                // publication, so consulting the recorded parent is sound
                // even under a racing prune elsewhere (Linux's equivalent
                // XA_BUG_ONs run only in writer sections).
                // SAFETY: the parent was traversed by this same protected descent.
                let parent = unsafe { &*cursor.path[cursor.depth - 1] };
                debug_assert_eq!(
                    node.height(),
                    parent.height() - 1,
                    "child height must drop one level per descent"
                );
                // NOT asserted: re-reading the parent slot to reconfirm the
                // descended pointer. A concurrent, legal reader/writer
                // interleaving (prune of an emptied child between the two
                // loads) would panic on a correct descent — the spine's
                // slot-consistency is instead pinned writer-side by the
                // quiescent cursor tests.
            }
            cursor.path[cursor.depth] = node as *const Node as *mut Node;
            cursor.depth += 1;
            if node.height() == 1 {
                cursor.stop = Stop::Leaf;
                return cursor;
            }
            let child = node.slot(index).load(Ordering::Acquire);
            if child.is_null() {
                cursor.stop = Stop::Gap {
                    above: node.height(),
                };
                return cursor;
            }
            raw = child;
        }
    }

    /// Where the descent stopped.
    pub fn stop(&self) -> Stop {
        self.stop
    }

    /// The leaf slot for the key, if the walk reached a leaf.
    pub fn leaf_slot(&self) -> Option<&'a AtomicPtr<()>> {
        if self.stop != Stop::Leaf {
            return None;
        }
        // SAFETY: the recorded leaf is a traversed node of the same
        // protected descent.
        let leaf = unsafe { &*self.path[self.depth - 1] };
        Some(leaf.slot(self.index))
    }

    /// The recorded spine, root first, down to the stop. The container refreshes
    /// its own mark words over this range; after [`Cursor::prune_after_remove`]
    /// the spine is exactly the surviving prefix.
    pub fn spine(&self) -> &[*mut Node] {
        &self.path[..self.depth]
    }

    /// How many fresh nodes a publish at this key would take (the
    /// `xas_create` allocation budget). `None` means the key is occupied.
    pub fn growth_budget(&self) -> Option<usize> {
        let height = height_for(self.index);
        match self.stop {
            Stop::NoRoot => Some(height as usize),
            Stop::TooShort { root_height } => {
                debug_assert!(root_height < height, "covers() said too short");
                // H-R ancestors to outgrow the old root plus H-1 path nodes
                // below it (the old root becomes a leaf of the new shape).
                Some((height - root_height + height - 1) as usize)
            }
            Stop::Gap { above } => Some((above - 1) as usize),
            Stop::Leaf => match self.leaf_slot() {
                Some(slot) if slot.load(Ordering::Acquire).is_null() => Some(0),
                _ => None, // occupied
            },
        }
    }

    /// Grow the tree to cover the key and fill the missing path below the stop
    /// (Linux `xas_create` with `xas_alloc`), re-recording the spine so the
    /// cursor ends [`Stop::Leaf`]. Takes exactly [`Cursor::growth_budget`]
    /// nodes from `supply`.
    ///
    /// Returns the (possibly new) root pointer; the caller publishes it AFTER
    /// the leaf write, preserving the publish order that makes a reader which
    /// sees the root also see the stored entry.
    ///
    /// - `supply` yields one unpublished node at the requested height. Where a
    ///   node comes from and what it costs is the container's business; kradix
    ///   only ever learns the address.
    /// - `on_inner` runs once per newly created WRAPPER level, after the shorter
    ///   tree has been attached to it. A wrapper can sit beside the recorded
    ///   spine rather than on it (when the key selects a non-zero slot at that
    ///   height), so the container initializes its mark words here, while the
    ///   attached child's metadata is final, rather than hoping a later spine
    ///   pass reaches it.
    /// - `on_child` fires per newly attached inner child, at the same point the
    ///   pre-cursor `publish` invoked the test hook.
    ///
    /// # Safety
    /// Writer exclusion is held; `supply` can yield `growth_budget()` nodes; the
    /// cursor's walk predates no concurrent writer (the same guard spans walk,
    /// budget and this call).
    pub unsafe fn grow(
        &mut self,
        supply: &mut dyn FnMut(u32) -> *mut Node,
        on_inner: &mut dyn FnMut(&Node),
        on_child: &mut dyn FnMut(),
    ) -> *mut Node {
        // CG-044: the preconditions on `supply` are checked where they are
        // consumed, before the pointer is dereferenced or published: it must
        // yield real storage, and that storage must be at the height that was
        // asked for (a wrong height would make the published edge contradict the
        // level its parent just computed). The count is compared against
        // `growth_budget` at the end, so a supplier that yields too few or too
        // many nodes is caught too. What remains unverifiable here is that the
        // node is unpublished — no check short of the container's own ledger can
        // see that, which is why the safety clause states it as a precondition.
        let budget = self.growth_budget();
        let mut supplied = 0usize;
        let mut draw = |height: u32| -> *mut Node {
            supplied += 1;
            let raw = supply(height);
            debug_assert!(!raw.is_null(), "a supplier must yield real storage");
            // SAFETY: the caller's contract is that `supply` returns initialized
            // node storage; reading its height is the cheap check that it is the
            // node that was asked for.
            let yielded = unsafe { (*raw).height() };
            debug_assert_eq!(
                yielded, height,
                "a supplier must yield a node at the requested height"
            );
            raw
        };
        let mut root: *mut Node = self.root.load(Ordering::Acquire);
        let height = height_for(self.index);
        let mut current_height = if root.is_null() {
            0
        } else {
            // SAFETY: writers retain the live initialized root.
            unsafe { (*root).height() }
        };
        if current_height == 0 {
            root = draw(height);
            current_height = height;
        }
        while current_height < height {
            let parent = draw(current_height + 1);
            // SAFETY: parent is private, initialized storage handed over by the
            // container; nothing else can reach it yet.
            let parent_ref = unsafe { &*parent };
            // SAFETY: attaching the old root transfers its graph ownership to
            // slot 0 of this unpublished node (xas_create's wrap loop).
            unsafe { parent_ref.insert_slot(0, root.cast()) };
            // The wrapper's own mark words are the container's rule, and this is
            // the point where they can still be derived from the child that was
            // just attached.
            on_inner(parent_ref);
            root = parent;
            current_height += 1;
        }
        // Fill the gap downward and re-record the full spine.
        let mut raw: *mut () = root.cast();
        self.depth = 0;
        loop {
            // SAFETY: every traversed node is initialized and retained.
            let node = unsafe { &*raw.cast::<Node>() };
            self.path[self.depth] = node as *const Node as *mut Node;
            self.depth += 1;
            if node.height() == 1 {
                break;
            }
            let mut child = node.slot(self.index).load(Ordering::Acquire);
            if child.is_null() {
                child = draw(node.height() - 1).cast();
                // SAFETY: this node is on the spine being built under writer
                // exclusion, and the slot was just observed empty.
                unsafe { node.insert_slot(self.index, child) };
                on_child();
            }
            raw = child;
        }
        self.stop = Stop::Leaf;
        debug_assert_eq!(
            Some(supplied),
            budget,
            "a growth must draw exactly its budget from the supplier"
        );
        root
    }

    /// Write a payload into the empty leaf slot (Linux `xas_store` onto an
    /// empty leaf, `occupied` bookkeeping included).
    ///
    /// `stale_bit` names the mark field whose bit for this key must not survive
    /// onto the new occupant (Linux `xas_init_marks`: a stale hole bit would
    /// otherwise brand a freshly stored entry as already marked). Pass a field
    /// the container does not want cleared only when that is deliberate.
    ///
    /// # Safety
    /// Writer exclusion held; the cursor ends [`Stop::Leaf`] and the slot is
    /// empty.
    pub unsafe fn store(&mut self, entry: *mut (), stale_bit: Mark) {
        let leaf = self.leaf_leaf();
        // SAFETY: writer exclusion holds and the caller proved the slot empty.
        unsafe { leaf.insert_slot(self.index, entry) };
        let s = leaf.slot_index(self.index);
        if leaf.mask(stale_bit) & (1u64 << s) != 0 {
            // SAFETY: the cursor ends Leaf (store's contract) and the
            // caller's writer exclusion is exactly ours.
            unsafe { self.apply_bit(stale_bit, false) };
        }
    }

    /// Clear the occupied leaf slot and return the old entry (Linux
    /// `xas_store(NULL)`; the released entry's fate is the caller's).
    ///
    /// # Safety
    /// Writer exclusion held; the cursor ends [`Stop::Leaf`] and the slot is
    /// occupied.
    pub unsafe fn remove(&mut self) -> *mut () {
        let leaf = self.leaf_leaf();
        // SAFETY: writer exclusion holds and the caller proved the slot occupied.
        unsafe { leaf.remove_slot(self.index) }
    }

    /// Prune levels that the just-completed [`Cursor::remove`] emptied (Linux
    /// `xas_shrink`, reached from `xas_store(NULL)`). Detached nodes are handed
    /// back to the caller; the root slot is cleared when the tree emptied.
    ///
    /// `carry` names the mark field whose bits survive erasure as a hole bit on
    /// the parent slot (Linux `xas_collapse` keeps a pruned child's marks;
    /// a field the container recomputes from occupancy needs no carry).
    ///
    /// Returns the detached array (index = level). The cursor's spine shrinks to
    /// the surviving prefix, so [`Cursor::spine`] afterwards is exactly the
    /// refresh range that remains.
    ///
    /// # Safety
    /// Writer exclusion held and the cursor ends [`Stop::Leaf`]; call after
    /// [`Cursor::remove`] so the emptiness the loop observes is current.
    pub unsafe fn prune_after_remove(&mut self, carry: Mark) -> [*mut Node; MAX_HEIGHT as usize] {
        debug_assert_eq!(
            self.stop,
            Stop::Leaf,
            "prune requires a completed leaf descent"
        );
        let mut detached = [core::ptr::null_mut(); MAX_HEIGHT as usize];
        let mut depth = self.depth;
        let mut level = depth;
        while level > 0 {
            level -= 1;
            // SAFETY: writer exclusion retains all nodes saved in the path.
            let node = unsafe { &*self.path[level] };
            if !node.is_empty() {
                break;
            }
            if level == 0 {
                self.root.store(core::ptr::null_mut(), Ordering::Release);
            } else {
                // SAFETY: the parent remains live and owns this child until
                // the following removal (xas_shrink unlinks bottom-up).
                let parent = unsafe { &*self.path[level - 1] };
                // xas_collapse form: a pruned child's carried marks survive on
                // the parent slot as a hole bit — the marked walk stops there,
                // and a fresh insert clears it (no inheritance).
                if node.mask(carry) != 0 {
                    let ps = parent.slot_index(self.index);
                    parent.set_mask(carry, parent.mask(carry) | (1u64 << ps));
                }
                // SAFETY: writer exclusion holds and the child is empty by the
                // test above, so its slot toward this key is occupied.
                unsafe { parent.remove_slot(self.index) };
            }
            detached[level] = self.path[level];
            depth = level;
        }
        self.depth = depth;
        detached
    }

    /// A hole subtree that straddles `from` yields `from` itself; one entirely
    /// above it yields its start.
    fn hole_candidate(subtree_start: usize, from: usize, height: u32) -> usize {
        let straddles = from >= subtree_start
            && from.wrapping_sub(subtree_start) < 1usize << ((height - 1) * RADIX_BITS);
        if straddles { from } else { subtree_start }
    }

    /// First index in `[from, max]` whose subtree can yield an index (the
    /// `xas_find_marked` shape on a mark the container uses for free space,
    /// which Linux `__xa_alloc` runs): an empty leaf slot, a directly-buildable
    /// gap subtree, or an index beyond the root's coverage all qualify; full
    /// subtrees are skipped through the aggregated bits (tree-path pruning,
    /// never a numeric scan).
    ///
    /// # Safety
    /// Caller protection retains every traversed node for the walk: either
    /// writer exclusion or a live RCU read scope. The mark bits are only
    /// WRITTEN under writer exclusion, so a read-scope caller gets a
    /// point-in-time candidate, never a torn one (Acquire/Release on the mark
    /// words and slot links) — occupancy must be revalidated before use,
    /// exactly as Linux `xa_find` callers revalidate after the walk.
    pub unsafe fn find_allocatable(
        root: &AtomicPtr<Node>,
        from: usize,
        max: usize,
        free: Mark,
    ) -> Option<usize> {
        if from > max {
            {
                return None;
            }
        }
        let raw = root.load(Ordering::Acquire);
        if raw.is_null() {
            {
                return Some(from);
            }
        }
        // SAFETY: caller protection — writer exclusion OR the live RCU
        // read scope any read-side wrapper provides — retains the live root.
        let top = unsafe { &*raw };
        let root_end = Self::subtree_end(top);
        let full_cover = top.height() * RADIX_BITS >= usize::BITS;
        if !full_cover && from >= root_end {
            // Past the current root: growing a taller root builds here.
            // A full-height root's end saturates at usize::MAX, so skipping
            // this shortcut for it keeps its LAST index honest.
            {
                return Some(from);
            }
        }
        // Seed the `from` spine; each frame scans from `from`'s slot at that
        // level, later frames restart at 0 once the spine's slot is spent.
        let mut path = [core::ptr::null_mut::<Node>(); MAX_HEIGHT as usize];
        let mut start = [0usize; MAX_HEIGHT as usize];
        let mut next = [0u32; MAX_HEIGHT as usize];
        // SAFETY: caller protection (writer exclusion or the live RCU read
        // scope of the read-side entry, e.g. find_empty) retained the root.
        let Ok(mut depth) =
            (unsafe { Self::seed_spine(top, from, &mut path, &mut start, &mut next) })
        else {
            // The `from` spine breaks at an empty slot: `from` itself is
            // buildable (its whole subtree is free).
            {
                return Some(from);
            }
        };
        // Scan forward from the spine.
        'scan: loop {
            // SAFETY: every frame was recorded under the caller's protection
            // (writer exclusion or the live RCU read scope).
            let node = unsafe { &*path[depth] };
            let height = node.height();
            let shift = if height > 1 {
                (height - 1) * RADIX_BITS
            } else {
                0
            };
            let slots = if height == MAX_HEIGHT {
                1usize << (usize::BITS - shift)
            } else {
                FANOUT
            };
            let bits = node.mask(free);
            while (next[depth] as usize) < slots {
                let s = next[depth] as usize;
                next[depth] += 1;
                if bits & (1u64 << s) == 0 {
                    // Occupied-without-freedom (or pruned by invariant):
                    // nothing inside can yield an index.
                    continue;
                }
                let subtree_start = start[depth] | (s << shift);
                if subtree_start > max {
                    {
                        return None;
                    }
                }
                if height == 1 {
                    // An empty leaf slot: `subtree_start` IS the index.
                    {
                        return Some(subtree_start.max(from));
                    }
                }
                let child_raw = node.slots()[s].load(Ordering::Acquire);
                if child_raw.is_null() {
                    // Directly buildable gap. On the `from` spine the first
                    // such frame contains `from`; elsewhere the subtree is
                    // above it.
                    let cand = Self::hole_candidate(subtree_start, from, height);
                    {
                        return (cand <= max).then_some(cand);
                    }
                }
                depth += 1;
                path[depth] = child_raw.cast::<Node>();
                start[depth] = subtree_start;
                // SAFETY: caller protection — writer exclusion or the live
                // RCU read scope, per this walk's contract — retains the child.
                let child = unsafe { &*child_raw.cast::<Node>() };
                next[depth] = if from >= subtree_start
                    && from.wrapping_sub(subtree_start) < Self::subtree_end(child)
                {
                    (((from >> ((child.height() - 1) * RADIX_BITS)) & (FANOUT - 1)) as u32).min(
                        if child.height() == MAX_HEIGHT {
                            (1usize << (usize::BITS - (child.height() - 1) * RADIX_BITS)) as u32 - 1
                        } else {
                            63
                        },
                    )
                } else {
                    0
                };
                continue 'scan;
            }
            if depth == 0 {
                break 'scan;
            }
            depth -= 1;
        }
        // Nothing free inside coverage: the first past-root index would
        // build through a taller root — but a full-height root HAS no past
        // index (end saturates inside every window).
        (!full_cover && root_end <= max).then_some(root_end)
    }

    /// Set this key's slot bit in `mark` and re-aggregate the spine (Linux
    /// `xas_set_mark` shape): a leaf bit becomes the parent's bit for this slot
    /// iff the child carries any bit, up the spine.
    ///
    /// # Safety
    /// Writer exclusion is held and the cursor ends [`Stop::Leaf`].
    pub unsafe fn set_marked(&self, mark: Mark) {
        // SAFETY: the caller's writer exclusion is exactly ours.
        unsafe { self.apply_bit(mark, true) };
    }

    /// Clear this key's bit in `mark` and re-aggregate (Linux `xas_clear_mark`).
    ///
    /// # Safety
    /// Writer exclusion is held and the cursor ends [`Stop::Leaf`].
    pub unsafe fn clear_marked(&self, mark: Mark) {
        // SAFETY: the caller's writer exclusion is exactly ours.
        unsafe { self.apply_bit(mark, false) };
    }

    /// True when this key's OCCUPIED slot carries `mark` (Linux `xa_get_mark`
    /// is entry-bound: a surviving hole bit reads false — existence remains the
    /// slot pointer's authority).
    ///
    /// # Safety
    /// Caller protection retains the traversed nodes.
    pub unsafe fn is_marked(&self, mark: Mark) -> bool {
        if self.stop != Stop::Leaf {
            return false;
        }
        // SAFETY: the recorded leaf belongs to this protected descent.
        let leaf = unsafe { &*self.path[self.depth - 1] };
        if leaf.slot(self.index).load(Ordering::Acquire).is_null() {
            return false;
        }
        leaf.mask(mark) & (1u64 << leaf.slot_index(self.index)) != 0
    }

    /// Write one leaf bit in `mark`, then rebuild every parent's aggregate bit
    /// along the spine bottom-up.
    ///
    /// # Safety
    /// Writer exclusion is held and the cursor ends [`Stop::Leaf`].
    unsafe fn apply_bit(&self, mark: Mark, set: bool) {
        debug_assert_eq!(self.stop, Stop::Leaf);
        // SAFETY: writer exclusion retains the spine.
        let leaf = unsafe { &*self.path[self.depth - 1] };
        let s = leaf.slot_index(self.index);
        leaf.set_mask(
            mark,
            if set {
                leaf.mask(mark) | (1u64 << s)
            } else {
                leaf.mask(mark) & !(1u64 << s)
            },
        );
        let mut child = leaf;
        let mut level = self.depth;
        while level > 1 {
            level -= 1;
            // SAFETY: writer exclusion retains spine nodes.
            let parent = unsafe { &*self.path[level - 1] };
            let ps = parent.slot_index(self.index);
            let bit = if child.mask(mark) != 0 { 1u64 << ps } else { 0 };
            parent.set_mask(mark, (parent.mask(mark) & !(1u64 << ps)) | bit);
            child = parent;
        }
    }

    /// First index carrying a bit of `mark` in `[from, max]` (the marked-slot
    /// walk of Linux `xas_find_marked`, single mark). A hit may address an EMPTY
    /// slot: bits survive erasure (a marked hole, found by the walk exactly
    /// like `xas_collapse` retains pruned marks), and an entry-bound read of the
    /// bit stays the container's business — the slot pointer remains the
    /// existence authority.
    ///
    /// Ordering: writers publish node contents and mark words with Release under
    /// writer exclusion; this walk Acquire-loads the root, each child slot and
    /// each mark word, so an observed non-null pointer or set bit corresponds to
    /// fully initialized node data. The result is a point-in-time candidate: a
    /// concurrent writer may fill it first, so callers revalidate occupancy
    /// before use (Linux `xa_find` callers do the same).
    ///
    /// # Safety
    /// Caller protection retains the traversed nodes.
    pub unsafe fn find_marked(
        root: &AtomicPtr<Node>,
        from: usize,
        max: usize,
        mark: Mark,
    ) -> Option<usize> {
        let raw = root.load(Ordering::Acquire);
        if raw.is_null() || from > max {
            return None;
        }
        // SAFETY: caller protection retains the root.
        let top = unsafe { &*raw };
        if !top.covers(from) && !top.covers(max) {
            // Both window ends sit above every index the tree can reach.
            // Marks exist only within coverage; without this, a height-1
            // root aliases `from` into its own slot range and answers an
            // index BELOW from.
            return None;
        }
        let mut path = [core::ptr::null_mut::<Node>(); MAX_HEIGHT as usize];
        let mut start = [0usize; MAX_HEIGHT as usize];
        let mut next = [0u32; MAX_HEIGHT as usize];
        // SAFETY: caller protection retains the spine.
        let mut depth =
            match unsafe { Self::seed_spine(top, from, &mut path, &mut start, &mut next) } {
                Ok(level) => level,
                Err(level) => {
                    // The spine broke at an empty slot. If that slot carries a
                    // collapse-retained hole bit, `from` lies inside marked ground
                    // and IS the window's first candidate (the same clamp the scan
                    // branch applies). Otherwise the hole's subtree holds no marks:
                    // resume one slot past it (xas_find_marked's sibling advance).
                    // SAFETY: caller protection retains the recorded ancestor.
                    let node = unsafe { &*path[level] };
                    if node.mask(mark) & (1u64 << node.slot_index(from)) != 0 {
                        return Some(from);
                    }
                    next[level] += 1;
                    level
                }
            };
        'scan: loop {
            // SAFETY: frames recorded from protected nodes.
            let node = unsafe { &*path[depth] };
            let height = node.height();
            let shift = if height > 1 {
                (height - 1) * RADIX_BITS
            } else {
                0
            };
            let slots = if height == MAX_HEIGHT {
                1usize << (usize::BITS - shift)
            } else {
                FANOUT
            };
            let bits = node.mask(mark);
            while (next[depth] as usize) < slots {
                let s = next[depth] as usize;
                next[depth] += 1;
                if bits & (1u64 << s) == 0 {
                    continue;
                }
                let subtree_start = start[depth] | (s << shift);
                if subtree_start > max {
                    return None;
                }
                if height == 1 {
                    return Some(subtree_start);
                }
                let child_raw = node.slots()[s].load(Ordering::Acquire);
                if child_raw.is_null() {
                    // Collapse-retained hole bit (Linux xas_collapse keeps a
                    // pruned child's marks on the parent slot): the whole
                    // subtree is findable marked ground — stop at its start.
                    // The `.max(from)` clamp is defensive: every scanned slot
                    // starts at/after `from`'s own slot, so today it is an
                    // identity; it stays as the guard that keeps a below-from
                    // answer structurally impossible.
                    return Some(subtree_start.max(from));
                }
                // SAFETY: a set inner bit aggregates a live child or a
                // collapsed hole handled above.
                let child = unsafe { &*child_raw.cast::<Node>() };
                depth += 1;
                path[depth] = child as *const Node as *mut Node;
                start[depth] = subtree_start;
                next[depth] = if from >= subtree_start
                    && from.wrapping_sub(subtree_start) < Self::subtree_end(child)
                {
                    (((from >> ((child.height() - 1) * RADIX_BITS)) & (FANOUT - 1)) as u32).min(
                        if child.height() == MAX_HEIGHT {
                            (1usize << (usize::BITS - (child.height() - 1) * RADIX_BITS)) as u32 - 1
                        } else {
                            63
                        },
                    )
                } else {
                    0
                };
                continue 'scan;
            }
            if depth == 0 {
                break 'scan;
            }
            depth -= 1;
        }
        None
    }

    /// Record the `from` spine into the frames, stopping at the leaf.
    /// `Ok(leaf level)` when the spine reaches a leaf, `Err(ancestor level)`
    /// where a slot broke — the frames up to and including that ancestor stay
    /// recorded so a marked scan can resume with the ancestor's LATER siblings
    /// (Linux `xas_find_marked` does not abort the whole window on a hole).
    ///
    /// # Safety
    /// Caller protection retains every traversed node.
    unsafe fn seed_spine(
        top: &Node,
        from: usize,
        path: &mut [*mut Node; MAX_HEIGHT as usize],
        start: &mut [usize; MAX_HEIGHT as usize],
        next: &mut [u32; MAX_HEIGHT as usize],
    ) -> Result<usize, usize> {
        let mut depth = 0usize;
        path[0] = top as *const Node as *mut Node;
        let mut node = top;
        loop {
            // Every frame — the leaf included — starts its scan at `from`'s
            // own slot; earlier slots of the spine leaf are below the range.
            next[depth] = node.slot_index(from) as u32;
            if node.height() == 1 {
                return Ok(depth);
            }
            let s = node.slot_index(from);
            let child_raw = node.slots()[s].load(Ordering::Acquire);
            if child_raw.is_null() {
                return Err(depth);
            }
            // SAFETY: caller protection retains published children.
            let child_ref = unsafe { &*child_raw.cast::<Node>() };
            depth += 1;
            path[depth] = child_ref as *const Node as *mut Node;
            start[depth] = from & !(Self::subtree_end(child_ref).wrapping_sub(1));
            node = child_ref;
        }
    }

    /// Coverage width of a node's subtree (`usize::MAX` saturates at the top
    /// level: a full-height root covers the whole key space).
    fn subtree_end(node: &Node) -> usize {
        let bits = node.height() as usize * RADIX_BITS as usize;
        if bits >= usize::BITS as usize {
            usize::MAX
        } else {
            1usize << bits
        }
    }

    /// Shared view of the recorded leaf (cursor ends [`Stop::Leaf`]).
    fn leaf_leaf(&self) -> &Node {
        debug_assert_eq!(self.stop, Stop::Leaf);
        // SAFETY: the recorded leaf comes from the same protected descent.
        unsafe { &*self.path[self.depth - 1] }
    }
}

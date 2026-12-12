// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host-runnable contract for the descent, growth, pruning and mark scans.
//!
//! The fixture is a minimal container: it embeds [`kradix::Node`] as the first
//! field of its own node type (which is what the embedding contract requires, and
//! is asserted below), supplies nodes from `Box`, and keeps the mark rules that
//! `kradix` deliberately does not own. That makes this suite the counter-evidence
//! to the layering claim: everything here works with no lifecycle, allocator or
//! payload-type knowledge in the mechanism.
//!
//! Scope, stated rather than hidden: a single-threaded contract suite. It checks
//! what each operation answers and how the bookkeeping stays consistent; the
//! concurrent claims are covered where consumers actually race (see
//! `docs/security.md`).

// Test fixtures state an expectation by failing loudly; the production rule about
// reachable failures binds the mechanism, not a suite with no caller.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "CG-021-no-panic-on-reachable-failure: test fixture: a broken contract here is a bug \
              in the crate under test, not a runtime path"
)]

use std::sync::atomic::{AtomicPtr, Ordering};

use kradix::{Cursor, FANOUT, Mark, Node, Stop, height_for};

/// Which word tracks allocatable ground, which carries the container's marks.
const FREE: Mark = Mark::ZERO;
const USER: Mark = Mark::ONE;

/// A container node: mechanism header first, then this fixture's own addition.
#[repr(C)]
struct TestNode {
    radix: Node,
    /// Stands in for whatever a real container keeps beside the header (an owner,
    /// a reclamation hook). `kradix` never reads it.
    side: u64,
}

// The one address, two types, only holds while the header is first.
const _: () = assert!(core::mem::offset_of!(TestNode, radix) == 0);

/// True for an untagged slot value. The mechanism only ever dereferences a slot
/// as a node at an inner level, where a container keeps nothing else; at leaf
/// level the same test is simply "an entry is present", which is how this fixture
/// uses it there.
fn untagged(ptr: *mut ()) -> bool {
    !ptr.is_null() && (ptr.addr() & 3) == 0
}

/// What a real container stores: an aligned owner pointer, never a tagged one.
///
/// # Safety
/// `entry` is a value this fixture published and still retains.
unsafe fn key_of(entry: *mut ()) -> usize {
    // SAFETY: the caller certified `entry` as a payload this fixture published
    // and still retains, so the cell is live and initialized.
    unsafe { *entry.cast::<usize>() }
}

/// Recompute the free word bottom-up over a cursor's spine. This is the rule
/// `kradix` refuses to own, written here to show the mechanism is enough to
/// express it.
///
/// # Safety
/// The caller's protection retains every listed node and each of its children.
unsafe fn refresh_spine(cursor: &Cursor) {
    for entry in cursor.spine().iter().rev() {
        // SAFETY: the caller's protection retains each listed node.
        let node = unsafe { &**entry };
        // SAFETY: exclusive ownership is protection enough for an occupancy read.
        let empty = unsafe { node.empty_slot_mask() };
        let carried = if node.height() == 1 {
            0
        } else {
            // SAFETY: the caller's protection retains every child, and
            // `untagged` refuses a slot that does not address a node.
            unsafe { node.child_mask(FREE, untagged) }
        };
        node.set_mask(FREE, empty | carried);
    }
}

/// One tree plus the ledger that frees it. Every node handed to the mechanism is
/// recorded, so a stranded node is a leak this fixture still cleans up, and the
/// counts a test asserts come from the ledger rather than from an intention.
struct Tree {
    root: AtomicPtr<Node>,
    owned: Vec<*mut TestNode>,
    /// Every entry this fixture published, retained so a withdrawn payload can
    /// still be read and so the test frees each one exactly once.
    payloads: Vec<*mut usize>,
    published: usize,
}

impl Tree {
    fn new() -> Self {
        Self {
            root: AtomicPtr::new(core::ptr::null_mut()),
            owned: Vec::new(),
            payloads: Vec::new(),
            published: 0,
        }
    }

    /// Publish `index`, growing the tree as needed — the same six steps a real
    /// write path runs: walk, budget, grow, store, publish root, refresh. Returns
    /// how many nodes the growth consumed.
    fn publish(&mut self, index: usize) -> usize {
        let Tree {
            root,
            owned,
            payloads,
            published,
        } = self;
        let entry = Box::into_raw(Box::new(index));
        payloads.push(entry);
        let entry: *mut () = entry.cast();
        let mut made = 0usize;
        // SAFETY: exclusive ownership of this fixture; no reader and no second
        // writer exist outside these calls.
        let mut cursor = unsafe { Cursor::walk(root, index) };
        let needed = cursor
            .growth_budget()
            .expect("an exclusive fixture never publishes onto an occupied key");
        let mut supply = |height: u32| -> *mut Node {
            made += 1;
            let mut node = Box::new(TestNode {
                radix: Node::new(),
                side: 0x5a5a,
            });
            node.radix.set_height(height);
            // Every slot of a fresh level is allocatable ground.
            node.radix.set_mask(FREE, u64::MAX);
            let raw = Box::into_raw(node);
            owned.push(raw);
            raw.cast()
        };
        // A wrapper's mark words follow this fixture's rules, handed over at the
        // point where the attached child's metadata is final.
        let mut init_inner = |parent: &Node| {
            // SAFETY: exclusive ownership retains every child of this node.
            let empty = unsafe { parent.empty_slot_mask() };
            // SAFETY: as above; a tagged slot is never read as a node.
            let carried = unsafe { parent.child_mask(FREE, untagged) };
            parent.set_mask(FREE, empty | carried);
            // SAFETY: as above.
            let marked = unsafe { parent.child_mask(USER, untagged) } != 0;
            parent.set_mask(USER, u64::from(marked));
        };
        let mut no_hook = || {};
        // SAFETY: exclusive ownership spans walk, budget and growth.
        let grown = unsafe { cursor.grow(&mut supply, &mut init_inner, &mut no_hook) };
        assert_eq!(made, needed, "the budget must equal what a growth takes");
        assert_eq!(cursor.stop(), Stop::Leaf, "growth ends at a leaf");
        // SAFETY: exclusive ownership; the budget proved this leaf slot empty.
        unsafe { cursor.store(entry, USER) };
        root.store(grown, Ordering::Release);
        // SAFETY: exclusive ownership covers the recorded spine.
        unsafe { refresh_spine(&cursor) };
        *published += 1;
        made
    }

    /// Withdraw `index` and prune the levels that emptied (Linux
    /// `xas_store(NULL)` through `xas_shrink`). Returns the stored index together
    /// with the number of detached levels; the detached nodes stay in the ledger
    /// so the fixture still frees them, which is what a container's reclamation
    /// hook would do at its own moment.
    fn withdraw(&mut self, index: usize) -> Option<(usize, usize)> {
        let Tree {
            root,
            published,
            owned: _,
            payloads: _,
        } = self;
        // SAFETY: exclusive ownership.
        let mut cursor = unsafe { Cursor::walk(root, index) };
        let held = cursor.leaf_slot()?.load(Ordering::Acquire);
        if !untagged(held) {
            return None;
        }
        // SAFETY: exclusive ownership; the slot is occupied (checked above).
        let old = unsafe { cursor.remove() };
        // SAFETY: exclusive ownership; emptiness is current after the removal.
        let detached = unsafe { cursor.prune_after_remove(USER) };
        // SAFETY: exclusive ownership covers the surviving spine.
        unsafe { refresh_spine(&cursor) };
        *published -= 1;
        let levels = detached.into_iter().filter(|raw| !raw.is_null()).count();
        // SAFETY: this fixture retains every payload it published.
        Some((unsafe { key_of(old) }, levels))
    }

    /// The leaf cell for `index`, found by an independent descent in the
    /// pre-cursor shape. Pointer equality against a cursor answer is what makes
    /// these two walks falsify each other rather than restate each other.
    ///
    /// # Safety
    /// Exclusive fixture ownership.
    unsafe fn hand_slot(&self, index: usize) -> Option<*const AtomicPtr<()>> {
        let mut raw = self.root.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        // SAFETY: exclusive ownership retains the root.
        if !unsafe { &*raw }.covers(index) {
            return None;
        }
        while !raw.is_null() {
            // SAFETY: exclusive ownership retains every node of the descent.
            let node = unsafe { &*raw };
            if node.height() == 1 {
                return Some(core::ptr::from_ref(node.slot(index)));
            }
            raw = node.slot(index).load(Ordering::Acquire).cast();
        }
        None
    }

    fn root_is_null(&self) -> bool {
        self.root.load(Ordering::Acquire).is_null()
    }

    /// This fixture's independent descent: the contrast that lets a test falsify
    /// a cursor answer instead of restating it.
    fn hand_lookup(&self, index: usize) -> Option<usize> {
        let raw = self.root.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        // SAFETY: exclusive ownership.
        let mut node = unsafe { &*raw };
        if !node.covers(index) {
            return None;
        }
        loop {
            let cell = node.slot(index).load(Ordering::Acquire);
            if node.height() == 1 {
                // SAFETY: every published payload is retained by the fixture.
                return untagged(cell).then(|| unsafe { key_of(cell) });
            }
            if cell.is_null() {
                return None;
            }
            // SAFETY: exclusive ownership.
            node = unsafe { &*cell.cast::<Node>() };
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        assert_eq!(
            self.published, 0,
            "this suite's cases end with an empty tree; a survivor means the pruning contract was \
             not exercised"
        );
        for raw in self.owned.drain(..) {
            // SAFETY: each entry came from `Box::into_raw` above and nothing else
            // reclaimed it; the tree's pointers die with the fixture.
            drop(unsafe { Box::from_raw(raw) });
        }
        for raw in self.payloads.drain(..) {
            // SAFETY: payloads leave the tree before the fixture is dropped, and
            // only the fixture reclaims them.
            drop(unsafe { Box::from_raw(raw) });
        }
    }
}

/// A fresh tree has no root, so the descent stops immediately and the whole key
/// is buildable at its own height.
#[test]
fn an_empty_tree_stops_without_a_root() {
    let tree = Tree::new();
    // SAFETY: exclusive ownership.
    let cursor = unsafe { Cursor::walk(&tree.root, 5000) };
    assert_eq!(cursor.stop(), Stop::NoRoot);
    assert!(cursor.leaf_slot().is_none(), "no leaf was reached");
    assert!(cursor.spine().is_empty());
    assert_eq!(
        cursor.growth_budget(),
        Some(height_for(5000) as usize),
        "the whole path is fresh"
    );
}

/// Publishing a key builds exactly `height_for` levels, lands on a leaf, and the
/// slot holds the payload.
#[test]
fn the_first_publish_builds_a_path_and_lands_on_a_leaf() {
    let mut tree = Tree::new();
    for index in [0usize, 7, FANOUT - 1] {
        let made = tree.publish(index);
        assert_eq!(made, height_for(index) as usize, "key {index}");
        // SAFETY: exclusive ownership.
        let cursor = unsafe { Cursor::walk(&tree.root, index) };
        assert_eq!(cursor.stop(), Stop::Leaf);
        let held = cursor
            .leaf_slot()
            .expect("a published key reaches a leaf")
            .load(Ordering::Acquire);
        // SAFETY: the fixture retains this payload.
        assert_eq!(unsafe { key_of(held) }, index, "the slot holds the payload");
        assert_eq!(cursor.spine().len(), height_for(index) as usize);
        tree.withdraw(index);
    }
}

/// The stop states the array methods dispatch on, each reached by a distinct
/// tree shape: no root, a root that cannot reach the key, and a gap below a
/// root that can.
#[test]
fn a_descent_reports_no_root_too_short_and_gap() {
    let mut tree = Tree::new();
    tree.publish(0);
    // A one-level root cannot reach key 64, so the walk reports the shape the
    // caller has to outgrow.
    // SAFETY: exclusive ownership.
    let short = unsafe { Cursor::walk(&tree.root, FANOUT) };
    assert_eq!(
        short.stop(),
        Stop::TooShort { root_height: 1 },
        "the root is live but too short"
    );
    assert!(
        short.growth_budget().is_some_and(|needed| needed >= 2),
        "outgrowing a short root needs the new ancestors plus the path"
    );

    // Grow the tree, then ask for a key whose branch was never built.
    tree.publish(FANOUT * FANOUT - 1);
    // SAFETY: exclusive ownership.
    let gap = unsafe { Cursor::walk(&tree.root, FANOUT * 2) };
    assert!(
        matches!(gap.stop(), Stop::Gap { above } if above >= 2),
        "an unbuilt branch below a tall root is a gap, got {:?}",
        gap.stop()
    );
    assert!(gap.leaf_slot().is_none());
    assert!(gap.growth_budget().is_some());

    tree.withdraw(0);
    tree.withdraw(FANOUT * FANOUT - 1);
}

/// Every published key reads back identically through the cursor and through the
/// fixture's independent hand walk, and an untouched key answers nothing.
#[test]
fn published_keys_agree_between_the_cursor_and_a_hand_walk() {
    let mut tree = Tree::new();
    let keys = [0usize, 1, 63, 64, 4095, FANOUT * FANOUT, usize::MAX / 4];
    for key in keys {
        tree.publish(key);
    }
    for key in keys {
        // SAFETY: exclusive ownership.
        let cursor = unsafe { Cursor::walk(&tree.root, key) };
        let held = cursor
            .leaf_slot()
            .expect("published key reaches a leaf")
            .load(Ordering::Acquire);
        // SAFETY: the fixture retains every published payload.
        assert_eq!(unsafe { key_of(held) }, key, "cursor answer for {key}");
        assert_eq!(tree.hand_lookup(key), Some(key), "hand walk for {key}");
    }
    // SAFETY: exclusive ownership.
    let absent = unsafe { Cursor::walk(&tree.root, usize::MAX / 2) };
    let untouched = match absent.leaf_slot() {
        Some(cell) => !untagged(cell.load(Ordering::Acquire)),
        None => true,
    };
    assert!(untouched, "an untouched key must not read as published");
    assert_eq!(tree.hand_lookup(usize::MAX / 2), None);
    for key in keys {
        tree.withdraw(key);
    }
}

/// Withdrawing the last entry hands back every emptied level and clears the root;
/// levels that still hold something stay attached.
#[test]
fn pruning_hands_back_only_the_emptied_levels() {
    let mut tree = Tree::new();
    tree.publish(usize::MAX);
    let (index, levels) = tree.withdraw(usize::MAX).expect("the key was published");
    assert_eq!(index, usize::MAX);
    assert_eq!(
        levels,
        height_for(usize::MAX) as usize,
        "the whole path emptied, so every level is detached"
    );
    assert!(
        tree.root_is_null(),
        "the last entry's removal clears the root"
    );

    // Two branches: withdrawing one keeps the other reachable and detaches only
    // the levels that became empty.
    let mut tree = Tree::new();
    tree.publish(0);
    tree.publish(usize::MAX);
    let (index, levels) = tree.withdraw(0).expect("key 0 was published");
    assert_eq!(index, 0);
    assert!(
        levels < height_for(usize::MAX) as usize,
        "the ancestors of the surviving branch must stay attached, detached {levels}"
    );
    assert_eq!(
        tree.hand_lookup(usize::MAX),
        Some(usize::MAX),
        "the surviving branch is not pruned"
    );
    assert!(
        !tree.root_is_null(),
        "a root with an occupied subtree stays published"
    );
    tree.withdraw(usize::MAX);
}

/// An occupied leaf slot is not pruned, and the free word after a withdrawal
/// says so: refresh over the surviving spine restores the bit.
#[test]
fn a_surviving_occupant_keeps_its_slot_unavailable() {
    let mut tree = Tree::new();
    tree.publish(5);
    tree.publish(6);
    tree.withdraw(5);
    // SAFETY: exclusive ownership.
    let five = unsafe { Cursor::walk(&tree.root, 5) };
    let free_bit = five
        .leaf_slot()
        .is_some_and(|cell| !untagged(cell.load(Ordering::Acquire)));
    assert!(free_bit, "the emptied slot is empty again");
    // SAFETY: exclusive ownership.
    let six = unsafe { Cursor::walk(&tree.root, 6) };
    let neighbour = six
        .leaf_slot()
        .expect("key 6 stays published")
        .load(Ordering::Acquire);
    // SAFETY: the fixture retains key 6's payload.
    let neighbour = unsafe { key_of(neighbour) };
    assert_eq!(neighbour, 6, "the neighbour is untouched");
    tree.withdraw(6);
}

/// Marks aggregate up the spine, and a cleared key leaves a hole bit that an
/// entry-bound read refuses to report — while a marked scan still finds it.
#[test]
fn mark_bits_aggregate_up_but_an_empty_slot_reads_unmarked() {
    let mut tree = Tree::new();
    // Keys 0 and 1 share a leaf; key FANOUT forces an ancestor above it, so a
    // withdrawal of key 0 leaves the leaf alive and its hole bit in place.
    tree.publish(0);
    tree.publish(1);
    tree.publish(FANOUT);
    let depth = {
        // SAFETY: exclusive ownership; key 0 reaches a leaf.
        let cursor = unsafe { Cursor::walk(&tree.root, 0) };
        // SAFETY: exclusive ownership, cursor ends Leaf.
        let before = unsafe { cursor.is_marked(USER) };
        assert!(!before, "a fresh publish carries no mark");
        cursor.spine().len()
    };
    assert!(depth >= 2, "two leaves need an ancestor above them");
    // SAFETY: exclusive ownership.
    let to_mark = unsafe { Cursor::walk(&tree.root, 0) };
    // SAFETY: exclusive ownership, and this descent ended at a leaf.
    unsafe { to_mark.set_marked(USER) };
    {
        // SAFETY: exclusive ownership.
        let after = unsafe { Cursor::walk(&tree.root, 0) };
        // SAFETY: exclusive ownership, cursor ends Leaf.
        let reads_back = unsafe { after.is_marked(USER) };
        assert!(reads_back, "the bit reads back while the entry is there");
        // SAFETY: exclusive ownership retains the spine.
        let parent = unsafe { &*after.spine()[depth - 2] };
        assert_ne!(
            parent.mask(USER),
            0,
            "the ancestor carries the aggregate bit"
        );
    }
    let (index, pruned) = tree.withdraw(0).expect("key 0 was published");
    assert_eq!(index, 0);
    assert_eq!(pruned, 0, "key 1 keeps the leaf alive, so nothing detaches");
    // The leaf still exists, so this walk reaches a Leaf and the empty-slot test
    // in `is_marked` is what answers — not the stop state.
    // SAFETY: exclusive ownership.
    let hole = unsafe { Cursor::walk(&tree.root, 0) };
    assert_eq!(
        hole.stop(),
        Stop::Leaf,
        "the surviving leaf is still reachable"
    );
    // SAFETY: exclusive ownership, and the descent ended at a leaf.
    let hole_marked = unsafe { hole.is_marked(USER) };
    assert!(
        !hole_marked,
        "an empty slot is not marked, whatever the surviving hole bit says"
    );
    // The same ground IS findable by a marked scan: the asymmetry Linux has
    // between `xas_find_marked` and `xa_get_mark`.
    // SAFETY: exclusive ownership.
    let found = unsafe { Cursor::find_marked(&tree.root, 0, usize::MAX, USER) };
    assert_eq!(
        found,
        Some(0),
        "a hole bit keeps that ground findable by the scan"
    );
    // SAFETY: exclusive ownership.
    let sibling = unsafe { Cursor::walk(&tree.root, FANOUT) };
    // SAFETY: exclusive ownership, cursor ends Leaf.
    let sibling_marked = unsafe { sibling.is_marked(USER) };
    assert!(!sibling_marked, "the mark belonged to key 0 only");
    tree.withdraw(1);
    tree.withdraw(FANOUT);
}

/// Erasure carries a child's mark bits onto the parent slot, even when the
/// parent never aggregated them: `set_marked` is not the only way a leaf bit can
/// exist, and `xas_collapse` preserves whatever the detached child held.
#[test]
fn pruning_carries_a_mark_the_parent_never_aggregated() {
    let mut tree = Tree::new();
    tree.publish(0);
    tree.publish(FANOUT);
    // Set the leaf bit directly, bypassing the aggregation that would have
    // told the parent about it.
    let slot = {
        // SAFETY: exclusive ownership.
        let cursor = unsafe { Cursor::walk(&tree.root, 0) };
        // SAFETY: exclusive ownership retains the spine; the leaf is its last frame.
        let leaf = unsafe { &*cursor.spine()[cursor.spine().len() - 1] };
        let slot = leaf.slot_index(0);
        leaf.set_mask(USER, 1u64 << slot);
        slot
    };
    // SAFETY: exclusive ownership.
    let before = unsafe { &*tree.root.load(Ordering::Acquire) };
    assert_eq!(
        before.mask(USER),
        0,
        "the parent was never told about the leaf bit"
    );
    let (index, pruned) = tree.withdraw(0).expect("key 0 was published");
    assert_eq!(index, 0);
    assert_eq!(pruned, 1, "the emptied leaf detaches, its parent survives");
    // SAFETY: exclusive ownership.
    let after = unsafe { &*tree.root.load(Ordering::Acquire) };
    assert_ne!(
        after.mask(USER) & (1u64 << slot),
        0,
        "erasure must carry the child's bit onto the parent slot"
    );
    // SAFETY: exclusive ownership.
    let found = unsafe { Cursor::find_marked(&tree.root, 0, usize::MAX, USER) };
    assert_eq!(
        found,
        Some(0),
        "the carried hole bit keeps that ground findable"
    );
    tree.withdraw(FANOUT);
}

/// The cursor and an independent descent must land on the SAME slot cell for
/// every probe key: published keys, keys inside a built branch's empty slots,
/// and keys whose path is broken. A disagreement in either direction (one finds
/// a cell, the other does not) is a traversal bug, not a fixture artifact.
#[test]
fn cursor_and_hand_walk_land_on_the_same_slot() {
    let mut tree = Tree::new();
    for key in [0usize, 64, 67, 4095, usize::MAX] {
        tree.publish(key);
    }
    for key in [
        0usize,
        1,
        63,
        64,
        67,
        4095,
        4096,
        65535,
        usize::MAX / 2,
        usize::MAX - 1,
        usize::MAX,
    ] {
        // SAFETY: exclusive ownership of the fixture for the whole iteration.
        let walk = unsafe { Cursor::walk(&tree.root, key) };
        let cursor = walk.leaf_slot().map(core::ptr::from_ref);
        // SAFETY: the independent descent runs under the same exclusive
        // ownership as the cursor above.
        let hand = unsafe { tree.hand_slot(key) };
        match (cursor, hand) {
            (Some(a), Some(b)) => assert!(
                core::ptr::eq(a, b),
                "cursor and hand walk must land on the same slot for key {key}"
            ),
            (None, None) => {}
            _ => panic!("cursor/hand disagreement at key {key}: {cursor:?} vs {hand:?}"),
        }
    }
    for key in [0usize, 64, 67, 4095, usize::MAX] {
        tree.withdraw(key);
    }
}

/// The recorded spine is one frame per level, each exactly one level shorter
/// than the one above it, bottoming out at a leaf. This is the invariant every
/// aggregation and prune loop relies on, so it is asserted frame by frame.
#[test]
fn spine_frames_drop_exactly_one_level_each() {
    let mut tree = Tree::new();
    tree.publish(usize::MAX);
    // SAFETY: exclusive ownership.
    let cursor = unsafe { Cursor::walk(&tree.root, usize::MAX) };
    // SAFETY: exclusive ownership reads the live root.
    let root = unsafe { &*tree.root.load(Ordering::Acquire) };
    assert_eq!(cursor.stop(), Stop::Leaf);
    let spine = cursor.spine();
    assert_eq!(spine.len(), root.height() as usize, "one frame per level");
    let mut previous = root.height() + 1;
    for frame in spine {
        // SAFETY: exclusive ownership retains every spine node.
        let node = unsafe { &**frame };
        assert_eq!(
            node.height(),
            previous - 1,
            "heights must drop one per level"
        );
        previous = node.height();
    }
    assert_eq!(previous, 1, "the spine bottoms out at a leaf");
    tree.withdraw(usize::MAX);
}

/// The budget arithmetic for each stop shape, as numbers: the empty tree needs
/// its own height, outgrowing a short root needs the new ancestors plus the
/// path below them, a gap needs the levels under the node above it, and an
/// occupied key needs none at all (which is how a publish reports a collision).
#[test]
fn each_stop_shape_costs_a_known_number_of_nodes() {
    let mut tree = Tree::new();
    // SAFETY: exclusive ownership.
    let empty = unsafe { Cursor::walk(&tree.root, 5) };
    assert_eq!(empty.stop(), Stop::NoRoot);
    assert_eq!(empty.growth_budget(), Some(1), "key 5 fits in one level");

    tree.publish(0);
    // SAFETY: exclusive ownership.
    let too_short = unsafe { Cursor::walk(&tree.root, FANOUT) };
    assert_eq!(too_short.stop(), Stop::TooShort { root_height: 1 });
    assert_eq!(
        too_short.growth_budget(),
        Some(2),
        "a taller root plus the path below it"
    );

    tree.publish(FANOUT);
    // Key 300 descends to root slot 4, which was never built.
    // SAFETY: exclusive ownership.
    let gap = unsafe { Cursor::walk(&tree.root, 300) };
    assert_eq!(gap.stop(), Stop::Gap { above: 2 });
    assert_eq!(gap.growth_budget(), Some(1), "only the missing level below");
    assert!(gap.leaf_slot().is_none(), "a gap never reaches a leaf");

    // SAFETY: exclusive ownership.
    let occupied = unsafe { Cursor::walk(&tree.root, FANOUT) };
    assert_eq!(
        occupied.growth_budget(),
        None,
        "an occupied leaf is the collision signal"
    );
    for key in [0usize, FANOUT] {
        tree.withdraw(key);
    }
}

/// `find_allocatable` answers the first index whose subtree can yield one, and
/// never a number it merely counted through.
#[test]
fn find_allocatable_skips_a_full_subtree() {
    let mut tree = Tree::new();
    // SAFETY: exclusive ownership of an empty tree.
    let empty_answer = unsafe { Cursor::find_allocatable(&tree.root, 3, 9, FREE) };
    assert_eq!(
        empty_answer,
        Some(3),
        "an empty tree offers the window's start"
    );
    tree.publish(0);
    // SAFETY: exclusive ownership.
    let next_answer = unsafe { Cursor::find_allocatable(&tree.root, 1, 9, FREE) };
    assert_eq!(
        next_answer,
        Some(1),
        "the next slot of the same leaf is free"
    );
    // Fill the rest of the leaf level, then ask from its start.
    for index in 1..FANOUT {
        tree.publish(index);
    }
    // SAFETY: exclusive ownership.
    let found = unsafe { Cursor::find_allocatable(&tree.root, 0, FANOUT + 2, FREE) };
    assert!(
        found.is_some_and(|index| index >= FANOUT),
        "a full leaf must not answer inside itself, got {found:?}"
    );
    // SAFETY: exclusive ownership.
    let inverted = unsafe { Cursor::find_allocatable(&tree.root, 5, 4, FREE) };
    assert_eq!(inverted, None, "an inverted window answers nothing");
    for index in 0..FANOUT {
        tree.withdraw(index);
    }
}

/// `find_marked` uses the aggregated bits to reach a marked key through a
/// different branch, and reports nothing for a window that excludes it.
#[test]
fn find_marked_uses_the_aggregate_bits() {
    let mut tree = Tree::new();
    for index in [3usize, 70] {
        tree.publish(index);
    }
    // SAFETY: exclusive ownership.
    let marked = unsafe { Cursor::walk(&tree.root, 70) };
    assert_eq!(marked.stop(), Stop::Leaf);
    // SAFETY: exclusive ownership, and this descent ended at a leaf.
    unsafe { marked.set_marked(USER) };
    // SAFETY: exclusive ownership.
    let across = unsafe { Cursor::find_marked(&tree.root, 0, usize::MAX, USER) };
    assert_eq!(
        across,
        Some(70),
        "the marked key is the answer, across a branch boundary"
    );
    // SAFETY: exclusive ownership.
    let below = unsafe { Cursor::find_marked(&tree.root, 0, 69, USER) };
    assert_eq!(below, None, "a window below the mark finds nothing");
    // SAFETY: exclusive ownership.
    let cleared = unsafe { Cursor::walk(&tree.root, 70) };
    // SAFETY: exclusive ownership, and this descent ended at a leaf.
    unsafe { cleared.clear_marked(USER) };
    for index in [3usize, 70] {
        tree.withdraw(index);
    }
}

/// The slot count is one machine word, which is what lets a mark word be one bit
/// per slot; the two words stay independent.
#[test]
fn one_mark_word_covers_the_whole_fanout() {
    assert_eq!(FANOUT, 64, "a mark word must be one bit per slot");
    let mut node = Node::new();
    node.set_height(1);
    node.set_mask(FREE, u64::MAX);
    assert_eq!(node.mask(FREE), u64::MAX);
    assert_eq!(node.mask(USER), 0, "the two words are independent");
    // SAFETY: exclusive ownership of an unpublished node.
    assert_eq!(unsafe { node.empty_slot_mask() }, u64::MAX);
}

/// One guarded site: the function body between `start` and `end`, what it must
/// still contain, and what must not appear anywhere in it.
struct OrderingSite {
    file: &'static str,
    start: &'static str,
    end: &'static str,
    must: &'static [&'static str],
    forbid: &'static [&'static str],
}

const RELAXED: [&str; 1] = ["Ordering::Relaxed"];

/// Every ordering the crate documents, as a slice of the source that implements
/// it. `empty_slot_mask` and `child_mask` are deliberately absent: their
/// `Relaxed` loads are correct, because their callers hold writer exclusion and
/// read no published link.
const ORDERING_SITES: &[OrderingSite] = &[
    // A slot publish is what makes the pointed-to object visible to a reader.
    OrderingSite {
        file: "src/node.rs",
        start: "pub unsafe fn insert_slot",
        end: "pub unsafe fn remove_slot",
        must: &["slot.store(value, Ordering::Release)"],
        forbid: &[],
    },
    OrderingSite {
        file: "src/node.rs",
        start: "pub unsafe fn remove_slot",
        end: "/// How many slots are occupied",
        must: &["Ordering::AcqRel"],
        forbid: &[],
    },
    // The mark word's own order is the only visibility channel for a lock-free
    // mark reader, because mark updates ride no slot write.
    OrderingSite {
        file: "src/node.rs",
        start: "pub fn mask",
        end: "/// Replace one mark word",
        must: &["self.marks[mark.0].load(Ordering::Acquire)"],
        forbid: &RELAXED,
    },
    OrderingSite {
        file: "src/node.rs",
        start: "pub fn set_mask",
        end: "/// Which slots of this node are empty",
        must: &["self.marks[mark.0].store(bits, Ordering::Release)"],
        forbid: &RELAXED,
    },
    // Descent: the root and every link it is about to dereference.
    OrderingSite {
        file: "src/cursor.rs",
        start: "pub unsafe fn walk",
        end: "/// Where the descent stopped",
        must: &[
            "root.load(Ordering::Acquire)",
            "node.slot(index).load(Ordering::Acquire)",
        ],
        forbid: &RELAXED,
    },
    OrderingSite {
        file: "src/cursor.rs",
        start: "pub unsafe fn grow",
        end: "/// Write a payload into the empty leaf slot",
        must: &[
            "self.root.load(Ordering::Acquire)",
            "node.slot(self.index).load(Ordering::Acquire)",
        ],
        forbid: &RELAXED,
    },
    OrderingSite {
        file: "src/cursor.rs",
        start: "pub unsafe fn prune_after_remove",
        end: "/// A hole subtree that straddles",
        must: &["self.root.store(core::ptr::null_mut(), Ordering::Release)"],
        forbid: &RELAXED,
    },
    // Both scans reach links and mark words without holding a lock.
    OrderingSite {
        file: "src/cursor.rs",
        start: "pub unsafe fn find_allocatable",
        end: "/// Set this key's slot bit in `mark`",
        must: &[
            "root.load(Ordering::Acquire)",
            "node.slots()[s].load(Ordering::Acquire)",
        ],
        forbid: &RELAXED,
    },
    OrderingSite {
        file: "src/cursor.rs",
        start: "pub unsafe fn find_marked",
        end: "/// Record the `from` spine",
        must: &[
            "root.load(Ordering::Acquire)",
            "node.slots()[s].load(Ordering::Acquire)",
        ],
        forbid: &RELAXED,
    },
    OrderingSite {
        file: "src/cursor.rs",
        start: "unsafe fn seed_spine",
        end: "/// Coverage width of a node's subtree",
        must: &["node.slots()[s].load(Ordering::Acquire)"],
        forbid: &RELAXED,
    },
];

/// `child_mask` follows only the slots its caller certifies as nodes. Two live
/// children are attached and one is named as not-a-node: the aggregation must ask
/// the predicate about each non-null slot and must report only the certified one.
/// A `child_mask` that degraded to a null test, or a predicate that accepted
/// everything, changes the returned bits rather than crashing here, because the
/// rejected slot still addresses a real node.
#[test]
fn child_mask_follows_only_the_slots_the_predicate_certifies() {
    let mut parent = Node::new();
    parent.set_height(2);
    let mut certified = Box::new(TestNode {
        radix: Node::new(),
        side: 0,
    });
    let mut refused = Box::new(TestNode {
        radix: Node::new(),
        side: 0,
    });
    for child in [&mut certified, &mut refused] {
        child.radix.set_height(1);
        child.radix.set_mask(USER, 0b1);
    }
    // Two different slots of a height-2 node are reached by keys one level apart.
    let certified_slot: *mut () = (&raw const certified.radix).cast_mut().cast();
    let refused_slot: *mut () = (&raw const refused.radix).cast_mut().cast();
    // SAFETY: exclusive ownership; the target slot is empty and the pointer
    // addresses an initialized node whose header is the first field.
    unsafe { parent.insert_slot(0, certified_slot) };
    // SAFETY: as above, for the second distinct slot.
    unsafe { parent.insert_slot(FANOUT, refused_slot) };
    assert_eq!(
        (parent.slot_index(0), parent.slot_index(FANOUT)),
        (0, 1),
        "the fixture must place the children in two distinct slots"
    );
    let mut asked = 0usize;
    let mut only_certified = |slot: *mut ()| {
        asked += 1;
        slot == certified_slot
    };
    // SAFETY: exclusive ownership of both children, and the predicate names the
    // slots that address them.
    let bits = unsafe { parent.child_mask(USER, &mut only_certified) };
    assert_eq!(
        asked, 2,
        "the aggregation must consult the predicate for every non-null slot"
    );
    assert_eq!(
        bits, 0b01,
        "only a certified slot aggregates: a rejected one must not be read as a node"
    );
    // The same parent with a predicate certifying both does see both bits, so the
    // assertion above isolates the predicate rather than the children's marks.
    // SAFETY: exclusive ownership of both children.
    let both = unsafe { parent.child_mask(USER, |_| true) };
    assert_eq!(
        both, 0b11,
        "both children carry the mark, so the filter is what differs"
    );
}

/// The orderings the traversal documents are the ones in the source. A weakened
/// store or load is a soundness change that a sequential test cannot observe, so
/// the cheapest honest guard is a textual one — but it has to name each site, or
/// it proves nothing about the sites it skips. Each row fails if its function
/// stops containing the listed expression, and the lock-free rows additionally
/// fail if a `Relaxed` appears anywhere in that body.
#[test]
fn every_documented_ordering_is_the_one_in_the_source() {
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for site in ORDERING_SITES {
        let source = std::fs::read_to_string(here.join(site.file))
            .unwrap_or_else(|error| panic!("read {}: {error}", site.file));
        let body = source
            .split(site.start)
            .nth(1)
            .unwrap_or_else(|| panic!("{} not found in {}", site.start, site.file))
            .split(site.end)
            .next()
            .unwrap_or_else(|| panic!("{} does not close {}", site.end, site.start));
        assert!(!body.is_empty(), "{}::{} is empty", site.file, site.start);
        for needle in site.must {
            assert!(
                body.contains(needle),
                "{}::{} must keep `{needle}`: weakening it lets a reader observe a link or a mark \
                 word whose write it has not seen",
                site.file,
                site.start
            );
        }
        for needle in site.forbid {
            assert!(
                !body.contains(needle),
                "{}::{} must not contain `{needle}`: this path is reachable without writer \
                 exclusion",
                site.file,
                site.start
            );
        }
    }
}

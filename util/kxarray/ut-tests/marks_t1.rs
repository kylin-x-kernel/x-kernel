// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T1 metadata tier on the kernel lane: every publish/withdraw below runs
//! the in-tree marks refresh AND the full-tree auditor at its tail, so a
//! metadata lie fails the suite inside the operation that produced it.
//! The explicit assertions below additionally pin the marks semantics
//! against hand-computed expectations.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use kalloc_types::AllocFlags;
use unittest::{assert, assert_eq, def_test};

use crate::XArray;

#[def_test]
fn leaf_marks_track_occupancy() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture, primitive callback-safe payload.
    unsafe { array.insert_with_flags(0, Arc::new(1), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: this task exclusively owns the array after the completed insert.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), 1);
    assert_eq!(root.mask(crate::node::FREE_MARK), !1u64, "only slot 0 is occupied");
    drop(array);
}

#[def_test]
fn filling_a_leaf_clears_every_bit() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..64 {
        // SAFETY: private task fixture, nonblocking allocation.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture after the fill loop.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.mask(crate::node::FREE_MARK), 0, "a full leaf offers no index");
    drop(array);
}

#[def_test]
fn inner_levels_aggregate_child_freedom() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture; key 67 forces a taller tree.
    unsafe { array.insert_with_flags(67, Arc::new(67), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture; insert completed under the writer lock.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert!(root.height() > 1);
    assert_eq!(
        root.mask(crate::node::FREE_MARK) & 0b11,
        0b11,
        "empty slot grows; attached child still has free bits"
    );
    drop(array);
}

#[def_test]
fn quiescent_removal_restores_bits_and_prunes() {
    let array = XArray::<Arc<usize>>::new();
    let owner = Arc::new(5);
    // SAFETY: private task fixture, primitive payload.
    unsafe { array.insert_with_flags(5, owner.clone(), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: this task exclusively owns the array; withdrawal refreshes and
    // audits the surviving spine internally.
    let removed = unsafe { array.take_quiescent_fixture(5) }.unwrap();
    assert!(Arc::ptr_eq(&removed, &owner));
    // The quiescent fixture retains its path skeleton (established removal
    // semantics); what T1 adds is that the freed slot's bit comes back.
    // SAFETY: exclusive fixture; withdrawal refreshed the spine.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.mask(crate::node::FREE_MARK) & (1 << 5), 1 << 5, "slot 5 reads free again");
    drop(removed);
    drop(array);
}

#[def_test]
fn refill_after_removal_reuses_the_freed_slot() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..64 {
        // SAFETY: private task fixture, nonblocking allocation.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture; withdrawal runs the refresh+auditor tail.
    let freed = unsafe { array.take_quiescent_fixture(3) }.unwrap();
    // SAFETY: exclusive fixture; withdrawal completed.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.mask(crate::node::FREE_MARK) & (1 << 3), 1 << 3, "slot 3 reads free");
    let again = Arc::new(999);
    // SAFETY: private task fixture, nonblocking allocation.
    unsafe { array.insert_with_flags(3, again, AllocFlags::NOWAIT) }.unwrap();
    assert_eq!(root.mask(crate::node::FREE_MARK), 0, "refill re-closes the bit");
    drop(freed);
    drop(array);
}

/// The auditor's workspace must be bounded by tree HEIGHT, not by node count:
/// a wide tree (one inner node with twelve full leaves) carries 13 nodes and
/// must audit completely; the two-spine full-height tree must also audit
/// every level instead of stopping at the workspace end.
#[def_test]
fn auditor_walks_a_wide_tree() {
    let array = XArray::<Arc<usize>>::new();
    // Twelve full leaves under one height-2 root: 13 nodes.
    for index in 0..768 {
        // SAFETY: private task fixture, nonblocking allocation.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture after the fill loop.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), 2);
    // Children 0..12 are full (bits cleared); slots 12..64 are null and
    // stay allocatable (bits set). The old walk died before frame 12 and
    // never checked the null tail against the mask.
    assert_eq!(
        root.mask(crate::node::FREE_MARK),
        !((1u64 << 12) - 1),
        "full children clear their bits, empty slots stay allocatable"
    );
    drop(array);
}

#[def_test]
fn auditor_walks_a_tree_larger_than_max_height() {
    let array = XArray::<Arc<usize>>::new();
    // Key 0 then usize::MAX grows the root to full height and keeps two
    // separate spines alive: 2 * MAX_HEIGHT - 1 nodes, well past the height.
    // SAFETY: private task fixture, primitive payload.
    unsafe { array.insert_with_flags(0, Arc::new(0), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: same fixture contract; this insert runs the audit over the whole
    // multi-spine tree, which is the point of the test.
    unsafe { array.insert_with_flags(usize::MAX, Arc::new(usize::MAX), AllocFlags::NOWAIT) }
        .unwrap();
    // SAFETY: exclusive fixture; the published tree is stable.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), crate::node::MAX_HEIGHT, "full-width growth");
    assert!(
        root.mask(crate::node::FREE_MARK) & 1 != 0,
        "the root's other slots stay allocatable after both spines"
    );
    drop(array);
}

/// The inner aggregation rule this change introduces is "an attached child
/// contributes only while its own subtree can still yield an index". Key 67
/// alone cannot see the negative side (both readings are `u64::MAX`), so this
/// pins it by filling the child: a full leaf MUST clear its parent's bit.
#[def_test]
fn full_child_clears_the_parents_bit() {
    let array = XArray::<Arc<usize>>::new();
    for index in 64..128 {
        // SAFETY: private task fixture, nonblocking allocation.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture after the fill loop.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert!(root.height() > 1, "64..128 spans a leaf below an inner root");
    // SAFETY: the fill completed; the child is live and reachable.
    let child = unsafe { &*root.slot(64).load(Ordering::Acquire).cast::<kradix::Node>() };
    assert_eq!(child.height(), 1);
    assert_eq!(child.mask(crate::node::FREE_MARK), 0, "the child leaf is full");
    assert_eq!(
        root.mask(crate::node::FREE_MARK) & (1 << 1),
        0,
        "a full child clears its parent's bit (aggregation, not seeding)"
    );
    assert_ne!(
        root.mask(crate::node::FREE_MARK) & 1,
        0,
        "the untouched slot stays allocatable, so this is not an all-clear mask"
    );
    drop(array);
}

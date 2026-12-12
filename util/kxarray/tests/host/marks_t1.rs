// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T1 metadata tier: leaf marks track occupancy, inner levels aggregate
//! child freedom, the tree auditor agrees with re-derivation, and the
//! auditor is proven live (deliberate corruption must go red). Removal
//! pruning is exercised by the kernel-tier suite (retirement needs the
//! host RCU service).

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use crate::{AllocFlags, XArray};

fn leaf_array(key: usize) -> XArray<Arc<usize>> {
    let array = XArray::<Arc<usize>>::new();
    assert!(
        // SAFETY: host task-equivalent context with nonblocking allocation/free.
        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.is_ok()
    );
    array
}

#[test]
fn leaf_marks_track_occupancy() {
    let array = leaf_array(0);
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), 1);
    assert_eq!(
        root.mask(crate::node::FREE_MARK),
        u64::MAX & !1,
        "only slot 0 is occupied"
    );
    // SAFETY: single-threaded test, writer-exclusive observation.
    unsafe { array.check_marks_tree() };
}

#[test]
fn filling_a_leaf_clears_every_bit() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..64 {
        assert!(
            // SAFETY: host task-equivalent context, nonblocking fixture.
            unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.is_ok()
        );
    }
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(
        root.mask(crate::node::FREE_MARK),
        0,
        "a full leaf offers no index"
    );
    // SAFETY: writer-exclusive observation.
    unsafe { array.check_marks_tree() };
}

#[test]
fn inner_levels_aggregate_child_freedom() {
    // Key 67 lands in a taller tree: root inner, slot 1's child leaf has
    // one occupied bit, slot 0 was never attached (growable).
    let array = leaf_array(67);
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert!(root.height() > 1);
    assert_eq!(
        root.mask(crate::node::FREE_MARK) & 0b11,
        0b11,
        "empty slot grows; attached child still has free bits"
    );
    // SAFETY: writer-exclusive observation.
    unsafe { array.check_marks_tree() };
}

#[test]
#[should_panic(expected = "marks drift")]
fn auditor_catches_corruption() {
    let array = leaf_array(0);
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    root.set_mask(crate::node::FREE_MARK, 0);
    // SAFETY: writer-exclusive observation; must detect the lie.
    unsafe { array.check_marks_tree() };
}

/// A wide tree (13 nodes under one inner root) must audit completely: the
/// workspace is bounded by height, not node count.
#[test]
fn auditor_walks_a_wide_tree() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..768 {
        // SAFETY: host task-equivalent context with nonblocking allocation/free.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture after the fill loop.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), 2);
    assert_eq!(
        root.mask(crate::node::FREE_MARK),
        !((1u64 << 12) - 1),
        "full children clear their bits, empty slots stay allocatable"
    );
}

/// The auditor's workspace must be bounded by tree height, not node count.
#[test]
fn auditor_walks_a_tree_larger_than_max_height() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host task-equivalent context with nonblocking allocation/free.
    unsafe { array.insert_with_flags(0, Arc::new(0), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: same fixture contract; this publish audits the multi-spine tree.
    unsafe { array.insert_with_flags(usize::MAX, Arc::new(usize::MAX), AllocFlags::NOWAIT) }
        .unwrap();
    // SAFETY: exclusive fixture; the published tree is stable.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), crate::node::MAX_HEIGHT, "full-width growth");
    assert!(
        root.mask(crate::node::FREE_MARK) & 1 != 0,
        "other slots stay allocatable"
    );
}

/// A full child must clear its parent's bit (the negative side of aggregation).
#[test]
fn full_child_clears_the_parents_bit() {
    let array = XArray::<Arc<usize>>::new();
    for index in 64..128 {
        // SAFETY: host task-equivalent context with nonblocking allocation/free.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture after the fill loop.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert!(
        root.height() > 1,
        "64..128 spans a leaf below an inner root"
    );
    // SAFETY: the fill completed; the child is live and reachable.
    let child = unsafe { &*root.slot(64).load(Ordering::Acquire).cast::<kradix::Node>() };
    assert_eq!(
        child.mask(crate::node::FREE_MARK),
        0,
        "the child leaf is full"
    );
    assert_eq!(
        root.mask(crate::node::FREE_MARK) & (1 << 1),
        0,
        "a full child clears the parent bit"
    );
    assert_ne!(
        root.mask(crate::node::FREE_MARK) & 1,
        0,
        "untouched slots stay allocatable"
    );
}

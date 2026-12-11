// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! R1 cursor tier on the kernel lane: the cursor must answer every key
//! exactly like an independent hand-written descent (the pre-cursor shape,
//! re-implemented here as the contrast), record the full spine, and report
//! the stop states the array methods dispatch on.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicPtr, Ordering};

use kalloc_types::AllocFlags;
use unittest::{assert, assert_eq, def_test};

use crate::cursor::{Cursor, Stop};
use crate::XArray;

/// Independent descent in the pre-cursor shape; the contrast for every
/// cursor answer below.
///
/// # Safety
/// Writer lock or exclusive fixture ownership, as in the array methods.
unsafe fn hand_slot(array: &XArray<Arc<usize>>, index: usize) -> Option<*const AtomicPtr<()>> {
    let mut raw = array.root.load(Ordering::Acquire);
    if raw.is_null() {
        return None;
    }
    // SAFETY: the protection contract above retains the root.
    if !unsafe { &*raw }.covers(index) {
        return None;
    }
    while !raw.is_null() {
        // SAFETY: exclusive fixture retains every node.
        let node = unsafe { &*raw };
        if node.height == 1 {
            return Some(core::ptr::from_ref(node.slot(index)));
        }
        raw = node.slot(index).load(Ordering::Acquire).cast();
    }
    None
}

fn seeded_array() -> XArray<Arc<usize>> {
    let array = XArray::<Arc<usize>>::new();
    for key in [0usize, 64, 67, 4095, usize::MAX] {
        // SAFETY: private task fixture, primitive callback-safe payload.
        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.unwrap();
    }
    array
}

#[def_test]
fn cursor_matches_the_hand_walk_for_every_probe_key() {
    let array = seeded_array();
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
        // SAFETY: exclusive fixture; the writer lock is not contended here.
        let cursor = unsafe { Cursor::walk(&array.root, key) };
        // SAFETY: exclusive fixture for the whole loop body.
        let hand = unsafe { hand_slot(&array, key) };
        let both = (cursor.leaf_slot().map(core::ptr::from_ref), hand);
        match both {
            (Some(a), Some(b)) => assert!(
                core::ptr::eq(a, b),
                "cursor and hand walk must land on the same slot for key {key}"
            ),
            (None, None) => {}
            _ => assert!(false, "cursor/hand disagreement at key {key}: {both:?}"),
        }
    }
    drop(array);
}

#[def_test]
fn spine_records_the_full_descent() {
    let array = seeded_array();
    // SAFETY: exclusive fixture.
    let cursor = unsafe { Cursor::walk(&array.root, usize::MAX) };
    // SAFETY: exclusive fixture reads the live root.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(cursor.stop(), Stop::Leaf);
    let spine = cursor.spine();
    assert_eq!(spine.len(), root.height as usize, "one frame per level");
    let mut previous = root.height + 1;
    for frame in spine {
        // SAFETY: exclusive fixture retains every spine node.
        let node = unsafe { &**frame };
        assert_eq!(node.height, previous - 1, "heights must drop one per level");
        previous = node.height;
    }
    assert_eq!(previous, 1, "the spine bottoms out at a leaf");
    drop(array);
}

#[def_test]
fn stop_states_and_budgets_match_the_method_shapes() {
    let empty = XArray::<Arc<usize>>::new();
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { Cursor::walk(&empty.root, 5) }.stop(), Stop::NoRoot);
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { Cursor::walk(&empty.root, 5) }.growth_budget(), Some(1));

    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture; first insert builds a leaf root.
    unsafe { array.insert_with_flags(0, Arc::new(0), AllocFlags::NOWAIT) }.unwrap();
    // Key 64 needs a taller root: TooShort, budget = (2-1)+(2-1) = 2.
    // SAFETY: exclusive fixture.
    let too_short = unsafe { Cursor::walk(&array.root, 64) };
    assert_eq!(too_short.stop(), Stop::TooShort { root_height: 1 });
    assert_eq!(too_short.growth_budget(), Some(2));

    // Grow and probe an interior gap: root h2, key 300 descends to root
    // slot 4, which is empty: Gap above height 2, budget 1.
    // SAFETY: exclusive fixture chain.
    unsafe { array.insert_with_flags(64, Arc::new(64), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    let gap = unsafe { Cursor::walk(&array.root, 300) };
    assert_eq!(gap.stop(), Stop::Gap { above: 2 });
    assert_eq!(gap.growth_budget(), Some(1));
    assert!(gap.leaf_slot().is_none(), "a gap never reaches a leaf");

    // Occupied leaf: budget None is the AlreadyExists signal.
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { Cursor::walk(&array.root, 64) }.growth_budget(), None);
    drop(array);
}

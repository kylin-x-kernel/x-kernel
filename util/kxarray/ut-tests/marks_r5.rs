// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Round-5 semantic pins: the mark lifecycle across erasure, pruning,
//! sparse spines and growth — collapse hole retention, entry-bound reads,
//! no mark inheritance, and off-spine wrapper metadata.

use alloc::sync::Arc;

use kalloc_types::AllocFlags;
use krcu;
use unittest::{assert, assert_eq, def_test};

use crate::XArray;

/// F1 pin — pruning a marked leaf must NOT lose its mark: the bit
/// collapses onto the parent slot (Linux xas_collapse) and the marked
/// walk finds the HOLE at that position. Pre-fix, the removal itself
/// panicked the auditor on the stale aggregate.
#[def_test]
fn prune_collapses_marks_and_hole_stays_findable() {
    let array = XArray::<Arc<usize>>::new();
    // Keys 2 and 70: height-2 root, slot 0 and slot 1 each own a leaf.
    // SAFETY: private task fixture.
    unsafe { array.insert_with_flags(2, Arc::new(2), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: same fixture contract.
    unsafe { array.insert_with_flags(70, Arc::new(70), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(70) };
    assert!(krcu::with_read(|scope| array.get_mark(scope, 70)), "marked while occupied");
    // SAFETY: task-context fixture with RCU service for the retirement.
    unsafe { array.remove(70) }.unwrap();
    // The leaf emptied and was pruned: get_mark is entry-bound now, and
    // the walk still finds the hole through the collapsed parent bit.
    assert!(
        !krcu::with_read(|scope| array.get_mark(scope, 70)),
        "a pruned slot is not marked to readers"
    );
    // Collapse granularity is the SUBTREE: the detached leaf's own bit died
    // with the node; the parent slot bit survives and the walk stops at the
    // subtree's start (xas_collapse/xas_find_marked semantics — callers see
    // "marked ground here", not the original slot).
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 0, 127)),
        Some(64),
        "the collapsed hole bit survives pruning at subtree granularity"
    );
    drop(array);
}

/// F3 pin — a hole on `from`'s own spine must not abort the marked scan;
/// the walk resumes with the ancestor's later siblings.
#[def_test]
fn broken_spine_scan_finds_marked_siblings() {
    let array = XArray::<Arc<usize>>::new();
    // Only index 320 present: the root's slot 0 (from=0's spine) is empty.
    // SAFETY: private task fixture.
    unsafe { array.insert_with_flags(320, Arc::new(320), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(320) };
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 0, 1000)),
        Some(320),
        "a hole below `from` must not hide marked siblings"
    );
    drop(array);
}

/// F5 pin — marks are entry-bound: removal hides them from get_mark and a
/// fresh entry does not inherit the stale bit (Linux xas_init_marks).
#[def_test]
fn marks_are_entry_bound_and_never_inherited() {
    let array = XArray::<Arc<usize>>::new();
    // Fill the leaf's neighbors so removal cannot prune it away.
    for key in [0usize, 1, 5] {
        // SAFETY: private task fixture.
        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(5) };
    assert!(krcu::with_read(|scope| array.get_mark(scope, 5)));
    // SAFETY: task-context fixture; retirement path.
    unsafe { array.remove(5) }.unwrap();
    assert!(
        !krcu::with_read(|scope| array.get_mark(scope, 5)),
        "an empty slot never reads as marked"
    );
    let again = Arc::new(5);
    // SAFETY: private task fixture.
    unsafe { array.insert_with_flags(5, again.clone(), AllocFlags::NOWAIT) }.unwrap();
    assert!(
        !krcu::with_read(|scope| array.get_mark(scope, 5)),
        "a new occupant starts unmarked"
    );
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(5) };
    assert!(krcu::with_read(|scope| array.get_mark(scope, 5)), "and re-marks cleanly");
    drop(again);
    drop(array);
}

/// F2/F7 pin — a two-level growth over a FULL, user-marked root leaves no
/// stale metadata on the off-spine wrapping chain: free bits aggregate the
/// full child, user bits carry the old mark upward, and the marked walk
/// finds it after the growth.
#[def_test]
fn off_spine_wrapper_metadata_is_current_after_growth() {
    let array = XArray::<Arc<usize>>::new();
    for key in 0..64usize {
        // SAFETY: private task fixture, fills the height-1 root completely.
        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(7) };
    // 0x1_0000 needs a height-3 root: two wrapper levels, the key's own
    // spine selects non-zero slots, so the slot-0 wrapper chain is OFF the
    // recorded spine.
    // SAFETY: private task fixture.
    unsafe { array.insert_with_flags(0x1_0000, Arc::new(0x1_0000), AllocFlags::NOWAIT) }.unwrap();
    // The auditor ran inside publish and stayed green; the marks must also
    // READ correctly through the new wrappers:
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 0, usize::MAX)),
        Some(7),
        "the wrapped subtree's mark survives the growth upward"
    );
    // And the free walk must not descend into the full wrapped root:
    assert_eq!(
        krcu::with_read(|scope| array.find_empty(scope, 1, 63)),
        None,
        "the full child's free aggregate must not claim slot 0"
    );
    drop(array);
}

/// O7 pin — a window entirely above the root's coverage must refund None,
/// not alias `from` into the root's own slot range and answer a marked
/// index BELOW from. Shape that produces the pre-fix aliasing: a height-2
/// root (covers 0..4096), a mark at 1000 (root slot 15), and from=5000 —
/// the pre-fix walk seeded slot_index(5000) = 14 and happily returned the
/// marked subtree at 960.., below the window.
#[def_test]
fn marked_walk_refunds_above_coverage() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture; 1000 forces a height-2 root.
    unsafe { array.insert_with_flags(1000, Arc::new(1000), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    unsafe { array.set_mark(1000) };
    // Sanity: below coverage the mark IS found.
    assert_eq!(krcu::with_read(|scope| array.find_marked(scope, 0, 4095)), Some(1000));
    // Above coverage: no aliasing into the root's slot range.
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 5000, 6000)),
        None,
        "a window above coverage must not alias into the tree"
    );
    drop(array);
}

/// O5 pin — a full-height root's last index stays honest: `find_empty` must
/// not short-circuit to an OCCUPIED usize::MAX through the past-root shortcut.
#[def_test]
fn find_empty_full_height_last_index_is_occupied() {
    let array = XArray::<Arc<usize>>::new();
    // Grow the full 11-level tree and occupy MAX's leaf slot.
    // SAFETY: private task fixture chain.
    unsafe { array.insert_with_flags(usize::MAX, Arc::new(usize::MAX), AllocFlags::NOWAIT) }
        .unwrap();
    // MAX's own slot is taken; the one-wide window must refuse.
    assert_eq!(
        krcu::with_read(|scope| array.find_empty(scope, usize::MAX, usize::MAX)),
        None,
        "a full-height root has no index past its (saturated) end to build"
    );
    // And a wide window still finds the untouched low ground.
    assert_eq!(krcu::with_read(|scope| array.find_empty(scope, 0, usize::MAX)), Some(0));
    drop(array);
}

/// O2 pin — `from` INSIDE a collapse-retained marked hole answers `from`
/// itself (the window's first candidate), and a window starting past the
/// hole in an unmarked sibling answers None deterministically.
#[def_test]
fn marked_walk_answers_from_inside_a_hole() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture chain.
    unsafe { array.insert_with_flags(2, Arc::new(2), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture chain.
    unsafe { array.insert_with_flags(70, Arc::new(70), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture chain.
    unsafe { array.set_mark(70) };
    // SAFETY: task-context fixture (retirement admitted); prune leaves the
    // collapse bit on root slot 1, covering [64, 128).
    unsafe { array.remove(70) }.unwrap();
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 70, 127)),
        Some(70),
        "from inside the marked hole is its own first candidate"
    );
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 65, 127)),
        Some(65),
        "any window start inside the hole clamps to from"
    );
    // Past the hole: slot 2's subtree is unmarked ground — nothing to find.
    assert_eq!(krcu::with_read(|scope| array.find_marked(scope, 150, 191)), None);
    drop(array);
}

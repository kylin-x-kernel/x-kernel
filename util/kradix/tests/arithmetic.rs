// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host-runnable contract for the key→slot arithmetic.
//!
//! These are the functions every traversal depends on: if one of them changes,
//! the descent, the growth budget and the mark aggregation disagree about where
//! a key lives. The cases are boundary-shaped rather than exhaustive, because
//! the arithmetic has two edges that matter — a key that starts a new level,
//! and the top of the key space, where `MAX_HEIGHT` saturates.

use kradix::{FANOUT, MAX_HEIGHT, Node, RADIX_BITS, height_for};

/// A key whose bit length is `bits` needs exactly the levels to hold it, and
/// one level per `RADIX_BITS` bits.
#[test]
fn height_grows_only_when_a_key_widens() {
    assert_eq!(height_for(0), 1, "a zero key still needs one level");
    assert_eq!(height_for(1), 1);
    assert_eq!(height_for(FANOUT - 1), 1, "the last key of a leaf");
    assert_eq!(
        height_for(FANOUT),
        2,
        "the first key that needs a level above"
    );
    assert_eq!(height_for(usize::MAX), MAX_HEIGHT);
    // Every level boundary: the last key of level h and the first of level h+1.
    for height in 1..MAX_HEIGHT {
        let last = (1usize << (height * RADIX_BITS)) - 1;
        assert_eq!(height_for(last), height, "last key of level {height}");
        assert_eq!(
            height_for(last + 1),
            height + 1,
            "first key of the next level"
        );
    }
}

/// The slot arithmetic is the only place a key turns into an offset, so it must
/// agree with the level a key belongs to and stay inside the fanout.
#[test]
fn slot_index_is_the_level_bits_of_the_key() {
    assert_eq!(Node::slot_index_at(0, 1), 0);
    assert_eq!(Node::slot_index_at(FANOUT - 1, 1), FANOUT - 1);
    assert_eq!(Node::slot_index_at(FANOUT, 2), 1, "a leaf below slot 1");
    assert_eq!(Node::slot_index_at(FANOUT + 3, 2), 1);
    // The top level is partial whenever the key width is not a multiple of
    // RADIX_BITS: 11 levels of 6 bits address 66 bits, so a 64-bit key space
    // leaves only the low 2^4 slots of the root usable.
    assert_eq!(
        Node::slot_index_at(usize::MAX, MAX_HEIGHT),
        (1usize << (usize::BITS - (MAX_HEIGHT - 1) * RADIX_BITS)) - 1,
        "the highest key lands on the last usable slot of a partial root"
    );
    assert_eq!(FANOUT, 1 << RADIX_BITS);
    for index in [0usize, 1, 63, 64, 65, 4095, 4096, usize::MAX] {
        for height in 1..=MAX_HEIGHT {
            let slot = Node::slot_index_at(index, height);
            assert!(slot < FANOUT, "slot {slot} escapes the fanout");
        }
    }
}

/// Coverage is what makes a descent stop early instead of walking a gap: a node
/// covers every key whose bits above its levels are zero, and a full-height node
/// covers everything.
#[test]
fn coverage_matches_the_level() {
    let node_at = |height: u32| {
        let mut node = Node::new();
        node.set_height(height);
        node
    };
    let leaf = node_at(1);
    assert!(leaf.covers(0) && leaf.covers(FANOUT - 1));
    assert!(!leaf.covers(FANOUT), "a leaf cannot reach the next level");

    let two = node_at(2);
    assert!(two.covers(FANOUT * FANOUT - 1));
    assert!(!two.covers(FANOUT * FANOUT));

    let top = node_at(MAX_HEIGHT);
    assert!(
        top.covers(usize::MAX),
        "a full-height node saturates the key space"
    );
    assert!(top.covers(0));
}

/// A fresh node is empty with no marks, so the container's own mark
/// initialization is the only thing that can say a slot is allocatable.
#[test]
fn a_fresh_node_holds_nothing_and_claims_no_marks() {
    let node = Node::new();
    assert_eq!(node.height(), 0, "the level is the container's choice");
    assert!(node.is_empty());
    assert_eq!(node.occupied(), 0);
    assert_eq!(node.mask(kradix::Mark::ZERO), 0);
    assert_eq!(node.mask(kradix::Mark::ONE), 0);
    assert_eq!(node.slots().len(), FANOUT);
    // SAFETY: exclusive ownership of an unpublished node.
    assert_eq!(unsafe { node.empty_slot_mask() }, u64::MAX);
}

/// Level zero is nonsense — the descent would shift by a negative number — and
/// so is anything above the key width.
#[test]
#[should_panic(expected = "radix level must be within the key width")]
fn a_zero_level_is_refused() {
    Node::new().set_height(0);
}

#[test]
#[should_panic(expected = "radix level must be within the key width")]
fn a_level_past_the_key_width_is_refused() {
    Node::new().set_height(MAX_HEIGHT + 1);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The seam between the index tier and this container, exercised on real kernel
//! allocations.
//!
//! The cursor contract itself lives with `kradix` (`util/kradix/tests/`), because
//! the mechanism has no execution-environment dependence. What only this lane can
//! check is that the seam holds for THIS node type: nodes carved from the kernel
//! allocator, each carrying a reclamation hook behind the header, walked through
//! the mechanism and handed back as pointers this container can reclaim. If the
//! header ever stopped being the allocation's first field, the height reads below
//! would land on the callback words and the chain assertion would fail rather
//! than silently walk a corrupted tree.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use kalloc_types::{AllocFlags, KBox};
use kradix::{Cursor, MAX_HEIGHT, Stop, height_for};
use unittest::{assert, assert_eq, def_test};

use crate::{Node, XArray};

/// Descent through kernel-allocated nodes: one level per frame, ending at a leaf,
/// with the spine no longer than the tree is tall.
#[def_test]
fn kernel_nodes_chain_one_level_per_frame() {
    let array = XArray::<Arc<usize>>::new();
    for key in [0usize, 64, 67, 4095, usize::MAX] {
        // SAFETY: private task fixture, primitive callback-safe payload.
        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive task fixture retains the live root.
    let root_height = unsafe { &*array.root.load(Ordering::Acquire) }.height();
    assert!(root_height >= 2, "a full-width key forces a multi-level tree");
    for key in [0usize, 64, 67, 4095, usize::MAX] {
        // SAFETY: exclusive task fixture for the whole loop body.
        let cursor = unsafe { Cursor::walk(&array.root, key) };
        assert_eq!(cursor.stop(), Stop::Leaf, "published key {key} reaches a leaf");
        let spine = cursor.spine();
        assert!(
            spine.len() as u32 <= root_height,
            "a spine cannot exceed the tree's height (key {key})"
        );
        let mut previous = root_height + 1;
        for frame in spine {
            // SAFETY: exclusive task fixture retains every spine node.
            let node = unsafe { &**frame };
            assert_eq!(
                node.height(),
                previous - 1,
                "heights must drop one per level at key {key}"
            );
            previous = node.height();
        }
        assert_eq!(previous, 1, "the descent bottoms out at a leaf (key {key})");
    }
    drop(array);
}

/// The pointers the mechanism hands back are this container's own allocations:
/// empty, ordered bottom-to-top of the surviving spine, and readable as either
/// type — which is exactly what `Node::retire` relies on when it projects the
/// reclamation hook from a `kradix` address.
#[def_test]
fn detached_levels_are_this_container_nodes() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture, primitive callback-safe payload.
    unsafe { array.insert_with_flags(usize::MAX, Arc::new(usize::MAX), AllocFlags::NOWAIT) }
        .unwrap();
    let levels_expected = height_for(usize::MAX) as usize;
    let detached = {
        let guard = array.writers.lock();
        // SAFETY: the writer lock spans the occupied-path inspection and the
        // withdrawal; this task owns the fixture and has no readers.
        let (entry, detached) = unsafe { array.withdraw(usize::MAX) };
        assert!(!entry.is_null(), "the withdrawn slot held the published owner");
        // SAFETY: the withdrawn owner is this task's single Arc reference; the
        // fixture excluded borrowed readers, and no retirement is submitted.
        drop(unsafe { Arc::from_raw(entry.cast::<usize>()) });
        drop(guard);
        detached
    };
    let levels = detached.iter().filter(|raw| !raw.is_null()).count();
    assert_eq!(
        levels, levels_expected,
        "removing the only entry empties every level of a {levels_expected}-level tree"
    );
    // Detached levels are recorded spine-order: the root first. Reclaiming them
    // in that order cannot strand a child, because each deeper detached level was
    // attached to the one before it and both are now unlinked from the tree.
    let mut previous = MAX_HEIGHT + 1;
    for raw in detached.into_iter().filter(|raw| !raw.is_null()) {
        // The layout fact itself is pinned at compile time by the assertion in
        // `src/node.rs`; what this lane observes is its consequence — one address
        // serving both tiers, read as the same node either way.
        let container = raw.cast::<Node>();
        // SAFETY: this level is detached, unlinked from the tree, and exclusive
        // to this task until reclaimed below.
        let header_height = unsafe { (&*raw).height() };
        // SAFETY: the same allocation seen through the container type, which the
        // layout assertion in `src/node.rs` makes one object with the header.
        let container_height = unsafe { (&*container).height() };
        // SAFETY: as above; the prune loop only detaches levels it found empty.
        let empty = unsafe { (&*container).is_empty() };
        assert_eq!(header_height, container_height, "both views read one node");
        assert!(empty, "a detached level holds nothing");
        assert!(
            header_height < previous,
            "detached levels descend the spine, never repeat a level"
        );
        previous = header_height;
        // SAFETY: exclusive ownership of an unpublished, empty node carved from
        // the kernel allocator; the shallow drop never follows slot pointers, and
        // every slot is empty.
        drop(unsafe { KBox::from_raw(container) });
    }
    assert!(array.root.load(Ordering::Acquire).is_null());
    drop(array);
}

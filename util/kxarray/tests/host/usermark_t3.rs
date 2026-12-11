// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T3 user-mark tier, host mirror (manual channel): bits attach to occupied slots
//! only, aggregate up the spine (parent bit = child carries any bit),
//! survive sibling edits untouched, and answer `find_marked` exactly like
//! a brute-force per-index scan.

use alloc::sync::Arc;

use kalloc_types::AllocFlags;
use krcu;

use crate::XArray;

#[test]
fn marks_roundtrip_on_occupied_slots_only() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture.
    unsafe { array.insert_with_flags(5, Arc::new(5), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture chain.
    unsafe { array.store_value(6, 6, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture chain.
    assert!(unsafe { array.set_mark(5) });
    // Empty slots carry no marks (Linux same: mark needs an entry).
    // SAFETY: exclusive fixture chain.
    assert!(!unsafe { array.set_mark(9) });
    // SAFETY: exclusive fixture chain.
    assert!(unsafe { array.clear_mark(5) });
    // SAFETY: exclusive fixture chain.
    assert!(
        !unsafe { array.clear_mark(5) },
        "a second clear reports no change"
    );
    assert!(!krcu::with_read(|scope| array.get_mark(scope, 6)));
    // Value slots are markable too (kida marks chunk entries, any kind).
    // SAFETY: exclusive fixture.
    assert!(unsafe { array.set_mark(6) });
    assert!(krcu::with_read(|scope| array.get_mark(scope, 6)));
}

#[test]
fn marks_aggregate_up_the_spine_without_disturbing_siblings() {
    let array = XArray::<Arc<usize>>::new();
    // Two full leaves under one inner root.
    for index in 0..128 {
        // SAFETY: private task fixture chain.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture.
    assert!(unsafe { array.set_mark(70) }); // child leaf of root slot 1
    // SAFETY: exclusive fixture chain.
    assert!(unsafe { array.set_mark(2) }); // child leaf of root slot 0
    // SAFETY: exclusive fixture reads the live inner root.
    let root = unsafe { &*array.root.load(core::sync::atomic::Ordering::Acquire) };
    assert!(root.height > 1, "0..127 spans an inner root");
    assert_eq!(root.user_marks() & 0b11, 0b11, "both children aggregate");
    // SAFETY: exclusive fixture chain.
    assert!(unsafe { array.clear_mark(70) });
    // SAFETY: same read contract.
    let root = unsafe { &*array.root.load(core::sync::atomic::Ordering::Acquire) };
    assert_eq!(
        root.user_marks() & 0b11,
        0b01,
        "clearing one child unsets exactly its parent bit"
    );
}

#[test]
fn find_marked_matches_brute_scan() {
    let array = XArray::<Arc<usize>>::new();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut marked: [bool; 128] = [false; 128];
    // Populate, mark a scattered subset.
    for index in 0..128 {
        // SAFETY: private task fixture chain.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    for entry in marked.iter_mut() {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *entry = (seed >> 33) % 5 < 2;
    }
    for (index, m) in marked.iter().enumerate() {
        if *m {
            // SAFETY: exclusive fixture chain.
            unsafe { array.set_mark(index) };
        }
    }
    let expected_first = (0..128).find(|i| marked[*i]);
    let got = krcu::with_read(|scope| array.find_marked(scope, 0, 127));
    assert_eq!(got, expected_first);
    // Sweep every window start: cursor answer equals the linear scan.
    for from in 0..128usize {
        let expected = (from..128).find(|i| marked[*i]);
        let step = krcu::with_read(|scope| array.find_marked(scope, from, 127));
        assert_eq!(step, expected, "sweep from {from}");
    }
    // Clear one and re-sweep its neighborhood.
    if let Some(first) = expected_first {
        // SAFETY: exclusive fixture.
        unsafe { array.clear_mark(first) };
        marked[first] = false;
        let again = krcu::with_read(|scope| array.find_marked(scope, first, 127));
        assert_eq!(again, (first..128).find(|i| marked[*i]));
    }
}

/// The auditor must also falsify user-mark aggregation drift.
#[test]
#[should_panic(expected = "user marks drift")]
fn auditor_catches_user_mark_corruption() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..128 {
        // SAFETY: host task-equivalent context, nonblocking allocation/free.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture; corrupt only the root's aggregate field.
    unsafe {
        array.set_mark(70);
        let root = &*array.root.load(core::sync::atomic::Ordering::Acquire);
        root.set_user_marks(0);
        array.check_marks_tree();
    }
}

/// Paired falsification: find_marked prunes by the aggregated bits; a
/// corrupted parent aggregate must hide the real marks behind it.
#[test]
fn find_marked_prunes_by_aggregate() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..128 {
        // SAFETY: private task fixture chain.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture chain.
    unsafe { array.set_mark(70) };
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 0, 127)),
        Some(70)
    );
    // Lie about the root's user aggregate (a false "no child is marked"):
    // the marked-slot walk prunes by that bit, so the whole second child
    // subtree disappears from the answer.
    // SAFETY: exclusive fixture reads the live root.
    let root = unsafe { &*array.root.load(core::sync::atomic::Ordering::Acquire) };
    // The lie is the test.
    root.set_user_marks(0);
    assert_eq!(
        krcu::with_read(|scope| array.find_marked(scope, 0, 127)),
        None,
        "a slot-scanning implementation would still walk in and find 70"
    );
}

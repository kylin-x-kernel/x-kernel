// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T3 allocation tier, host mirror of ut-tests/alloc_t3.rs (assertions
//! byte-identical to the kernel lane; only the test-attribute form differs):
//! exactly the first slot a brute-force null-slot scan would find (the
//! free-mark pruning is an optimization, never a semantic), reserved slots
//! stay invisible to every reader yet block reuse, and windows clamp.

use alloc::sync::Arc;

use kalloc_types::AllocFlags;
use krcu;

use crate::XArray;

#[test]
fn alloc_first_fit_walks_empty_then_gap_then_growth() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture; allocations run in task context.
    assert_eq!(
        unsafe { array.alloc_range(0, usize::MAX, AllocFlags::NOWAIT) }.unwrap(),
        0
    );
    assert!(krcu::with_read(|scope| array.is_reserved(scope, 0)));
    assert_eq!(
        unsafe { array.alloc_range(0, usize::MAX, AllocFlags::NOWAIT) }.unwrap(),
        1
    );
    // Fill the rest of the first leaf; the next alloc crosses into the
    // gap that grows below the leaf root.
    for _ in 2..64 {
        // SAFETY: same fixture contract.
        assert!(unsafe { array.alloc_range(0, usize::MAX, AllocFlags::NOWAIT) }.is_ok());
    }
    // SAFETY: same fixture contract.
    assert_eq!(
        unsafe { array.alloc_range(0, usize::MAX, AllocFlags::NOWAIT) }.unwrap(),
        64
    );
    assert_eq!(
        unsafe { array.alloc_range(0, 64, AllocFlags::NOWAIT) }.unwrap_err(),
        kerrno::KError::StorageFull
    );
}

#[test]
fn reserved_slots_hide_from_readers_and_block_reuse() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture chain.
    unsafe {
        assert_eq!(
            array
                .alloc_range(0, usize::MAX, AllocFlags::NOWAIT)
                .unwrap(),
            0
        );
        array.store_value(1, 7, AllocFlags::NOWAIT).unwrap();
        assert_eq!(
            array
                .alloc_range(0, usize::MAX, AllocFlags::NOWAIT)
                .unwrap(),
            2
        );
    }
    // The sentinel: invisible on both channels, unallocatable again.
    assert!(krcu::with_read(|scope| array.is_reserved(scope, 0)));
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 0)),
        None,
        "zero entry is hidden like xa_load hides it"
    );
    // The internal encoding keeps reservations OUT of the value channel:
    // remove_value refuses them: the reservation lives in the internal tag
    // (bits 0..1 = 10), which the value channel never matches (the v7.2
    // value-top ~0UL encoding would have leaked as the number 2^63-1).
    // SAFETY: exclusive fixture; remove_value reloads and only clears plain
    // value slots.
    let cleared = unsafe { array.remove_value(0) };
    assert_eq!(cleared, None, "a reservation is not a value slot");
    assert!(
        krcu::with_read(|scope| array.is_reserved(scope, 0)),
        "the reservation survives the value channel"
    );
    // The reservation still blocks its slot: the walk skips 0 (and 1, 2 are
    // occupied) and takes the next free.
    // SAFETY: exclusive fixture chain.
    assert_eq!(
        unsafe { array.alloc_range(0, usize::MAX, AllocFlags::NOWAIT) }.unwrap(),
        3
    );
}

#[test]
fn window_bounds_and_sentinel_ceiling() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..32 {
        // SAFETY: private task fixture chain.
        unsafe { array.store_value(index, index, AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: same contract; windows clamp both sides.
    assert_eq!(
        unsafe { array.alloc_range(0, 63, AllocFlags::NOWAIT) }.unwrap(),
        32
    );
    // SAFETY: exclusive fixture chain.
    assert_eq!(
        unsafe { array.alloc_range(40, 63, AllocFlags::NOWAIT) }.unwrap(),
        40
    );
    // A mixed window (values, a reserved internal at 32, free 33..39)
    // must answer at 33.
    // SAFETY: exclusive fixture chain.
    assert_eq!(
        unsafe { array.alloc_range(32, 39, AllocFlags::NOWAIT) }.unwrap(),
        33
    );
    // SAFETY: exclusive fixture chain.
    let spent = unsafe { array.alloc_range(32, 32, AllocFlags::NOWAIT) };
    assert!(
        spent.is_err(),
        "reserved slot alone fills a one-wide window"
    );
    // The value window keeps its FULL 63-bit ceiling: the reserved
    // sentinel lives in the internal encoding (bits 0..1 = `10`), not in
    // the value top slot.
    let ceiling = (1usize << (usize::BITS - 1)) - 1;
    // SAFETY: same contract.
    assert!(unsafe { array.store_value(100, ceiling, AllocFlags::NOWAIT) }.is_ok());
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 100)),
        Some(ceiling),
        "top value reads back"
    );
}

/// Mechanical proof of the pruning walk: after every mixed operation the
/// allocation result equals a brute-force first-null-slot scan, while the
/// tree skips full subtrees through the aggregated free bits.
#[test]
fn alloc_matches_brute_force_under_mixed_operations() {
    let array = XArray::<Arc<usize>>::new();
    let mut seed = 0x2545_F491_4BB6_4312u64;
    let limit = 300usize;
    for round in 0..400usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let roll = (seed >> 33) as usize % 100;
        if roll < 55 {
            // SAFETY: exclusive fixture access.
            let expected = unsafe { brute_first_free(&array, 0, limit) };
            // SAFETY: private task fixture; NOWAIT in task context.
            let got = unsafe { array.alloc_range(0, limit, AllocFlags::NOWAIT) };
            match expected {
                Some(idx) => assert_eq!(got.unwrap(), idx, "round {round}: first-fit mismatch"),
                None => assert!(got.is_err(), "round {round}: window must be full"),
            }
        } else if roll < 80 {
            // Store into some brute-found free slot below the limit.
            // SAFETY: exclusive fixture access.
            if let Some(idx) = unsafe { brute_first_free(&array, 0, limit) } {
                // SAFETY: exclusive fixture chain.
                unsafe { array.store_value(idx, round % 999 + 1, AllocFlags::NOWAIT) }.unwrap();
            }
        } else {
            // Clear some occupied plain-value slot (owners and reserved
            // internals are invisible to load_value, so skipped here).
            for idx in 0..limit {
                if let Some(value) = krcu::with_read(|scope| array.load_value(scope, idx))
                    .filter(|_| idx % 7 == round % 7)
                {
                    {
                        // SAFETY: exclusive fixture; remove_value reloads and
                        // only clears plain value slots.
                        assert_eq!(unsafe { array.remove_value(idx) }, Some(value));
                        break;
                    }
                }
            }
        }
    }
}

/// The ground truth: the first index whose slot pointer is null.
///
/// # Safety
/// Exclusive fixture access (test lane only).
unsafe fn brute_first_free(array: &XArray<Arc<usize>>, from: usize, max: usize) -> Option<usize> {
    (from..=max).find(|idx| {
        // SAFETY: caller's exclusive fixture access covers every lookup.
        unsafe { array.lookup(*idx) }.is_null()
    })
}

/// Paired falsification (T3 safety-mat rule): allocation reads the mark,
/// never the slot behind it. Corrupting the leaf mark field must change
/// the allocation answer — a slot-verifying scan would shrug and pass.
#[test]
#[should_panic(expected = "marks drift")]
fn alloc_prunes_by_mark_not_by_slot() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture chain.
    unsafe { array.store_value(7, 7, AllocFlags::NOWAIT) }.unwrap();
    // One occupied bit in an otherwise all-free leaf.
    // SAFETY: exclusive fixture corrupts only the aggregate field.
    let root = unsafe { &*array.root.load(core::sync::atomic::Ordering::Acquire) };
    assert_eq!(root.marks(), !(1u64 << 7));
    // The lie is the test; the setter is the same one the refresh uses.
    root.set_marks(0);
    // With the false "nothing free" mark, the window below the root's
    // coverage must come back full — although every slot 0..63 is real-free.
    // SAFETY: exclusive fixture chain.
    let lied = unsafe { array.alloc_range(0, 10, AllocFlags::NOWAIT) };
    assert!(
        lied.is_err(),
        "a mark-blind implementation would hand out 0"
    );
    // SAFETY: exclusive fixture chain.
    assert_eq!(
        unsafe { array.alloc_range(0, 100, AllocFlags::NOWAIT) }.unwrap(),
        64
    );
}

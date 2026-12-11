// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Kernel-lane contract suite for the Linux-shaped recycling pool (T4):
//! the flat form's seven accepted pins ported to chunk semantics, plus
//! the three-form state machine (value hit / upgrade / erase) and the
//! root-cause pin (a far-range request builds ONE chunk of state).
//! Mounted from kxarray-kernel-tests (kida itself has no kernel
//! consumer to link it).

use alloc::vec::Vec;

use kida::{ChunkForm, Ida, DEFAULT_DOMAIN};
use unittest::{assert, assert_eq, def_test};

/// Group 1 — empty-pool allocation is dense and starts at zero.
#[def_test]
fn alloc_is_dense_from_zero() {
    let mut pool = Ida::new();
    assert_eq!(pool.alloc(), Some(0));
    assert_eq!(pool.alloc(), Some(1));
    assert_eq!(pool.alloc(), Some(2));
    assert_eq!(pool.in_use(), 3);
    assert!(!pool.is_used(3), "nothing beyond the frontier is claimed");
}

/// Group 2 — the recycle promise: freeing the lowest id returns it on
/// the next alloc ("re-inserted device, same name").
#[def_test]
fn free_enables_lowest_reuse() {
    let mut pool = Ida::new();
    let a = pool.alloc().unwrap();
    let _b = pool.alloc().unwrap();
    let c = pool.alloc().unwrap();
    pool.free(a);
    assert_eq!(pool.lowest_free(), a);
    assert_eq!(pool.alloc(), Some(a), "freed low id is handed out first");
    pool.free(c);
    assert_eq!(pool.alloc(), Some(c));
}

/// Group 3 — ranges are honoured both ways, a range beyond the pool
/// grows INTO the range, and saturation refuses (`ida_alloc_range`).
#[def_test]
fn alloc_range_respects_the_window() {
    let mut pool = Ida::new();
    assert_eq!(pool.alloc_range(5, 3), None, "empty window has no ids");
    assert_eq!(pool.alloc_range(100, 200), Some(100), "grows towards min");
    assert_eq!(pool.alloc_range(100, 200), Some(101));
    pool.free(100);
    assert_eq!(pool.alloc_range(100, 200), Some(100), "reuse inside window");
    assert_eq!(pool.alloc_range(0, 99), Some(0), "low window allocates low");
    for _ in 102..=201 {
        assert!(pool.alloc_range(100, 201).is_some());
    }
    assert_eq!(pool.alloc_range(100, 101), None, "window is saturated");
}

/// Group 4 — form-crossing growth: allocate past the small word, free
/// holes in both storage forms, and the lowest hole wins before the
/// frontier (value-word hole, then bitmap hole, then fresh).
#[def_test]
fn reuse_beats_growth_across_forms() {
    let mut pool = Ida::new();
    let mut taken = Vec::new();
    for _ in 0..130 {
        taken.push(pool.alloc().unwrap());
    }
    assert_eq!(taken.last(), Some(&129));
    pool.free(70);
    pool.free(3);
    assert_eq!(pool.alloc(), Some(3), "the word-leaf hole is lowest");
    assert_eq!(pool.alloc(), Some(70), "then the bitmap hole");
    assert_eq!(pool.alloc(), Some(130), "only then the frontier");
}

/// Group 5 — bookkeeping invariants survive mixed traffic.
#[def_test]
fn bookkeeping_survives_mixed_traffic() {
    let mut pool = Ida::new();
    let mut held: Vec<u32> = Vec::new();
    for round in 0..64u32 {
        held.push(pool.alloc().unwrap());
        if round % 3 == 0 {
            pool.free(held[round as usize / 2].min(held[held.len() - 1]));
        }
    }
    // Bookkeeping invariant, asserted not smoked: in_use equals the true
    // occupancy census. (Counting `held` would double-count ids that were
    // freed and then re-allocated by the reuse path — the census over the
    // id range is the ground truth; all traffic stays below 64 here.)
    let mut expected: usize = 0;
    for id in 0..64u32 {
        if pool.is_used(id) {
            expected += 1;
        }
    }
    assert_eq!(pool.in_use(), expected, "in_use equals the occupancy census");
    // A fresh allocation extends the census by exactly one. (No check
    // against `held`: that list is a HISTORY — a freed id legitimately
    // reappears in it through the reuse path.)
    let extra = pool.alloc_range(0, u32::MAX).expect("domain not exhausted");
    assert!(pool.is_used(extra));
    assert_eq!(pool.in_use(), expected + 1);
    pool.free(extra);
    assert_eq!(pool.in_use(), expected);
}

/// Group 6 — constructors agree on empty state.
#[def_test]
fn constructors_agree_on_empty_state() {
    let a = Ida::new();
    let b = Ida::default();
    assert_eq!(a.in_use(), 0);
    assert_eq!(b.in_use(), 0);
    assert_eq!(a.lowest_free(), 0);
}

/// Group 7 — the bounded domain refuses far ranges without growing,
/// custom caps hold, exhaustion answers None, recycle works at the edge.
#[def_test]
fn domain_bound_rejects_far_ranges_without_growing() {
    let mut pool = Ida::new();
    assert_eq!(
        pool.alloc_range(0xFFFF_FFF0, u32::MAX),
        None,
        "a request above the cap must not allocate the pool towards it"
    );
    assert_eq!(pool.in_use(), 0, "refusal grew nothing");

    let mut tiny = Ida::with_domain(8);
    for _ in 0..8 {
        tiny.alloc().expect("fits within the 8-id domain");
    }
    assert_eq!(tiny.alloc(), None, "domain exhausted answers None");
    tiny.free(3);
    assert_eq!(tiny.alloc(), Some(3), "recycle still works at the edge");

    let mut edge = Ida::with_domain(100);
    assert_eq!(edge.alloc_range(99, 200), Some(99), "windows clip to domain");
    assert_eq!(edge.alloc_range(100, 200), None, "wholly-out windows refuse");
}

/// Group 8 (v2 form pin) — the first 63 ids of a chunk live in a
/// plain-value leaf: one slot, no `IdaBitmap` allocation (Linux
/// `xa_mk_value` fast path).
#[def_test]
fn value_leaf_is_the_small_fast_path() {
    let mut pool = Ida::new();
    for _ in 0..63 {
        pool.alloc().unwrap();
    }
    assert_eq!(pool.chunk_form(0), ChunkForm::Small, "63 bits fit the word");
    assert_eq!(pool.in_use(), 63);
    assert_eq!(pool.is_used(62), true);
    assert_eq!(pool.is_used(63), false);
}

/// Group 9 (v2 form pin) — crossing bit 63 upgrades the leaf to a full
/// bitmap carrying the word's occupancy (Linux copies `bitmap[0] = tmp`).
#[def_test]
fn crossing_bit_63_upgrades_to_bitmap() {
    let mut pool = Ida::new();
    for _ in 0..64 {
        pool.alloc().unwrap();
    }
    assert_eq!(pool.chunk_form(0), ChunkForm::Bitmap, "bit 63 forces upgrade");
    for id in 0..64 {
        assert!(pool.is_used(id), "the small word's occupancy survived upgrade");
    }
    assert_eq!(pool.alloc(), Some(64));
}

/// Group 10 (v2 form pin) — emptying a chunk erases it and the HOLE is
/// still found for reuse (the two-family mark invariants): free the
/// whole pool, then re-alloc must return dense ids, not grow.
#[def_test]
fn erased_holes_are_reused_and_memory_returns() {
    let mut pool = Ida::new();
    let mut ids = Vec::new();
    for _ in 0..2000 {
        // crosses chunk0 (1024) into chunk1, exercising both forms
        ids.push(pool.alloc().unwrap());
    }
    assert_eq!(pool.chunk_form(0), ChunkForm::Bitmap);
    assert_eq!(pool.chunk_form(1024), ChunkForm::Bitmap);
    for id in &ids {
        pool.free(*id);
    }
    assert_eq!(pool.in_use(), 0);
    assert_eq!(pool.chunk_form(0), ChunkForm::Hole, "empty chunk erased");
    assert_eq!(pool.chunk_form(1024), ChunkForm::Hole);
    // Reuse comes from the holes, dense again:
    for expected in 0..2000u32 {
        assert_eq!(pool.alloc(), Some(expected), "holes reuse before growth");
    }
}

/// Group 11 (root-cause pin, ruled) — a far-range request builds ONE
/// chunk of bitmap state; the chunks between zero and it stay unbuilt
/// holes (no 8KiB-class summons, no word-scan of the gap) and are
/// themselves reusable afterwards.
#[def_test]
fn far_range_touches_one_chunk_only() {
    let mut pool = Ida::new();
    let far = DEFAULT_DOMAIN - 1; // 65535, chunk 63
    assert_eq!(pool.alloc_range(far, far), Some(far));
    assert_eq!(pool.in_use(), 1);
    // The far chunk exists (value form: bit 1023 of its word space is
    // far-side — actually bit 1023 % 1024 = 1023 >= 63 -> bitmap form).
    assert_eq!(pool.chunk_form(far), ChunkForm::Bitmap);
    // Nothing in between was built:
    assert_eq!(pool.chunk_form(0), ChunkForm::Hole, "the gap stayed unbuilt");
    assert_eq!(pool.chunk_form(1024), ChunkForm::Hole);
    // And the gap is still findable for a later low request:
    assert_eq!(pool.alloc_range(0, 1023), Some(0), "gap reused, not skipped");
    pool.free(far);
    assert_eq!(pool.alloc_range(far, far), Some(far), "erased far hole returns");
}

/// Group 12 (round-5 O7) — a WINDOW miss must not evict the chunk's mark:
/// bits below the window stay findable for later low requests.
#[def_test]
fn window_miss_does_not_evict_the_mark() {
    let mut pool = Ida::with_domain(2048);
    for _ in 0..1024 {
        pool.alloc().unwrap();
    }
    pool.free(5); // a low hole in the (bitmap-form) chunk, marked
    assert_eq!(
        pool.alloc_range(1020, 1023),
        None,
        "the window sits fully on occupied bits above the hole"
    );
    assert_eq!(
        pool.alloc(),
        Some(5),
        "the low hole survived the unrelated window miss"
    );
}

/// Group 13 (round-5 O5) — an upgrade taking the very last bit must clear
/// the mark only on PROVEN fullness; free bits between 63 and the window
/// keep the chunk findable.
#[def_test]
fn upgrade_take_keeps_mark_when_bitmap_still_free() {
    let mut pool = Ida::new();
    for _ in 0..63 {
        pool.alloc().unwrap(); // value word fills up
    }
    assert_eq!(
        pool.alloc_range(1023, 2000),
        Some(1023),
        "the upgrade lands on bit 1023"
    );
    assert_eq!(pool.chunk_form(0), ChunkForm::Bitmap);
    assert_eq!(
        pool.alloc_range(63, 100),
        Some(63),
        "bits 63..1022 stayed marked-findable"
    );
}

/// Group 14 (round-7 O2) — an empty domain hands out nothing (and never
/// aliases id 0 through the saturating bound).
#[def_test]
fn empty_domain_allocates_nothing() {
    let mut pool = Ida::with_domain(0);
    assert_eq!(pool.alloc(), None, "no ids exist below domain 0");
    assert_eq!(pool.alloc_range(0, u32::MAX), None);
    assert_eq!(pool.in_use(), 0);
}

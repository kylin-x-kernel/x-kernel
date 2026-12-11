// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Actual storage paths without a fabricated kernel ReadScope. These fixtures
//! exclude destructive mutations while holding unscoped raw borrows.
//! Kernel tests separately exercise admission through the real RCU host.

extern crate std;

use alloc::{collections::BTreeMap, vec::Vec};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::{Barrier, mpsc},
    thread,
    time::Duration,
};

use super::*;

std::thread_local! {
    static ALLOCATION_COUNTS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[test]
fn empty_removal_storage_can_be_retained_by_its_future_owner() {
    struct Owner {
        _removal: PreparedRemove<Arc<Owner>>,
    }
    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<Owner>();
    let array = XArray::<Arc<Owner>>::new();
    // SAFETY: host allocation context; empty storage needs no RCU provider.
    let removal = unsafe { array.prepare_remove(AllocFlags::NOWAIT) }.unwrap();
    thread::spawn(move || drop(Owner { _removal: removal }))
        .join()
        .unwrap();
}

#[test]
fn removal_preparation_cancels_without_rcu_or_publication() {
    let array = XArray::<Arc<usize>>::new();
    let mut allocator = FailingAllocator {
        array: &array,
        remaining: 0,
    };
    let failure = PreparedRemove::<Arc<usize>>::with_allocator(&mut allocator);
    assert!(matches!(failure, Err(KError::NoMemory)));
    assert!(matches!(
        // SAFETY: host task-equivalent context; invalid permissions reject first.
        unsafe { array.prepare_remove(AllocFlags::from_bits_retain(1 << 31)) },
        Err(KError::InvalidInput)
    ));
    ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
    // SAFETY: host private allocation/free context; no RCU service needed.
    let prepared = unsafe { array.prepare_remove(AllocFlags::NOWAIT) }.unwrap();
    drop(prepared);
    let counts = ALLOCATION_COUNTS.with(|counts| counts.replace(None));
    assert_eq!(counts, Some((1, 1)));
    assert!(array.root.load(Ordering::Acquire).is_null());
}

#[test]
fn prepared_insert_survives_root_changes_without_allocating() {
    for key in [0, 63, 64, usize::MAX] {
        let array = XArray::<Arc<usize>>::new();
        // SAFETY: host task-equivalent context with nonblocking allocation/free.
        let prepared = unsafe { array.prepare_insert(key, AllocFlags::NOWAIT) }.unwrap();
        let other = if key == usize::MAX { 0 } else { usize::MAX };
        assert!(
            // SAFETY: primitive owner and host writer context.
            unsafe { array.insert_with_flags(other, Arc::new(other), AllocFlags::NOWAIT) }.is_ok()
        );
        let value = Arc::new(key);
        ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
        // SAFETY: same context and primitive ownership as above; key is absent.
        let result = unsafe { array.insert_prepared(value, prepared) };
        let counts = ALLOCATION_COUNTS
            .with(|counts| counts.replace(None))
            .unwrap();
        assert!(result.is_ok());
        assert_eq!(counts.0, 0);
        assert_eq!(*array.get_owned_locked(key).unwrap(), key);
        assert_eq!(*array.get_owned_locked(other).unwrap(), other);
    }
}

#[test]
fn prepared_insert_conflict_returns_owner_and_cancels_private_capacity() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host task-equivalent fixture permits private allocation/free.
    let prepared = unsafe { array.prepare_insert(7, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: primitive owner, host writer context.
    assert!(unsafe { array.insert_with_flags(7, Arc::new(9), AllocFlags::NOWAIT) }.is_ok());
    let owner = Arc::new(11);
    let offered = owner.clone();
    ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
    // SAFETY: valid context and primitive release chain; conflict must preserve it.
    let result = unsafe { array.insert_prepared(offered, prepared) };
    let counts = ALLOCATION_COUNTS
        .with(|counts| counts.replace(None))
        .unwrap();
    let (error, returned) = result.unwrap_err();
    assert_eq!(error, KError::AlreadyExists);
    assert!(Arc::ptr_eq(&owner, &returned));
    assert_eq!(counts, (0, 2 * MAX_HEIGHT as usize));
    assert_eq!(*array.get_owned_locked(7).unwrap(), 9);
}

#[test]
fn prepared_capacity_failure_releases_every_private_node() {
    let array = XArray::<Arc<usize>>::new();
    assert!(matches!(
        // SAFETY: host allocation context; invalid flags must reject before allocation.
        unsafe { array.prepare_insert(0, AllocFlags::from_bits_retain(1 << 31)) },
        Err(KError::InvalidInput)
    ));
    for remaining in 0..2 * MAX_HEIGHT as usize {
        let mut allocator = FailingAllocator {
            array: &array,
            remaining,
        };
        ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
        let result = PreparedInsert::with_allocator(usize::MAX, &mut allocator);
        let counts = ALLOCATION_COUNTS
            .with(|counts| counts.replace(None))
            .unwrap();
        assert!(matches!(result, Err(KError::NoMemory)));
        assert_eq!(counts, (remaining, remaining));
        assert!(array.root.load(Ordering::Acquire).is_null());
    }
    ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
    // SAFETY: host task-equivalent allocation and deallocation context, no RCU.
    let cancelled = unsafe { array.prepare_insert(0, AllocFlags::NOWAIT) }.unwrap();
    drop(cancelled);
    let counts = ALLOCATION_COUNTS
        .with(|counts| counts.replace(None))
        .unwrap();
    assert_eq!(counts, (2 * MAX_HEIGHT as usize, 2 * MAX_HEIGHT as usize));
    assert!(array.root.load(Ordering::Acquire).is_null());
}

#[test]
fn locked_lookup_retains_identity_without_allocating_or_rcu() {
    let array = XArray::<Arc<usize>>::new();
    assert!(array.get_owned_locked(0).is_none());
    for key in [0, 63, 64, usize::MAX] {
        let owner = Arc::new(key);
        // SAFETY: host task-equivalent fixture with primitive nonblocking release.
        assert!(unsafe { array.insert_with_flags(key, owner.clone(), AllocFlags::NOWAIT) }.is_ok());
        ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
        let retained = array.get_owned_locked(key);
        let counts = ALLOCATION_COUNTS.with(|counts| counts.replace(None));
        assert_eq!(counts, Some((0, 0)));
        let retained = retained.unwrap();
        assert!(Arc::ptr_eq(&retained, &owner));
        assert_eq!(Arc::strong_count(&owner), 3);
        assert!(array.writers.try_lock().is_some());
    }
    assert!(array.get_owned_locked(65).is_none());
    let retained = array.get_owned_locked(usize::MAX).unwrap();
    drop(array);
    assert_eq!(*retained, usize::MAX);
    assert_eq!(Arc::strong_count(&retained), 1);
}

#[test]
fn locked_lookup_overlaps_root_growth() {
    let array = XArray::<Arc<usize>>::new();
    let anchor = Arc::new(17);
    // SAFETY: host task-equivalent fixture; primitive owner cannot block on release.
    assert!(unsafe { array.insert_with_flags(0, anchor.clone(), AllocFlags::NOWAIT) }.is_ok());
    let barrier = Barrier::new(2);
    thread::scope(|threads| {
        let writer = threads.spawn(|| {
            barrier.wait();
            for bit in 0..usize::BITS {
                let key = 1usize << bit;
                assert!(
                    // SAFETY: host writer with real SMP exclusion and primitive owners.
                    unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }
                        .is_ok()
                );
            }
        });
        barrier.wait();
        for bit in 0..usize::BITS {
            assert!(Arc::ptr_eq(&array.get_owned_locked(0).unwrap(), &anchor));
            if let Some(value) = array.get_owned_locked(1usize << bit) {
                assert_eq!(*value, 1usize << bit);
            }
        }
        writer.join().unwrap();
    });
    for bit in 0..usize::BITS {
        assert_eq!(
            *array.get_owned_locked(1usize << bit).unwrap(),
            1usize << bit
        );
    }
}

#[global_allocator]
static HOST_ALLOCATOR: CountingAllocator = CountingAllocator;

// SAFETY: all storage operations delegate unchanged pointers/layouts to System.
// The const-initialized thread-local Cell only counts operations and does not
// allocate, unwind or share mutable state between concurrent test threads.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc's caller supplies a valid nonzero allocation layout.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let _ = ALLOCATION_COUNTS.try_with(|counts| {
                if let Some((allocated, freed)) = counts.get() {
                    counts.set(Some((allocated + 1, freed)));
                }
            });
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller returns a live allocation with its original layout;
        // every allocation above came directly from System without adjustment.
        unsafe { System.dealloc(pointer, layout) };
        let _ = ALLOCATION_COUNTS.try_with(|counts| {
            if let Some((allocated, freed)) = counts.get() {
                counts.set(Some((allocated, freed + 1)));
            }
        });
    }
}

struct FailingAllocator<'a, P: EntryOwner> {
    array: &'a XArray<P>,
    remaining: usize,
}

impl<P: EntryOwner> Allocator for FailingAllocator<'_, P> {
    fn allocate<T>(&mut self, value: T) -> KResult<KBox<T>> {
        assert!(self.array.writers.try_lock().is_some());
        if self.remaining == 0 {
            return Err(KError::NoMemory);
        }
        self.remaining -= 1;
        KBox::new_nowait(value)
    }
}

#[test]
fn partial_node_preparation_releases_storage_without_publication() {
    for has_anchor in [false, true] {
        let reservations = if has_anchor {
            2 * (MAX_HEIGHT as usize - 1)
        } else {
            MAX_HEIGHT as usize
        };
        for remaining in 0..reservations {
            let array = XArray::<Arc<usize>>::new();
            if has_anchor {
                assert!(
                    // SAFETY: host fixture with primitive nonblocking Arc release.
                    unsafe { array.insert_with_flags(0, Arc::new(7), AllocFlags::NOWAIT) }.is_ok()
                );
            }
            let root = array.root.load(Ordering::Acquire);
            let offered = Arc::new(9);
            let mut allocator = FailingAllocator {
                array: &array,
                remaining,
            };
            ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
            // SAFETY: no destructive concurrency; allocations use the host backend.
            let result =
                unsafe { array.insert_with_allocator(usize::MAX, offered.clone(), &mut allocator) };
            let counts = ALLOCATION_COUNTS.with(|counts| counts.replace(None));
            assert_eq!(counts, Some((remaining, remaining)));
            let (error, returned) = result.unwrap_err();
            assert_eq!(error, KError::NoMemory);
            assert!(Arc::ptr_eq(&returned, &offered));
            assert_eq!(array.root.load(Ordering::Acquire), root);
            // SAFETY: the fixture owns the array and excludes destructive mutations.
            assert!(unsafe { array.lookup(usize::MAX) }.is_null());
            drop(returned);
            assert_eq!(Arc::strong_count(&offered), 1);
        }
    }
}

#[test]
fn invalid_permissions_return_owner_before_insertion() {
    let array = XArray::<Arc<usize>>::new();
    let offered = Arc::new(7);
    let invalid = AllocFlags::from_bits_retain(1 << 31);
    // SAFETY: host fixture; invalid flags reject before allocation or RCU access.
    let (error, returned) =
        unsafe { array.insert_with_flags(0, offered.clone(), invalid) }.unwrap_err();
    assert_eq!(error, KError::InvalidInput);
    assert!(Arc::ptr_eq(&returned, &offered));
    assert!(array.root.load(Ordering::Acquire).is_null());
}

#[test]
fn radix_boundaries_and_sparse_keys_match_a_reference_map() {
    let array = XArray::<KBox<usize>>::new();
    let mut model = BTreeMap::new();
    let boundaries = (1..usize::BITS).flat_map(|bit| {
        let boundary = 1_usize << bit;
        [boundary - 1, boundary, boundary + 1]
    });
    for key in [0, usize::MAX].into_iter().chain(boundaries) {
        let value = KBox::new_nowait(key).unwrap();
        let original = core::ptr::from_ref(&*value);
        // SAFETY: host-thread test with real SMP writer exclusion; primitive
        // ownership has no blocking destructor or kernel context dependency.
        let result =
            unsafe { array.insert_with_flags(key, value, kalloc_types::AllocFlags::NOWAIT) };
        if model.insert(key, key).is_some() {
            let (error, rejected) = result.unwrap_err();
            assert_eq!(error, kerrno::KError::AlreadyExists);
            assert_eq!(core::ptr::from_ref(&*rejected), original);
        } else {
            assert!(result.is_ok());
        }
        for expected in model.keys() {
            // SAFETY: this fixture performs only insertion, never reclamation.
            let raw = unsafe { array.lookup(*expected) }.cast::<usize>();
            // SAFETY: inserted KBox remains array-owned; no removal or mutable
            // payload access exists, and the array outlives this comparison.
            assert_eq!(unsafe { raw.as_ref() }, Some(expected));
        }
    }
    // SAFETY: no destructive mutations occur in this fixture.
    assert!(unsafe { array.lookup(42) }.is_null());
}

#[test]
fn concurrent_same_key_insertion_retains_exactly_one_strong_owner() {
    let array = XArray::<Arc<usize>>::new();
    let owners: Vec<_> = (0..4).map(Arc::new).collect();
    let barrier = Barrier::new(owners.len());
    thread::scope(|threads| {
        let handles: Vec<_> = owners
            .iter()
            .map(|owner| {
                let barrier = &barrier;
                let array = &array;
                threads.spawn(move || {
                    let offered = owner.clone();
                    barrier.wait();
                    // SAFETY: host task-equivalent context, primitive Arc release,
                    // real SMP lock; array remains alive through all thread joins.
                    match unsafe {
                        array.insert_with_flags(
                            usize::MAX,
                            offered,
                            kalloc_types::AllocFlags::NOWAIT,
                        )
                    } {
                        Ok(()) => true,
                        Err((error, returned)) => {
                            assert_eq!(error, kerrno::KError::AlreadyExists);
                            assert!(Arc::ptr_eq(&returned, owner));
                            false
                        }
                    }
                })
            })
            .collect();
        let wins = handles
            .into_iter()
            .map(|handle| usize::from(handle.join().unwrap()))
            .sum::<usize>();
        assert_eq!(wins, 1);
    });
    // SAFETY: all writers joined and this fixture never retires entries.
    let stored = unsafe { array.lookup(usize::MAX) }.cast::<usize>();
    for owner in &owners {
        assert_eq!(
            Arc::strong_count(owner),
            if Arc::as_ptr(owner) == stored { 2 } else { 1 }
        );
    }
    drop(array);
    assert!(owners.iter().all(|owner| Arc::strong_count(owner) == 1));
}

#[test]
fn root_growth_preserves_an_existing_payload_borrow() {
    let array = XArray::<KBox<u8>>::new();
    assert!(
        // SAFETY: primitive payload and host allocator, no kernel context needed.
        unsafe {
            array.insert_with_flags(
                0,
                KBox::new_nowait(7).unwrap(),
                kalloc_types::AllocFlags::NOWAIT,
            )
        }
        .is_ok()
    );
    // SAFETY: only insertions follow; array retains this path and owner.
    let raw = unsafe { array.lookup(0) }.cast::<u8>();
    // SAFETY: insertion-only storage retains the KBox through array destruction;
    // later growth modifies atomic links, never the borrowed payload.
    let borrowed = unsafe { &*raw };
    for bit in (6..usize::BITS).step_by(6) {
        assert!(
            // SAFETY: same host context and primitive ownership as above.
            unsafe {
                array.insert_with_flags(
                    1 << bit,
                    KBox::new_nowait(9).unwrap(),
                    kalloc_types::AllocFlags::NOWAIT,
                )
            }
            .is_ok()
        );
        assert_eq!(*borrowed, 7);
        // SAFETY: only insertion occurs, retaining all previously published nodes.
        assert_eq!(unsafe { array.lookup(0) }.cast::<u8>(), raw);
    }
    // The align-4 ZST (not bare `()`): slot bits 0..1 belong to the tag
    // tier, so the owner-entry contract refuses align-1 dangling pointers
    // at runtime; this fixture documents that by using a compliant type.
    #[repr(align(4))]
    #[derive(Debug, PartialEq, Eq)]
    struct AlignedZst;
    let units = XArray::<KBox<AlignedZst>>::new();
    for key in [0, 64, usize::MAX] {
        assert!(
            // SAFETY: unit has no destructor and ZST KBox requires no deallocation.
            unsafe {
                units.insert_with_flags(
                    key,
                    KBox::new_nowait(AlignedZst).unwrap(),
                    kalloc_types::AllocFlags::NOWAIT,
                )
            }
            .is_ok()
        );
        // SAFETY: insertion-only fixture retains the path and aligned ZST owner.
        let raw = unsafe { units.lookup(key) }.cast::<AlignedZst>();
        // SAFETY: the array retains this aligned ZST owner throughout the borrow.
        assert_eq!(unsafe { raw.as_ref() }, Some(&AlignedZst));
    }
}

#[test]
fn next_owned_locked_is_inclusive_sparse_and_monotonic() {
    let array = XArray::<Arc<usize>>::new();
    let keys = [0usize, 63, 64, 4095, 4096, 1usize << 60, usize::MAX];
    for key in keys {
        // SAFETY: host task-equivalent fixture with primitive nonblocking owners.
        assert!(unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.is_ok());
    }

    assert_eq!(array.get_next_owned_locked(0).map(|(key, _)| key), Some(0));
    assert_eq!(array.get_next_owned_locked(1).map(|(key, _)| key), Some(63));
    assert_eq!(
        array.get_next_owned_locked(63).map(|(key, _)| key),
        Some(63)
    );
    assert_eq!(
        array.get_next_owned_locked(64).map(|(key, _)| key),
        Some(64)
    );
    assert_eq!(
        array.get_next_owned_locked(65).map(|(key, _)| key),
        Some(4095)
    );
    assert_eq!(
        array.get_next_owned_locked(4096).map(|(key, _)| key),
        Some(4096)
    );
    assert_eq!(
        array
            .get_next_owned_locked((1usize << 60) + 1)
            .map(|(key, _)| key),
        Some(usize::MAX)
    );
    assert_eq!(
        array.get_next_owned_locked(usize::MAX).map(|(key, _)| key),
        Some(usize::MAX)
    );
    assert_eq!(
        *array.get_next_owned_locked(usize::MAX).unwrap().1,
        usize::MAX
    );

    let mut cursor = 0usize;
    let mut seen = Vec::new();
    while let Some((key, owner)) = array.get_next_owned_locked(cursor) {
        assert_eq!(*owner, key);
        seen.push(key);
        cursor = match key.checked_add(1) {
            Some(next) => next,
            None => break,
        };
    }
    assert_eq!(seen, keys);
}

#[test]
fn next_owned_locked_empty_and_after_root_cover_are_none() {
    let array = XArray::<Arc<usize>>::new();
    assert!(array.get_next_owned_locked(0).is_none());
    assert!(array.get_next_owned_locked(usize::MAX).is_none());
    // SAFETY: host fixture; primitive owner.
    assert!(unsafe { array.insert_with_flags(7, Arc::new(7), AllocFlags::NOWAIT) }.is_ok());
    assert!(array.get_next_owned_locked(8).is_none());
    assert_eq!(array.get_next_owned_locked(7).map(|(key, _)| key), Some(7));
}

#[test]
fn next_owned_locked_survives_withdrawal_and_keeps_retained_owner() {
    let array = XArray::<Arc<usize>>::new();
    for key in [0usize, 64, usize::MAX] {
        // SAFETY: host fixture; primitive owner.
        assert!(unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.is_ok());
    }
    let retained = array.get_next_owned_locked(0).unwrap().1;
    // SAFETY: host fixture excludes all other readers; test-only quiescent removal.
    let removed = unsafe { array.take_quiescent_fixture(0) }.unwrap();
    assert_eq!(*removed, 0);
    drop(removed);
    assert_eq!(*retained, 0);
    assert_eq!(Arc::strong_count(&retained), 1);
    assert_eq!(array.get_next_owned_locked(0).map(|(key, _)| key), Some(64));
    // SAFETY: same test-only quiescent removal.
    assert!(unsafe { array.take_quiescent_fixture(64) }.is_some());
    // SAFETY: same test-only quiescent removal.
    assert!(unsafe { array.take_quiescent_fixture(usize::MAX) }.is_some());
    assert!(array.get_next_owned_locked(0).is_none());
}

#[test]
fn next_owned_locked_does_not_allocate() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture; primitive owner.
    assert!(
        unsafe { array.insert_with_flags(usize::MAX, Arc::new(1), AllocFlags::NOWAIT) }.is_ok()
    );
    ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
    let found = array.get_next_owned_locked(0);
    let counts = ALLOCATION_COUNTS.with(|counts| counts.replace(None));
    assert_eq!(counts, Some((0, 0)));
    assert_eq!(found.unwrap().0, usize::MAX);
}

#[test]
fn next_owned_locked_scans_slots_not_the_numeric_key_range() {
    let array = XArray::<Arc<usize>>::new();
    for key in [1usize << 60, usize::MAX] {
        // SAFETY: host fixture; primitive owner.
        assert!(unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }.is_ok());
    }
    let before = array.next_slot_inspections();
    assert_eq!(
        array.get_next_owned_locked(0).map(|(key, _)| key),
        Some(1usize << 60)
    );
    let inspected = array.next_slot_inspections() - before;
    assert!(
        inspected < 128,
        "sparse traversal inspected {inspected} slots for high keys"
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrowthStage {
    LowPublished,
    HighPublished,
}

#[test]
fn next_owned_locked_overlaps_root_growth_with_exact_sparse_results() {
    const LOW: [usize; 5] = [0, 1, 63, 64, 65];
    const HIGH: [usize; 4] = [1usize << 10, 1usize << 20, 1usize << 60, usize::MAX];
    const STAGE_TIMEOUT: Duration = Duration::from_secs(30);
    let array = XArray::<Arc<usize>>::new();
    let (published, stages) = mpsc::channel::<GrowthStage>();
    thread::scope(|threads| {
        let writer = threads.spawn({
            let array = &array;
            // The sole sender moves into the writer. A writer panic drops it and
            // disconnects the reader immediately instead of leaving the outer
            // scope holding a live sender.
            move || {
                for key in LOW {
                    // SAFETY: real host SMP writer exclusion and primitive owner.
                    assert!(
                        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }
                            .is_ok()
                    );
                }
                // One-way notification: the writer never waits for the reader, so a
                // reader assertion failure cannot strand this thread in scope join.
                let _ = published.send(GrowthStage::LowPublished);
                for key in HIGH {
                    // SAFETY: real host SMP writer exclusion and primitive owner.
                    assert!(
                        unsafe { array.insert_with_flags(key, Arc::new(key), AllocFlags::NOWAIT) }
                            .is_ok()
                    );
                }
                let _ = published.send(GrowthStage::HighPublished);
            }
        });

        assert_eq!(
            stages.recv_timeout(STAGE_TIMEOUT).unwrap(),
            GrowthStage::LowPublished
        );
        // These queries are known to follow the low insertion stage. High keys
        // are larger than every bound here, so a concurrent high branch cannot
        // change the expected successor.
        for (start, expected) in [(0, 0), (1, 1), (2, 63), (64, 64), (65, 65)] {
            let (key, owner) = array.get_next_owned_locked(start).unwrap();
            assert_eq!(key, expected);
            assert_eq!(*owner, key);
        }

        assert_eq!(
            stages.recv_timeout(STAGE_TIMEOUT).unwrap(),
            GrowthStage::HighPublished
        );
        // These starts exercise newly published high branches and gaps.
        for (start, expected) in [
            (2, 63),
            (66, 1usize << 10),
            (1usize << 10, 1usize << 10),
            (1usize << 20, 1usize << 20),
            ((1usize << 60) + 1, usize::MAX),
            (usize::MAX, usize::MAX),
        ] {
            let (key, owner) = array.get_next_owned_locked(start).unwrap();
            assert_eq!(key, expected);
            assert_eq!(*owner, key);
        }
        writer.join().unwrap();
    });

    let expected = [LOW.as_slice(), HIGH.as_slice()].concat();
    let mut actual = Vec::new();
    let mut cursor = 0usize;
    while let Some((key, owner)) = array.get_next_owned_locked(cursor) {
        assert_eq!(*owner, key);
        actual.push(key);
        cursor = match key.checked_add(1) {
            Some(next) => next,
            None => break,
        };
    }
    assert_eq!(actual, expected);
}

#[test]
fn next_owned_locked_rejects_keys_beyond_a_small_root() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture; primitive owner.
    assert!(unsafe { array.insert_with_flags(7, Arc::new(7), AllocFlags::NOWAIT) }.is_ok());
    assert!(array.get_next_owned_locked(8).is_none());
    assert!(array.get_next_owned_locked(64).is_none());
    assert!(array.get_next_owned_locked(usize::MAX).is_none());
}

#[test]
fn next_owned_locked_owner_survives_array_destruction() {
    let array = XArray::<Arc<usize>>::new();
    let external = Arc::new(9);
    // SAFETY: host fixture; primitive owner.
    assert!(
        unsafe { array.insert_with_flags(usize::MAX, external.clone(), AllocFlags::NOWAIT) }
            .is_ok()
    );
    let retained = array.get_next_owned_locked(usize::MAX).unwrap().1;
    drop(array);
    assert!(Arc::ptr_eq(&retained, &external));
    assert_eq!(*retained, 9);
    drop(retained);
    assert_eq!(Arc::strong_count(&external), 1);
}

#[repr(align(2))]
#[derive(Debug)]
struct OddUnit;

/// R1/R2 pin (CG-021): an owner whose address carries tag bits is refused
/// AT RUNTIME with the owner handed back. Deterministic by construction: a
/// KBox of an align-2 ZST dangles at address 2 — the internal-tag band —
/// in every profile and on every allocator (an Arc could not pin this: its
/// header makes the storage 8-aligned whatever the payload align is).
#[test]
fn underaligned_owner_is_refused_at_runtime() {
    let array = XArray::<KBox<OddUnit>>::new();
    let owned = KBox::new_nowait(OddUnit).unwrap();
    // SAFETY: private task fixture; ZST KBox has a trivial release chain.
    let refused = unsafe { array.insert_with_flags(0, owned, AllocFlags::NOWAIT) };
    match refused {
        Err((crate::KError::InvalidInput, back)) => drop(back),
        other => assert!(
            false,
            "an align-2 dangling owner must be refused at runtime, got {other:?}"
        ),
    }
}

/// O1 pin — `insert_prepared` is not a check exemption: the same align-2
/// dangling KBox is refused on the prepared adoption path too.
#[test]
fn insert_prepared_refuses_tagged_owner() {
    let array = XArray::<KBox<OddUnit>>::new();
    let owned = KBox::new_nowait(OddUnit).unwrap();
    // SAFETY: private task fixture.
    let prepared = unsafe { array.prepare_insert(0, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: private task fixture; preparation is consumed on every outcome.
    let result = unsafe { array.insert_prepared(owned, prepared) };
    match result {
        Err((crate::KError::InvalidInput, back)) => drop(back),
        other => assert!(
            false,
            "prepared adoption must run the same tag check, got {other:?}"
        ),
    }
}

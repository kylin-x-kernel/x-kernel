// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host fixtures retain every detached allocation until all borrows end.
//! They exercise real links but do not pretend to run a kernel grace period.

extern crate std;

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn append<T: Send + Sync + 'static>(list: &RcuList<T>, value: T) {
    // SAFETY: host fixture uses normal threads and a real SMP spinlock; no IRQ
    // entry or reentrant list writer exists. Entry preparation is outside it.
    unsafe { list.push_back(Entry::new_nowait(value).unwrap()) };
}

/// Host-only traversal: the caller retains every reachable allocation for the
/// returned borrow's lifetime, standing in for a grace period on this lane.
fn view<T: Send + Sync + 'static>(list: &RcuList<T>) -> Iter<'_, T> {
    list.fixture_view()
}

fn withdraw<'l, T: Send + Sync + 'static>(
    list: &RcuList<T>,
    mut predicate_fn: impl FnMut(&T) -> bool,
) -> Option<Unlinked<'l, Node<T>>> {
    // SAFETY: this fixture retains every node of the chain for `'l`, which is the
    // lifetime the enclosing borrow of `list` provides to the test.
    list.withdraw(&mut predicate_fn, unsafe { Protection::new() })
}

/// Reclaims one detached node; the fixture has ended all old borrows.
fn reclaim<T: Send + Sync + 'static>(detached: Unlinked<'_, Node<T>>) {
    let raw = detached.into_raw().cast_mut();
    // SAFETY: the token is the only handle on this allocation, every borrow ended,
    // and the address came from the entry's own `KBox::into_raw`.
    drop(unsafe { KBox::from_raw(raw) });
}

#[test]
fn append_preserves_order_and_empty_end() {
    let list = RcuList::new();
    // An empty list walks to nothing, and nothing is reclaimed in this fixture.
    assert_eq!(view(&list).count(), 0);
    for value in 0..4 {
        append(&list, value);
    }
    assert_eq!(view(&list).copied().collect::<Vec<_>>(), [0, 1, 2, 3]);
}

#[test]
fn removed_current_and_successor_keep_old_path() {
    let list = RcuList::new();
    for value in 0..4 {
        append(&list, value);
    }
    let mut reader = view(&list);
    assert_eq!(reader.next(), Some(&0));
    let removed_b = withdraw(&list, |value| *value == 1);
    let removed_c = withdraw(&list, |value| *value == 2);
    assert_eq!(reader.copied().collect::<Vec<_>>(), [1, 2, 3]);
    // The live list owns 0 and 3; the two detached nodes are still retained here.
    assert_eq!(view(&list).copied().collect::<Vec<_>>(), [0, 3]);
    // Every old iterator use ended, and each token owns one removed node.
    reclaim(removed_b.expect("middle entry"));
    reclaim(removed_c.expect("later entry"));
}

#[test]
fn removing_head_tail_and_last_repairs_append_position() {
    let list = RcuList::new();
    append(&list, 0);
    append(&list, 1);
    let head = withdraw(&list, |value| *value == 0);
    let tail = withdraw(&list, |value| *value == 1);
    assert!(list.head.is_empty());
    assert!(list.writers.lock().tail.is_none());
    append(&list, 2);
    // The new entry stays linked and nothing is reclaimed before this walk.
    assert_eq!(view(&list).copied().collect::<Vec<_>>(), [2]);
    // No readers of either withdrawn entry exist in this fixture.
    reclaim(head.expect("head entry"));
    reclaim(tail.expect("tail entry"));
}

#[test]
fn absent_match_does_not_change_ownership() {
    let list = RcuList::new();
    append(&list, 3);
    assert!(withdraw(&list, |value| *value == 4).is_none());
    // No node was detached or freed by a miss.
    assert_eq!(view(&list).copied().collect::<Vec<_>>(), [3]);
}

struct CountDrop(Arc<AtomicUsize>);
impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn prepared_live_and_retired_owners_release_once() {
    std::println!(
        "RCU_LIST_STORAGE usize_node_bytes={} arc_node_bytes={} entry_allocations=1 \
         retirement_allocations=0",
        core::mem::size_of::<Node<usize>>(),
        core::mem::size_of::<Node<Arc<usize>>>(),
    );
    let drops = Arc::new(AtomicUsize::new(0));
    drop(Entry::new_nowait(CountDrop(drops.clone())).unwrap());
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    let list = RcuList::new();
    append(&list, CountDrop(drops.clone()));
    append(&list, CountDrop(drops.clone()));
    let detached = withdraw(&list, |_| true);
    drop(list);
    assert_eq!(drops.load(Ordering::Relaxed), 2);
    reclaim(detached.expect("one detached entry"));
    assert_eq!(drops.load(Ordering::Relaxed), 3);
}

#[test]
fn concurrent_writers_publish_each_entry_once() {
    let list = RcuList::new();
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let list = &list;
            scope.spawn(move || {
                for item in 0..32 {
                    append(list, writer * 32 + item);
                }
            });
        }
    });

    let mut values = view(&list).copied().collect::<Vec<_>>();
    values.sort_unstable();
    assert_eq!(values, (0..128).collect::<Vec<_>>());
}

#[test]
fn concurrent_unlink_preserves_borrowed_values_and_cursor() {
    let list = RcuList::new();
    for value in 0..4 {
        append(&list, value);
    }
    let phase = std::sync::Barrier::new(2);
    let mut removed: [Option<Unlinked<'_, Node<usize>>>; 2] = [None, None];
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // The coordinator retains every detached allocation until this thread
            // joins: the fixture supplies lifetime, not a fake grace period.
            let mut cursor = view(&list);
            let first = cursor.next();
            phase.wait();
            phase.wait();
            assert_eq!(first, Some(&0));
            assert_eq!(cursor.copied().collect::<Vec<_>>(), [1, 2, 3]);
        });
        phase.wait();
        removed[0] = withdraw(&list, |value| *value == 1);
        removed[1] = withdraw(&list, |value| *value == 2);
        phase.wait();
    });
    for detached in removed {
        // The reader thread joined, so each detached allocation is reclaimed once.
        reclaim(detached.expect("both entries matched"));
    }
}

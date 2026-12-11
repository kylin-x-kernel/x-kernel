// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host-runnable suite for the klist roster contract: roster-owned
//! handle-keyed nodes, walk-pinned klist iteration with the documented
//! stop-on-cursor-removal contract, idempotent listing, count coherence,
//! and the guard/unsized instantiation axes.
//!
//! These tests need no kernel context (lists, arcs, atomics only), so
//! klist rides the host lane like kbus. The seven generic groups re-run
//! the accepted bus-roster probes (`drivers/base/kbus/tests/kbus_inventory.rs`)
//! against the base itself; groups 8-9 carry the two design claims that no
//! bus probe covered (the guard parameter and `?Sized` handles); group 10
//! pins the `find` contract (first-hit scan returning the pinned handle).

use std::sync::Arc;

use klist::KList;
use kspin::NoPreemptIrqSave;

/// The handle side the suite lists: `dyn Named` keeps every core group on
/// the unsized shape the roster is designed for (the batch-1 consumers
/// list `Arc<dyn BusDevice>`-style handles).
trait Named: Send + Sync {
    fn name(&self) -> &'static str;
}

struct Item {
    name: &'static str,
}

impl Named for Item {
    fn name(&self) -> &'static str {
        self.name
    }
}

fn item(name: &'static str) -> Arc<Item> {
    Arc::new(Item { name })
}

/// Group 1 — listing: the handle lands on the roster and the walk hands
/// back the very handle inserted.
#[test]
fn insert_lists_by_handle() {
    let list = KList::<dyn Named>::new();
    let it = item("a");
    let handle: Arc<dyn Named> = it;
    list.insert(handle.clone());
    assert_eq!(list.count(), 1);
    let listed = list.walk().next().expect("one listing");
    assert!(Arc::ptr_eq(&listed, &handle));
}

/// Group 2 — re-insertion is idempotent: the same allocation is never
/// double-listed.
#[test]
fn re_insert_is_idempotent() {
    let list = KList::<dyn Named>::new();
    let handle: Arc<dyn Named> = item("a");
    list.insert(handle.clone());
    list.insert(handle);
    assert_eq!(list.count(), 1, "the roster never double-lists");
    assert_eq!(list.walk().count(), 1, "and lists it exactly once");
}

/// Group 3 — removal: the listed handle comes back, the unlisted one
/// removes nothing, and the roster is already clean at the moment the
/// caller receives the handle (the base is silent by ruling; a consumer's
/// detach notification runs after this call, on the returned handle).
#[test]
fn remove_returns_handle_and_absent_removes_nothing() {
    let list = KList::<dyn Named>::new();
    let handle: Arc<dyn Named> = item("a");
    list.insert(handle.clone());
    let back = list.remove(&handle).expect("listed handle removes");
    assert!(Arc::ptr_eq(&back, &handle));
    assert_eq!(list.count(), 0, "unlinked before the caller got the handle");
    assert!(list.walk().next().is_none(), "and invisible to fresh walks");
    assert!(
        list.remove(&handle).is_none(),
        "an unlisted handle removes nothing"
    );
    // A consumer-style notify on the detached handle still works by name.
    assert_eq!(back.name(), "a");
}

/// Group 4 — identity is the handle, not the payload: twins are two
/// listings and link order is insertion order.
#[test]
fn identity_is_handle_not_name() {
    let a: Arc<dyn Named> = item("twin");
    let b: Arc<dyn Named> = item("twin");
    assert!(!Arc::ptr_eq(&a, &b), "same name is not the same handle");
    let list = KList::<dyn Named>::new();
    list.insert(a.clone());
    list.insert(b.clone());
    assert_eq!(list.count(), 2, "twins are two listings");
    let mut walk = list.walk();
    let first = walk.next().expect("first listed");
    let second = walk.next().expect("second listed");
    assert!(Arc::ptr_eq(&first, &a), "link order is insertion order");
    assert!(Arc::ptr_eq(&second, &b));
    assert!(walk.next().is_none(), "the walk ends where the roster does");
    assert!(list.remove(&a).is_some());
    assert!(list.remove(&b).is_some(), "handles address listings");
}

/// Group 5 — walk protocol under change, observed through refcount
/// probes: the cursor's node is pinned by the walk (its anchor), the
/// yielded handle is a value-level clone on its own account; removing a
/// node BEHIND the cursor is skipped over, removing the CURRENT node ends
/// the walk, and the node's memory dies exactly when roster and walk have
/// both let go — while held handles keep the VALUE alive.
#[test]
fn walk_pins_survive_concurrent_removal() {
    let list = KList::<dyn Named>::new();
    let a = item("a");
    let dyn_a: Arc<dyn Named> = a.clone();
    list.insert(dyn_a.clone());
    let b = item("b");
    let dyn_b: Arc<dyn Named> = b.clone();
    list.insert(dyn_b.clone());
    let c = item("c");
    let dyn_c: Arc<dyn Named> = c.clone();
    list.insert(dyn_c.clone());
    assert_eq!(Arc::strong_count(&a), 3, "local + key + roster node");

    let mut walk = list.walk();
    let first = walk.next().expect("a is first");
    assert_eq!(first.name(), "a");
    assert_eq!(
        Arc::strong_count(&a),
        4,
        "first rides the roster node's handle"
    );

    // Remove b while the cursor sits on a: the walk skips the hole.
    drop(list.remove(&dyn_b).expect("b listed and removes"));
    let second = walk.next().expect("a's successor skips unlinked b");
    assert_eq!(second.name(), "c");
    assert_eq!(
        Arc::strong_count(&a),
        4,
        "the anchor moving off changes nothing afoot: roster + public handles"
    );

    // Remove c while it IS the cursor's node: the walk ends there (the
    // documented stop-instead-of-relink contract), and a's node dies with
    // the anchor moving off it, never touching the held handle.
    drop(list.remove(&dyn_c).expect("c listed and removes"));
    assert!(
        walk.next().is_none(),
        "current-node removal ends the walk (documented contract)"
    );
    assert_eq!(
        Arc::strong_count(&c),
        3,
        "local + key + the yielded value-level handle"
    );
    drop(second);
    assert_eq!(Arc::strong_count(&c), 2, "c's node is gone; values stay");

    // Unlisting a leaves only the public handles: the yielded `first`
    // keeps the VALUE alive without ever having pinned the node.
    drop(list.remove(&dyn_a).expect("a listed and removes"));
    assert_eq!(Arc::strong_count(&a), 3, "local + key + first");
    drop(first);
    assert_eq!(Arc::strong_count(&a), 2);
    drop(walk);
}

/// Group 6 — the lock-guarded count agrees with a fresh walk through the
/// whole churn.
#[test]
fn count_matches_walk() {
    let list = KList::<dyn Named>::new();
    assert_eq!(list.count(), list.walk().count(), "empty is coherent");
    let a: Arc<dyn Named> = item("a");
    let b: Arc<dyn Named> = item("b");
    list.insert(a.clone());
    list.insert(b.clone());
    assert_eq!(list.count(), 2);
    assert_eq!(list.count(), list.walk().count());
    drop(list.remove(&a));
    assert_eq!(list.count(), 1, "and still coherent after removals");
    assert_eq!(list.count(), list.walk().count());
    drop(list.remove(&b));
    assert_eq!(list.count(), 0);
    assert_eq!(list.count(), list.walk().count());
}

/// Group 7 — compile-time threadability pin: rosters are shared across
/// threads behind their locks (the bus rosters learned that Cell-based
/// links silently un-Send the whole object until the safety proofs are
/// stated). Walks are deliberately NOT asserted: a `KWalk` carries its
/// own anchor pin, so it stays thread-local by shape. Note on scope: on
/// the host lane every kspin guard aliases the same `NoOp`, so the second
/// assertion is one spelling of the first type; it pins that the named
/// guard still yields a threadable roster, nothing more.
#[test]
fn klist_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<KList<dyn Named>>();
    assert_send_sync::<KList<dyn Named, NoPreemptIrqSave>>();
}

/// Group 8 — the irq-guard spelling instantiates and the roster API
/// round-trips through it. Scope note: on the host lane `NoPreempt` and
/// `NoPreemptIrqSave` are THE SAME TYPE (both alias `NoOp`,
/// task/kspin/src/guard/types.rs:195-199), so this group cannot and does
/// not verify the guard axis behaviourally. The axis is pinned at compile
/// time inside `list.rs` (the `_guard_reaches_the_lock` coercion: a
/// phantom-`G` implementation fails the KERNEL build, where the guard
/// types are distinct), and gains behavioural coverage through kernel
/// consumers' UT-mirror lanes. Real interrupt semantics belong to
/// kspin's own suites.
#[test]
fn irq_guard_roster_behaves() {
    let list = KList::<dyn Named, NoPreemptIrqSave>::new();
    let a: Arc<dyn Named> = item("a");
    let b: Arc<dyn Named> = item("b");
    list.insert(a.clone());
    list.insert(b.clone());
    assert_eq!(list.count(), 2);
    assert_eq!(list.walk().count(), 2);
    assert!(Arc::ptr_eq(&list.remove(&a).expect("listed"), &a));
    assert_eq!(list.count(), 1);
}

/// Group 9 — the sized handle shape compiles and behaves too (`?Sized`
/// is a widening, not a requirement).
#[test]
fn sized_handles_round_trip() {
    let list: KList<Item> = KList::new();
    let a = item("a");
    list.insert(a.clone());
    let listed = list.walk().next().expect("one listing");
    assert!(Arc::ptr_eq(&listed, &a));
    assert!(Arc::ptr_eq(&list.remove(&a).expect("listed"), &a));
    assert_eq!(list.count(), 0);
}

/// Group 10 — `find`: predicate scan over the anchor protocol. First hit
/// in link order wins, the returned handle IS the live listing (pinned
/// value clone, not a re-lookup key), removals reshuffle who answers, and
/// a drained roster misses. The predicate runs between walk steps — never
/// under the lock.
#[test]
fn find_returns_first_pinned_handle() {
    let list = KList::<dyn Named>::new();
    let a: Arc<dyn Named> = item("a");
    let b: Arc<dyn Named> = item("b");
    list.insert(a.clone());
    list.insert(b.clone());

    let hit = list.find(|d| d.name() == "b").expect("predicate matches b");
    assert!(Arc::ptr_eq(&hit, &b), "the handle itself, pinned");
    assert!(list.find(|d| d.name() == "zz").is_none(), "a miss is None");

    // First-hit semantics on indistinguishable payloads: link order wins,
    // and the survivor answers once the first twin departs.
    let t1: Arc<dyn Named> = item("twin");
    let t2: Arc<dyn Named> = item("twin");
    let twins = KList::<dyn Named>::new();
    twins.insert(t1.clone());
    twins.insert(t2.clone());
    assert!(
        Arc::ptr_eq(&twins.find(|d| d.name() == "twin").unwrap(), &t1),
        "the earlier listing answers first"
    );
    drop(twins.remove(&t1).expect("first twin removes"));
    assert!(
        Arc::ptr_eq(&twins.find(|d| d.name() == "twin").unwrap(), &t2),
        "after the first twin departs, the survivor answers"
    );
    drop(twins.remove(&t2));
    assert!(
        twins.find(|d| d.name() == "twin").is_none(),
        "drained is drained"
    );
}

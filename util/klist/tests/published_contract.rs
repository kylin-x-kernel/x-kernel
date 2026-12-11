// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Host-runnable suite for the published operation set (`src/published.rs`):
//! acquire/release traversal over the base link, a detach that leaves the detached
//! node's own forward edge intact, the `Unlinked` handoff type, and the caller-
//! certified protection window.
//!
//! Scope notes, stated rather than hidden:
//! - the base dependency owns the ordering and the detach discipline; this suite
//!   checks the facade klist adds, which is what consumers actually call;
//! - liveness comes from `Box` nodes whose only handle sits in their edge until a
//!   group reclaims them, which is what makes each `Protection` honest here. The suite
//!   therefore checks ordering and the detach shape, NOT that a grace period ended;
//! - group 5 is the only concurrent group and its reader takes **no lock**: the head
//!   edge lives outside the writer's mutex, so the walk and the topology changes
//!   genuinely overlap. Exhaustive interleaving coverage of the memory order lives in
//!   `tests/models/`, which is where a weakened ordering can actually be caught.

use std::{
    ptr::NonNull,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use klist::{Protection, Published, RcuLink, RcuLinked, Unlinked};

/// A published node: payload plus the base edge, placed mid-struct so nothing may
/// assume where the edge sits. `drops` is bumped by the destructor itself, so a
/// suite that frees a node twice, or never frees it, cannot report a clean count.
struct Item {
    drops: Arc<AtomicUsize>,
    link: RcuLink<Item>,
    value: u32,
}

impl Drop for Item {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

impl RcuLinked for Item {
    fn rcu_link(&self) -> &RcuLink<Self> {
        &self.link
    }
}

/// Writer-side bookkeeping: the tail edge to append at, and the ledger of every
/// address published, which is what lets a group free each node exactly once.
struct State {
    tail: Option<NonNull<Item>>,
    published: Vec<*mut Item>,
}

// SAFETY: the tail and the ledger are reached only through the fixture's mutex, so
// no two threads hold them at once. The nodes they name are `Item`, which is
// `Send + Sync` because it is an atomic edge plus plain data.
unsafe impl Send for State {}

/// One chain. The head edge sits OUTSIDE the mutex on purpose: a published chain is
/// readable without exclusion, and a test that locked around its own walk would not
/// be testing that.
struct Fixture {
    head: RcuLink<Item>,
    state: Mutex<State>,
    drops: Arc<AtomicUsize>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            head: RcuLink::new(),
            state: Mutex::new(State {
                tail: None,
                published: Vec::new(),
            }),
            drops: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Publish a fresh node at the tail. Returns its address.
    fn push(&self, value: u32) -> *mut Item {
        let node = Box::into_raw(Box::new(Item {
            drops: Arc::clone(&self.drops),
            link: RcuLink::new(),
            value,
        }));
        let mut state = self.lock();
        let edge: &RcuLink<Item> = match state.tail {
            // SAFETY: the mutex is this chain's writer exclusion, and the recorded
            // tail addresses a live published node of this chain.
            Some(tail) => unsafe { &tail.as_ref().link },
            None => &self.head,
        };
        // SAFETY: same exclusion; the node is initialized, published nowhere, and the
        // edge belongs to this chain.
        unsafe { edge.publish_node(node) };
        // SAFETY: `Box::into_raw` output is non-null.
        state.tail = Some(unsafe { NonNull::new_unchecked(node) });
        state.published.push(node);
        node
    }

    /// Detach the head node under the writer exclusion.
    fn detach_head(&self, window: Protection<'static>) -> Option<Unlinked<'static, Item>> {
        let mut state = self.lock();
        // SAFETY: the mutex is this chain's writer exclusion, held across the detach.
        let detached = unsafe { self.head.detach(window) };
        if self.head.is_empty() {
            // Nothing is published any more, so the next push starts a fresh chain.
            state.tail = None;
        }
        detached
    }

    /// A window in which nothing this chain reaches can be freed: storage is only ever
    /// taken back inside `reclaim`, which runs after every borrow and thread is done.
    fn proof(&self) -> Protection<'static> {
        // SAFETY: every published node keeps its only handle in its edge until
        // `reclaim`, and no `reclaim` runs while a borrow or a reader thread is live.
        unsafe { Protection::new() }
    }

    fn values(&self, window: Protection<'static>) -> Vec<u32> {
        self.head.walk_with(window).map(|item| item.value).collect()
    }

    /// Free every published node exactly once, reporting `(published, destroyed)`.
    fn reclaim(self) -> (usize, usize) {
        let published = self.lock().published.len();
        let drops = Arc::clone(&self.drops);
        for raw in std::mem::take(&mut self.lock().published) {
            // SAFETY: each address came from `Box::into_raw` in `push`, was never
            // reconstructed, and no borrow, window or reader thread is live here.
            drop(unsafe { Box::from_raw(raw) });
        }
        // The count comes from `Drop for Item`, not from this loop, so it reports
        // what actually ran rather than what this function intended to do.
        (published, drops.load(Ordering::Relaxed))
    }
}

/// Group 1 — publish/reach: a fresh edge reaches nothing, and each publish makes
/// exactly that node reachable, in link order.
#[test]
fn publish_and_walk_keep_link_order() {
    let fixture = Fixture::new();
    let window = fixture.proof();
    assert!(
        fixture.head.first(window).is_none(),
        "a fresh edge reaches nothing"
    );
    assert_eq!(fixture.head.walk_with(window).count(), 0);

    for value in 1..=3 {
        fixture.push(value);
    }
    assert_eq!(
        fixture.values(window),
        vec![1, 2, 3],
        "link order is publish order"
    );
    assert_eq!(fixture.reclaim(), (3, 3), "each node freed exactly once");
}

/// Group 2 — the detach discipline through the facade: a cursor already standing on
/// the detached node finishes the chain, because no operation cleared its own edge,
/// and the chain spliced exactly once.
#[test]
fn detached_node_keeps_its_forward_edge_for_in_flight_readers() {
    let fixture = Fixture::new();
    for value in 1..=4 {
        fixture.push(value);
    }
    let window = fixture.proof();

    let detached = fixture.detach_head(window).expect("chain of four");
    assert_eq!(
        detached.value().value,
        1,
        "the token names the detached node"
    );

    // The reader that had already stepped onto the detached node keeps walking.
    let mut walk = detached.value().link.walk_with(window);
    assert_eq!(walk.next().map(|item| item.value), Some(2));
    assert_eq!(walk.next().map(|item| item.value), Some(3));
    assert_eq!(walk.next().map(|item| item.value), Some(4));
    assert_eq!(walk.next().map(|item| item.value), None);

    assert_eq!(
        fixture.values(window),
        vec![2, 3, 4],
        "the survivor is spliced in, exactly once"
    );
    assert_eq!(
        detached.into_raw() as *const _,
        fixture.lock().published[0] as *const _,
        "and the handoff address is the published one"
    );
    assert_eq!(fixture.reclaim(), (4, 4));
}

/// Group 3 — repeated detaching from the head returns every node exactly once, in
/// order, and strands nothing.
#[test]
fn detaching_from_the_head_returns_every_node_once() {
    let fixture = Fixture::new();
    for value in 1..=5 {
        fixture.push(value);
    }
    let window = fixture.proof();
    let published: Vec<*const Item> = fixture
        .lock()
        .published
        .iter()
        .map(|raw| *raw as *const Item)
        .collect();

    let mut values = Vec::new();
    let mut addresses = Vec::new();
    while let Some(detached) = fixture.detach_head(window) {
        values.push(detached.value().value);
        addresses.push(detached.into_raw());
    }
    assert_eq!(
        values,
        vec![1, 2, 3, 4, 5],
        "each node detached once, in order"
    );
    assert_eq!(
        addresses, published,
        "and the addresses handed back are the ones published"
    );
    assert!(fixture.head.is_empty(), "an emptied head reaches nothing");
    assert_eq!(
        fixture.values(window),
        Vec::<u32>::new(),
        "nothing stranded"
    );
    assert_eq!(fixture.reclaim(), (5, 5));
}

/// Group 4 — exclusive teardown: `drain_with` returns every published address in
/// link order and empties the edge; abandoning it after one step leaves the remainder
/// reachable instead of dangling.
#[test]
fn drain_returns_owned_addresses_and_leaves_no_dangling_edge() {
    let mut fixture = Fixture::new();
    for value in 1..=4 {
        fixture.push(value);
    }
    let taken: Vec<u32> = {
        let window = fixture.proof();
        // SAFETY: the window covers the whole chain, and this fixture owns every
        // node in it — nothing else holds a handle and nothing is pending
        // reclamation, which is what the drain's ownership half requires.
        let drain = unsafe { fixture.head.drain_with(window) };
        drain
            // SAFETY: exclusive drain proof; each address is a live owned node.
            .map(|raw| unsafe { (*raw).value })
            .collect()
    };
    assert_eq!(
        taken,
        vec![1, 2, 3, 4],
        "drain returns the chain in link order"
    );
    assert!(fixture.head.is_empty());
    assert_eq!(fixture.reclaim(), (4, 4));

    // Abandoned after one step: the rest must stay reachable.
    let mut fixture = Fixture::new();
    for value in 1..=3 {
        fixture.push(value);
    }
    let window = fixture.proof();
    let first = {
        // SAFETY: as above — this fixture owns every node it published.
        let mut drain = unsafe { fixture.head.drain_with(window) };
        drain.next().expect("one node")
    };
    // SAFETY: exclusive drain proof; the node is live and fixture-owned.
    assert_eq!(
        unsafe { (*first).value },
        1,
        "the taken node is the head it was"
    );
    assert_eq!(
        fixture.values(window),
        vec![2, 3],
        "the untaken remainder stays reachable, not dangling"
    );
    // `first` is still in the ledger, so `reclaim` frees it with the rest.
    let _ = fixture.reclaim();
}

/// Group 5 — a lock-free reader against a writer that appends and detaches.
///
/// The reader walks the head edge with no lock held, which is the whole point of a
/// published chain. Every observation must be strictly increasing (no revisit, no
/// backward jump), the reader must keep making progress, the writer must actually
/// detach, and every published node must die exactly once after the reader joins.
#[test]
fn lock_free_walks_never_observe_a_broken_chain() {
    const ROUNDS: usize = 200;
    const APPEND: u32 = 3;

    let fixture = Fixture::new();
    let longest = AtomicUsize::new(0);
    let severed = AtomicUsize::new(0);
    let passes = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let mut next_value = 1_u32;

    let steps = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            // SAFETY: a published node keeps its only handle in its edge until this
            // thread joins and the fixture is reclaimed, so nothing a walk reaches
            // can be freed inside this window.
            let window = unsafe { Protection::new() };
            let mut steps = 0usize;
            loop {
                let (mut last, mut seen) = (0, 0);
                // No lock here: this walk overlaps the writer's mutations.
                for item in fixture.head.walk_with(window) {
                    assert!(
                        item.value > last,
                        "a walk moves forward only: never revisit, never jump back"
                    );
                    last = item.value;
                    seen += 1;
                    steps += 1;
                }
                longest.fetch_max(seen, Ordering::Relaxed);
                // Announce the pass before testing termination, so the writer can
                // never finish before any interleaving was sampled.
                passes.fetch_add(1, Ordering::Release);
                if done.load(Ordering::Acquire) >= ROUNDS {
                    return steps;
                }
                thread::yield_now();
            }
        });

        for round in 0..ROUNDS {
            while passes.load(Ordering::Acquire) <= round {
                thread::yield_now();
            }
            for _ in 0..APPEND {
                fixture.push(next_value);
                next_value += 1;
            }
            // SAFETY: the reader's window is backed by retained storage, so reading
            // the detached node while the reader walks is within its contract.
            let window = unsafe { Protection::new() };
            if let Some(detached) = fixture.detach_head(window) {
                severed.fetch_add(1, Ordering::Relaxed);
                // Dropping the token releases only the handoff right; the node stays
                // in the ledger until teardown.
                drop(detached);
            }
            done.store(round + 1, Ordering::Release);
        }

        done.store(ROUNDS, Ordering::Release);
        reader.join().unwrap()
    });

    assert!(steps > ROUNDS, "readers must keep progressing: {}", steps);
    assert!(
        severed.load(Ordering::Relaxed) > 0,
        "the writer must actually have detached nodes for this to mean anything"
    );
    assert!(
        longest.load(Ordering::Relaxed) >= APPEND as usize,
        "a lock-free reader must at least once see a chain as long as one append round"
    );
    let (published, destroyed) = fixture.reclaim();
    assert_eq!(
        published,
        ROUNDS * APPEND as usize,
        "every appended node stayed in the ledger"
    );
    assert_eq!(
        destroyed, published,
        "each published node died exactly once"
    );
}

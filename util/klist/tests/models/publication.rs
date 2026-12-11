// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Published-chain memory models, not a second list implementation.
//!
//! Production counterparts are `RcuLink` in the vendored list base
//! (`vendor/intrusive-collections/src/rcu_linked_list.rs`), reached through
//! `klist::Published`: `publish_next` is the `Release` store into an edge, `reach`
//! is the `Acquire` load out of one, and `detach_next` reads the detached node's
//! successor and rewrites THIS slot only — it must never write the detached node's
//! own edge.
//!
//! See README.md for the mapping and the run command.

use loom::{
    sync::{
        Arc,
        atomic::{
            AtomicUsize,
            Ordering::{self, *},
        },
    },
    thread,
};

const EMPTY: usize = 0;
const A: usize = 1;
const B: usize = 2;

struct Chain {
    head: AtomicUsize,
    a_next: AtomicUsize,
    a_payload: AtomicUsize,
    b_next: AtomicUsize,
    b_payload: AtomicUsize,
}

impl Default for Chain {
    fn default() -> Self {
        Self {
            head: AtomicUsize::new(EMPTY),
            a_next: AtomicUsize::new(EMPTY),
            a_payload: AtomicUsize::new(EMPTY),
            b_next: AtomicUsize::new(EMPTY),
            b_payload: AtomicUsize::new(EMPTY),
        }
    }
}

/// Model of `publish_next` against `reach` for the first node: nothing reaches the
/// chain until the payload exists, and the slot store is the only exposure event.
fn first_publication(publish: Ordering, reach: Ordering) {
    loom::model(move || {
        let chain = Arc::new(Chain::default());
        let writer_chain = Arc::clone(&chain);
        let writer = thread::spawn(move || {
            writer_chain.a_payload.store(23, Relaxed);
            writer_chain.head.store(A, publish);
        });
        if chain.head.load(reach) == A {
            assert_eq!(
                chain.a_payload.load(Relaxed),
                23,
                "published initialization: a reached node carries its payload"
            );
        }
        writer.join().unwrap();
    });
}

#[test]
fn release_publish_acquire_reach_exposes_initialized_node() {
    first_publication(Release, Acquire);
}

#[test]
#[should_panic(expected = "published initialization")]
fn relaxed_publish_can_reach_an_uninitialized_node() {
    first_publication(Relaxed, Acquire);
}

/// Model of the slots `detach_next` may write. The chain A -> B is fully built
/// before any thread runs, so the only race left is the detach against a reader: a
/// reader still standing on the detached node must be able to walk on.
/// `poison_victim` adds the forbidden write — clearing a detached node's own
/// forward edge, which is what `list_del` does and `list_del_rcu` must not.
fn detach_writes_only_its_own_slot(poison_victim: bool) {
    loom::model(move || {
        let chain = Arc::new(Chain::default());
        chain.a_payload.store(23, Relaxed);
        chain.head.store(A, Release);
        chain.b_payload.store(42, Relaxed);
        chain.a_next.store(B, Release);

        let writer_chain = Arc::clone(&chain);
        let writer = thread::spawn(move || {
            // Detach A: read the victim's successor, rewrite THIS slot only.
            let successor = writer_chain.a_next.load(Acquire);
            writer_chain.head.store(successor, Release);
            if poison_victim {
                writer_chain.a_next.store(EMPTY, Release);
            }
        });

        if chain.head.load(Acquire) == A {
            assert_eq!(
                chain.a_next.load(Acquire),
                B,
                "a detached node keeps the forward edge its readers are standing on"
            );
        }
        writer.join().unwrap();
    });
}

#[test]
fn sever_leaves_the_detached_forward_edge_walkable() {
    detach_writes_only_its_own_slot(false);
}

#[test]
#[should_panic(expected = "a detached node keeps the forward edge")]
fn clearing_a_detached_forward_edge_strands_readers() {
    detach_writes_only_its_own_slot(true);
}

/// Model of the ordering chain a splice creates: B is initialized and appended on
/// the writer thread with release stores, and can only reach a reader through the
/// detach's slot rewrite — so a reader that lands on the spliced survivor must see
/// its payload, unless either end of that chain is weakened.
fn spliced_survivor_carries_its_payload(splice: Ordering, reach: Ordering) {
    loom::model(move || {
        let chain = Arc::new(Chain::default());
        let writer_chain = Arc::clone(&chain);
        let writer = thread::spawn(move || {
            writer_chain.a_payload.store(23, Relaxed);
            writer_chain.head.store(A, Release);
            // B exists only as an appended successor: its payload precedes the
            // release store that makes it reachable from A.
            writer_chain.b_payload.store(42, Relaxed);
            writer_chain.a_next.store(B, Release);
            // Then the detach splices it into the head slot.
            let successor = writer_chain.a_next.load(Acquire);
            writer_chain.head.store(successor, splice);
        });

        if chain.head.load(reach) == B {
            assert_eq!(
                chain.b_payload.load(Relaxed),
                42,
                "the survivor spliced into a detached node's place carries its payload"
            );
        }
        writer.join().unwrap();
    });
}

#[test]
fn release_splice_acquire_reach_exposes_the_survivor_payload() {
    spliced_survivor_carries_its_payload(Release, Acquire);
}

#[test]
#[should_panic(expected = "carries its payload")]
fn relaxed_splice_can_reach_a_survivor_before_its_payload() {
    spliced_survivor_carries_its_payload(Relaxed, Acquire);
}

#[test]
#[should_panic(expected = "carries its payload")]
fn relaxed_reach_can_miss_the_spliced_payload() {
    spliced_survivor_carries_its_payload(Release, Relaxed);
}

/// Model of two successive detaches against a reader sampling the head twice: the
/// head must never step **back** to a node that was already detached. That is the
/// property a stale-splice bug breaks — a writer that reuses a successor read from
/// before its previous detach publishes a node the chain already dropped, handing a
/// fresh reader a detached node again.
///
/// `stale_splice` models exactly that bug by splicing the previously detached node's
/// address instead of the current successor, and must be detected; `reach` is the
/// reader-side ordering.
fn repeated_detach_head_never_steps_back(stale_splice: bool, reach: Ordering) {
    loom::model(move || {
        let chain = Arc::new(Chain::default());
        let writer_chain = Arc::clone(&chain);
        let writer = thread::spawn(move || {
            writer_chain.a_payload.store(23, Relaxed);
            writer_chain.head.store(A, Release);
            writer_chain.b_payload.store(42, Relaxed);
            writer_chain.a_next.store(B, Release);
            writer_chain.b_next.store(EMPTY, Release);
            // Detach A: read the successor, rewrite this edge only.
            let successor = writer_chain.a_next.load(Acquire);
            writer_chain.head.store(successor, Release);
            // Detach B: correctly this re-reads B's own successor (the chain end);
            // the bug keeps using the node the scan detached last time, so the head is
            // set back to a node that was already dropped.
            let second = if stale_splice {
                A
            } else {
                writer_chain.b_next.load(Acquire)
            };
            writer_chain.head.store(second, Release);
        });

        // One reader, two samples: a node already detached from the head may not
        // reappear there.
        let first = chain.head.load(reach);
        let second = chain.head.load(reach);
        if second != EMPTY {
            assert!(
                second >= first,
                "the head never steps back to an already detached node"
            );
        }
        writer.join().unwrap();
    });
}

#[test]
fn repeated_detach_keeps_the_head_from_stepping_back() {
    repeated_detach_head_never_steps_back(false, Acquire);
}

#[test]
#[should_panic(expected = "the head never steps back")]
fn reusing_a_stale_successor_republishes_a_detached_node() {
    repeated_detach_head_never_steps_back(true, Acquire);
}

/// Drift guard for the mapping table above.
///
/// The models restate the production edges with integers instead of calling them,
/// because Loom needs its own atomics. That buys exhaustive interleavings at the
/// price of a manual link back to production, so this test checks the link: it reads
/// the production source and fails if an exposure store, a reach load or the detach
/// path no longer uses the ordering the models assume. It is a textual check, not a
/// semantic one — it catches a weakened or reordered edge, not a redesign.
#[test]
fn production_edges_still_use_the_modelled_ordering() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../vendor/intrusive-collections/src/rcu_linked_list.rs"
    );
    let source = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read the production source at {path}: {error}"));

    fn body(source: &str, name: &str) -> String {
        let start = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("production lost `fn {name}`"));
        let mut depth = 0usize;
        let mut end = start;
        for (offset, ch) in source[start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        source[start..end].to_string()
    }

    let reach = body(&source, "reach");
    assert!(
        reach.contains("Ordering::Acquire"),
        "reach must load with Acquire, which is what every positive model assumes"
    );
    assert!(
        !reach.contains("Ordering::Relaxed"),
        "reach must not weaken to Relaxed"
    );

    let publish = body(&source, "publish_next");
    assert!(
        publish.contains("Ordering::Release"),
        "publish_next must store the exposure edge with Release"
    );
    assert!(
        publish.contains("Ordering::Relaxed"),
        "publish_next clears the new node's own edge before exposure; that store stays Relaxed"
    );

    let detach = body(&source, "detach_next");
    assert!(
        detach.contains("Ordering::Acquire") && detach.contains("Ordering::Release"),
        "detach_next must read the successor with Acquire and republish with Release"
    );
    assert_eq!(
        detach.matches(".store(").count(),
        1,
        "detach_next must write exactly one edge: its own. A second store means it \
         touches the detached node's forward edge, which the detach model forbids"
    );
}

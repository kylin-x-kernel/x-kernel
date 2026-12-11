// Local addition to this crate (see vendor/README.md in the kernel repository):
// a published operation set over a singly-linked chain, the shape Linux calls
// include/linux/rculist.h. Distributed under the same terms as the rest of this
// crate:
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! A published (RCU-readable) singly-linked chain.
//!
//! This module is a SECOND OPERATION SET, not another collection: it exists so a
//! chain can be walked by readers who take no lock while a writer, under its own
//! exclusion, appends and detaches. Linux draws the same line —
//! `include/linux/rculist.h` includes `include/linux/list.h` (`rculist.h:10-11`)
//! and adds operations whose whole difference is ordering and which pointer
//! survives a detach:
//!
//! - exposure writes are `rcu_assign_pointer` (`rculist.h:97-107`), here
//!   [`RcuLink::publish_next`] (`Release`);
//! - reads are `READ_ONCE` + acquire, here [`RcuLink::reach`] (`Acquire`);
//! - `list_del_rcu` "can not poison the forward pointers that may still be used for
//!   walking the list" (`rculist.h:152-180`), here [`RcuLink::detach_next`], which
//!   writes only the edge it was called on.
//!
//! # Why this is not one of the crate's container link types
//!
//! This crate's collections take a `LinkOps` parameter whose contract is "if this
//! succeeds then the intrusive collection will have exclusive access to the link"
//! (`link_ops.rs:17-28`): that already-linked check is what stops safe code from
//! inserting one object twice, and `release_link` is where the unlinked marker gets
//! written. A published chain can honour neither half — an edge is either null or a
//! live successor, so there is no room for a marker without another word per node,
//! and `release_link` must NOT clear the edge because a reader may be standing on it.
//! Claiming that contract with an `acquire_link` that always reports success would
//! let safe code build a self-cycle through `SinglyLinkedList` and then drop the same
//! counted owner repeatedly while clearing, so this module implements no `LinkOps`
//! at all: [`RcuLink`] is a link field type with its own operation set, and the
//! collections cannot accept it as one.
//!
//! # Representation
//!
//! One `AtomicPtr` per edge, addressing the **node** rather than the next edge. The
//! node-to-edge direction comes from [`RcuLinked`], a safe one-line implementation on
//! the consumer's own field, so recovery involves no offsets and no pointer
//! arithmetic and never narrows a borrow below the node.
//!
//! A chain head is just an `RcuLink` living in the list struct instead of in a node:
//! [`RcuLink::new`] stays `const` (a list can be a `static`), and because no node ever
//! stores the head's address, moving a list struct is not a hazard.
//!
//! # What this module does NOT do
//!
//! - It owns nothing: every operation takes or returns raw addresses, and whoever
//!   allocated a node owned it before publication and owns it after detachment.
//! - It reclaims nothing and names no lifecycle concept: no callback, no grace
//!   period, no read scope. [`RcuLink::walk`] is `unsafe` precisely because the base
//!   cannot know what keeps reached nodes alive; the layer that does knows supplies
//!   that claim.
//! - It does not walk backwards. Reverse reach needs exclusion, so it belongs to this
//!   crate's guarded collections, and mixing the two on one chain is the hazard
//!   `rculist.h:34-43` states as a rule.

use core::marker::PhantomData;
use core::sync::atomic::{AtomicPtr, Ordering};

/// A node type that embeds a published forward edge.
///
/// Safe to implement, because nothing here needs a layout fact: the only promise is
/// that the returned edge is this node's own field, so publishing or detaching through
/// it edits this chain rather than somebody else's. An implementation returning a
/// different object's edge corrupts that other chain's shape, which is a logic fault,
/// not undefined behaviour.
pub trait RcuLinked: Sized {
    /// This node's own forward edge.
    fn rcu_link(&self) -> &RcuLink<Self>;
}

/// One forward edge of a published chain: an acquire/release pointer to a node.
///
/// The same type serves as a node's edge and as a chain head. An edge is either null
/// (end of chain) or a published node; there is no third "unlinked" state, which is
/// exactly what makes this incompatible with the crate's collections (see the module
/// header).
pub struct RcuLink<N> {
    next: AtomicPtr<N>,
}

impl<N> RcuLink<N> {
    /// An edge that reaches nothing.
    #[inline]
    pub const fn new() -> RcuLink<N> {
        RcuLink {
            next: AtomicPtr::new(core::ptr::null_mut()),
        }
    }
}

impl<N: RcuLinked> RcuLink<N> {
    /// The node this edge reaches, as an address, or null at the end of a chain.
    ///
    /// The load is `Acquire`, pairing with [`RcuLink::publish_next`]: a non-null
    /// result means every write the publisher made before exposing the node — the
    /// payload included — is visible to the caller.
    ///
    /// This hands back an address rather than a borrow on purpose. Reading an edge is
    /// always defined; *following* it is what needs a lifecycle argument, and that
    /// argument belongs to the caller, not to this type.
    #[inline]
    pub fn reach(&self) -> *const N {
        self.next.load(Ordering::Acquire)
    }

    /// Whether this edge reaches nothing.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.next.load(Ordering::Acquire).is_null()
    }

    /// Publish `node` as the node this edge reaches.
    ///
    /// The exposure store is `Release` and happens last: the node's own edge is
    /// cleared first, so a reader that reaches the node never sees a successor it does
    /// not have. Publishing never reclaims the previous target — whoever owned it
    /// still does.
    ///
    /// # Safety
    /// - The caller holds this chain's writer exclusion. Two publishers racing on one
    ///   edge lose an edge, and the lost node leaves the chain with no owner and no
    ///   detach receipt.
    /// - `node` addresses a fully initialized, live node whose sole handle the caller
    ///   owns and which is published in no chain.
    /// - This edge belongs to a place that stays put while the chain is non-empty (a
    ///   node of this chain, or a chain head inside the list struct).
    #[inline]
    pub unsafe fn publish_next(&self, node: *mut N) {
        // SAFETY: `node` addresses a live node of this type, so `rcu_link` names a
        // field of that allocation.
        let link = unsafe { (*node).rcu_link() };
        // The node is not reachable through this edge yet, so no reader can observe
        // the state between these two stores.
        link.next.store(core::ptr::null_mut(), Ordering::Relaxed);
        self.next.store(node, Ordering::Release);
    }

    /// Detach the node this edge reaches, splicing in that node's own successor.
    ///
    /// Only this edge is written. The detached node keeps its forward edge, which is
    /// what a reader already standing on it needs in order to finish the walk, and no
    /// operation in this module clears a published node's own edge, so forgetting that
    /// rule cannot be expressed through this API.
    ///
    /// Returns the detached node's address, or null when the edge already ended the
    /// chain. The result is unowned: the caller becomes responsible for it and must
    /// not free it while readers may still be walking, which is why nothing here
    /// promises when that becomes safe.
    ///
    /// # Safety
    /// The caller holds this chain's writer exclusion (see
    /// [`RcuLink::publish_next`]).
    #[inline]
    pub unsafe fn detach_next(&self) -> *mut N {
        // SAFETY: writer exclusion means the reached node is live, so its own edge is a
        // published edge of this chain.
        let victim = self.next.load(Ordering::Acquire);
        if victim.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: same exclusion, so `victim` addresses a live published node.
        let successor = unsafe { (*victim).rcu_link() }.next.load(Ordering::Acquire);
        // SAFETY: the same writer exclusion is held, `successor` may be null (chain
        // end), and this only republishes an edge that already existed one step further
        // along, after an acquire load of it.
        self.next.store(successor, Ordering::Release);
        victim
    }

    /// Walk from this edge for as long as the caller's protection lasts.
    ///
    /// The walk is not a snapshot: nodes appended after a step may or may not be seen,
    /// and a node detached behind the cursor stays reachable from the cursor.
    ///
    /// # Safety
    /// Every node reached while iterating stays allocated and readable for `'w`: either
    /// reclamation is impossible during that window, or the reclamation path provably
    /// cannot free a node a walker may still be standing on. The base cannot check this
    /// and grants no protection of its own; a lifecycle layer should turn this into a
    /// safe operation by requiring a witness at the point where it knows the answer.
    #[inline]
    pub unsafe fn walk<'w>(&'w self) -> RcuIter<'w, N> {
        // SAFETY: the cursor starts at this edge's target, so it inherits exactly this
        // call's protection claim.
        unsafe { RcuIter::new(self.reach()) }
    }

    /// Take back each published node in order, leaving the untaken remainder
    /// reachable.
    ///
    /// This is the teardown path for an owner that never handed its nodes to a
    /// deferred-reclamation policy. Each step leaves the rest of the chain reachable
    /// from the drained edge, so abandoning the drain leaks the remainder instead of
    /// dangling.
    ///
    /// It is `unsafe` because a `&mut` edge proves only exclusivity over **this slot**,
    /// not that the nodes beyond it are live. The step dereferences each reached node
    /// to read its successor, and a detached node deliberately keeps its forward edge —
    /// so if that successor was already reclaimed, a "safe" drain would follow freed
    /// storage. The caller must know the whole remainder is live and owned.
    ///
    /// # Safety
    /// Every node reachable from this edge is live, and the caller owns each of them
    /// (no other handle exists and no reclamation is pending on any of them).
    pub unsafe fn drain(&mut self) -> RcuDrain<'_, N> {
        RcuDrain { edge: self }
    }
}

impl<N> Default for RcuLink<N> {
    #[inline]
    fn default() -> RcuLink<N> {
        RcuLink::new()
    }
}

impl<N> core::fmt::Debug for RcuLink<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RcuLink")
            .field("reaches", &!self.next.load(Ordering::Relaxed).is_null())
            .finish()
    }
}

// One atomic word holding an address is shareable by itself; what that word MEANS may
// only be dereferenced under the protection each reading operation demands.
const _: () = {
    fn _edge_is_shareable<N: RcuLinked + Send + Sync>(edge: &RcuLink<N>) {
        let _: &dyn Sync = edge;
        let _: &dyn Send = edge;
    }
};

/// Read-only cursor over a published chain.
///
/// Takes no lock and allocates nothing; each step is one acquire load. It carries the
/// lifetime of its constructor's protection claim rather than a borrow of a list,
/// because the base cannot express what protects the walk.
pub struct RcuIter<'w, N: RcuLinked> {
    current: *const N,
    _window: PhantomData<&'w N>,
}

impl<'w, N: RcuLinked> RcuIter<'w, N> {
    /// Starts at `current`; null ends the walk.
    ///
    /// # Safety
    /// Every node reachable from `current` stays allocated and readable for `'w`, for
    /// the same reason as [`RcuLink::walk`].
    #[inline]
    pub unsafe fn new(current: *const N) -> RcuIter<'w, N> {
        RcuIter {
            current,
            _window: PhantomData,
        }
    }

    /// Where the cursor stands, as an address, for a caller that resumes later.
    #[inline]
    pub fn at(&self) -> *const N {
        self.current
    }
}

impl<'w, N: RcuLinked> Iterator for RcuIter<'w, N> {
    type Item = &'w N;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.current.is_null() {
            return None;
        }
        // SAFETY: the constructor's protection claim covers every reached node for
        // `'w`, and the acquire load that produced this address pairs with the release
        // store that published it, so the payload is initialized.
        let node = unsafe { &*self.current };
        // Stepping onto the yielded node's own edge is what keeps a node detached
        // behind the cursor from stranding it.
        self.current = node.rcu_link().reach();
        Some(node)
    }
}

impl<'w, N: RcuLinked> Clone for RcuIter<'w, N> {
    #[inline]
    fn clone(&self) -> RcuIter<'w, N> {
        RcuIter {
            current: self.current,
            _window: PhantomData,
        }
    }
}

/// Teardown cursor handing back owned node addresses, one per step.
pub struct RcuDrain<'a, N: RcuLinked> {
    edge: &'a mut RcuLink<N>,
}

impl<'a, N: RcuLinked> Iterator for RcuDrain<'a, N> {
    type Item = *mut N;

    #[inline]
    fn next(&mut self) -> Option<*mut N> {
        // SAFETY: `RcuLink::drain`'s contract covers the whole remainder — every
        // reached node is live and owned here — and the exclusive `&mut` borrow means
        // no publisher, detacher or walker remains, so nothing else touches this edge
        // or those nodes, and no ordering is needed against them.
        let victim = self.edge.next.load(Ordering::Relaxed);
        if victim.is_null() {
            return None;
        }
        // SAFETY: exclusive proof; `victim` addresses a live published node.
        let successor = unsafe { (*victim).rcu_link() }.next.load(Ordering::Relaxed);
        // Keep the untaken remainder reachable from the drained edge.
        self.edge.next.store(successor, Ordering::Relaxed);
        Some(victim)
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering as StdOrdering};
    use std::thread;

    struct Obj {
        link: RcuLink<Obj>,
        value: u32,
    }

    impl RcuLinked for Obj {
        fn rcu_link(&self) -> &RcuLink<Self> {
            &self.link
        }
    }

    /// Builds a chain of `count` leaked nodes, returning the head edge and every
    /// published address so each test can free them exactly once.
    fn build(count: u32) -> (RcuLink<Obj>, Vec<*mut Obj>) {
        let mut head = RcuLink::new();
        let mut keep = Vec::new();
        let mut edge: &mut RcuLink<Obj> = &mut head;
        for value in 1..=count {
            let node = Box::into_raw(Box::new(Obj {
                link: RcuLink::new(),
                value,
            }));
            keep.push(node);
            // SAFETY: single-threaded build; each node is fresh and published nowhere,
            // and each edge belongs to this chain.
            unsafe { edge.publish_next(node) };
            // SAFETY: `node` addresses the node just published into this chain.
            edge = unsafe { &mut (*node).link };
        }
        (head, keep)
    }

    fn free_all(keep: Vec<*mut Obj>) {
        for node in keep {
            // SAFETY: each address came from `Box::into_raw` and was never
            // reconstructed, and no cursor is live at this point.
            drop(unsafe { Box::from_raw(node) });
        }
    }

    #[test]
    fn publish_and_walk_keep_link_order() {
        let (head, keep) = build(3);
        assert!(!head.is_empty());
        // SAFETY: nothing is reclaimed while these borrows are used.
        let seen: Vec<u32> = unsafe { head.walk() }.map(|obj| obj.value).collect();
        assert_eq!(seen, [1_u32, 2, 3], "link order is publish order");

        let empty = RcuLink::<Obj>::new();
        assert!(empty.is_empty());
        assert!(empty.reach().is_null());
        // SAFETY: sole publisher, and the edge is empty.
        assert!(unsafe { empty.detach_next() }.is_null(), "an empty edge detaches nothing");
        free_all(keep);
    }

    #[test]
    fn detach_leaves_the_detached_forward_edge_walkable() {
        let (mut head, keep) = build(3);
        // SAFETY: sole publisher in this test.
        let victim = unsafe { head.detach_next() };
        assert!(!victim.is_null());
        // SAFETY: `victim` addresses a live node owned by `keep`.
        let detached = unsafe { &*victim };
        assert_eq!(detached.value, 1, "the edge's target came back");

        // A reader standing on the detached node still walks the rest, because no
        // operation cleared the detached node's own edge.
        // SAFETY: storage stays alive through `keep`.
        let onward: Vec<u32> = unsafe { detached.link.walk() }.map(|obj| obj.value).collect();
        assert_eq!(onward, [2_u32, 3], "a detached edge survives its detach");
        // SAFETY: sole publisher.
        let rest: Vec<u32> = unsafe { head.walk() }.map(|obj| obj.value).collect();
        assert_eq!(rest, [2_u32, 3], "the successor was spliced in, once");

        // Draining hands back owned addresses and empties the edge.
        // SAFETY: `keep` owns every node in this chain and none was reclaimed.
        let taken: Vec<*mut Obj> = unsafe { head.drain() }.collect();
        assert_eq!(taken.len(), 2, "drain returns each remaining node once");
        assert!(head.is_empty());
        free_all(keep);
    }

    #[test]
    fn a_reader_against_a_detaching_writer_only_walks_forward() {
        const ROUNDS: usize = 200;
        let (head, keep) = build(4);
        let severed = AtomicUsize::new(0);
        let passes = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);

        thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut steps = 0usize;
                loop {
                    // SAFETY: storage is freed only after this scope ends, so every
                    // reached node stays allocated and readable.
                    let mut cursor = unsafe { head.walk() };
                    let mut last = 0;
                    for obj in &mut cursor {
                        assert!(
                            obj.value > last,
                            "a walk moves forward only: never revisit, never jump back"
                        );
                        last = obj.value;
                        steps += 1;
                    }
                    passes.fetch_add(1, StdOrdering::Release);
                    if done.load(StdOrdering::Acquire) >= ROUNDS {
                        return steps;
                    }
                    thread::yield_now();
                }
            });

            for round in 0..ROUNDS {
                // Let the reader sample this shape before changing it.
                while passes.load(StdOrdering::Acquire) <= round {
                    thread::yield_now();
                }
                // SAFETY: this thread is the chain's only writer.
                if unsafe { head.detach_next() }.is_null() {
                    // Re-publish the same nodes so the reader keeps finding work: only
                    // edges are rewritten, never storage.
                    // Ascending order, because publishing a node clears that
                    // node's own edge first: the head must reach node 0 before
                    // node 0 is given a successor, and so on down the chain.
                    // SAFETY: sole writer; the head edge is empty and node 0 is live.
                    unsafe { head.publish_next(*keep.first().unwrap()) };
                    for pair in keep.windows(2) {
                        // SAFETY: sole writer; each node is live, published in no other
                        // chain, and each edge belongs to this chain.
                        unsafe { (*pair[0]).link.publish_next(pair[1]) };
                    }
                } else {
                    severed.fetch_add(1, StdOrdering::Relaxed);
                }
                done.store(round + 1, StdOrdering::Release);
            }

            let steps = reader.join().unwrap();
            assert!(steps > ROUNDS, "readers keep progressing: {}", steps);
        });

        assert!(
            severed.load(StdOrdering::Relaxed) > 0,
            "the writer must actually have detached nodes for this to mean anything"
        );
        free_all(keep);
    }

    #[test]
    fn edges_are_shareable_without_local_proofs() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RcuLink<Obj>>();
    }
}

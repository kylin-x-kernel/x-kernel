// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The published operation set, spelled the way the base intends: one link field
//! type with a second set of operations on it.
//!
//! The mechanism lives in the vendored list base: `Release` exposure stores,
//! `Acquire` reach loads, and a detach that rewrites only the edge it was called on,
//! so a reader already standing on the detached node still walks on
//! ([`RcuLink`], re-exported here because this crate is the repository's sole holder
//! of that dependency). What the dependency must not know is **who says the storage
//! stays readable** — that is what this module adds.
//!
//! | need | owner |
//! | --- | --- |
//! | ordered edges, detach discipline, cursor stepping | the base dependency (`vendor/intrusive-collections`) |
//! | the claim "nothing reached here is freed for `'p`" | [`Protection`], minted by the lifecycle layer |
//! | "a detached node's edge is not mine to rewrite" | [`Unlinked`], the detach's return type |
//! | reclamation timing (grace period, refcount, immediate) | the consumer, above this crate |
//!
//! Nothing here names a grace period, a callback or a read scope: an RCU layer mints
//! [`Protection`] from its read guard and a lock-held consumer mints it from its
//! exclusion, and both get the same safe traversal.
//!
//! ```
//! use klist::{Protection, Published, RcuLink, RcuLinked};
//!
//! struct Item {
//!     value: u32,
//!     link: RcuLink<Item>,
//! }
//!
//! impl RcuLinked for Item {
//!     fn rcu_link(&self) -> &RcuLink<Self> {
//!         &self.link
//!     }
//! }
//!
//! // The chain head is one edge living in the list struct. No node stores its
//! // address, so the list may move; while non-empty its nodes' edges point at it.
//! let head = RcuLink::<Item>::new();
//! let mut keep = Vec::new();
//! // SAFETY: this example is the chain's only publisher and frees nothing until
//! // `keep` is drained at the end, so every node a walk reaches stays allocated and
//! // readable for as long as the returned borrow is used.
//! let window = unsafe { Protection::new() };
//! for value in 1..=3 {
//!     let node = Box::into_raw(Box::new(Item {
//!         value,
//!         link: RcuLink::new(),
//!     }));
//!     keep.push(node);
//!     // Append at the tail: walk to the last published node, or use the head when
//!     // the chain is empty. `first` alone would re-insert after the head and drop
//!     // everything past the second node.
//!     let mut tail: &RcuLink<Item> = &head;
//!     let mut cursor = head.walk_with(window);
//!     while let Some(last) = cursor.next() {
//!         tail = &last.link;
//!     }
//!     // SAFETY: sole publisher while building; the node is initialized, published
//!     // nowhere, and `tail` is an edge of this chain.
//!     unsafe { tail.publish_node(node) };
//! }
//!
//! let seen: Vec<u32> = head.walk_with(window).map(|item| item.value).collect();
//! assert_eq!(seen, vec![1, 2, 3]);
//!
//! // Detach the first node. The token can be read and turned into an address, and
//! // offers no way to clear the edge a reader may still be standing on. `detach`
//! // reports an empty edge as `None`, so the example binds it as an option instead
//! // of panicking on it: CG-021 applies to the shape this API teaches, examples
//! // included.
//! // SAFETY: `detach` needs the chain's writer exclusion, and this example is that
//! // chain's only writer — nothing else appends to or detaches from it while this
//! // runs, so no racing publisher can lose the edge and no second detacher can take
//! // the same node. The window minted above is what the returned token inherits, so
//! // the detached node stays allocated and readable for the token's lifetime.
//! if let Some(detached) = unsafe { head.detach(window) } {
//!     assert_eq!(detached.value().value, 1);
//!     assert_eq!(
//!         detached.value().link.first(window).map(|item| item.value),
//!         Some(2),
//!         "the detached node still reaches its successor"
//!     );
//!     assert_eq!(
//!         head.walk_with(window)
//!             .map(|item| item.value)
//!             .collect::<Vec<_>>(),
//!         vec![2, 3]
//!     );
//!     // `into_raw` names the detached node, which is also `keep[0]`: the ledger
//!     // stays the single place that decides when storage is freed.
//!     assert_eq!(detached.into_raw() as usize, keep[0] as usize);
//! }
//! for node in keep {
//!     // SAFETY: each address here is the exact value `Box::into_raw` returned for
//!     // that node and is recorded once in `keep`; no `Box::from_raw` has run on it
//!     // before, the allocation is still live, and with every window closed no borrow
//!     // of any node is outstanding. So this reconstructs the one valid `Box`.
//!     drop(unsafe { Box::from_raw(node) });
//! }
//! ```

use core::{marker::PhantomData, ptr::NonNull};

use crate::{RcuDrain, RcuIter, RcuLink, RcuLinked};

/// A caller-certified window in which everything reached stays readable.
///
/// The base cannot know a chain's lifecycle policy: a walk may be protected by an RCU
/// read scope, by an exclusion nobody else takes, or by the fact that this chain is
/// never detached. `Protection` is where the layer that DOES know vouches once, so the
/// borrows a traversal hands out are safe and the vouch is not repeated at every
/// dereference.
#[derive(Clone, Copy)]
pub struct Protection<'p> {
    witness: PhantomData<&'p ()>,
}

impl<'p> Protection<'p> {
    /// Certifies a window of `'p`.
    ///
    /// # Safety
    /// For all of `'p`, every node reached from any edge walked in this window stays
    /// allocated and readable. That holds when reclamation is impossible while the
    /// window is open, or when the reclamation path provably cannot free a node a
    /// walker may still be standing on. A `Protection` grants no protection: it records
    /// a promise the caller keeps somewhere else.
    pub const unsafe fn new() -> Self {
        Self {
            witness: PhantomData,
        }
    }
}

/// The published operation set over a base [`RcuLink`] edge.
///
/// A chain head is just an edge in the list struct, so the same methods serve the head
/// and a node's edge: that is what lets one scan detach at any depth without a special
/// case for the first node.
pub trait Published<N: RcuLinked> {
    /// The node this edge reaches, or `None` at the end of the chain.
    ///
    /// The load is `Acquire`, so whatever the publisher wrote into the node before
    /// exposure is visible in the returned borrow.
    fn first<'w>(&'w self, _window: Protection<'w>) -> Option<&'w N>;

    /// Walk what this edge reaches, for as long as `window` certifies.
    ///
    /// Named apart from the base's unprotected `RcuLink::walk`: this is the variant
    /// that takes the caller's witness, and it is the one consumers should call.
    ///
    /// The walk is not a snapshot: nodes appended after a step may or may not be seen,
    /// and a node detached behind the cursor stays reachable from the cursor. The
    /// borrows it yields live for `'w`, the window the caller certified; the types
    /// cannot check that claim, which is why minting a `Protection` is `unsafe` and why
    /// the ordering itself is pinned by Loom models rather than by threads.
    fn walk_with<'w>(&'w self, window: Protection<'w>) -> RcuIter<'w, N>;

    /// Append a fresh node after this edge.
    ///
    /// # Safety
    /// - The caller holds this chain's writer exclusion. Two publishers racing on one
    ///   edge lose an edge, and the lost node leaves the chain with no owner and no
    ///   detach receipt.
    /// - `node` addresses a fully initialized node whose sole handle the caller owns and
    ///   which is published in no chain.
    unsafe fn publish_node(&self, node: *mut N);

    /// Detach the node this edge reaches, splicing in its successor.
    ///
    /// The detached node keeps its forward edge, and [`Unlinked`] is the only way to
    /// name it: it reads the node for as long as `window` certifies and hands its
    /// address back, and it never writes the edge a reader may still be following.
    ///
    /// # Safety
    /// The caller holds this chain's writer exclusion (see [`Published::publish_node`]).
    unsafe fn detach<'w>(&self, window: Protection<'w>) -> Option<Unlinked<'w, N>>;

    /// Take back each published node in order, leaving the untaken remainder
    /// reachable.
    ///
    /// Unsafe, and the window alone is not the reason. A drain does two things a
    /// liveness witness cannot cover: it walks *into* the nodes beyond this edge (a
    /// `&mut` edge proves exclusivity over that one slot only, and a detached node
    /// keeps its forward edge, so the walk could otherwise follow freed storage), and
    /// it hands each node's address to the caller to free. Ownership is the caller's
    /// claim, not the window's.
    ///
    /// # Safety
    /// - `window` certifies that every node reachable from this edge stays allocated
    ///   and readable while the drain runs;
    /// - the caller owns each of those nodes: no other handle exists and no
    ///   reclamation is pending on any of them.
    unsafe fn drain_with<'w>(&mut self, window: Protection<'w>) -> RcuDrain<'_, N>;
}

impl<N: RcuLinked> Published<N> for RcuLink<N> {
    fn first<'w>(&'w self, _window: Protection<'w>) -> Option<&'w N> {
        // SAFETY: two things make this dereference sound for `'w`. The caller minted
        // `_window` under `Protection::new`'s contract, which states that every node
        // this edge reaches stays allocated and unmutated for all of `'w`. And
        // `RcuLink::reach` loads the edge with `Acquire`, pairing with the `Release`
        // store in `RcuLink::publish_next`, so a non-null address already carries an
        // initialized payload. This crate adds no protection of its own: it forwards
        // the caller's claim, which is why a `Protection` is required as an argument.
        unsafe { RcuIter::new(self.reach()) }.next()
    }

    fn walk_with<'w>(&'w self, _window: Protection<'w>) -> RcuIter<'w, N> {
        // SAFETY: the base's `RcuLink::walk` is unsafe because it turns every reached
        // address into a borrow for its lifetime `'w` while knowing nothing about what
        // keeps those nodes alive. `_window` supplies exactly that knowledge: the
        // caller certified at `Protection::new` that every node reachable from this
        // edge stays allocated and readable for `'w`, and each cursor step only
        // follows an edge published by a `Release` store, so the payload at each step
        // is initialized.
        unsafe { self.walk() }
    }

    unsafe fn publish_node(&self, node: *mut N) {
        // SAFETY: `publish_next` needs the chain's writer exclusion (so a racing
        // publisher cannot lose an edge) and a node that is fully initialized, solely
        // owned by the handle being handed over, and published in no other chain. Both
        // are stated on this method as caller obligations and forwarded unchanged.
        unsafe { self.publish_next(node) };
    }

    unsafe fn detach<'w>(&self, _window: Protection<'w>) -> Option<Unlinked<'w, N>> {
        // SAFETY: `detach_next` needs the chain's writer exclusion, which the caller
        // stated on this method; it writes only this edge, so the node it returns keeps
        // its own forward edge for any reader standing on it. Wrapping the address in
        // `NonNull` records that a non-null result is a live node whose sole handle is
        // now held by the token, and `_window`'s `'w` is the span the caller certified
        // for reading it.
        NonNull::new(unsafe { self.detach_next() }).map(|node| Unlinked {
            node,
            _window: PhantomData,
        })
    }

    unsafe fn drain_with<'w>(&mut self, _window: Protection<'w>) -> RcuDrain<'_, N> {
        // SAFETY: the caller just certified both halves the base's drain needs — that
        // every node reachable from this edge stays allocated and readable for the
        // window's span, and that the caller owns each of them. The `&mut` edge adds
        // exclusivity over the slot itself, so no publisher or walker is mid-step.
        unsafe { self.drain() }
    }
}

/// A node detached from its chain while readers may still walk through it.
///
/// This is where `list_del_rcu`'s documented prohibition becomes a property of the
/// type: the holder reads the node and hands its address back, and has no way to clear
/// the forward edge an in-flight reader is standing on.
///
/// Dropping the token abandons the node on purpose. Its storage may still be borrowed,
/// so nothing here frees it; the owner's choice — reclaim now under its own exclusion,
/// or defer to a reclamation layer — stays above this crate.
///
/// Two properties make the handoff honest: the token is single-owner and cannot cross
/// an execution context (the `NonNull` inside it is neither `Send` nor `Sync`), and a
/// borrow from [`Unlinked::value`] is tied to the token itself, so consuming the token
/// with [`Unlinked::into_raw`] while a read is live does not compile:
///
/// ```compile_fail
/// # use klist::Unlinked;
/// # struct Item { value: u32 }
/// fn hand_off_while_read(token: Unlinked<'static, Item>) -> u32 {
///     let read = token.value();
///     // Freeing the node through the consumed token would dangle `read`.
///     let raw = token.into_raw();
///     let _ = raw;
///     read.value
/// }
/// ```
///
/// `'p` records the window the detach was certified for; it bounds the address, not a
/// borrow the type can no longer guarantee.
///
/// ```compile_fail
/// # use klist::Unlinked;
/// # struct Item { value: u32 }
/// fn require_shareable<T: Sync>() {}
/// fn reject_sharing() {
///     require_shareable::<Unlinked<'static, Item>>();
/// }
/// ```
///
/// ```compile_fail
/// # use klist::Unlinked;
/// # struct Item { value: u32 }
/// fn reject_duplicating(token: Unlinked<'static, Item>) {
///     let duplicate = token.clone();
///     drop((token, duplicate));
/// }
/// ```
#[must_use = "a detached node is still reachable by readers until its owner reclaims it"]
pub struct Unlinked<'p, N> {
    node: NonNull<N>,
    _window: PhantomData<&'p N>,
}

impl<'p, N> Unlinked<'p, N> {
    /// Read the detached node, for as long as the token is held.
    ///
    /// The borrow is tied to `&self` and not to the window `'p`: handing the node to
    /// its owner through [`Unlinked::into_raw`] consumes the only thing that keeps the
    /// read honest, so the compiler refuses to move the token while a `value()` borrow
    /// is live. That is what makes the handoff usable without an extra unsafe step.
    pub fn value(&self) -> &N {
        // SAFETY: the address came from `detach_next` under the caller's writer
        // exclusion, so it names a live allocation; this token is the only handle on
        // it, and no operation reachable from the token frees the node, so nothing has
        // deallocated it. `'p` is the window the caller certified at the detach, which
        // is what bounds this borrow; see the type-level note about `into_raw`.
        unsafe { self.node.as_ref() }
    }

    /// The node's address, keeping the token.
    ///
    /// Derived from the published edge rather than from a borrow, so it carries the
    /// whole allocation's provenance, which is what a later owner needs to reconstruct
    /// its handle.
    /// The node's address, for a caller that will hand it to a reclamation step.
    ///
    /// Unlike [`Unlinked::value`] this returns a raw address: the caller, not the type
    /// system, then decides when the node may be freed, and any address obtained here
    /// must not be dereferenced after that free.
    pub fn as_ptr(&self) -> *const N {
        self.node.as_ptr().cast_const()
    }

    /// Hand the node over to whoever owns its storage (to retire or free it), consuming
    /// the token.
    pub fn into_raw(self) -> *const N {
        self.as_ptr()
    }
}

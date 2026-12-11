// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Shape ②: the owning roster — `KList<T, G>` lists `Arc<T>` handles on
//! nodes the roster itself owns, read through the Linux klist walk protocol.
//!
//! Linux counterpart (PRINCIPLES P11): this is `struct klist`
//! (include/linux/klist.h:18) used the way the driver core uses it — the
//! table holds the node (`knode_bus` style), registrations carry handles,
//! and iteration runs the `klist_iter_init`/`klist_next` anchor protocol
//! (klist.h:60, klist.h:65; the pin step is the `kref_get` at
//! lib/klist.c:394). Three documented departures from Linux:
//!
//! 1. the walk STOPS when its current node is concurrently unlinked, where
//!    Linux re-anchors and continues (lib/klist.c:396); stopping is what
//!    this safe port can promise without a dead-node relink machinery
//!    (P2 family, recorded on [`KWalk`]);
//! 2. `insert` is idempotent on the handle (Linux trusts the caller);
//! 3. the roster carries no subsystem notification hooks — Linux's
//!    get/put pair (klist.h:21-22) guards a C refcount, while the `Arc`
//!    strong count is the modern `n_ref` here, so no callbacks are needed.
//!    Detach-style notifications are consumer contracts, not roster
//!    semantics (ruling 12-10-A).
//!
//! The lock guard type is a parameter ([`kspin::BaseGuard`]): the default
//! is the same non-preempting spinlock the driver-core rosters already
//! use, and an irq-safe guard is available for lists that must be
//! interrupt-reachable. In all cases the critical sections are pure
//! link/unlink work: nodes are built outside the lock, and every consumer
//! callback runs outside it.

use alloc::sync::Arc;

use kspin::{BaseGuard, NoPreempt, SpinLock};

use crate::link::{LinkedList, LinkedListLink, intrusive_adapter};

/// One listed value: the roster-owned node (the stand-in for Linux's
/// `knode_bus`), keyed by handle.
struct KNode<T: ?Sized> {
    value: Arc<T>,
    link: LinkedListLink,
}

intrusive_adapter!(NodeAdapter<T> = Arc<KNode<T>>: KNode<T> { link => LinkedListLink } where T: ?Sized);

/// Roster = list plus its length (the backend lists carry no `len()`).
/// `count` is guarded by the same lock as the list, and no operation may
/// touch the list without it — the consistency of the two is pinned by
/// tests.
struct Roster<T: ?Sized> {
    list: LinkedList<NodeAdapter<T>>,
    count: usize,
}

// SAFETY: the only way to reach the roster is through its `SpinLock` —
// Cell-based list links are never touched by two threads at once.
// Everything reachable out of a node is send-shareable by contract: the
// value is an `Arc<T>` and `KList` bounds `T: Send + Sync`. This is the
// same argument the bus rosters carried before sinking into this base,
// and the deferred-probe adapter states for its nodes
// (drivers/base/drvcore/src/lifecycle/deferred.rs). The compile-time
// pin lives in the host suite.
//
// SAFETY: see the proof above.
unsafe impl<T: ?Sized + Send + Sync> Send for Roster<T> {}
// SAFETY: see the proof above.
unsafe impl<T: ?Sized + Send + Sync> Sync for Roster<T> {}

/// A list of `Arc<T>` handles, addressed by handle identity and walked
/// under the klist anchor protocol.
///
/// Identity rule: a listing IS the allocation — `insert` never double-lists
/// the same `Arc`, `remove` matches pointer equality, and holding a handle
/// rules out stale-address confusion (the allocation cannot be recycled
/// while pinned), which is why no numeric receipt is ever issued
/// (PRINCIPLES P13).
///
/// `G` selects the guard: [`kspin::NoPreempt`] (default) or
/// [`kspin::NoPreemptIrqSave`] for interrupt-reachable lists; the
/// build-outside/apply-inside discipline makes either guard's promise
/// real, because the critical sections never allocate.
pub struct KList<T: ?Sized + Send + Sync, G: BaseGuard = NoPreempt> {
    inner: SpinLock<G, Roster<T>>,
}

impl<T: ?Sized + Send + Sync, G: BaseGuard> KList<T, G> {
    /// Create an empty roster.
    pub const fn new() -> Self {
        Self {
            inner: SpinLock::new(Roster {
                list: LinkedList::new(NodeAdapter::NEW),
                count: 0,
            }),
        }
    }

    /// List a handle: the node is built OUTSIDE the lock, then linked in
    /// at the tail (link order is insertion order). Idempotent on the
    /// handle: re-listing the same allocation leaves the roster unchanged;
    /// a racing duplicate destroys its own freshly built node outside the
    /// lock.
    pub fn insert(&self, value: Arc<T>) {
        let node = Arc::new(KNode {
            value,
            link: LinkedListLink::new(),
        });
        let mut roster = self.inner.lock();
        let hit = roster
            .list
            .iter()
            .any(|listed| Arc::ptr_eq(&listed.value, &node.value));
        if hit {
            drop(roster);
            drop(node);
            return;
        }
        roster.list.push_back(node);
        roster.count += 1;
    }

    /// Unlist a handle: the node leaves the roster FIRST (record-before-
    /// death, PRINCIPLES P13), then the handle is returned. An unlisted
    /// handle removes nothing and returns `None`. A walker currently
    /// pinning the node keeps the node itself alive until the last owner
    /// releases it.
    ///
    /// Deliberately silent: a detach notification is the consumer's own
    /// contract, to be run on the returned handle after this call (ruling
    /// 12-10-A). This shape is what lets a bus call its detach hook with
    /// the entry already off the roster, outside the lock.
    pub fn remove(&self, value: &Arc<T>) -> Option<Arc<T>> {
        let removed = {
            let mut roster = self.inner.lock();
            let mut cursor = roster.list.cursor_mut();
            cursor.move_next();
            let mut hit = None;
            while !cursor.is_null() {
                if cursor
                    .get()
                    .is_some_and(|node| Arc::ptr_eq(&node.value, value))
                {
                    hit = cursor.remove();
                    roster.count -= 1;
                    break;
                }
                cursor.move_next();
            }
            hit
        };
        let handle = removed.as_ref().map(|node| Arc::clone(&node.value));
        // Node destruction (if this was its last owner) happens here,
        // outside the lock.
        drop(removed);
        handle
    }

    /// First listed handle satisfying `pred`, in link order — the
    /// predicate scan runs on the walk protocol: evaluations happen
    /// OUTSIDE the lock on value-level clones, the scan stops at the
    /// first hit, and the returned handle is the already-pinned clone
    /// (never an index to re-lookup). This is the shape listing
    /// consumers (bus find-by-property) need from a roster; a racing
    /// remove may still take the value between predicate and return —
    /// the same openness every [`KWalk`] step has.
    pub fn find<F>(&self, mut pred: F) -> Option<Arc<T>>
    where
        F: FnMut(&T) -> bool,
    {
        self.walk().find(|handle| pred(handle))
    }

    /// Walk the listed handles (klist anchor protocol; see [`KWalk`]).
    pub fn walk(&self) -> KWalk<'_, T, G> {
        KWalk {
            list: self,
            current: None,
        }
    }

    /// Count of listed handles (lock-guarded, kept consistent with the
    /// roster by every operation).
    pub fn count(&self) -> usize {
        self.inner.lock().count
    }
}

impl<T: ?Sized + Send + Sync, G: BaseGuard> Default for KList<T, G> {
    fn default() -> Self {
        Self::new()
    }
}

// Compile-time proof that the guard parameter reaches the lock: the
// coercion below type-checks ONLY while the field is exactly
// `SpinLock<G, Roster<T>>` for every `G`, so an implementation that keeps
// `G` as a phantom marker (e.g. hard-coding `SpinLock<NoPreempt, _>`)
// fails to BUILD on the kernel lane, where the guards are distinct types.
// No host test can carry this axis: on `not(target_os = "none")` every
// kspin guard aliases the same `NoOp`
// (task/kspin/src/guard/types.rs:195-199), collapsing `G` before any test
// could observe it.
const _: () = {
    fn _guard_reaches_the_lock<T: ?Sized + Send + Sync, G: BaseGuard>(
        list: &KList<T, G>,
    ) -> &SpinLock<G, Roster<T>> {
        &list.inner
    }
};

/// Rebuild an owning `Arc` for a live roster node.
///
/// This is the walk's own anchor pin — the Rust stand-in for the
/// `klist_get` inside `klist_next` (lib/klist.c:394). The step handle
/// handed to the caller is a plain value-level clone: node life is
/// {roster, walk anchor}, handle life is its own.
///
/// # Safety
///
/// Contract upheld by every caller below:
/// - pointer source: `node` addresses a live member of the list, whose
///   ownership handle is exactly `Arc<KNode<T>>` (the adapter's pointer
///   ops), so rebuilding that form is symmetric;
/// - pin lifetime: the count is incremented before the owning `Arc` is
///   handed out, so the node cannot die while a returned owner exists;
///   owners are dropped outside the lock;
/// - lock timing: called while the roster lock is held, never racing a
///   concurrent unlink of the same node.
unsafe fn pin<T: ?Sized>(node: *const KNode<T>) -> Arc<KNode<T>> {
    debug_assert!(!node.is_null(), "pin requires a live node pointer");
    // SAFETY: caller-upheld contract above — `node` addresses a live node
    // whose owning handle is exactly `Arc<KNode<T>>`.
    unsafe { Arc::increment_strong_count(node) };
    // SAFETY: the count was incremented above, and the same contract makes
    // the address a live owned allocation.
    unsafe { Arc::from_raw(node) }
}

/// Steady iterator over a [`KList`], Linux klist-protocol shape: the
/// cursor's node is pinned by the walk itself (never by anything handed
/// out), the roster is never emptied while walked, and consumer code never
/// runs under the roster lock.
///
/// The yielded handle is a value-level strong clone: it keeps the VALUE
/// alive on its own, independent of the node. A handle inserted after the
/// walk started may or may not be seen (the same openness as
/// `klist_next`); if the walk's current node is concurrently removed, the
/// walk stops there — no completeness is promised against races (Linux
/// klist, racing the same way, moves on instead; stopping is the shape
/// this safe port can promise without a dead-node relink machinery).
///
/// Consequence of stopping — a real behaviour difference from Linux
/// (P2 family), and a contract for its consumers: teardown-style
/// walk-while-removing iterations TRUNCATE EARLY when a concurrent
/// remove takes the cursor's node. Such consumers must pick one of two
/// shapes:
/// 1. restart-style — on truncation, restart the walk from the head;
///    sound because removing an absent handle is a documented no-op
///    (roster operations are idempotent);
/// 2. pre-snapshot — `walk().collect()` the handles first, then remove
///    one by one (collected handles keep their values alive on their own
///    account, immune to roster churn).
///
/// Picking (1) or (2) is a per-consumer ruling, made once at its design
/// review — not silently at first use.
///
/// Thread shape: a walk owns its anchor pin (`Arc<KNode>` over a
/// link-carrying node), so it is thread-LOCAL by construction — the roster
/// is `Send + Sync`, the walk is meant to be driven by the one caller that
/// created it (same standing the bus walks had).
pub struct KWalk<'a, T: ?Sized + Send + Sync, G: BaseGuard = NoPreempt> {
    list: &'a KList<T, G>,
    /// The walk's anchor: its OWN pin of the cursor's node, which is what
    /// keeps `cursor_from_ptr` legal across lock windows.
    current: Option<Arc<KNode<T>>>,
}

impl<'a, T: ?Sized + Send + Sync, G: BaseGuard> Iterator for KWalk<'a, T, G> {
    type Item = Arc<T>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut step = None;
        {
            let roster = self.list.inner.lock();
            match &self.current {
                None => {
                    if let Some(node) = roster.list.front().get() {
                        // SAFETY: list-front node, roster lock held —
                        // the pin contract above is fulfilled.
                        step = Some(unsafe { pin(core::ptr::from_ref(node)) });
                    }
                }
                Some(cur) => {
                    if cur.link.is_linked() {
                        // SAFETY: `is_linked` was just read under the
                        // same lock that unlinks, so `cur` is a live
                        // member of this list — exactly the
                        // cursor_from_ptr precondition.
                        let mut cursor = unsafe { roster.list.cursor_from_ptr(Arc::as_ptr(cur)) };
                        cursor.move_next();
                        if let Some(node) = cursor.get() {
                            // SAFETY: cursor node, roster lock held —
                            // the pin contract above is fulfilled.
                            step = Some(unsafe { pin(core::ptr::from_ref(node)) });
                        }
                    }
                }
            }
        }
        // The previous anchor is released here, outside the lock; a node
        // already unlinked dies at this point if the roster was gone too.
        self.current = step;
        self.current.as_ref().map(|node| Arc::clone(&node.value))
    }
}

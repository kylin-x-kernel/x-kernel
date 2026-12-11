// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The embedded-link view (guarded set): the host object carries its own link
//! field, the list never owns the node.
//!
//! Linux counterpart (PRINCIPLES P11): this is the structural half of
//! `struct klist_node` (include/linux/klist.h:37 — the `n_node` list head
//! embedded in whatever object is being listed). Linux wraps that half in a
//! refcounted `klist` with get/put callbacks; the wrapper — the roster that
//! owns nodes and pins walks — is [`crate::KList`].
//! A consumer picks this shape when the host struct must carry the link itself
//! (node fields live beside the payload; ownership may be `KBox` or any custom
//! pointer type) and [`crate::KList`] when a listing is keyed by a handle and
//! iterated under the anchor protocol.
//!
//! This module also re-exports the published-set link type and its operations
//! ([`crate::RcuLink`], [`crate::Published`]), because this crate is the
//! repository's sole holder of the dependency that carries them; the consumer
//! never names the dependency. The published set is a second operation set over
//! one link field, not another node concept — see the module docs of
//! [`crate::published`].
//!
//! Why the names are re-exported rather than imported from the backend
//! directly: the 12-10 ruling ("others depend on klist alone") designates
//! this crate the repository's single holder of the backend dependency.
//! Consumers write `use klist::...` so the backend name stays out of their
//! manifests and sources; pre-migration crates still import it directly
//! until their batches retire those uses, which the dependency-rule check
//! (check-deps rule 4, pending) will then enforce.
//!
//! # Node discipline (template for every shape-① user)
//!
//! 1. **Build outside the lock.** The node allocation and field
//!    initialization complete before the list lock is taken; the critical
//!    section only links or unlinks. This is what keeps interrupt-reachable
//!    list operations honest (a `SpinNoIrq`-style guard must not guard an
//!    allocator call) — precedent: the module header of the
//!    deferred-probe queues
//!    (`drivers/base/drvcore/src/lifecycle/deferred.rs`).
//! 2. **Validate before removing.** Every liveness judgement (pointer
//!    matches, link is currently part of this list) must be read under the
//!    same lock that later removes the node; a pointer captured outside the
//!    lock never re-enters one as a trusted cursor. Precedent: the walk
//!    re-anchor check in this base's own `KWalk::next` (shape ②).
//! 3. **The SAFETY note has three fixed parts.** For every `Adapter`
//!    implementation or `container_of` use, the note states (a) the
//!    precondition the backend contract supplies (live, initialized node;
//!    uniquely linked), (b) which lock serializes access, and (c) why the
//!    two directions line out (`offset_of!` forward, `container_of!`
//!    backward over the exact same field). Template: the hand-written
//!    `RequestAdapter` in
//!    `drivers/base/drvcore/src/lifecycle/deferred.rs`.
//!
//! Nodes reached through these types are raw intrusions: sharing a node
//! across two threads without an external lock is UB regardless of which
//! link type is chosen. The atomic link below buys multi-list membership,
//! not internal synchronization.

pub use intrusive_collections::{
    Adapter, DefaultLinkOps, LinkOps, LinkedList, LinkedListAtomicLink, LinkedListLink,
    container_of, intrusive_adapter,
};
// The published operation set of the same base dependency. No container link-ops come
// with these names: a published edge deliberately cannot be used as one, which is what
// keeps the base's safe containers from accepting it. See `crate::published`.
pub use intrusive_collections::{RcuDrain, RcuIter, RcuLink, RcuLinked};
// NOTE on the macro name: the adapter-definition macro keeps its own name
// in this facade — its internal arms recurse by BARE NAME
// (`intrusive_adapter!(@impl …)`, upstream adapter.rs), and bare-name
// macro recursion resolves at the CALLER's scope, so a renamed re-export
// breaks every consumer expansion. The dependency rule is fully served
// without the rename: consumers import the macro through klist
// (`use klist::intrusive_adapter;`), and the backend crate PATH root
// (`intrusive_collections`) — what the dependency rule blacklists —
// never appears outside this crate.

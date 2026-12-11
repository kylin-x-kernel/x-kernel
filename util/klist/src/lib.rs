// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The system-wide intrusive-list base: one name, two operation sets.
//!
//! The name is the contract (PRINCIPLES P3). The 12-10 ruling designates
//! this crate the repository's single holder of the intrusive-list
//! backend: everything that lists things should speak `klist` so the
//! backend name disappears from consumer sources — the exclusivity is the
//! migration target (see `docs/design.md`), not yet the graph at head.
//! Linux counterpart (PRINCIPLES P11):
//! `include/linux/klist.h` — and, like Linux, this base carries no subsystem
//! vocabulary; it is the model's shared plumbing (the same standing Linux
//! gives `struct klist` under `drivers/base/`).
//!
//! | klist concept        | Linux anchor                                   |
//! |--------------------|------------------------------------------------|
//! | embedded link, guarded (`link` module) | `struct list_head` inside the host; `struct klist_node` (klist.h:37) |
//! | owning roster, guarded ([`KList`]) | `struct klist` (klist.h:18) + "the table holds the node" usage |
//! | published chain ([`Published`]) | `rculist.h`'s second operation set over that same field (rculist.h:10-11, 97-107, 152-180) |
//! | walk anchor pin    | `klist_next`'s `kref_get(&n->n_ref)` (lib/klist.c:394) |
//! | node late death    | `klist_put` → zero ref → unlink and free (lib/klist.c:209) |
//!
//! The guarded side is two shapes: the `link` module is zero logic (backend type
//! re-exports plus the node discipline every embedded-link user must follow), and
//! [`KList`] is all of the logic — the roster that owns nodes, the walk anchor
//! protocol, and the single dense point of SAFETY the repository converges on.
//!
//! The published side ([`Published`] over [`RcuLink`]) is the operation set a
//! reader can walk while a writer, under its own exclusion, appends and detaches:
//! `Release` exposure, `Acquire` reach, and a detach that never clears the
//! detached node's own forward edge. Its mechanism lives in the vendored list base
//! (the sole holder of which is this crate); what this crate adds is
//! [`Protection`] — the caller's own claim that reached storage stays readable —
//! and [`Unlinked`], which is the only way to name a detached node. Neither names
//! a grace period, a callback or a read scope, so a lifecycle layer grows on this
//! base without the base learning what RCU is.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

mod link;
mod list;
mod published;

pub use link::{
    Adapter, DefaultLinkOps, LinkOps, LinkedList, LinkedListAtomicLink, LinkedListLink, RcuDrain,
    RcuIter, RcuLink, RcuLinked, container_of, intrusive_adapter,
};
pub use list::{KList, KWalk};
pub use published::{Protection, Published, Unlinked};

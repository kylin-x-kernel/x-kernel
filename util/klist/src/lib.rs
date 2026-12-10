// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The system-wide intrusive-list base: one name, two shapes.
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
//! | shape ① embedded link | `struct klist_node` lives inside the host (`link.rs`; klist.h:37) |
//! | shape ② owning roster | `struct klist` (klist.h:18) + "the table holds the node" usage |
//! | walk anchor pin    | `klist_next`'s `kref_get(&n->n_ref)` (lib/klist.c:394) |
//! | node late death    | `klist_put` → zero ref → unlink and free (lib/klist.c:209) |
//!
//! Shape ① (the `link` module) is zero logic: type re-exports plus the node
//! discipline every embedded-link user must follow. Shape ② ([`KList`]) is
//! all of the logic: the roster that owns nodes, the walk anchor protocol,
//! and the single dense point of SAFETY the whole repository converges on.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

mod link;
mod list;

pub use link::{
    Adapter, DefaultLinkOps, LinkOps, LinkedList, LinkedListAtomicLink, LinkedListLink,
    container_of, intrusive_adapter,
};
pub use list::{KList, KWalk};

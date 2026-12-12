// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The radix index mechanism: key-to-path arithmetic, node shape, descent,
//! growth, pruning and mark scans.
//!
//! This crate is the index half of the mechanism tier — the sibling of
//! [`klist`](https://docs.rs/klist), which holds the link half. Both hold
//! structure and nothing else: neither knows what a stored value is, when a
//! detached node may be freed, or what a mark bit means.
//!
//! Linux counterparts (all shape, all policy-free):
//!
//! | kradix concept | Linux anchor |
//! |---|---|
//! | node shape: fixed fanout, published height, one atomic per slot | `struct radix_tree_node` (`include/linux/radix-tree.h`), `struct xa_node` (`include/linux/xarray.h`) |
//! | key-to-slot arithmetic and the height a key needs | `RADIX_TREE_MAP_SHIFT`, `offset`/`shift` in `xas_load`, `xas_expand` |
//! | one recorded descent and where it stopped | `struct xa_state` (`include/linux/xarray.h`) |
//! | budgeted growth of the spine | `xas_expand` + `xas_alloc` (`lib/xarray.c`) |
//! | empty-spine pruning that hands detached levels back | `xas_shrink` (`lib/xarray.c`) |
//! | two mark words per node, stored and aggregated | `xa_node::marks[XA_NR_MARKS]` and `xas_set_mark`/`xas_clear_mark` propagation |
//! | scan for the first index whose subtree can yield one | `xas_find_marked` on `XA_FREE_MARK`, as `__xa_alloc` runs it |
//!
//! # What this crate deliberately does not contain
//!
//! - **Entry encoding.** Whether a leaf slot holds a pointer, a tagged value, a
//!   reserved placeholder or something else is the container's choice. kradix
//!   stores `AtomicPtr<()>` and only ever dereferences a slot as a *node*, never
//!   as a payload.
//! - **Reclamation.** A detached node leaves through a return value as a raw
//!   pointer. Freeing it at once, after a grace period, or never is the
//!   container's policy; no callback field, no allocator and no lifecycle
//!   vocabulary appears here. That is what keeps the index tier usable without
//!   the lifecycle tier.
//! - **Allocation.** Nodes come from a caller-supplied closure, so the index
//!   mechanism never decides where memory comes from or what failing means.
//! - **Mark meaning.** A node carries two 64-bit mark words ([`Mark`]). Which
//!   word means "allocatable", which means "user tag", and which bits must
//!   survive erasure are container decisions expressed at the call site, not
//!   here.
//! - **Whole-tree walks.** A container's auditor must not share the
//!   implementation's traversal, or it cannot falsify it.
//!
//! # Embedding contract
//!
//! A container embeds [`Node`] as the FIRST field of a `#[repr(C)]` node type, so
//! the address in a slot is both `*mut kradix::Node` and the address of the
//! container's own node. Containers that need to recover their node from a slot
//! pointer must pin the offset with a compile-time assertion — see
//! `docs/design.md`, and `docs/security.md` for the failure modes that follow
//! if the header ever stops being first.

#![no_std]
#![deny(missing_docs)]

mod cursor;
mod node;

pub use cursor::{Cursor, Stop};
pub use node::{FANOUT, MAX_HEIGHT, Mark, Node, RADIX_BITS, height_for};

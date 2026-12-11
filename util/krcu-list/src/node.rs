// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Stable entry storage on the base's published link, with the retirement
//! callback embedded in the same allocation.

use kalloc_types::KBox;
use klist::{RcuLink, RcuLinked, Unlinked};
use krcu::{CallbackNode, RetireInPlace, retire};

/// One list entry: the published forward edge, the payload and the callback.
///
/// The edge type is the list base's own
/// ([`RcuLink`], reached through [`klist::Published`]), so this crate adds no link
/// representation of its own: it only decides what a detached node is used for
/// (deferred release) and what protects a walk (`krcu::ReadScope`).
pub(super) struct Node<T> {
    pub(super) link: RcuLink<Node<T>>,
    pub(super) value: T,
    callback: CallbackNode,
}

impl<T: Send + Sync + 'static> Node<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            link: RcuLink::new(),
            value,
            callback: CallbackNode::new(Self::release),
        }
    }

    /// Submits an already detached node for release after its grace period.
    ///
    /// Rejection retains the node: a node this list has unlinked may still be
    /// borrowed by a reader, so the only honest postures are "release after the
    /// grace period" and "keep it", never "reclaim now".
    ///
    /// # Safety
    /// `detached` came from this list's own detach, so it carries the node's sole
    /// retirement right. Preflight succeeded before withdrawal, and submission
    /// happens from the same task without a writer lock or an explicit context
    /// transition held.
    pub(super) unsafe fn retire(detached: Unlinked<'_, Node<T>>) -> bool {
        // The token carries the node's address as the chain's edge produced it, so it
        // names the whole allocation that was published.
        let raw = detached.into_raw().cast_mut();
        // SAFETY: `raw` is the unique live allocation address produced by
        // `KBox::into_raw`, the submission right is held nowhere else, and the
        // caller established withdrawal and admission context.
        match unsafe { retire::<Self>(raw) } {
            Ok(()) => true,
            // The primitive already ran `cancel`, which deliberately retains the
            // node; report the rejection instead of freeing reader-visible storage.
            Err(_) => false,
        }
    }
}

// The base's cursor needs one thing from a node type: which field is its edge. This
// implementation returns the type's own field, so publishing or detaching through it
// edits this chain and nothing else.
impl<T: Send + Sync + 'static> RcuLinked for Node<T> {
    fn rcu_link(&self) -> &RcuLink<Self> {
        &self.link
    }
}

// SAFETY: `CALLBACK` is the offset of this type's own embedded callback field, so
// the recovery below subtracts the same value the primitive added. `release` runs
// only after the protecting grace period and consumes the whole allocation, which
// also carries the payload; `cancel` runs before any grace period and does nothing,
// because a rejected submission leaves a node that readers may still be walking.
// Neither path moves the allocation, and both are reachable from softirq context.
unsafe impl<T: Send + Sync + 'static> RetireInPlace for Node<T> {
    const CALLBACK: usize = core::mem::offset_of!(Node<T>, callback);

    /// # Safety
    /// `callback` is the field projection of one accepted `Node<T>` KBox, detached
    /// and invoked exactly once after its grace period. `T`'s release chain is
    /// nonblocking and does not unwind.
    unsafe fn release(callback: *mut CallbackNode) {
        // SAFETY: the primitive derived `callback` by adding this type's own field
        // offset to the allocation address, so subtracting it returns that address.
        let raw = unsafe { callback.byte_sub(Self::CALLBACK) }.cast::<Node<T>>();
        // SAFETY: the grace period ended every borrow, and this callback holds the
        // only handle to the allocation. Dropping it releases the node and its
        // payload, and never follows the possibly stale forward link.
        drop(unsafe { KBox::from_raw(raw) });
    }

    /// # Safety
    /// `callback` is the field projection of one unqueued `Node<T>` KBox whose
    /// storage may still be reached by readers.
    unsafe fn cancel(_callback: *mut CallbackNode) {
        // Retention is the whole operation: the node stays allocated because a
        // walk that started before the rejection can still be standing on it.
    }
}

#[cfg(test)]
#[path = "../tests/host/retirement.rs"]
mod tests;

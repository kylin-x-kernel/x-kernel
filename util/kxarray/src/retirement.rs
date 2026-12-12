// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! A detached owner stays raw until the callback's grace period has completed.

use core::{marker::PhantomData, mem::offset_of};

use kalloc_types::KBox;
use krcu::{CallbackNode, RetireInPlace, retire};

use crate::{
    EntryOwner,
    node::{MAX_HEIGHT, Node},
};

pub(super) struct Retirement<P> {
    callback: CallbackNode,
    owner: *mut (),
    carrier: PhantomData<P>,
}

impl<P: EntryOwner> Retirement<P> {
    /// # Safety
    /// Uphold submit's ownership/context obligations. Each nonnull node must be
    /// an empty, uniquely detached node protected by the same preflight. Hold no
    /// writer lock and make no explicit context transition through submission.
    pub(super) unsafe fn submit_with_nodes(
        record: KBox<Self>,
        owner: *mut (),
        detached: [*mut kradix::Node; MAX_HEIGHT as usize],
    ) {
        // SAFETY: caller supplies unique withdrawn owner and current admission.
        unsafe { Self::submit(record, owner) };
        for raw in detached.into_iter().filter(|raw| !raw.is_null()) {
            // SAFETY: caller supplies unique empty detached nodes. The stack
            // array supplies each next pointer even if an earlier callback ran.
            unsafe { Node::retire(raw) };
        }
    }

    pub(super) fn prepare(allocator: &mut impl crate::Allocator) -> kerrno::KResult<KBox<Self>> {
        allocator.allocate(Self {
            callback: CallbackNode::new(Self::release),
            owner: core::ptr::null_mut(),
            carrier: PhantomData,
        })
    }

    /// # Safety
    /// `owner` transfers one displaced raw P whose release chain is callback-safe.
    /// Preflight succeeded before withdrawal; submit from the same task without
    /// explicit context transitions, holding no writer/RCU/scheduler lock.
    pub(super) unsafe fn submit(mut record: KBox<Self>, owner: *mut ()) {
        record.owner = owner;
        let raw = KBox::into_raw(record);
        // SAFETY: `raw` is the unique live address of this KBox allocation, the
        // submission right is held nowhere else, and the caller supplied
        // preflight, withdrawal and execution context.
        let result = unsafe { retire::<Self>(raw) };
        // Rejection after withdrawal violates permanent-service or caller
        // context invariants. The primitive already cancelled the record;
        // retain the raw owner rather than reclaim early or falsely report an
        // unchanged association as an ordinary error.
        assert!(result.is_ok(), "admitted XArray retirement was rejected");
    }
}

// SAFETY: `CALLBACK` is the offset of this type's own embedded callback field,
// so the projection and the two recoveries below subtract the same value the
// primitive added. `release` runs only after the protecting grace period and
// consumes the record plus the one displaced owner; `cancel` runs only before
// any grace period and consumes the record alone. Neither moves the allocation.
unsafe impl<P: EntryOwner> RetireInPlace for Retirement<P> {
    const CALLBACK: usize = offset_of!(Retirement<P>, callback);

    /// # Safety
    /// `node` is the raw field projection of one accepted `Retirement<P>` KBox,
    /// now detached for its sole invocation after the protecting grace period.
    /// No executor will access it again. Its complete payload release must not
    /// block.
    unsafe fn release(node: *mut CallbackNode) {
        // SAFETY: the primitive derived `node` from this allocation by adding
        // `Self::CALLBACK`, so subtracting it returns the whole allocation.
        let raw = unsafe { node.byte_sub(Self::CALLBACK) }.cast::<Retirement<P>>();
        // SAFETY: the callback has unique record ownership; readers borrow only
        // the separate payload allocation, whose ownership is not reconstructed
        // yet.
        let record = unsafe { KBox::from_raw(raw) };
        // SAFETY: this grace period ended all readers of the displaced
        // ownership. Reconstruct and release that one P only now, independently
        // of the array.
        unsafe { P::drop_raw(record.owner) };
    }

    /// # Safety
    /// `node` is the raw field projection of one unqueued `Retirement<P>` KBox.
    /// Consume only its record; withdrawal does not prove payload readers ended.
    unsafe fn cancel(node: *mut CallbackNode) {
        // SAFETY: subtract the same field offset within the same KBox
        // allocation.
        let raw = unsafe { node.byte_sub(Self::CALLBACK) }.cast::<Retirement<P>>();
        // SAFETY: a unique rejected submission owns the record. Its owner field
        // is deliberately raw, so dropping the record cannot release protected
        // data.
        drop(unsafe { KBox::from_raw(raw) });
    }
}

#[cfg(test)]
#[path = "../tests/host/retirement.rs"]
mod tests;

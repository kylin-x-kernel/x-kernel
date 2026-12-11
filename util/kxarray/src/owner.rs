// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Sealed raw ownership conversions. OWNERS carry no tag bits (the entry-tag
//! tier — value `bit0`, internal `bits01=10` — claims slot bits 0..1, so
//! adopted owner addresses are refused at runtime unless both bits are
//! clear; within that contract an owner pointer is a plain pointer: no
//! payload wrappers, no packing, nothing encoded in it).

use alloc::sync::Arc;

use kalloc_types::KBox;

/// Supported ownership carriers: KBox and Arc of a sized, shareable value.
///
/// This sealed trait describes representation, not destructor safety. Inserting
/// a value separately requires certification of its complete release chain.
pub trait EntryOwner: private::RawOwner + Send + Sync {
    /// Value borrowed by an indexed lookup.
    type Target: Send + Sync;
}

pub(crate) mod private {
    pub trait RawOwner {
        fn into_raw(self) -> *mut ();

        /// The slot address this owner would occupy, WITHOUT consuming it
        /// — the runtime tag-bit validation the insert/set entries perform
        /// before adopting an owner (CG-021: a reachable failure must be
        /// refused, not merely debug-asserted).
        fn addr_of(&self) -> usize;

        /// # Safety
        /// `raw` must retain exactly one owner produced by this implementation;
        /// all borrows protected by that owner must have ended before release.
        unsafe fn drop_raw(raw: *mut ());
    }
}

impl<T: Send + Sync> EntryOwner for KBox<T> {
    type Target = T;
}

impl<T> private::RawOwner for KBox<T> {
    fn into_raw(self) -> *mut () {
        KBox::into_raw(self).cast()
    }

    fn addr_of(&self) -> usize {
        (&**self as *const T).addr()
    }

    unsafe fn drop_raw(raw: *mut ()) {
        // SAFETY: the caller returns this implementation's unique raw KBox only
        // after its borrowers have ended, preserving allocation provenance.
        drop(unsafe { KBox::from_raw(raw.cast::<T>()) });
    }
}

impl<T: Send + Sync> EntryOwner for Arc<T> {
    type Target = T;
}

impl<T> private::RawOwner for Arc<T> {
    fn into_raw(self) -> *mut () {
        Arc::into_raw(self).cast_mut().cast()
    }

    fn addr_of(&self) -> usize {
        Arc::as_ptr(self).addr()
    }

    unsafe fn drop_raw(raw: *mut ()) {
        // SAFETY: the caller returns exactly the strong reference transferred
        // by into_raw, after all borrows protected by that reference have ended.
        drop(unsafe { Arc::from_raw(raw.cast::<T>()) });
    }
}

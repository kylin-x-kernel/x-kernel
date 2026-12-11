// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! One audited path for retiring an object inside its own allocation.
//!
//! A consumer embeds a [`CallbackNode`] beside its payload, then submits that
//! node once the object has been withdrawn from every publication route. The
//! field projection, the submission-right transfer and the cancellation on
//! rejection are identical at every site; only the two endpoint actions differ.
//! This module owns the shared part so the provenance-sensitive arithmetic and
//! the handle transfer are audited once instead of per container.
//!
//! The two endpoint actions are deliberately left to the consumer because the
//! repository uses three different rejection postures: retain the whole object
//! because readers may still reach it, release the record while keeping the
//! displaced payload raw, or release one reference-count handle. Choosing one
//! here would erase the distinction each site documents.

use core::ptr::NonNull;

use kerrno::KError;
use krcu_core::CallbackNode;

use super::PreparedCallback;

/// Identifies a type that carries its own retirement callback.
///
/// # Safety
/// `CALLBACK` must be the byte offset of the [`CallbackNode`] field within
/// `Self`, taken with `offset_of!` on that same field. `release` and `cancel`
/// must each recover the enclosing object from a callback pointer produced by
/// [`retire`] and consume it exactly once: `release` runs only after the
/// protecting grace period has ended, `cancel` only before any grace period,
/// including after a rejected submission. The enclosing allocation must stay
/// live and immovable from preparation until exactly one of the two paths has
/// run, and both must be safe to reach from the softirq callback context.
pub unsafe trait RetireInPlace: Sized {
    /// Byte offset of the embedded callback field within `Self`.
    const CALLBACK: usize;

    /// Consume the enclosing object after its grace period.
    ///
    /// # Safety
    /// `callback` was produced by [`retire`] for a live object of this type and
    /// has neither been invoked nor cancelled before.
    unsafe fn release(callback: *mut CallbackNode);

    /// Undo the preparation without releasing storage still under protection.
    ///
    /// # Safety
    /// `callback` was produced by [`retire`] for a live object of this type
    /// that no completed grace period protects yet.
    unsafe fn cancel(callback: *mut CallbackNode);
}

/// Submits `raw` for in-place retirement.
///
/// A rejection runs [`RetireInPlace::cancel`] exactly once and returns the
/// error, so the caller's payload stays in its pre-withdrawal state; the
/// caller then decides whether rejection is a reportable error or an invariant
/// violation. Success does not imply the callback is still pending.
///
/// # Errors
/// `InvalidInput` in NMI or unwatched execution, `BadState` when the service is
/// unavailable or not ready, or this CPU is not a participant. Neither rejection
/// nor cancellation establishes permission to reclaim retired data.
///
/// # Safety
/// `raw` must be the unique, live, immovable address of an object produced by
/// converting its owning allocation into a raw pointer, with the submission
/// right held nowhere else. All publication routes to the protected data must
/// already be withdrawn, and the caller must satisfy the submission context
/// contract documented on [`PreparedCallback::submit`]. Both endpoint actions
/// must not block or unwind.
pub unsafe fn retire<N: RetireInPlace>(raw: *mut N) -> Result<(), KError> {
    // SAFETY: `raw` addresses a live allocation, so adding this type's own
    // field offset stays within it and inherits its provenance. No reference is
    // formed, so the whole allocation remains recoverable by `cancel` or
    // `release` subtracting the same offset.
    let node = unsafe { raw.cast::<u8>().add(N::CALLBACK).cast::<CallbackNode>() };
    // SAFETY: a field of a live allocation cannot be null.
    let node = unsafe { NonNull::new_unchecked(node) };
    // SAFETY: `raw` transferred the sole submission right, and the trait
    // contract supplies a cancellation that is safe before any grace period.
    let callback = unsafe { PreparedCallback::new(node, N::cancel) };
    // SAFETY: the caller withdrew every publication route and holds an admitted
    // context with no scheduler or RCU bookkeeping lock held.
    match unsafe { callback.submit() } {
        Ok(()) => Ok(()),
        Err((error, callback)) => {
            // Rejection returns the handle untouched; dropping it runs the
            // cancellation once, which is the only path that may free storage.
            drop(callback);
            Err(error)
        }
    }
}

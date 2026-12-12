// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Sparse usize-indexed ownership with lockless, RCU-scoped borrowing.
//!
//! `XArray<KBox<T>>` owns each inserted object; `XArray<Arc<T>>` owns one strong
//! reference and also supports explicit strong-reference acquisition. Insertion
//! transfers ownership only on success. Reads allocate nothing and never take
//! the writer lock. Replacement retires the displaced owner through RCU without
//! waiting for readers. Removal withdraws the association and retires its owner
//! through the same callback path.
//!
//! Insertion is an unsafe adoption boundary: Send/Sync cannot certify that a
//! value's destructor is suitable for RCU callback execution. Callers must audit
//! the full release chain, including nested fields and last-Arc destruction.
//!
//! # Usage
//!
//! The following sequence runs in initialized, watched task context with the
//! permanent RCU service available. Read scopes must not sleep or voluntarily
//! yield. Updates run outside scopes and scheduler/RCU bookkeeping locks.
//! Default updates require reclaim-safe, sleepable task context with IRQs and
//! preemption enabled and no locks needed by reclaim, IO or filesystem entry.
//! Successful replacement/removal publishes a change; it does not mean old
//! objects have been destroyed. Stored data needs its own mutation protocol.
//!
//! ```no_run
//! extern crate alloc;
//! use kalloc_types::KBox;
//!
//! # fn example() -> Result<(), kerrno::KError> {
//! let entries = kxarray::XArray::<KBox<usize>>::new();
//! let first = KBox::new_nowait(7)?;
//! // SAFETY: initialized task context, primitive payload and the kernel's
//! // nonblocking allocator release; no callback-needed locks are held.
//! unsafe { entries.insert(42, first) }.map_err(|(error, _owner)| error)?;
//! let copied = krcu::with_read(|scope| entries.read(scope, 42).copied());
//! assert_eq!(copied, Some(7));
//! let replacement = KBox::new_nowait(9)?;
//! // SAFETY: same audited primitive release chain; eligible task outside
//! // read scopes/locks, with the permanent RCU service remaining available.
//! unsafe { entries.set(42, replacement) }.map_err(|(error, _owner)| error)?;
//! assert_eq!(
//!     krcu::with_read(|scope| entries.read(scope, 42).copied()),
//!     Some(9)
//! );
//! // SAFETY: eligible task and live RCU service, no callback-required lock.
//! let removed = unsafe { entries.remove(42) }?;
//! assert!(removed);
//! assert_eq!(
//!     krcu::with_read(|scope| entries.read(scope, 42).copied()),
//!     None
//! );
//! drop(entries); // Retired callbacks do not borrow the array.
//! //
//! # Ok(())
//! # }
//! ```
//!
//! With Arc, an explicitly acquired owner can outlive both the read scope and
//! the association. The caller is responsible for that owner's final Drop:
//!
//! ```no_run
//! extern crate alloc;
//! use alloc::sync::Arc;
//!
//! # fn example() -> Result<(), kerrno::KError> {
//! let entries = kxarray::XArray::<Arc<usize>>::new();
//! // SAFETY: allocation-permitted task; usize and Arc storage have a
//! // nonblocking release chain, including last-reference destruction.
//! unsafe { entries.insert(5, Arc::new(11)) }.map_err(|(error, _owner)| error)?;
//! let retained = krcu::with_read(|scope| entries.get_owned(scope, 5));
//! // SAFETY: initialized watched task outside scopes/locks, permanent RCU service.
//! let removed = unsafe { entries.remove(5) }?;
//! assert!(removed);
//! drop(entries);
//! assert_eq!(retained.as_deref(), Some(&11));
//! drop(retained); // This need not be the last Arc: retirement may still be pending.
//! //
//! # Ok(())
//! # }
//! ```
//!
//! Before RCU service readiness, new insertions and root growth are permitted
//! with explicit NOWAIT permissions once allocation and local IRQ/per-CPU
//! prerequisites exist. Default updates require sleepable, reclaim-safe task
//! context. Replacement and
//! removal need runtime admission. There is no per-array callback drain; use
//! the system RCU drain contract separately when shutdown needs completion.
#![no_std]

extern crate alloc;

use alloc::sync::Arc;
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::{
    marker::PhantomData,
    sync::atomic::{AtomicPtr, Ordering},
};

use kalloc_types::{AllocFlags, KBox};
use kerrno::{KError, KResult};
use krcu::ReadScope;
use kspin::SpinNoPreempt;

pub(crate) mod node;
mod owner;
mod prepared;
mod retirement;

use kradix::{Cursor, Stop};
use node::{
    FANOUT, FREE_MARK, MAX_HEIGHT, Node, PreparedNodes, RADIX_BITS, USER_MARK, expected_free_bits,
    marked_children,
};
pub use owner::EntryOwner;
pub use prepared::{PendingRetirement, PreparedInsert, PreparedRemove};
use retirement::Retirement;

trait Allocator {
    fn allocate<T>(&mut self, value: T) -> KResult<KBox<T>>;
}

impl Allocator for AllocFlags {
    fn allocate<T>(&mut self, value: T) -> KResult<KBox<T>> {
        KBox::new_with_flags(value, *self)
    }
}

fn validate_flags(flags: AllocFlags) -> KResult {
    if flags.bits() & !AllocFlags::all().bits() != 0 {
        return Err(KError::InvalidInput);
    }
    Ok(())
}

/// An owning sparse index supporting concurrent insertion and scoped reads.
///
/// Exclusive destruction releases all still-stored owners without waiting for
/// a grace period: safe borrows cannot outlive the array. Drop must run in a
/// context supporting allocator deallocation and the admitted values' release,
/// not NMI. Shared payload mutation remains the caller's responsibility.
///
/// Shared mutation must not allow shortening the carrier's lifetime:
///
/// ```compile_fail
/// use kalloc_types::KBox;
/// fn inject<'short>(array: &kxarray::XArray<KBox<&'static usize>>, value: &'short usize)
///     -> Result<(), kerrno::KError>
/// {
///     let narrowed: &kxarray::XArray<KBox<&'short usize>> = array;
///     let owned = KBox::new_nowait(value)?;
///     // SAFETY: primitive reference payload has no blocking destructor.
///     unsafe { narrowed.insert(0, owned) }.map_err(|(error, _owner)| error)?;
///     Ok(())
/// }
/// ```
pub struct XArray<P: EntryOwner> {
    root: AtomicPtr<kradix::Node>,
    writers: SpinNoPreempt<()>,
    owner: PhantomData<P>,
    // Shared insertion must not shorten lifetimes within the owning carrier.
    invariant: PhantomData<fn(P) -> P>,
    #[cfg(unittest)]
    preparation_hook: SpinNoPreempt<Option<tests::PreparationHook<P>>>,
    #[cfg(unittest)]
    publication_hook: SpinNoPreempt<Option<tests::PublicationHook<P>>>,
    #[cfg(test)]
    next_slot_inspections: AtomicUsize,
}

/// Test-only traversal counter used to prove sparse slot scanning.
struct TraversalCounter<'a> {
    #[cfg(test)]
    value: Option<&'a AtomicUsize>,
    #[cfg(not(test))]
    _marker: PhantomData<&'a ()>,
}

impl TraversalCounter<'_> {
    fn inspect_slot(&self) {
        #[cfg(test)]
        if let Some(value) = self.value {
            value.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl<P: EntryOwner> Default for XArray<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: EntryOwner> XArray<P> {
    /// Creates an empty index without allocation or RCU service readiness.
    pub const fn new() -> Self {
        Self {
            root: AtomicPtr::new(core::ptr::null_mut()),
            writers: SpinNoPreempt::new(()),
            owner: PhantomData,
            invariant: PhantomData,
            #[cfg(unittest)]
            preparation_hook: SpinNoPreempt::new(None),
            #[cfg(unittest)]
            publication_hook: SpinNoPreempt::new(None),
            #[cfg(test)]
            next_slot_inspections: AtomicUsize::new(0),
        }
    }

    /// Borrows an entry for no longer than both the array and RCU scope.
    ///
    /// No allocation, writer lock or reference-count increment is performed.
    /// Concurrent insertion may be observed before or after publication.
    ///
    /// ```compile_fail
    /// use kalloc_types::KBox;
    /// let array = kxarray::XArray::<KBox<usize>>::new();
    /// let escaped = krcu::with_read(|scope| array.read(scope, 0));
    /// println!("{escaped:?}");
    /// ```
    ///
    /// The array must also remain alive for the entire borrow:
    ///
    /// ```compile_fail,E0505
    /// use kalloc_types::KBox;
    /// let array = kxarray::XArray::<KBox<usize>>::new();
    /// krcu::with_read(|scope| {
    ///     let borrowed = array.read(scope, 0);
    ///     drop(array);
    ///     println!("{borrowed:?}");
    /// });
    /// ```
    pub fn read<'a>(&'a self, _scope: &'a ReadScope<'_>, index: usize) -> Option<&'a P::Target> {
        // SAFETY: the caller's live RCU scope protects every traversed node.
        let raw = unsafe { self.lookup(index) };
        // A tagged entry (value or reserved internal) is not an owner: the
        // owner channel never dereferences tagged bits.
        if raw.is_null() || node::is_tagged(raw) {
            return None;
        }
        // SAFETY: lookup follows initialized atomic links owned by this array.
        // The real RCU scope protects both detached nodes and
        // any displaced payload until this borrowed reference can no longer be used.
        unsafe { raw.cast::<P::Target>().as_ref() }
    }

    /// Inserts only if absent, returning the offered owner unchanged on conflict.
    ///
    /// Slot pointers reserve bits 0..1 for the value/internal tags, so every
    /// stored owner pointer must be `align >= 4`-shaped (both tag bits clear)
    /// — true for real allocations and for zero-sized owners only at
    /// `align >= 4` (Linux states the same entry requirement where it
    /// documents `xa_mk_value`).
    ///
    /// Nodes are prepared outside the writer lock and the path is rechecked.
    /// KERNEL allocation requires sleepable, reclaim-safe task context, enabled IRQs
    /// and preemption, and no locks needed by reclaim/IO/filesystem entry. Use
    /// explicit NOWAIT permissions for allocation-permitted early boot. Initial
    /// insertion and root growth do not require a running reclamation service.
    ///
    /// # Errors
    /// Returns `(AlreadyExists, value)` on conflict or `(NoMemory, value)` on
    /// reservation failure, preserving the offered owner. A failed operation
    /// publishes nothing; concurrent writers may independently change the tree.
    ///
    /// # Safety
    /// Call from sleepable, reclaim-safe task context with local IRQ/per-CPU
    /// primitives initialized; never from IRQ, softirq or NMI or an RCU scope.
    /// The offered owner's complete release chain must not block or unwind and
    /// must be valid in ordinary RCU callback context, including nested values,
    /// last strong-reference destruction and allocator deallocation. This is an
    /// adoption contract, not a consequence of Send/Sync. Rejected ownership
    /// remains the caller's responsibility.
    pub unsafe fn insert(&self, index: usize, value: P) -> Result<(), (KError, P)> {
        // SAFETY: insert's unsafe contract requires initialized local IRQ/per-CPU
        // primitives and sleepable reclaim-safe task context, outside RCU scopes
        // and reclaim/IO/filesystem locks. It also requires the offered owner's
        // nested drops, final Arc release and deallocation to be nonblocking and
        // non-unwinding in RCU callbacks. Forwarding the same owner with KERNEL
        // permissions preserves these caller-established obligations.
        unsafe { self.insert_with_flags(index, value, AllocFlags::KERNEL) }
    }

    /// Prepares private capacity for one insertion, without inspecting the array.
    ///
    /// Does not reserve the key or publish anything. Capacity covers any later
    /// root shape, at the cost of up to twice the maximum tree height in nodes.
    /// Invalid flags or allocation failure return an error without mutation.
    /// Cancel by dropping the result; no RCU service is needed.
    ///
    /// # Safety
    /// Use initialized local primitives and the allocation context required by
    /// [`Self::insert_with_flags`]. NOWAIT permits allocation-ready early boot,
    /// not interrupt/NMI context. Drop unused preparation only where allocator
    /// deallocation is permitted.
    pub unsafe fn prepare_insert(
        &self,
        index: usize,
        mut flags: AllocFlags,
    ) -> KResult<PreparedInsert> {
        validate_flags(flags)?;
        PreparedInsert::with_allocator(index, &mut flags)
    }

    /// Inserts at the prepared key without allocating or waiting for RCU.
    ///
    /// Consumes preparation on both success and conflict. An occupied key returns
    /// `(AlreadyExists, value)` without changing the association. Spare private
    /// nodes are deallocated after unlocking; this is not a no-deallocation API.
    /// Writers must separately serialize multi-array transactions; preparation
    /// does not prevent a competing insertion.
    ///
    /// # Safety
    /// Uphold [`Self::insert`]'s nonblocking, non-unwinding payload release and
    /// initialized task/early-boot context requirements. This operation requires
    /// no sleeping allocation permission, but cannot run in IRQ/NMI context or
    /// a read scope. Local guard release may run a scheduling checkpoint.
    pub unsafe fn insert_prepared(
        &self,
        value: P,
        mut prepared: PreparedInsert,
    ) -> Result<(), (KError, P)> {
        // Same runtime tag validation as the allocating entries (CG-021):
        // preparation is not a check exemption for owner adoption.
        if owner::private::RawOwner::addr_of(&value) & 3 != 0 {
            return Err((KError::InvalidInput, value));
        }
        let guard = self.writers.lock();
        if self.nodes_needed(prepared.index).is_none() {
            drop(guard);
            return Err((KError::AlreadyExists, value));
        }
        self.publish(prepared.index, value, &mut prepared.nodes);
        drop(guard);
        Ok(())
    }

    /// Performs [`Self::insert`] with explicit allocation permissions.
    ///
    /// Flags govern only private node/retirement storage, never payload construction
    /// or destruction. Invalid bits return InvalidInput before inspecting the tree.
    /// NOWAIT does not grant IRQ/NMI access, reserves or bounded latency. NOIO/NOFS
    /// still permit sleeping; callers must exclude locks needed by allowed reclaim.
    ///
    /// # Safety
    /// Uphold [`Self::insert`]'s release-chain and RCU obligations. Without sleeping
    /// reclaim, insertion/root growth may also run in initialized early boot;
    /// replacement/removal still require eligible watched task context outside RCU
    /// scopes. KERNEL requires sleepable, reclaim-safe task context, IRQs and
    /// preemption enabled, and no lock needed by reclaim, IO or filesystem entry.
    pub unsafe fn insert_with_flags(
        &self,
        index: usize,
        value: P,
        mut flags: AllocFlags,
    ) -> Result<(), (KError, P)> {
        if let Err(error) = validate_flags(flags) {
            return Err((error, value));
        }
        // SAFETY: the unsafe entry contract establishes initialized IRQ/per-CPU
        // primitives, no RCU read scope, and a nonblocking, non-unwinding owner
        // release chain. The caller supplies either reclaim-safe task context
        // for sleeping permissions or allocation-permitted early boot for NOWAIT.
        // validate_flags rejected unknown bits; the AllocFlags allocator forwards
        // these same permissions to KBox, and preparation releases the writer lock.
        unsafe { self.insert_with_allocator(index, value, &mut flags) }
    }

    /// # Safety
    /// The allocator must obey the caller-selected permissions; all other
    /// obligations match the corresponding public update operation.
    unsafe fn insert_with_allocator(
        &self,
        index: usize,
        value: P,
        allocator: &mut impl Allocator,
    ) -> Result<(), (KError, P)> {
        // Runtime tag validation (CG-021): an owner pointer with tag bits
        // set would be silently misread as a value or a reservation; refuse
        // and hand the owner back instead of storing it. The debug asserts
        // deeper down stay as unreachable-path pins.
        if owner::private::RawOwner::addr_of(&value) & 3 != 0 {
            return Err((KError::InvalidInput, value));
        }
        let mut prepared = PreparedNodes::new();
        loop {
            let guard = self.writers.lock();
            let Some(needed) = self.nodes_needed(index) else {
                drop(guard);
                return Err((KError::AlreadyExists, value));
            };
            if prepared.len < needed {
                drop(guard);
                if let Err(error) = prepared.prepare(needed, allocator) {
                    return Err((error, value));
                }
                continue;
            }
            self.publish(index, value, &mut prepared);
            drop(guard);
            return Ok(());
        }
    }

    /// Inserts or replaces an association without waiting for old readers.
    ///
    /// Replacement atomically publishes the new owner and retires only this
    /// array's old ownership after a grace period. It never returns the old
    /// owner. Detached callbacks do not borrow the array and may finish before
    /// this call returns. Missing keys may be inserted before RCU starts.
    /// Owners must be `'static`: asynchronous release cannot depend on a
    /// caller's stack lifetime even after the array itself has been destroyed.
    ///
    /// # Errors
    /// Replacement returns `(error, value)` unchanged if RCU preflight rejects
    /// service readiness or caller context. Publication is unchanged on error.
    /// Node/retirement reservation failure returns `(NoMemory, value)` before
    /// publication. Default KERNEL permissions require the context of insert.
    ///
    /// # Safety
    /// Uphold all of [`Self::insert`]'s context and full release-chain obligations.
    /// Hold no scheduler/RCU bookkeeping lock. If initialized, keep the permanent
    /// RCU service and participating CPUs available through callback execution.
    /// Preflight checks watched, sleepable task context outside read scopes
    /// before permitting replacement; failure returns the input unchanged.
    pub unsafe fn set(&self, index: usize, value: P) -> Result<(), (KError, P)>
    where
        P: 'static,
    {
        // SAFETY: set's unsafe contract establishes initialized IRQ/per-CPU state,
        // sleepable reclaim-safe context outside RCU scopes and scheduler/RCU
        // locks, and a nonblocking, non-unwinding complete payload release chain.
        // The caller retains permanent RCU service/CPU availability; the delegated
        // replacement path checks runtime admission before publishing. KERNEL
        // permissions match this caller-established context.
        unsafe { self.set_with_flags(index, value, AllocFlags::KERNEL) }
    }

    /// Performs [`Self::set`] with explicit allocation permissions.
    ///
    /// Flags govern only private node/retirement storage, never payload construction
    /// or destruction. Invalid bits return InvalidInput before inspecting the tree.
    /// NOWAIT does not grant IRQ/NMI access, reserves or bounded latency. NOIO/NOFS
    /// still permit sleeping; callers must exclude locks needed by allowed reclaim.
    ///
    /// # Safety
    /// Uphold [`Self::set`]'s release-chain and RCU obligations. Without sleeping
    /// reclaim, insertion/root growth may also run in initialized early boot;
    /// replacement/removal still require eligible watched task context outside RCU
    /// scopes. KERNEL requires sleepable, reclaim-safe task context, IRQs and
    /// preemption enabled, and no lock needed by reclaim, IO or filesystem entry.
    pub unsafe fn set_with_flags(
        &self,
        index: usize,
        value: P,
        mut flags: AllocFlags,
    ) -> Result<(), (KError, P)>
    where
        P: 'static,
    {
        if let Err(error) = validate_flags(flags) {
            return Err((error, value));
        }
        // SAFETY: the caller establishes the same initialized execution context and
        // nonblocking, non-unwinding full owner release chain required by set,
        // excludes scheduler/RCU and reclaim-needed locks, and keeps the permanent
        // service/CPUs available for retirement. Validated flags are forwarded
        // unchanged by the allocator. The helper preflights occupied replacement
        // and prepares outside the writer lock before rechecking publication.
        unsafe { self.set_with_allocator(index, value, &mut flags) }
    }

    /// # Safety
    /// The allocator must obey the caller-selected permissions; all other
    /// obligations match the corresponding public update operation.
    unsafe fn set_with_allocator(
        &self,
        index: usize,
        value: P,
        allocator: &mut impl Allocator,
    ) -> Result<(), (KError, P)>
    where
        P: 'static,
    {
        // Same runtime tag validation as the insert entry (CG-021).
        if owner::private::RawOwner::addr_of(&value) & 3 != 0 {
            return Err((KError::InvalidInput, value));
        }
        let mut prepared = PreparedNodes::new();
        let mut retirement = None;
        loop {
            let guard = self.writers.lock();
            if let Some(needed) = self.nodes_needed(index) {
                if prepared.len < needed {
                    drop(guard);
                    if let Err(error) = prepared.prepare(needed, allocator) {
                        return Err((error, value));
                    }
                    #[cfg(unittest)]
                    tests::after_set_preparation(self, index);
                    continue;
                }
                self.publish(index, value, &mut prepared);
                drop(guard);
                return Ok(());
            }
            if let Some(record) = retirement.take() {
                // nodes_needed observed an occupied leaf under this same lock;
                // no intervening writer can remove its path or association.
                #[expect(
                    clippy::expect_used,
                    reason = "CG-021-no-panic-on-reachable-failure: nodes_needed verified an \
                              occupied leaf under the same writer lock"
                )]
                // SAFETY: writer exclusion retains all nodes through the swap.
                let slot = unsafe { self.lookup_slot(index) }.expect("occupied radix path");
                let new = value.into_raw();
                debug_assert!(
                    new.addr() & 3 == 0,
                    "owner entries must clear bits 0..1: the tag tier owns them"
                );
                let old = slot.swap(new, Ordering::AcqRel);
                if node::is_tagged(old) {
                    // The displaced slot held a value or a reservation, not an
                    // owner: nothing
                    // retires (the value word dies with the swap, as Linux
                    // `xa_store` does over `xa_mk_value`). The unused
                    // retirement record is dropped, which is a permitted
                    // cancellation.
                    drop(record);
                    drop(guard);
                    return Ok(());
                }
                drop(guard);
                // SAFETY: preflight succeeded before preparing this record.
                // The swap withdrew exactly one certified owner. No user code
                // or explicit context transition intervenes before submission.
                unsafe { Retirement::<P>::submit(record, old) };
                return Ok(());
            }
            drop(guard);
            if let Err(error) = krcu::preflight_callback_submission() {
                return Err((error, value));
            }
            retirement = Some(match Retirement::<P>::prepare(allocator) {
                Ok(record) => record,
                Err(error) => return Err((error, value)),
            });
            #[cfg(unittest)]
            tests::after_set_preparation(self, index);
            // Reinspect after allocation: never use a path retained across unlock.
        }
    }

    /// Allocates private retirement storage without inspecting or withdrawing an entry.
    ///
    /// Invalid flags or allocation failure leave the array unchanged. The result
    /// is storage only, not a transferable RCU readiness/context permit. It may
    /// be cancelled by dropping it before RCU service startup.
    ///
    /// # Safety
    /// Supply the allocation context required by [`Self::prepare_insert`], and
    /// cancel only where allocator deallocation is permitted. No payload release
    /// or RCU submission occurs in this operation.
    pub unsafe fn prepare_remove(&self, mut flags: AllocFlags) -> KResult<PreparedRemove<P>> {
        validate_flags(flags)?;
        PreparedRemove::with_allocator(&mut flags)
    }

    /// Removes the entry currently at `index` using preallocated retirement storage.
    ///
    /// Rechecks RCU admission before any mutation, including for an absent key.
    /// Returns a preflight error unchanged, false for absence, or true after
    /// withdrawal and callback submission. No allocation occurs. Unused storage
    /// is deallocated outside the writer lock. Preparation is consumed on every
    /// outcome and does not identify an earlier version of this entry: callers
    /// requiring identity-matched removal must serialize all competing writers.
    ///
    /// # Safety
    /// Uphold [`Self::remove`]'s context, stored-owner release and permanent-service
    /// obligations. Hold no RCU scope or scheduler/bookkeeping lock. Preparation
    /// does not relax these conditions or make two arrays an atomic transaction.
    pub unsafe fn remove_prepared(&self, index: usize, prepared: PreparedRemove<P>) -> KResult<bool>
    where
        P: 'static,
    {
        krcu::preflight_callback_submission()?;
        // SAFETY: current preflight precedes the internal writer critical
        // section; this method's caller supplies release and service obligations.
        let Some(retirement) = (unsafe { self.withdraw_prepared(index, prepared) }) else {
            return Ok(false);
        };
        // SAFETY: withdrawal released the writer guard; no caller code or
        // explicit context transition intervenes before submission.
        unsafe { retirement.retire() };
        Ok(true)
    }

    /// Withdraws an entry without allocating or submitting its RCU retirement.
    ///
    /// This advanced entrance separates index mutation from callback submission
    /// for callers serializing several indexes under their own short lock.
    /// It consumes preparation and returns None for an absent key, or ownership
    /// of the pending retirement. No payload is returned and no grace period
    /// has yet begun on behalf of this removal. The caller must retire every
    /// returned record after releasing its locks, even if later work fails.
    /// Preparation and this operation do not reserve a key or compare identities.
    ///
    /// # Safety
    /// Successfully call [`krcu::preflight_callback_submission`] in the current
    /// task before acquiring caller-held writer exclusion. Uphold insertion's
    /// payload-release obligations and the permanent-service contract. Between
    /// preflight, withdrawal and [`PendingRetirement::retire`], allow only the
    /// index transaction and temporary exclusion guards, not arbitrary caller
    /// code, explicit context changes or RCU scopes. IRQ masking/preemption
    /// exclusion for the transaction is allowed; IRQ/NMI/BH callers are not.
    /// Release those guards and restore preflight context before retirement.
    /// Serialize competing writers when removing a previously selected identity.
    /// This operation deliberately does not recheck sleepable context under
    /// the caller's short lock; use [`Self::remove_prepared`] otherwise.
    pub unsafe fn withdraw_prepared(
        &self,
        index: usize,
        prepared: PreparedRemove<P>,
    ) -> Option<PendingRetirement<P>>
    where
        P: 'static,
    {
        let guard = self.writers.lock();
        // SAFETY: writer exclusion retains the current path and payload owner.
        let raw = unsafe { self.lookup(index) };
        if raw.is_null() || node::is_tagged(raw) {
            drop(guard);
            return None;
        }
        // SAFETY: the occupied path was checked under this same writer guard.
        let (old, detached) = unsafe { self.withdraw(index) };
        drop(guard);
        Some(PendingRetirement {
            record: prepared.record,
            owner: old,
            detached,
        })
    }

    /// Removes an association without waiting for readers or returning its owner.
    ///
    /// Returns whether this call removed an entry. Old borrows remain valid until
    /// their scopes end; the callback releases only the array's ownership.
    /// Empty branches are detached and released after a grace period. Removing
    /// the last entry clears the root; nonempty roots are not compacted.
    ///
    /// # Errors
    /// Returns the RCU preflight error without changing the association when
    /// service readiness or caller context is unsuitable. Even a missing-key
    /// removal requires successful preflight. Retirement reservation failure returns
    /// NoMemory before withdrawal. KERNEL requires sleepable, reclaim-safe
    /// task context without locks needed by reclaim/IO/filesystem entry.
    ///
    /// # Safety
    /// Uphold [`Self::set`]'s execution-context and permanent-service obligations.
    /// Stored owners have already been admitted under the insertion release
    /// contract. No scheduler/RCU bookkeeping lock may be held.
    pub unsafe fn remove(&self, index: usize) -> Result<bool, KError>
    where
        P: 'static,
    {
        // SAFETY: remove's unsafe contract requires sleepable reclaim-safe task
        // context with initialized IRQ/per-CPU state, no read scope or scheduler/
        // RCU/reclaim-needed locks, and permanent service/CPU availability through
        // callback execution. Stored owners were admitted with nonblocking,
        // non-unwinding release chains by insertion. Delegation preserves KERNEL
        // permissions and performs runtime preflight before withdrawal.
        unsafe { self.remove_with_flags(index, AllocFlags::KERNEL) }
    }

    /// Performs [`Self::remove`] with explicit allocation permissions.
    ///
    /// Flags govern only private node/retirement storage, never payload construction
    /// or destruction. Invalid bits return InvalidInput before inspecting the tree.
    /// NOWAIT does not grant IRQ/NMI access, reserves or bounded latency. NOIO/NOFS
    /// still permit sleeping; callers must exclude locks needed by allowed reclaim.
    ///
    /// # Safety
    /// Uphold [`Self::remove`]'s release-chain and RCU obligations. Without sleeping
    /// reclaim, insertion/root growth may also run in initialized early boot;
    /// replacement/removal still require eligible watched task context outside RCU
    /// scopes. KERNEL requires sleepable, reclaim-safe task context, IRQs and
    /// preemption enabled, and no lock needed by reclaim, IO or filesystem entry.
    pub unsafe fn remove_with_flags(
        &self,
        index: usize,
        mut flags: AllocFlags,
    ) -> Result<bool, KError>
    where
        P: 'static,
    {
        validate_flags(flags)?;
        // SAFETY: the caller establishes eligible watched task context outside read
        // scopes and scheduler/RCU/reclaim-needed locks, with initialized local
        // primitives and permanent service/CPU availability. Insertion already
        // admitted the stored owners' nonblocking, non-unwinding release chains.
        // The allocator preserves validated permissions; the helper preflights
        // before withdrawal and rechecks ownership under the writer lock.
        unsafe { self.remove_with_allocator(index, &mut flags) }
    }

    /// # Safety
    /// The allocator must obey the caller-selected permissions; all other
    /// obligations match the corresponding public update operation.
    unsafe fn remove_with_allocator(
        &self,
        index: usize,
        allocator: &mut impl Allocator,
    ) -> Result<bool, KError>
    where
        P: 'static,
    {
        krcu::preflight_callback_submission()?;
        let mut retirement = None;
        loop {
            let guard = self.writers.lock();
            // SAFETY: the writer lock retains the path through this iteration.
            let Some(slot) = (unsafe { self.lookup_slot(index) }) else {
                drop(guard);
                return Ok(false);
            };
            let present = slot.load(Ordering::Acquire);
            if present.is_null() || node::is_tagged(present) {
                // Empty or tagged-channel slot (value or reservation): owner
                // removal leaves it untouched (counterpart of `remove_value`
                // and `cancel_reservation` refusing owner slots).
                drop(guard);
                return Ok(false);
            }
            if let Some(record) = retirement.take() {
                // SAFETY: this guard spans the occupied-slot check above and
                // withdrawal, so no writer can invalidate the verified path.
                let (old, detached) = unsafe { self.withdraw(index) };
                drop(guard);
                // SAFETY: preflight preceded withdrawal, and the writer lock
                // serialized inspection and removal of exactly one owner.
                // Each non-null detached pointer is an empty node uniquely
                // unlinked under that same guard and covered by that preflight.
                // No explicit context transition precedes unlocked submission.
                unsafe { Retirement::<P>::submit_with_nodes(record, old, detached) };
                return Ok(true);
            }
            drop(guard);
            retirement = Some(Retirement::<P>::prepare(allocator)?);
            // Another writer may remove or replace the entry during preparation.
            // Discard the old path and inspect the current association again.
        }
    }

    /// # Safety
    /// Hold an RCU scope, writer lock, or exclude all destructive mutations
    /// throughout traversal and use of the returned pointer.
    unsafe fn lookup(&self, index: usize) -> *mut () {
        // SAFETY: caller retains traversal and payload lifetime protection.
        unsafe { self.lookup_slot(index) }
            .map_or(core::ptr::null_mut(), |slot| slot.load(Ordering::Acquire))
    }

    /// # Safety
    /// Hold an RCU scope, writer lock, or exclude destructive mutation for the
    /// entire traversal and every use of the returned slot reference.
    unsafe fn lookup_slot(&self, index: usize) -> Option<&AtomicPtr<()>> {
        // SAFETY: caller protection retains every node the cursor traverses.
        (unsafe { Cursor::walk(&self.root, index) }).leaf_slot()
    }

    /// Full-tree marks auditor (test/unittest tiers only): re-derives every
    /// node's expected bits from slot occupancy and child aggregation,
    /// comparing against stored values. A mismatch is a metadata bug in the
    /// write paths and must fail the suite at its introduction, not at the
    /// first consumer.
    ///
    /// # Safety
    /// Writer exclusion is held (or the array is quiescent and exclusively owned).
    #[cfg(any(test, unittest))]
    unsafe fn check_marks_tree(&self) {
        let raw = self.root.load(Ordering::Acquire);
        if raw.is_null() {
            return;
        }
        // Frame-based depth-first walk: one frame per radix level (a node
        // pointer plus its next-child cursor), so the workspace is bounded by
        // tree HEIGHT while the traversal still covers EVERY node. A queue of
        // all nodes would instead need the node count as capacity.
        let mut path = [core::ptr::null_mut::<kradix::Node>(); MAX_HEIGHT as usize];
        let mut next_child = [0u32; MAX_HEIGHT as usize];
        let mut depth = 0usize;
        path[depth] = raw;
        'walk: loop {
            // SAFETY: every frame entry is a live node of the writer-locked tree.
            let node = unsafe { &*path[depth] };
            if next_child[depth] == 0 {
                // SAFETY: writer exclusion (or exclusive ownership) covers the
                // whole audited tree, so every child slot is a live node.
                let expected = unsafe { expected_free_bits(node) };
                assert_eq!(
                    node.mask(FREE_MARK),
                    expected,
                    "kxarray marks drift at height {}",
                    node.height()
                );
                if node.height() > 1 {
                    // User-mark aggregation is ONE-WAY: every live child
                    // with bits must have its parent bit set; a parent bit
                    // may also mark a collapsed hole (xas_collapse keeps a
                    // pruned child's marks) — equality would reject the
                    // very state erase-on-prune is required to produce.
                    // SAFETY: writer exclusion retains every child.
                    let carried = unsafe { marked_children(node) };
                    assert_eq!(
                        carried & !node.mask(USER_MARK),
                        0,
                        "kxarray user marks drift at height {}",
                        node.height()
                    );
                }
            }
            if node.height() > 1 {
                debug_assert!(
                    node.slots()
                        .iter()
                        .all(|s| !node::is_tagged(s.load(Ordering::Acquire))),
                    "tagged entries live only at leaf level"
                );
            }
            if node.height() == 1 {
                // Leaves have no children to visit: unwind this frame.
                if depth == 0 {
                    break 'walk;
                }
                depth -= 1;
                continue 'walk;
            }
            // The top level is partial whenever key width is not a multiple of
            // RADIX_BITS (same bound the sparse search applies).
            let shift = (node.height() - 1) * RADIX_BITS;
            let slots = if node.height() == MAX_HEIGHT {
                1usize << (usize::BITS - shift)
            } else {
                FANOUT
            };
            while (next_child[depth] as usize) < slots {
                let slot = next_child[depth] as usize;
                next_child[depth] += 1;
                let child = node.slots()[slot].load(Ordering::Acquire);
                if child.is_null() || node::is_tagged(child) {
                    continue;
                }
                depth += 1;
                path[depth] = child.cast::<kradix::Node>();
                next_child[depth] = 0;
                continue 'walk;
            }
            if depth == 0 {
                break 'walk;
            }
            depth -= 1;
        }
    }

    /// Reserves `index` with the zero entry (Linux `xa_reserve`): the slot
    /// is occupied, invisible to `read`/`load_value`, and blocks future
    /// allocations from handing it out. `AlreadyExists` when occupied.
    ///
    /// # Safety
    /// Same writer-context obligations as [`Self::store_value`].
    pub unsafe fn reserve(
        &self,
        index: usize,
        mut flags: AllocFlags,
    ) -> Result<(), (KError, usize)> {
        if let Err(error) = validate_flags(flags) {
            return Err((error, index));
        }
        // SAFETY: writer-context obligations established by the caller; the
        // entry is the reserved sentinel (value-tier parity).
        unsafe { self.publish_slot(index, node::zero_entry(), &mut flags) }
    }

    /// Whether `index` currently holds the reserved sentinel.
    pub fn is_reserved(&self, _scope: &ReadScope<'_>, index: usize) -> bool {
        // SAFETY: shared borrow excludes destruction; the read is atomic.
        node::is_zero_entry(unsafe { self.lookup(index) })
    }

    /// Allocates the first free index in `[from, max]` and reserves it with
    /// the zero entry — Linux `__xa_alloc`'s find-marked + store shape
    /// (lib/xarray.c `__xa_alloc`; ida's chunk placement uses the same
    /// forward-buildable walk measured in `ida_alloc_range`).
    ///
    /// # Errors
    /// `StorageFull` when the window holds no allocatable slot, or an
    /// allocator error on path growth.
    ///
    /// # Safety
    /// Same writer-context obligations as [`Self::insert_with_flags`].
    pub unsafe fn alloc_range(
        &self,
        from: usize,
        max: usize,
        mut flags: AllocFlags,
    ) -> Result<usize, KError> {
        if from > max {
            return Err(KError::InvalidInput);
        }
        validate_flags(flags)?;
        let mut prepared = PreparedNodes::new();
        loop {
            let guard = self.writers.lock();
            // SAFETY: writer lock held; the free marks are maintained under it.
            let Some(index) =
                (unsafe { Cursor::find_allocatable(&self.root, from, max, FREE_MARK) })
            else {
                drop(guard);
                return Err(KError::StorageFull);
            };
            // SAFETY: writer lock held for the descent.
            let mut cursor = unsafe { Cursor::walk(&self.root, index) };
            let Some(needed) = cursor.growth_budget() else {
                // A racing allocation within this lock window cannot occupy
                // a slot find_free just proved free; under writer exclusion
                // the two walks agree.
                drop(guard);
                return Err(KError::StorageFull);
            };
            if prepared.len < needed {
                drop(guard);
                prepared.prepare(needed, &mut flags)?;
                continue;
            }
            let mut no_hook = || {};
            let mut supply = |height| prepared.take(height);
            // A wrapper's mark words follow this container's rules, so kradix
            // asks for them at the point the shorter tree is attached.
            let mut init_inner = |parent: &kradix::Node| {
                // SAFETY: writer lock held; every child of a spine node is live.
                let free = unsafe { expected_free_bits(parent) };
                parent.set_mask(FREE_MARK, free);
                // SAFETY: same writer lock; a fresh wrapper carries one child.
                let carried = unsafe { marked_children(parent) } != 0;
                parent.set_mask(USER_MARK, u64::from(carried));
            };
            // SAFETY: writer lock held; prepared covers growth_budget from
            // this same guard.
            let root = unsafe { cursor.grow(&mut supply, &mut init_inner, &mut no_hook) };
            // SAFETY: writer lock held; find_free proved this slot empty.
            unsafe { cursor.store(node::zero_entry(), USER_MARK) };
            self.root.store(root, Ordering::Release);
            // SAFETY: writer lock held; spine nodes are live members.
            unsafe { refresh_spine(&cursor) };
            #[cfg(any(test, unittest))]
            // SAFETY: writer lock held; tree consistent at this point.
            unsafe {
                self.check_marks_tree()
            };
            drop(guard);
            return Ok(index);
        }
    }

    /// Shared store plumbing for value-tier writes: walk, budget loop and
    /// the single cursor-shaped publish (the reserved sentinel and plain
    /// values ride it identically).
    ///
    /// # Safety
    /// Writer-context obligations of [`Self::store_value`]; `entry` is a
    /// value-tier pointer (never an owner).
    unsafe fn publish_slot(
        &self,
        index: usize,
        entry: *mut (),
        flags: &mut AllocFlags,
    ) -> Result<(), (KError, usize)> {
        debug_assert!(
            node::is_tagged(entry),
            "publish_slot takes only value-tier entries (owner stores go through publish)"
        );
        let mut prepared = PreparedNodes::new();
        loop {
            let guard = self.writers.lock();
            // SAFETY: writer lock held for the walk.
            let mut cursor = unsafe { Cursor::walk(&self.root, index) };
            let Some(needed) = cursor.growth_budget() else {
                drop(guard);
                return Err((KError::AlreadyExists, index));
            };
            if prepared.len < needed {
                drop(guard);
                if let Err(error) = prepared.prepare(needed, flags) {
                    return Err((error, index));
                }
                continue;
            }
            let mut no_hook = || {};
            let mut supply = |height| prepared.take(height);
            // A wrapper's mark words follow this container's rules, so kradix
            // asks for them at the point the shorter tree is attached.
            let mut init_inner = |parent: &kradix::Node| {
                // SAFETY: writer lock held; every child of a spine node is live.
                let free = unsafe { expected_free_bits(parent) };
                parent.set_mask(FREE_MARK, free);
                // SAFETY: same writer lock; a fresh wrapper carries one child.
                let carried = unsafe { marked_children(parent) } != 0;
                parent.set_mask(USER_MARK, u64::from(carried));
            };
            // SAFETY: writer lock held; prepared covers growth_budget from
            // this same guard; the slot is empty (budget Some under Leaf
            // means null, or the path must be grown).
            let root = unsafe { cursor.grow(&mut supply, &mut init_inner, &mut no_hook) };
            // SAFETY: writer lock held; the budget proved the leaf slot
            // empty under this same guard.
            unsafe { cursor.store(entry, USER_MARK) };
            self.root.store(root, Ordering::Release);
            // SAFETY: writer lock held; spine nodes are live members.
            unsafe { refresh_spine(&cursor) };
            #[cfg(any(test, unittest))]
            // SAFETY: writer lock held; tree consistent at this point.
            unsafe {
                self.check_marks_tree()
            };
            drop(guard);
            return Ok(());
        }
    }

    /// Sets the user mark on an occupied slot (Linux `xa_set_mark`, single
    /// mark): marks are placement facts for consumers (kida marks a chunk
    /// slot while its bitmap still has a free bit), never slot existence.
    /// Returns whether the mark was applied; empty slots answer `false`.
    ///
    /// # Safety
    /// Caller holds writer exclusion (or the array is quiescent/exclusive).
    pub unsafe fn set_mark(&self, index: usize) -> bool {
        // SAFETY: the caller's writer exclusion (or exclusive quiescence)
        // protects the descent.
        let cursor = unsafe { Cursor::walk(&self.root, index) };
        let occupied = cursor
            .leaf_slot()
            .is_some_and(|slot| !slot.load(Ordering::Acquire).is_null());
        if occupied {
            // SAFETY: cursor ends Leaf under the same exclusion.
            unsafe { cursor.set_marked(USER_MARK) };
            #[cfg(any(test, unittest))]
            // SAFETY: writer exclusion held; tree consistent at this point.
            unsafe {
                self.check_marks_tree()
            };
        }
        occupied
    }

    /// Clears the user mark (Linux `xa_clear_mark`), answering whether a
    /// marked slot was found.
    ///
    /// # Safety
    /// Caller holds writer exclusion (or the array is quiescent/exclusive).
    pub unsafe fn clear_mark(&self, index: usize) -> bool {
        // SAFETY: caller exclusion protects the descent.
        // SAFETY: caller exclusion protects the descent.
        let cursor = unsafe { Cursor::walk(&self.root, index) };
        // SAFETY: same writer exclusion spans the read.
        if unsafe { cursor.is_marked(USER_MARK) } {
            // SAFETY: cursor ends Leaf under the same exclusion.
            unsafe { cursor.clear_marked(USER_MARK) };
            #[cfg(any(test, unittest))]
            // SAFETY: writer exclusion held; tree consistent at this point.
            unsafe {
                self.check_marks_tree()
            };
            true
        } else {
            false
        }
    }

    /// Whether the slot carries the user mark (Linux `xa_get_mark`). The
    /// mark is read through the same RCU-protected path as the entry.
    pub fn get_mark(&self, _scope: &ReadScope<'_>, index: usize) -> bool {
        // SAFETY: the caller's read scope protects every traversed node.
        let cursor = unsafe { Cursor::walk(&self.root, index) };
        // SAFETY: the same read scope retains the leaf behind the bit.
        unsafe { cursor.is_marked(USER_MARK) }
    }

    /// Least user-marked index in `[from, max]` (Linux `xa_find_marked`
    /// with the single mark): a marked-slot walk pruned by the aggregated
    /// bits, never a numeric scan.
    /// Least index in `[from, max]` whose leaf slot is free (empty) or
    /// buildable, found by the free-mark walk (Linux `xas_find_marked(
    /// XA_FREE_MARK)`, the read side of `alloc_range`). First consumer:
    /// kida (chunk holes). Read-scope operation, not writer-only: `scope`
    /// keeps traversed nodes alive, and the walk's Acquire loads pair with
    /// the writers' Release stores, so the answer is a coherent
    /// point-in-time CANDIDATE — a concurrent writer may fill it first,
    /// and callers revalidate occupancy before use (kida does; Linux
    /// `xa_find` callers do the same).
    pub fn find_empty(&self, _scope: &ReadScope<'_>, from: usize, max: usize) -> Option<usize> {
        // SAFETY: the caller's read scope protects the traversal.
        unsafe { Cursor::find_allocatable(&self.root, from, max, FREE_MARK) }
    }

    pub fn find_marked(&self, _scope: &ReadScope<'_>, from: usize, max: usize) -> Option<usize> {
        // SAFETY: the caller's read scope protects the traversal.
        unsafe { Cursor::find_marked(&self.root, from, max, USER_MARK) }
    }

    /// Stores a value entry at `index` (Linux `xa_store` of `xa_mk_value`,
    /// the leaf fast path `ida_alloc_range` uses for a chunk's first bits).
    /// Only empty slots are accepted: an occupied owner or value slot
    /// answers `AlreadyExists` — the channels never overwrite implicitly.
    /// The descent, growth and leaf write all ride the shared cursor tier.
    ///
    /// # Errors
    /// `(InvalidInput, value)` beyond the 63-bit window or on bad flags,
    /// `(AlreadyExists, value)` on an occupied slot, allocator errors on path
    /// growth — the value is returned untouched in every case.
    ///
    /// # Safety
    /// Same writer-context obligations as [`Self::insert_with_flags`].
    pub unsafe fn store_value(
        &self,
        index: usize,
        value: usize,
        mut flags: AllocFlags,
    ) -> Result<(), (KError, usize)> {
        if value > node::VALUE_MAX {
            // The top encoding is the reserved-entry sentinel (Linux
            // XA_ZERO_ENTRY sits at xa_mk_value's ceiling the same way).
            return Err((KError::InvalidInput, value));
        }
        if let Err(error) = validate_flags(flags) {
            return Err((error, value));
        }
        // SAFETY: same writer-context obligations established above; the
        // entry is value-tier.
        unsafe { self.publish_slot(index, node::mk_value(value), &mut flags) }
            .map_err(|(error, _)| (error, value))
    }

    /// Reads a value entry under a live read scope (None for empty,
    /// reserved, or owner slots — the channels are mutually invisible,
    /// mirroring how owner readers skip values).
    pub fn load_value(&self, _scope: &ReadScope<'_>, index: usize) -> Option<usize> {
        // SAFETY: the caller's live read scope protects every traversed node
        // (same rule as `read`: node memory is RCU-retired, the shared borrow
        // alone does not cover a racing remove/prune).
        let raw = unsafe { self.lookup(index) };
        // The reserved sentinel is hidden from the value reader exactly as
        // XA_ZERO_ENTRY is hidden from xa_load.
        if raw.is_null() || !node::is_value(raw) {
            return None;
        }
        // SAFETY: is_value was just checked on this exact pointer.
        Some(unsafe { node::to_value(raw) })
    }

    /// Replaces a value slot in place (Linux `xa_assign_value`): returns the
    /// previous value, or None when the slot holds no value. Leaves owner and
    /// empty slots untouched.
    ///
    /// # Safety
    /// Caller holds writer exclusion (or the array is quiescent/exclusive).
    pub unsafe fn replace_value(&self, index: usize, value: usize) -> Option<usize> {
        if value > node::VALUE_MAX {
            return None;
        }
        // SAFETY: the caller's writer exclusion (or exclusive quiescence)
        // protects traversal of the slot path.
        let slot = (unsafe { self.lookup_slot(index) })?;
        let old = slot.load(Ordering::Acquire);
        if !node::is_value(old) {
            return None;
        }
        slot.store(node::mk_value(value), Ordering::Release);
        // SAFETY: checked value pointer from this slot.
        Some(unsafe { node::to_value(old) })
    }

    /// Removes a value slot (no retirement: values are not owners, and the
    /// path skeleton is retained as elsewhere on the value channel; the leaf
    /// free bit is restored through the standard refresh). An empty or
    /// owner-occupied slot answers `None` without mutation.
    ///
    /// # Safety
    /// Caller holds writer exclusion (or the array is quiescent/exclusive).
    pub unsafe fn remove_value(&self, index: usize) -> Option<usize> {
        // SAFETY: caller exclusion retains every traversed node.
        let mut cursor = unsafe { Cursor::walk(&self.root, index) };
        let slot = cursor.leaf_slot()?;
        let raw = slot.load(Ordering::Acquire);
        if !node::is_value(raw) {
            return None;
        }
        // SAFETY: cursor ends Leaf and the slot is occupied (checked above).
        let swapped = unsafe { cursor.remove() };
        debug_assert_eq!(swapped, raw);
        // SAFETY: writer lock held; spine nodes are live.
        unsafe { refresh_spine(&cursor) };
        #[cfg(any(test, unittest))]
        // SAFETY: writer lock held; tree consistent at this point.
        unsafe {
            self.check_marks_tree()
        };
        // SAFETY: is_value checked above.
        Some(unsafe { node::to_value(raw) })
    }

    /// Stack storage is bounded by key width, not entry count or callback timing.
    ///
    /// # Safety
    /// Hold this array's writer lock throughout the call. The key must have a
    /// nonempty payload, established while holding that same lock or by exclusive
    /// access before acquiring it. Retain the returned payload and detached nodes
    /// until all readers that could have observed them finish.
    unsafe fn withdraw(&self, index: usize) -> (*mut (), [*mut kradix::Node; MAX_HEIGHT as usize]) {
        // SAFETY: the occupied path was verified under the same writer lock.
        let mut cursor = unsafe { Cursor::walk(&self.root, index) };
        debug_assert_eq!(
            cursor.stop(),
            Stop::Leaf,
            "withdraw needs an occupied leaf path"
        );
        // SAFETY: cursor ends Leaf and the slot is occupied (preflight above).
        let old = unsafe { cursor.remove() };
        // SAFETY: writer exclusion held; emptiness is current after the remove.
        // Prunes bottom-up (xas_shrink), clearing the root when it empties,
        // and shortens the spine to the surviving prefix.
        let detached = unsafe { cursor.prune_after_remove(USER_MARK) };
        // SAFETY: writer lock held; surviving path nodes are live.
        unsafe { refresh_spine(&cursor) };
        #[cfg(any(test, unittest))]
        // SAFETY: writer lock held; the tree is consistent at this point.
        unsafe {
            self.check_marks_tree()
        };
        (old, detached)
    }

    // Called only under writers; no raw path escapes the critical section.
    fn nodes_needed(&self, index: usize) -> Option<usize> {
        // SAFETY: the writer lock retains every node of the descent.
        unsafe { Cursor::walk(&self.root, index) }.growth_budget()
    }

    fn publish(&self, index: usize, value: P, prepared: &mut PreparedNodes) {
        // SAFETY: the writer lock spans walk, budget (checked by the caller
        // preflight) and growth; it retains every node the cursor records.
        let mut cursor = unsafe { Cursor::walk(&self.root, index) };
        let mut on_child = || {
            #[cfg(unittest)]
            tests::after_child_publication(self, index);
        };
        let mut supply = |height| prepared.take(height);
        // A wrapper's mark words follow this container's rules, so kradix asks
        // for them at the point the shorter tree is attached.
        let mut init_inner = |parent: &kradix::Node| {
            // SAFETY: writer lock held; every child of a spine node is live.
            let free = unsafe { expected_free_bits(parent) };
            parent.set_mask(FREE_MARK, free);
            // SAFETY: same writer lock; a fresh wrapper carries one child.
            let carried = unsafe { marked_children(parent) } != 0;
            parent.set_mask(USER_MARK, u64::from(carried));
        };
        // SAFETY: writer lock held; prepared covers growth_budget, which the
        // callers' nodes_needed preflight verified under this same guard.
        let root = unsafe { cursor.grow(&mut supply, &mut init_inner, &mut on_child) };
        let entry = value.into_raw();
        debug_assert!(
            entry.addr() & 3 == 0,
            "owner entries must be even: bit 0 belongs to the value tier, so              \
             zero-sized owners need align >= 2 (Linux states the same entry              \
             requirement beside xa_mk_value)"
        );
        // SAFETY: writer lock held; the preflight proved this leaf slot empty.
        unsafe { cursor.store(entry, USER_MARK) };
        // Publish the (possibly grown) root only after the leaf write, the
        // same order the pre-cursor publish kept.
        self.root.store(root, Ordering::Release);
        debug_assert_eq!(cursor.stop(), Stop::Leaf);
        // SAFETY: callers hold the writer lock; spine nodes are live members.
        unsafe { refresh_spine(&cursor) };
        #[cfg(any(test, unittest))]
        // SAFETY: writer lock held; the tree is consistent at this point.
        unsafe {
            self.check_marks_tree()
        };
    }
}

/// THE mark maintenance hook: recompute this crate's free-mark word bottom-up
/// over a cursor's recorded spine. Every slot mutation on every write path ends
/// here — there is no other refresh entry — and the test-tier auditor walks the
/// whole tree independently to falsify it.
///
/// # Safety
/// Writer exclusion is held and every spine pointer is a live node.
unsafe fn refresh_spine(cursor: &Cursor) {
    for entry in cursor.spine().iter().rev() {
        // SAFETY: the caller's writer lock retains each listed node.
        let node = unsafe { &**entry };
        // SAFETY: the same exclusion retains every child the aggregation reads.
        let expected = unsafe { expected_free_bits(node) };
        node.set_mask(FREE_MARK, expected);
    }
}

/// # Safety
/// The array's writer lock retains every node traversed. `node.height()` must be
/// in `1..=MAX_HEIGHT`; debug builds assert this. `prefix` contains the already
/// selected high bits of this node's subtree and `start` is a global key within
/// that subtree's coverage.
unsafe fn next_in_node(
    node: &kradix::Node,
    start: usize,
    prefix: usize,
    counter: &TraversalCounter<'_>,
) -> Option<(usize, *mut ())> {
    debug_assert!((1..=MAX_HEIGHT).contains(&node.height()));
    if node.is_empty() {
        return None;
    }
    let shift = (node.height() - 1) * RADIX_BITS;
    let slots = if node.height() == MAX_HEIGHT {
        // The top level is partial whenever key width is not a multiple of
        // RADIX_BITS. Never construct an overflowing subtree end.
        1usize << (usize::BITS - shift)
    } else {
        FANOUT
    };
    let start_slot = (start >> shift) & (FANOUT - 1);
    if start_slot >= slots {
        return None;
    }
    for slot in start_slot..slots {
        counter.inspect_slot();
        // SAFETY: writer exclusion retains this node and its published slots.
        let entry = node.slots()[slot].load(Ordering::Acquire);
        if entry.is_null() {
            continue;
        }
        let slot_prefix = prefix | (slot << shift);
        if node.height() == 1 {
            // Tagged entries (values, reservations) never surface on the
            // owner search (Linux `xas_find` shape: searches skip tagged).
            if node::is_tagged(entry) {
                continue;
            }
            if slot_prefix >= start {
                return Some((slot_prefix, entry));
            }
            continue;
        }
        let child_start = if slot == start_slot {
            start
        } else {
            slot_prefix
        };
        let child = entry.cast::<kradix::Node>();
        // SAFETY: writer exclusion retains this published child subtree.
        let child = unsafe { &*child };
        // SAFETY: the child and all descendants are retained by writer exclusion.
        if let Some(found) = unsafe { next_in_node(child, child_start, slot_prefix, counter) } {
            return Some(found);
        }
    }
    None
}

impl<T: Send + Sync> XArray<Arc<T>> {
    /// Removes a quiescent synthetic fixture without pruning shared radix nodes.
    ///
    /// This test-only entrance is not an RCU retirement test. Nodes stay in the
    /// tree until reuse or container destruction, allowing unrelated-key readers.
    ///
    /// # Safety
    /// Exclude all readers and competing writers of this key, including readers
    /// retaining a borrowed payload after lookup. Owned Arc results may survive.
    /// Call only from allocator-capable task context, never IRQ/NMI/BH.
    #[cfg(any(unittest, test))]
    pub unsafe fn take_quiescent_fixture(&self, index: usize) -> Option<Arc<T>> {
        let _guard = self.writers.lock();
        // SAFETY: writer exclusion retains every traversed node.
        let mut cursor = unsafe { Cursor::walk(&self.root, index) };
        // Absent root, too-short root and path gaps all mean "no entry",
        // exactly as the pre-cursor walk returned None for those shapes.
        let slot = cursor.leaf_slot()?;
        let present = slot.load(Ordering::Acquire);
        if present.is_null() || node::is_tagged(present) {
            return None;
        }
        // SAFETY: cursor ends Leaf and the slot is occupied (checked above).
        let owner = unsafe { cursor.remove() }.cast::<T>();
        // The fixture retains the path skeleton (no detach), but the
        // freed slot restores its free bit: refresh the spine.
        // SAFETY: writer lock held; path nodes are live.
        unsafe { refresh_spine(&cursor) };
        #[cfg(any(test, unittest))]
        // SAFETY: writer lock held; tree consistent at this point.
        unsafe {
            self.check_marks_tree()
        };
        // SAFETY: the slot transfers exactly one Arc owner; the caller
        // excluded borrowed readers of this fixture. No nodes detach.
        Some(unsafe { Arc::from_raw(owner) })
    }

    /// Acquires an independent owner under writer exclusion, without an RCU scope.
    ///
    /// Intended for control paths and early boot after local lock primitives are
    /// initialized. No allocation or caller callback occurs under the lock, and
    /// the returned owner may outlive the array. The caller is responsible for
    /// its eventual destruction context.
    ///
    /// Do not call from IRQ, NMI or serving-softirq context: the interrupted
    /// code may hold this same preemption-disabling writer lock. Interrupt
    /// readers must use [`Self::get_owned`] with a real RCU scope instead.
    /// Releasing the guard may run the normal preemption checkpoint; this is
    /// not a no-schedule primitive. No initialized RCU service is required.
    pub fn get_owned_locked(&self, index: usize) -> Option<Arc<T>> {
        let _guard = self.writers.lock();
        // SAFETY: writer exclusion prevents detaching any traversed node or
        // payload, and the shared array borrow excludes container destruction.
        let raw = unsafe { self.lookup(index) };
        if raw.is_null() || node::is_tagged(raw) {
            return None;
        }
        let raw = raw.cast::<T>();
        if raw.is_null() {
            return None;
        }
        // SAFETY: the stored strong owner cannot be withdrawn under this lock;
        // raw is the original Arc allocation pointer, not a payload reborrow.
        unsafe { Arc::increment_strong_count(raw) };
        // SAFETY: consume only the newly acquired reference. The returned owner
        // is constructed before writer exclusion ends and is dropped by its caller.
        Some(unsafe { Arc::from_raw(raw) })
    }

    /// Returns the least occupied key greater than or equal to `start`.
    ///
    /// The search is inclusive and sparse. Recursion depth is bounded by the
    /// immutable radix height; total work depends on the nodes and slots
    /// visited, not on the numeric key range. It scans published slot pointers
    /// but never loops over numeric keys. The returned owner is an independent strong reference acquired
    /// under writer exclusion and may outlive both the array and the lookup.
    ///
    /// Weak consistency applies between calls: an entry inserted behind the
    /// cursor may be missed, and a returned entry may be removed immediately
    /// afterwards. `usize::MAX` is a valid inclusive bound and terminal key;
    /// callers advance with `checked_add(1)` rather than wraparound.
    ///
    /// Call from task/control context only, never from IRQ, NMI, serving
    /// softirq, a BH-disabled task, or an active RCU read scope. It does not
    /// allocate or wait for a sleeping lock, but acquiring the writer lock and
    /// releasing its guard can run the normal preemption checkpoint; this is
    /// not a no-schedule primitive. Do not recursively acquire this array's
    /// writer lock. Other subsystem locks follow their own protocols.
    pub fn get_next_owned_locked(&self, start: usize) -> Option<(usize, Arc<T>)> {
        let _guard = self.writers.lock();
        let raw = self.root.load(Ordering::Acquire);
        if raw.is_null() {
            return None;
        }
        // SAFETY: writer exclusion retains the live root.
        let root = unsafe { &*raw };
        if !root.covers(start) {
            return None;
        }
        let counter = TraversalCounter {
            #[cfg(test)]
            value: Some(&self.next_slot_inspections),
            #[cfg(not(test))]
            _marker: PhantomData,
        };
        // SAFETY: writer exclusion retains every traversed node and payload.
        let (key, owner) = unsafe { next_in_node(root, start, 0, &counter) }?;
        let owner = owner.cast::<T>();
        // SAFETY: the stored Arc owner cannot be withdrawn under writer
        // exclusion; consume only the newly acquired reference.
        unsafe { Arc::increment_strong_count(owner) };
        // SAFETY: the increment above establishes one reference for `from_raw`;
        // writer exclusion prevents withdrawal while it is consumed.
        let owner = unsafe { Arc::from_raw(owner) };
        Some((key, owner))
    }

    /// Number of slot pointers inspected by the test-only sparse counter.
    #[cfg(test)]
    pub(crate) fn next_slot_inspections(&self) -> usize {
        self.next_slot_inspections.load(Ordering::Relaxed)
    }

    /// Acquires an independent strong reference while the stored owner is protected.
    ///
    /// Unlike a borrowed entry, this owner may outlive the scope and array:
    ///
    /// ```no_run
    /// let array = kxarray::XArray::<std::sync::Arc<usize>>::new();
    /// let retained = krcu::with_read(|scope| array.get_owned(scope, 0));
    /// drop(array);
    /// drop(retained);
    /// ```
    pub fn get_owned(&self, _scope: &ReadScope<'_>, index: usize) -> Option<Arc<T>> {
        // SAFETY: the caller's read scope protects nodes and the stored Arc owner.
        let raw = unsafe { self.lookup(index) };
        if raw.is_null() || node::is_tagged(raw) {
            return None;
        }
        let raw = raw.cast::<T>();
        if raw.is_null() {
            return None;
        }
        // SAFETY: the read scope and array borrow protect the stored strong
        // owner; raw retains the original allocation's provenance.
        unsafe { Arc::increment_strong_count(raw) };
        // SAFETY: consumes only the newly acquired strong reference, not the
        // array's owner; this pointer comes from Arc::into_raw in the carrier.
        Some(unsafe { Arc::from_raw(raw) })
    }
}

impl<P: EntryOwner> Drop for XArray<P> {
    fn drop(&mut self) {
        let root = *self.root.get_mut();
        if !root.is_null() {
            // SAFETY: exclusive destruction excludes all operations/borrows;
            // downward ownership has no sharing or cycles between nodes.
            unsafe { destroy_tree::<P>(root) };
        }
    }
}

/// # Safety
/// Owns the complete downward graph; no reader or other owner may access its
/// nodes or borrow its stored payloads. Each slot transfers exactly one owner;
/// value entries carry no owner and die with the slot (Linux `xa_destroy`,
/// which frees nodes and ignores `xa_is_value` bits).
unsafe fn destroy_tree<P: EntryOwner>(raw: *mut kradix::Node) {
    // SAFETY: the layout assertion in `node.rs` makes this header address the
    // whole allocation, and exclusive graph ownership may reclaim it.
    let node = unsafe { KBox::from_raw(raw.cast::<Node>()) };
    for slot in node.slots() {
        let entry = slot.load(Ordering::Relaxed);
        if entry.is_null() {
            continue;
        }
        if node.height() == 1 {
            if node::is_tagged(entry) {
                continue;
            }
            // SAFETY: this leaf retained one owner of P and all its borrows ended.
            unsafe { P::drop_raw(entry) };
        } else {
            debug_assert!(
                !node::is_tagged(entry),
                "tagged entries live only at leaf level"
            );
            // SAFETY: this slot uniquely owns its lower, acyclic subtree.
            unsafe { destroy_tree::<P>(entry.cast()) };
        }
    }
}

unittest::path_mod_test!(tests, "../ut-tests/insert.rs");
unittest::path_mod_test!(tests_remove, "../ut-tests/remove.rs");
unittest::path_mod_test!(tests_marks_t1, "../ut-tests/marks_t1.rs");
unittest::path_mod_test!(tests_tier_seam, "../ut-tests/tier_seam.rs");
unittest::path_mod_test!(tests_marks_r5, "../ut-tests/marks_r5.rs");
unittest::path_mod_test!(tests_value_t2, "../ut-tests/value_t2.rs");
unittest::path_mod_test!(tests_alloc_t3, "../ut-tests/alloc_t3.rs");
unittest::path_mod_test!(tests_usermark_t3, "../ut-tests/usermark_t3.rs");

#[cfg(test)]
#[path = "../tests/host/storage.rs"]
mod tests_storage;

#[cfg(test)]
#[path = "../tests/host/marks_t1.rs"]
mod tests_marks_t1;

// Host-lane negative-control pins (expected-panic auditor traps). Named
// away from the cfg(unittest) mirrors so both mounts coexist.
#[cfg(test)]
#[path = "../tests/host/alloc_t3.rs"]
mod tests_alloc_t3_negctl;

#[cfg(test)]
#[path = "../tests/host/usermark_t3.rs"]
mod tests_usermark_t3_negctl;

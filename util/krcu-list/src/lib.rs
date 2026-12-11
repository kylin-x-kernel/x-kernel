// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Forward traversal concurrent with serialized insertion and removal.
//!
//! Prepare an [`Entry`] outside writer exclusion, append it with
//! [`RcuList::push_back`], and iterate using an existing [`krcu::ReadScope`].
//! [`RcuList::remove_first`] withdraws one entry without waiting for readers;
//! its embedded callback releases it after a grace period. An iterator is not a
//! snapshot: concurrent additions/removals may or may not be observed.
//! [`RcuList::with_prepared_take`] instead prepares a task-bound removal: unlink
//! under consumer exclusion, wait after unlocking, then recover the owned value.
//!
//! Mutation originates in task context. Readers may use task scopes or already
//! watched interrupt/NMI scopes. Removal requires a ready RCU service and a
//! payload destructor valid in its nonblocking callback context for asynchronous
//! removal. Prepared take returns ownership without callback-side destruction. `Send + Sync`
//! alone does not establish that destructor contract.
//!
//! Store `Arc<Action>` when a consumer must retain an action independently of
//! list membership. Removing it does not synchronously stop its execution.
//! List destruction releases still-linked entries in the dropping context;
//! previously removed entries remain owned by their independent callbacks.
//!
//! ```no_run
//! let actions = krcu_list::RcuList::new();
//! let entry = krcu_list::Entry::new(7_usize).unwrap();
//! // SAFETY: initialized task context, no reentrant writer operation.
//! unsafe { actions.push_back(entry) };
//! krcu::with_read(|scope| {
//!     for action in actions.iter(scope) {
//!         assert_eq!(*action, 7);
//!     }
//! });
//! // SAFETY: sleepable watched task outside scopes/locks; primitive payload
//! // and the kernel allocator can be released without sleeping or unwinding.
//! let removed = unsafe { actions.remove_first(|action| *action == 7) };
//! assert_eq!(removed, Ok(true));
//! ```

#![no_std]

extern crate alloc;

use core::{marker::PhantomData, ptr::NonNull};

use kalloc_types::KBox;
use kerrno::KResult;
use klist::{Protection, Published, RcuIter, RcuLink, Unlinked};
use krcu::ReadScope;
use kspin::SpinNoPreempt;

mod node;
use node::Node;
mod take;
pub use take::{PreparedListTake, RetiredListEntry};

/// A uniquely owned, unpublished entry. Preparation allocates once.
///
/// The allocation contains the payload, forward link and retirement callback.
/// Dropping an unused entry releases it immediately in the dropping context.
/// Publication consumes this handle; it cannot be inserted twice.
///
/// ```compile_fail,E0382
/// let list = krcu_list::RcuList::new();
/// let entry = krcu_list::Entry::new(1_usize).unwrap();
/// // SAFETY: assume initialized non-reentrant task context.
/// unsafe { list.push_back(entry) };
/// // SAFETY: context cannot restore the consumed ownership.
/// unsafe { list.push_back(entry) };
/// ```
pub struct Entry<T: Send + Sync + 'static>(KBox<Node<T>>);

impl<T: Send + Sync + 'static> Entry<T> {
    /// Mutably accesses the unpublished, uniquely owned payload. Publication
    /// consumes this entry before any reader can observe it.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.0.value
    }

    /// Prepares unpublished storage with KERNEL permissions before writer locking.
    ///
    /// Requires the sleepable, reclaim-safe context of [`KBox::new`]. Failure
    /// drops the payload in the caller's context without publishing an entry.
    pub fn new(value: T) -> KResult<Self> {
        Self::new_with_flags(value, kalloc_types::AllocFlags::KERNEL)
    }

    /// Prepares unpublished storage without entering reclaim.
    ///
    /// The allocator and payload context constraints of [`KBox::new_nowait`]
    /// apply. NOWAIT does not promise reserve access, NMI safety or bounded latency.
    pub fn new_nowait(value: T) -> KResult<Self> {
        Self::new_with_flags(value, kalloc_types::AllocFlags::NOWAIT)
    }

    /// Prepares an entry with caller-selected allocation permissions.
    ///
    /// Follows [`KBox::new_with_flags`]: unknown flags return InvalidInput,
    /// allocation failure returns NoMemory, and either error drops the payload.
    /// Permissions apply only to this owner, not payload construction/destruction.
    pub fn new_with_flags(value: T, flags: kalloc_types::AllocFlags) -> KResult<Self> {
        KBox::new_with_flags(Node::new(value), flags).map(Self)
    }
}

struct Writers<T: Send + Sync + 'static> {
    tail: Option<NonNull<Node<T>>>,
}

// SAFETY: only the list's writer guard accesses tail. It points into an owned
// allocation whose T is transferable and shareable, not into CPU-local storage.
unsafe impl<T: Send + Sync + 'static> Send for Writers<T> {}

/// An ordered collection whose readers never acquire the writer lock.
///
/// Each published entry owns one allocation. No mutable payload or detached
/// ownership is exposed while readers may still borrow it.
pub struct RcuList<T: Send + Sync + 'static> {
    /// The published chain's head slot: a base link that lives in the list struct
    /// instead of in a node. Nothing stores its address, so the list may be moved
    /// while empty or non-empty without invalidating a reader.
    head: RcuLink<Node<T>>,
    writers: SpinNoPreempt<Writers<T>>,
    ownership: PhantomData<KBox<Node<T>>>,
}

impl<T: Send + Sync + 'static> RcuList<T> {
    /// Creates an empty list without allocation or a running RCU service.
    pub const fn new() -> Self {
        Self {
            head: RcuLink::new(),
            writers: SpinNoPreempt::new(Writers { tail: None }),
            ownership: PhantomData,
        }
    }

    /// Appends a prepared entry without allocating or waiting for a grace period.
    ///
    /// No service is required until removal; boot-time construction is allowed
    /// once the task/preemption facilities needed by the writer lock are ready.
    ///
    /// # Safety
    /// Call from task context, never IRQ, softirq or NMI. Do not reenter the same
    /// list's writer operations. Publication does not certify a later destructor
    /// context: removal must independently meet its callback contract.
    pub unsafe fn push_back(&self, entry: Entry<T>) {
        let mut writers = self.writers.lock();
        let raw = KBox::into_raw(entry.0);
        let tail_slot = match writers.tail {
            // SAFETY: writer exclusion keeps the recorded tail a live node of this
            // chain, so its own link field is a slot of this chain.
            Some(tail) => unsafe { &tail.as_ref().link },
            None => &self.head,
        };
        // SAFETY: this guard is the chain's writer exclusion; the node is fully
        // initialized (entry preparation built it outside the lock), is owned solely
        // by the transferred handle, and is published nowhere.
        unsafe { tail_slot.publish_node(raw) };
        // SAFETY: `Box`-style `into_raw` output is non-null.
        writers.tail = Some(unsafe { NonNull::new_unchecked(raw) });
    }

    /// Borrows a forward iterator for at most the list and read scope lifetimes.
    ///
    /// Reads allocate nothing and do not clone payload owners.
    ///
    /// ```compile_fail
    /// fn escape(list: &krcu_list::RcuList<usize>) -> &usize {
    ///     krcu::with_read(|scope| list.iter(scope).next().unwrap())
    /// }
    /// ```
    ///
    /// The list cannot be destroyed while a borrowed item remains in use:
    ///
    /// ```compile_fail,E0505
    /// let list = krcu_list::RcuList::<usize>::new();
    /// krcu::with_read(|scope| {
    ///     let item = list.iter(scope).next();
    ///     drop(list);
    ///     assert!(item.is_none());
    /// });
    /// ```
    pub fn iter<'a>(&'a self, _scope: &'a ReadScope<'_>) -> Iter<'a, T> {
        // SAFETY: the borrow of `scope` is what certifies the window: RCU defers
        // releasing any node a walk can still reach until that scope ends. The list
        // borrow ties the same window to the chain's storage.
        let window = unsafe { Protection::new() };
        Iter {
            inner: self.head.walk_with(window),
        }
    }

    /// Host-fixture traversal without a read scope: the caller must instead retain
    /// every reachable allocation for the returned borrow's lifetime.
    #[cfg(test)]
    pub(crate) fn fixture_view<'a>(&'a self) -> Iter<'a, T> {
        // SAFETY: every fixture that calls this keeps the whole chain allocated
        // until its borrow ends; there is no grace period on the host lane.
        let window = unsafe { Protection::new() };
        Iter {
            inner: self.head.walk_with(window),
        }
    }

    /// Withdraws the first matching entry and schedules its deferred destruction.
    ///
    /// Returns false for no match. Success means unlinked, not reclaimed or no
    /// longer executing. The predicate runs under the list's writer lock.
    /// Sleepable watched task context outside read scopes and atomic exclusion
    /// is checked before mutation. A sleepable consumer management mutex may
    /// serialize the surrounding transaction.
    ///
    /// # Errors
    /// RCU admission errors are returned before invoking the predicate or changing
    /// the list. An impossible post-withdrawal rejection retains storage and
    /// diagnoses the violated service/context invariant, never frees it early.
    ///
    /// # Panics
    /// Panics if submission is rejected after successful admission and unlink,
    /// indicating a violated permanent-service or execution-context invariant.
    ///
    /// # Safety
    /// Hold no scheduler/RCU bookkeeping lock. The predicate must not block,
    /// allocate, reenter this list's writers, or leave execution context changed.
    /// The removed T and its entire release chain
    /// must be nonblocking, nonunwinding and safe in RCU callback context.
    pub unsafe fn remove_first(&self, mut predicate_fn: impl FnMut(&T) -> bool) -> KResult<bool> {
        krcu::preflight_callback_submission()?;
        // SAFETY: this task holds the writer guard for the whole scan, and no node
        // this list has linked is freed while it is held.
        let window = unsafe { Protection::new() };
        let Some(raw) = self.withdraw(&mut predicate_fn, window) else {
            return Ok(false);
        };
        // SAFETY: withdrawal transferred this allocation's sole retirement right;
        // preflight succeeded and the writer lock is released. The caller certifies
        // the callback-safe release chain and predicate context.
        // A rejection retains the node, so it is never reported as reclaimable.
        assert!(
            // SAFETY: the token came from this list's own detach.
            unsafe { Node::<T>::retire(raw) },
            "admitted RCU list retirement was rejected"
        );
        Ok(true)
    }

    // Acquire this list's exclusion here, so callers cannot supply a guard for
    // another list. The returned retirement right never retains the guard.
    fn withdraw<'w>(
        &self,
        predicate_fn: &mut impl FnMut(&T) -> bool,
        window: Protection<'w>,
    ) -> Option<Unlinked<'w, Node<T>>> {
        let mut writers = self.writers.lock();
        let mut previous: Option<NonNull<Node<T>>> = None;
        let mut slot = &self.head;
        while let Some(node) = slot.first(window) {
            if predicate_fn(&node.value) {
                // SAFETY: the same writer guard excludes every other publisher and
                // detacher of this slot.
                // The slot reached the node just matched under this same exclusion, so
                // the detach cannot report it empty; were it ever to do so, nothing was
                // taken from the chain and reporting no match is the safe answer.
                let detached = unsafe { slot.detach(window) }?;
                // The base leaves the detached node's own forward edge intact, so an
                // older walk continues through it, even after its successor is removed.
                if writers
                    .tail
                    .is_some_and(|tail| tail.as_ptr() as *const Node<T> == node)
                {
                    writers.tail = previous;
                }
                return Some(detached);
            }
            // SAFETY: the writer guard prevents unlinking this currently linked node,
            // so its address is stable and non-null for the tail bookkeeping.
            previous = NonNull::new(node as *const Node<T> as *mut Node<T>);
            slot = &node.link;
        }
        None
    }
}

impl<T: Send + Sync + 'static> Default for RcuList<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + Sync + 'static> Drop for RcuList<T> {
    fn drop(&mut self) {
        let Self {
            head,
            writers,
            ownership: _,
        } = self;
        // SAFETY: the exclusive `&mut self` excludes outstanding iterator borrows and
        // writers, so every linked node stays allocated for this window.
        let window = unsafe { Protection::new() };
        // SAFETY: exclusive destruction, so this is the chain's writer exclusion and
        // the detached node is not reachable through any other owner.
        while let Some(detached) = unsafe { head.detach(window) } {
            // SAFETY: exclusive destruction, and this node was never submitted to
            // RCU, so this handle is its only owner. The detached node's stale
            // forward link is never followed: the remainder stays reachable from the
            // head slot.
            drop(unsafe { KBox::from_raw(detached.into_raw().cast_mut()) });
        }
        writers.get_mut().tail = None;
    }
}

/// Forward iterator tied to a list and a protected scope; not transferable.
pub struct Iter<'a, T: Send + Sync + 'static> {
    inner: RcuIter<'a, Node<T>>,
}

impl<'a, T: Send + Sync + 'static> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        // The base cursor already did the acquire load and the link-to-node
        // recovery: this step only projects the payload out of the reached node.
        // Unlink preserves the forward edge, and retirement cannot free any
        // reachable node until the certifying scope ends.
        self.inner.next().map(|node| &node.value)
    }
}

#[cfg(test)]
#[path = "../tests/host/list.rs"]
mod tests;

unittest::path_mod_test!(tests_kernel, "../ut-tests/lifecycle.rs");

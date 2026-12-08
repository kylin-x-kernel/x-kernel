// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! User and pin lifetime capabilities for process address spaces.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use khal::paging::MappingFlags;
use ksync::Mutex;
use memaddr::VirtAddr;

use crate::{InvalidateHandle, MmSpace, MsyncPolicy, PageFaultOutcome};

pub(crate) struct MmUserLifetime {
    state: AtomicUsize,
}

impl MmUserLifetime {
    const TORN_DOWN: usize = 1usize << (usize::BITS as usize - 1);
    const USER_MASK: usize = !Self::TORN_DOWN;

    pub(crate) fn new() -> Self {
        Self {
            state: AtomicUsize::new(0),
        }
    }

    fn acquire_user(&self) -> bool {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                if state & Self::TORN_DOWN != 0 || state == Self::USER_MASK {
                    None
                } else {
                    Some(state + 1)
                }
            })
            .is_ok()
    }

    fn release_user(&self) -> bool {
        let old = self
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |users| {
                let count = users & Self::USER_MASK;
                debug_assert!(count > 0, "mm user count underflow");
                if count == 0 {
                    None
                } else if count == 1 {
                    Some(Self::TORN_DOWN)
                } else {
                    Some((users & Self::TORN_DOWN) | (count - 1))
                }
            })
            .expect("mm user release must have a live user");

        old & Self::USER_MASK == 1
    }

    fn is_user_alive(&self) -> bool {
        self.state.load(Ordering::Acquire) & Self::TORN_DOWN == 0
    }
}

/// Active user capability for a process address space.
///
/// This is the X-Kernel counterpart of Linux `mm_users`: process runtimes that
/// actively use the user mappings hold an `MmUserHandle`. Ordinary
/// `Arc<Mutex<MmSpace>>` observers do not keep mappings alive.
///
/// Dropping the last handle synchronously clears the address space's user
/// mappings. Callers must only release this capability from sleepable task
/// context, without holding spinlocks or running with IRQs/preemption disabled.
/// Releasing or dropping the last user must also not happen while the current
/// task already holds this handle's `MmSpace` mutex, because final release
/// synchronously locks the same mutex to tear mappings down.
#[doc(hidden)]
pub struct MmUserHandle {
    address_space: Arc<Mutex<MmSpace>>,
    lifetime: Option<Arc<MmUserLifetime>>,
}

impl MmUserHandle {
    pub(crate) fn acquire(address_space: Arc<Mutex<MmSpace>>) -> Option<Self> {
        let lifetime = address_space.lock().user_lifetime().clone();
        if !lifetime.acquire_user() {
            return None;
        }

        Some(Self {
            address_space,
            lifetime: Some(lifetime),
        })
    }

    /// Returns the virtual address space guarded by this active user.
    pub fn address_space(&self) -> &Arc<Mutex<MmSpace>> {
        &self.address_space
    }

    /// Synchronizes shared file mappings while retaining this active MM user.
    ///
    /// Requires sleepable task context without the MM mutex or provider locks.
    /// Persistence runs without MM serialization; later mappings are looked up
    /// afresh after each wait. Returns range, hole or filesystem errors.
    pub fn msync_range(
        &self,
        start: VirtAddr,
        size: usize,
        policy: MsyncPolicy,
    ) -> kerrno::KResult {
        MmSpace::msync_range(&self.address_space, start, size, policy)
    }

    /// Resolves a task-context fault, waiting for admission outside MM serialization.
    ///
    /// The active user retains this MM throughout waits. Each Retry retains only
    /// the current backing runtime, releases the MM mutex and waits on its
    /// resources. The next attempt looks up the VMA and checks access anew.
    /// Admission waits do not constitute failed materialization attempts.
    ///
    /// Requires sleepable task context with IRQs/preemption enabled, without an
    /// MM mutex, a non-sleepable lock or locks needed by the backing provider.
    /// Exception handlers must use the non-waiting raw MM fault entry instead.
    pub fn resolve_page_fault(&self, address: VirtAddr, flags: MappingFlags) -> PageFaultOutcome {
        // Direct-reclaim throttle: a task over its memcg `memory.high` reclaims
        // before faulting, billed as a Memory stall by the installed provider.
        // Runs outside MM serialization; inert (one Acquire load) when no
        // provider is installed, so a kernel without PSI pays no reclaim cost.
        crate::direct_reclaim::throttle();
        loop {
            let (outcome, retry) = {
                let mut mm = self.address_space.lock();
                let outcome = mm.handle_page_fault(address, flags);
                let retry = (outcome == PageFaultOutcome::Retry)
                    .then(|| mm.fault_retry_runtime(address))
                    .flatten();
                (outcome, retry)
            };
            if outcome != PageFaultOutcome::Retry {
                return outcome;
            }
            let Some((runtime, page_index)) = retry else {
                return PageFaultOutcome::NoProgress;
            };
            // Admission retries wait on the backing's resources outside MM
            // serialization. For file-backed runtimes this is the page-cache
            // read-in/write wait, an I/O stall; bill it for PSI. The guard is
            // inert when PSI is disabled and idempotent with the folio wait the
            // backing performs, so the population is not double-counted. The
            // direct-reclaim Memory stall is taken by the entry throttle
            // (`crate::direct_reclaim`), not here: this admission wait is purely
            // I/O on page-cache resources.
            let _stall = ktask::stall_guard(ktask::StallResource::Io);
            if let Err(error) = runtime.wait_for_fault(page_index) {
                // A killable admission wait interrupted by a pending fatal signal
                // is Linux `VM_FAULT_RETRY` with `fatal_signal_pending`, not a
                // materialization failure. Report Interrupted (retryable) so the
                // user-return tail delivers the fatal signal cleanly instead of a
                // spurious SIGSEGV ahead of the SIGKILL (G62 class in the
                // admission-wait path). Other errors are genuine failures.
                if matches!(
                    kerrno::KErrorKind::try_from(error.canonicalize()),
                    Ok(kerrno::KErrorKind::Interrupted | kerrno::KErrorKind::IoWaitInterrupted)
                ) {
                    return PageFaultOutcome::Interrupted;
                }
                warn!("Failed to wait for fault admission at {address:?}: {error}");
                return PageFaultOutcome::Failed;
            }
        }
    }

    /// Returns the immutable address-space identity.
    pub fn mm_id(&self) -> u64 {
        self.address_space.lock().mm_id()
    }

    /// Creates another active user if the address space has not been torn down.
    ///
    /// Acquisition only increments atomic reference counts: it does not allocate
    /// or take the MM mutex, and may run under a short spinlock. The returned
    /// handle must outlive that critical section and be released in sleepable
    /// task context, following the drop contract of [`MmUserHandle`].
    pub fn clone_user_unless_zero(&self) -> Option<Self> {
        let lifetime = self.lifetime.as_ref()?;
        if !lifetime.acquire_user() {
            return None;
        }

        Some(Self {
            address_space: self.address_space.clone(),
            lifetime: Some(lifetime.clone()),
        })
    }

    /// Creates an object pin that does not keep user mappings alive.
    pub fn pin(&self) -> MmPin {
        MmPin {
            address_space: self.address_space.clone(),
            lifetime: self
                .lifetime
                .as_ref()
                .expect("live mm user must carry lifetime state")
                .clone(),
        }
    }

    /// Releases this user and clears mappings if it was the last active user.
    ///
    /// This may take the `MmSpace` mutex and run VMA/backend teardown. It must
    /// not be called while holding a spinlock or from IRQ/preempt-disabled
    /// context, or while the current task already holds this handle's
    /// `MmSpace` mutex.
    pub fn release_and_clear_if_last(mut self) -> bool {
        let Some(lifetime) = self.lifetime.take() else {
            return false;
        };
        if !lifetime.release_user() {
            return false;
        }

        self.address_space.assert_not_owned_by_current(
            "MmUserHandle final release would relock the current task's MmSpace mutex",
        );
        self.address_space.lock().clear();
        true
    }
}

impl Drop for MmUserHandle {
    fn drop(&mut self) {
        let Some(lifetime) = self.lifetime.take() else {
            return;
        };
        if lifetime.release_user() {
            self.address_space.assert_not_owned_by_current(
                "MmUserHandle drop would relock the current task's MmSpace mutex",
            );
            self.address_space.lock().clear();
        }
    }
}

/// Object pin for an address space whose user mappings may already be torn down.
///
/// This reserves the Linux `mm_count` role for observers that need stable mm
/// identity without extending the lifetime of user mappings.
/// Cloning only increments reference counts, without allocation or MM locking;
/// it never acquires an active user. Final release can destroy the page table
/// and must occur outside spinlocks in sleepable context after CPU use has ended.
#[derive(Clone)]
#[doc(hidden)]
pub struct MmPin {
    address_space: Arc<Mutex<MmSpace>>,
    lifetime: Arc<MmUserLifetime>,
}

impl MmPin {
    /// Attempts to upgrade this object pin into an active user.
    pub fn try_upgrade_user(&self) -> Option<MmUserHandle> {
        if !self.lifetime.acquire_user() {
            return None;
        }

        Some(MmUserHandle {
            address_space: self.address_space.clone(),
            lifetime: Some(self.lifetime.clone()),
        })
    }

    /// Returns whether active users may still be acquired.
    pub fn is_user_alive(&self) -> bool {
        self.lifetime.is_user_alive()
    }

    /// Returns the pinned address-space object.
    pub fn address_space(&self) -> &Arc<Mutex<MmSpace>> {
        &self.address_space
    }
}

/// Observer capability for an address-space object.
///
/// This keeps the `MmSpace` object observable for mapping invalidation and
/// runtime callbacks, but it does not keep user mappings alive.
#[derive(Clone)]
pub struct MmObserver {
    address_space: Arc<Mutex<MmSpace>>,
}

impl MmObserver {
    /// Creates an observer from a known live or pinned address-space owner.
    pub fn new(address_space: &Arc<Mutex<MmSpace>>) -> Self {
        Self {
            address_space: address_space.clone(),
        }
    }

    /// Creates an invalidation handle for this observer.
    ///
    /// This takes the observed `MmSpace` mutex. Callers must not invoke it
    /// while already holding that same lock; paths that already hold the
    /// address-space lock should create the handle from the locked owner
    /// instead.
    pub fn invalidate_handle(&self) -> InvalidateHandle {
        self.address_space
            .lock()
            .invalidate_handle(&self.address_space)
    }
}

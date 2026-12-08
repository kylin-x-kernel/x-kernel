// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Direct-reclaim throttle hook for the sleepable fault path.
//!
//! `memspace` owns the *hook point*; the pressure/reclaim layer (`kpsi`)
//! installs the provider that decides whether and how much to reclaim. The
//! dependency is reversed on purpose: `memspace` must not depend on `kpsi`
//! (core MM would then pull in the pressure-accounting crate), so the provider
//! is a function pointer published once, mirroring `memacct`'s
//! current-memcg provider and `ktask`'s stall sink.
//!
//! With no provider installed (PSI disabled) [`throttle`] costs one `Acquire`
//! load and a branch on the fault path. The provider itself owns any stall
//! mark: it takes `ktask::stall_guard(Memory)` only when it actually performs
//! a direct-reclaim pass, so a fault that needs no reclaim is never billed.

use core::sync::atomic::{AtomicUsize, Ordering};

/// A direct-reclaim throttle run in sleepable task context before a fault.
///
/// The provider inspects the current task's memory cgroup and, when it is over
/// its `memory.high` threshold, performs a bounded reclaim pass. It must not
/// block indefinitely or allocate under a non-sleepable lock.
pub type DirectReclaimProvider = fn();

static PROVIDER: AtomicUsize = AtomicUsize::new(0);

/// Installs the direct-reclaim throttle provider.
///
/// Returns `true` on the first installation; later calls are ignored, so a
/// second PSI consumer cannot replace the throttle. Call from the reclaim
/// layer's init in task context, before the workload to be throttled.
pub fn install_provider(provider: DirectReclaimProvider) -> bool {
    PROVIDER
        .compare_exchange(0, provider as usize, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Runs the installed direct-reclaim throttle, if any.
///
/// Sleepable task context only, without the MM mutex or a non-sleepable lock:
/// the provider may take mapping locks to reclaim. Called at the entry of the
/// waiting fault path, before each fault attempt serializes on the MM mutex.
pub(crate) fn throttle() {
    let provider = PROVIDER.load(Ordering::Acquire);
    if provider == 0 {
        return;
    }
    // SAFETY: the only writer stores a valid `DirectReclaimProvider` function
    // pointer via `install_provider` and never replaces it; the `Acquire` load
    // above synchronizes with that `AcqRel` publication.
    let provider: DirectReclaimProvider = unsafe { core::mem::transmute(provider) };
    provider();
}

unittest::path_mod_test!(tests, "../ut-tests/direct_reclaim.rs");

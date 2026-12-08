// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `memory.high` direct-reclaim throttle installed into the fault path.
//!
//! This is the allocator-side Memory-stall producer: a task whose memory cgroup
//! is over its `memory.high` threshold reclaims *itself* before faulting, rather
//! than waiting for the background `kpsid` pass. The time it spends reclaiming
//! is billed as a Memory stall, which is what `lmkd` reads as memory pressure.
//!
//! `kpsi` owns the decision and the stall mark; the hook point lives in
//! `memspace` ([`memspace::direct_reclaim`]) and the actual eviction in
//! `pagecache`. The dependency is reversed (`kpsi -> memspace`, never the
//! reverse) so core MM does not depend on the pressure-accounting crate.
//!
//! # Scope and limits
//!
//! This is a minimal, bounded throttle, not Linux's full `mem_cgroup_handle_over_high`:
//! it reclaims a single bounded batch of clean page-cache folios and returns;
//! there is no sleep-based delay loop, no per-cgroup reclaim target negotiation
//! and no global-watermark direct reclaim here (the background pass covers
//! global watermarks). It never fabricates a stall: the guard is taken only when
//! a reclaim pass actually runs.

use crate::{account, memcg, reclaim};

/// Base page size used to convert a byte overage into a page target.
const PAGE_SIZE: u64 = 4096;

/// Upper bound on one direct-reclaim batch, in pages.
///
/// A faulting task reclaims at most this many folios per fault so the throttle
/// cannot stall a fault indefinitely; repeated faults repeat the bounded pass.
const MAX_RECLAIM_BATCH: u64 = 64;

/// Returns the bounded reclaim target (pages) when `usage` is over `high`.
///
/// `None` when `high` is unlimited or usage is at or below the threshold, so
/// the caller takes no stall mark and does no reclaim. The target is at least
/// one page whenever the threshold is crossed, capped at [`MAX_RECLAIM_BATCH`].
pub fn high_reclaim_target(usage_bytes: u64, high: Option<u64>) -> Option<u64> {
    let high = high?;
    let over = usage_bytes.checked_sub(high)?;
    if over == 0 {
        return None;
    }
    Some((over / PAGE_SIZE).clamp(1, MAX_RECLAIM_BATCH))
}

/// Installs the fault-path throttle into `memspace`.
///
/// Idempotent: `memspace` accepts only the first provider. Call from
/// [`crate::hooks::install`] in task context.
pub fn install() {
    memspace::direct_reclaim::install_provider(throttle);
}

/// Direct-reclaim throttle for the current task's memory cgroup.
///
/// Sleepable task context (the fault path). Fast-returns when the task has no
/// memcg, the cgroup is gone, `memory.high` is unlimited, or usage is within the
/// threshold. Only an actual over-threshold reclaim pass is billed as a Memory
/// stall; the guard ends on every return path.
fn throttle() {
    let id = memacct::current_memcg();
    if id.is_none() {
        return;
    }
    let Some(node) = memacct::get(id) else {
        return;
    };
    let Some(target) = high_reclaim_target(node.hierarchical_usage(), node.high()) else {
        return;
    };
    let _stall = ktask::stall_guard(ktask::StallResource::Memory);
    let start_ns = account::now_ns();
    let reclaimed = pagecache::reclaim::reclaim(target);
    // Bill the same span to the faulting task's memcg and its ancestors, so
    // cgroup-v2 memory.pressure reflects this cgroup's own reclaim stalls. The
    // global guard above bills the system-wide total through the scheduler sink.
    memcg::attribute(
        &node,
        account::StallKind::Some,
        account::now_ns().saturating_sub(start_ns),
    );
    reclaim::stats().scanned.fetch_add(
        reclaimed.saturating_add(1),
        core::sync::atomic::Ordering::Relaxed,
    );
}

unittest::path_mod_test!(tests, "../ut-tests/direct_reclaim.rs");

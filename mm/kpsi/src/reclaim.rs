// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Watermarks and a kswapd-like reclaim check.
//!
//! The actual page reclaim and free/total page counts come from a
//! [`ReclaimProvider`] that the memory-management integration installs (see
//! [`crate::provider`]); `kpsi` does not own page ownership or the page cache.
//! With [`StubReclaim`] (an empty machine) [`check`] is a no-op, so a kernel
//! without the provider cannot disturb the existing MM path.
//!
//! The watermark ratios follow zeroemu's approximation of Linux's
//! `/proc/zoneinfo` min/low/high. Stall time is *not* synthesized here: it is
//! sampled from real task stalls by the scheduler hooks and by the reclaim
//! guard in [`crate::provider`].

use core::sync::atomic::{AtomicU64, Ordering};

use klazy::Lazy;

/// Simplified (min, low, high) watermarks in pages, as zeroemu approximates.
///
/// Linux's are tighter, but there a large page cache stands in front of them.
pub fn watermarks(ram_pages: u64) -> (u64, u64, u64) {
    (ram_pages * 3 / 200, ram_pages / 40, ram_pages / 25)
}

/// The memory-management capabilities the reclaim check consumes.
///
/// The integration implements this over `memspace`/`pagecache`/`memacct`;
/// `kpsi` only calls it. All methods must be callable from task/worker context.
pub trait ReclaimProvider: Send + Sync {
    /// Total managed RAM in pages.
    fn ram_pages(&self) -> u64;
    /// Currently free pages.
    fn free_pages(&self) -> u64;
    /// Reclaims up to `target_pages`, returning the number actually reclaimed.
    fn reclaim(&self, target_pages: u64) -> u64;
}

/// Counters mirroring `pgscan_kswapd` and a `workingset_refault_file` stand-in.
pub struct ReclaimStats {
    /// Pages looked at by reclaim (plus one per pass, as zeroemu).
    pub scanned: AtomicU64,
    /// Times memory ran short below the low watermark.
    pub short: AtomicU64,
}

static STATS: Lazy<ReclaimStats> = Lazy::new(|| ReclaimStats {
    scanned: AtomicU64::new(0),
    short: AtomicU64::new(0),
});

/// The global reclaim counters.
pub fn stats() -> &'static ReclaimStats {
    &STATS
}

/// One kswapd-like pass: reclaim toward the high watermark and count shortage.
///
/// With [`StubReclaim`] (ram = 0) it returns immediately. Stall time is not
/// synthesized here: the provider's own reclaim guard samples the memory stall
/// this pass causes, so the reported pressure is measured rather than nominal.
pub fn check(provider: &dyn ReclaimProvider) {
    let ram = provider.ram_pages();
    if ram == 0 {
        return;
    }
    let (_min, low, high) = watermarks(ram);
    let free = provider.free_pages();
    if free >= high {
        return;
    }
    let reclaimed = provider.reclaim(high.saturating_sub(free));
    STATS
        .scanned
        .fetch_add(reclaimed.saturating_add(1), Ordering::Relaxed);
    if provider.free_pages() < low {
        STATS.short.fetch_add(1, Ordering::Relaxed);
    }
}

/// Current hierarchical memcg memory usage in bytes, from existing `memacct`.
pub fn memory_usage_bytes() -> u64 {
    memacct::root().hierarchical_usage()
}

/// A no-op provider used until the MM integration installs a real one.
pub struct StubReclaim;

impl ReclaimProvider for StubReclaim {
    fn ram_pages(&self) -> u64 {
        0
    }

    fn free_pages(&self) -> u64 {
        0
    }

    fn reclaim(&self, _target_pages: u64) -> u64 {
        0
    }
}
unittest::path_mod_test!(tests, "../ut-tests/reclaim.rs");

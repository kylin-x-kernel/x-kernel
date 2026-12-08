// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Live-object counters for byte-heap leak isolation (diagnostic).
//!
//! The long Android boot grows the kernel byte heap until OOM while page-cache
//! *data* stays small. These relaxed-atomic counters track the live population
//! of the page-cache metadata objects (folios, mapping indexes, reclaim
//! registrations) so a periodic snapshot can tell whether the growth is an
//! unbounded metadata population or per-operation churn that never frees.
//!
//! Counters are always compiled (two relaxed atomics per object lifecycle event,
//! no lock); the snapshot is only printed by a diagnostic consumer.

use core::sync::atomic::{AtomicI64, Ordering};

static FOLIO_LIVE: AtomicI64 = AtomicI64::new(0);
static MAPPING_LIVE: AtomicI64 = AtomicI64::new(0);

/// Records one folio allocation.
pub(crate) fn folio_alloc() {
    FOLIO_LIVE.fetch_add(1, Ordering::Relaxed);
}

/// Records one folio drop.
pub(crate) fn folio_drop() {
    FOLIO_LIVE.fetch_sub(1, Ordering::Relaxed);
}

/// Records one mapping-index construction.
pub(crate) fn mapping_alloc() {
    MAPPING_LIVE.fetch_add(1, Ordering::Relaxed);
}

/// Records one mapping-index destruction.
pub(crate) fn mapping_drop() {
    MAPPING_LIVE.fetch_sub(1, Ordering::Relaxed);
}

/// Live page-cache metadata population: (folios, mapping indexes, reclaim
/// registrations). A monotonically growing folio/mapping count with small data
/// residency indicates metadata that is never detached; a stable count with a
/// growing byte heap indicates per-operation churn elsewhere.
pub fn live_counts() -> (i64, i64, usize) {
    (
        FOLIO_LIVE.load(Ordering::Relaxed),
        MAPPING_LIVE.load(Ordering::Relaxed),
        crate::reclaim::registry_len(),
    )
}

/// Summed derived-index populations across live mappings:
/// (entries, dirty_marks, writeback_marks, towrite_marks).
pub fn index_totals() -> (usize, usize, usize, usize) {
    crate::reclaim::index_totals()
}

/// Dumps read-ownership parts alive longer than `min_age_ns` (leaked-token
/// candidates that keep a folio locked after its bio retired). Gated by
/// `xkernel.foliotrace=1`; a no-op when tracing is off.
pub fn dump_stale_read_parts(min_age_ns: u64) {
    crate::folio::read_parts::dump_stale_parts(min_age_ns);
}

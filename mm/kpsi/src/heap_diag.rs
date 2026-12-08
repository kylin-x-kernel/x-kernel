// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Periodic byte-heap metadata population snapshot (`xkernel.memtrace=1`).
//!
//! The long Android boot grows the kernel byte heap until OOM while page-cache
//! *data* stays small. This prints the live page-cache and VFS object populations
//! alongside the byte-heap usage so growth can be attributed to a growing metadata
//! population (never detached) versus per-operation churn elsewhere.
//!
//! Diagnostic-only: gated by the boot parameter, throttled to one snapshot per
//! 10s, read-only. Called from the kpsid sampling loop.

use core::sync::atomic::{AtomicU64, Ordering};

static LAST_NS: AtomicU64 = AtomicU64::new(0);

/// Whether the `xkernel.memtrace=1` boot parameter requests heap diagnostics.
fn enabled() -> bool {
    khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.memtrace=1")
}

/// Prints one throttled heap/population snapshot if diagnostics are enabled.
pub fn snapshot() {
    if !enabled() {
        return;
    }
    let now = ktime::realtime_and_monotonic().1.as_nanos_u64_saturating();
    let last = LAST_NS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 10_000_000_000 {
        return;
    }
    LAST_NS.store(now, Ordering::Relaxed);
    let (folios, mappings, regs) = pagecache::diag::live_counts();
    let (dentries, inodes, files) = kvfs::diag::live_counts();
    let views = kvfs::diag::live_views();
    let (entries, dirty, wb, tw) = pagecache::diag::index_totals();
    let alloc = kalloc::global_allocator();
    klogger::kprintln!(
        "[heapdiag] rustheap={}MiB pc_data={}MiB | folios={} mappings={} regs={} | dentries={} \
         inodes={} files={} views={} | idx={} dirty={} wb={} tw={}",
        alloc.usages().get(kalloc::UsageKind::RustHeap) >> 20,
        alloc.usages().get(kalloc::UsageKind::PageCache) >> 20,
        folios,
        mappings,
        regs,
        dentries,
        inodes,
        files,
        views,
        entries,
        dirty,
        wb,
        tw,
    );
}

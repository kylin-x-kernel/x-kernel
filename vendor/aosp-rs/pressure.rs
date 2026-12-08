// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PSI (Pressure Stall Information) and memory-reclaim scaffold for Android's
//! `lmkd` and `system_server` memory trimming.
//!
//! # Status
//!
//! Analysis/scaffold only. Not a workspace member, not compiled.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/pressure.rs` at
//! commit `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). zeroemu
//! implements a kswapd-like reclaim loop over the page cache and exposes
//! `/proc/pressure/memory` triggers (`some`/`full`) that lmkd polls to kill
//! the least important apps.
//!
//! # Target crate
//!
//! `mm/kpsi` (PSI accounting + triggers) plus reclaim in `memspace`/`memacct`.
//! The procfs adapter lives in `fs/filesystems/procfs`. PSI must not own page
//! ownership or cgroup membership; it consumes their accounting.
//!
//! # Contract highlights
//!
//! - `/proc/pressure/{memory,cpu,io}` report `some`/`full` stall percentages
//!   over 10s/60s/300s windows and a total stall time in microseconds.
//! - Triggers are registered by writing e.g. `some 150000 1000000` to
//!   `/proc/pressure/memory`; the fd becomes pollable when the stall exceeds
//!   the threshold within the window. lmkd uses this.
//! - X-Kernel already has `memacct`/memcg accounting; it lacks PSI stall
//!   tracking and a reclaim loop. This scaffold covers the PSI surface.
//! - Watermarks (min/low/high) drive the reclaim loop; zeroemu uses
//!   `ram*3/200`, `ram/40`, `ram/25` as a simplified approximation.
//!
//! # Implementation TODO
//!
//! - [ ] Per-task stall accounting (memory/cpu/io) at schedule/fault/reclaim points.
//! - [ ] PSI windows (10s/60s/300s) and `some`/`full` aggregation.
//! - [ ] `/proc/pressure/*` procfs files with trigger write + poll/epoll.
//! - [ ] memcg-aware reclaim loop (kswapd-like) over page cache.
//! - [ ] Watermark tuning and `workingset_refault_file` for lmkd.
//! - [ ] Integration with `memory.high`/`memory.max` and OOM policy.

use core::sync::atomic::{AtomicU64, Ordering};

/// PSI sampling interval (100 ms, as zeroemu).
pub const INTERVAL_MS: u64 = 100;

/// PSI trigger state for one resource (memory/cpu/io).
pub struct Pressure {
    /// Stall time (us) for `some` tasks stalled; triggers wake on this.
    pub some: AtomicU64,
    /// Stall time (us) for `full` (all tasks stalled).
    pub full: AtomicU64,
    /// Pages scanned by reclaim (`pgscan_kswapd` in vmstat).
    pub scanned: AtomicU64,
    /// Times memory ran short (`workingset_refault_file` stand-in for lmkd).
    pub short: AtomicU64,
}

impl Pressure {
    /// Record a stall sample. Production version aggregates into windows.
    pub fn record_some(&self, micros: u64) {
        self.some.fetch_add(micros, Ordering::Relaxed);
    }

    /// Record a full stall sample.
    pub fn record_full(&self, micros: u64) {
        self.full.fetch_add(micros, Ordering::Relaxed);
    }
}

/// Simplified watermarks (min, low, high) in pages, as zeroemu approximates.
/// Linux's are tighter, but there a large page cache stands in front of them.
pub fn watermarks(ram_pages: u64) -> (u64, u64, u64) {
    (ram_pages * 3 / 200, ram_pages / 40, ram_pages / 25)
}

/// PSI resource kinds exposed under `/proc/pressure`.
pub const RESOURCES: [&str; 3] = ["memory", "cpu", "io"];

/// PSI averaging windows in seconds.
pub const WINDOWS_S: [u64; 3] = [10, 60, 300];

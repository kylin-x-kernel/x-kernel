// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Lock-free sampling allocation-site profiler (diagnostic, `tracking` feature).
//!
//! Per-allocation backtrace tracking ([`crate::tracking]) holds a global IRQ-off
//! lock around a heap-allocating map insert, which stalls/deadlocks a live Android
//! boot (TLB-shootdown IPI vs the spinning CPU). This profiler instead samples
//! every N-th allocation in the dominant growth size classes and records a short
//! raw frame-pointer backtrace into a preallocated global ring. The sample path
//! takes **no lock and performs no allocation**: the backtrace capture uses
//! [`backtrace::Backtrace::capture`]'s fixed stack buffer, and the ring slot is
//! claimed with a single relaxed `fetch_add`. A periodic dump (run from the
//! `kmemtrace` monitor task, never on the allocation path) aggregates the sampled
//! instruction pointers so the host can resolve them against `kernel.debug.elf`
//! and name the churning subsystem in one shot.
//!
//! Gated by `xkernel.allocprof=1` on the kernel cmdline; absent disables sampling
//! with a single relaxed load on the allocation path.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicUsize, Ordering};

use backtrace::Backtrace;
use klogger::kprintln;

/// Frames recorded per sample (after skipping the profiler/allocator entry frames).
const PROF_DEPTH: usize = 10;
/// Ring capacity in samples. At ~1k samples/s this covers a ~16s window, ample to
/// name a steady churn site. Static BSS cost is `RING * (DEPTH+2) * 8` bytes.
const PROF_RING: usize = 16384;
/// Sample every N-th allocation in the target size classes.
const SAMPLE_RATE: usize = 64;
/// Allocator-entry frames to skip so the recorded window reaches caller code.
const SKIP_FRAMES: usize = 3;

/// One ring slot: a short raw backtrace plus its size bucket, published by `len`.
struct ProfSample {
    frames: [AtomicUsize; PROF_DEPTH],
    /// Power-of-two size bucket of the sampled allocation (ilog2 of bytes).
    bucket: AtomicUsize,
    /// Number of valid frames; stored last with `Release` to publish the slot.
    len: AtomicUsize,
}

impl ProfSample {
    const fn new() -> Self {
        Self {
            frames: [const { AtomicUsize::new(0) }; PROF_DEPTH],
            bucket: AtomicUsize::new(0),
            len: AtomicUsize::new(0),
        }
    }
}

static PROF_ENABLED: AtomicUsize = AtomicUsize::new(0);
static PROF_HEAD: AtomicUsize = AtomicUsize::new(0);
static PROF_COUNT: AtomicUsize = AtomicUsize::new(0);
static PROF_SAMPLES: [ProfSample; PROF_RING] = [const { ProfSample::new() }; PROF_RING];

/// Enables or disables sampling. The `kmemtrace` monitor calls this once with
/// the parsed `xkernel.allocprof=1` cmdline value (kalloc cannot depend on khal
/// for cmdline access without a dependency cycle).
pub fn set_enabled(on: bool) {
    PROF_ENABLED.store(usize::from(on), Ordering::Relaxed);
}

/// Returns whether sampling is enabled (single relaxed load on the hot path).
#[inline]
fn enabled() -> bool {
    PROF_ENABLED.load(Ordering::Relaxed) != 0
}

/// Records a sampled backtrace for an allocation in `bucket` (ilog2 of size).
///
/// Lock-free and allocation-free: claims a ring slot with one relaxed atomic,
/// captures a fixed-buffer backtrace, and publishes the raw caller frames. Only
/// the dominant growth classes (128 B = bucket 7, 2048 B = bucket 11) are sampled
/// to keep the ring focused on the churn under investigation.
#[inline]
pub fn sample(bucket: usize) {
    if !enabled() || (bucket != 7 && bucket != 11) {
        return;
    }
    if !PROF_COUNT
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(SAMPLE_RATE)
    {
        return;
    }
    let bt = Backtrace::capture();
    let Some(raw) = bt.raw_frames() else {
        return;
    };
    let slot_idx = PROF_HEAD.fetch_add(1, Ordering::Relaxed) % PROF_RING;
    let slot = &PROF_SAMPLES[slot_idx];
    // Invalidate the slot before rewriting so a concurrent dump never reads a
    // stale length against fresh frames.
    slot.len.store(0, Ordering::Relaxed);
    let mut written = 0usize;
    for frame in raw.iter().skip(SKIP_FRAMES).take(PROF_DEPTH) {
        slot.frames[written].store(frame.ip, Ordering::Relaxed);
        written += 1;
    }
    slot.bucket.store(bucket, Ordering::Relaxed);
    slot.len.store(written, Ordering::Release);
}

/// Aggregates sampled backtraces and prints the hottest allocation paths.
///
/// Runs in task context (the `kmemtrace` monitor), never on the allocation path,
/// so it may allocate the aggregation map. Samples are grouped by their full
/// frame signature so the dominant *path* (not just a shared frame) is named;
/// raw IPs are printed for host resolution against `kernel.debug.elf`.
pub fn dump() {
    if !enabled() {
        return;
    }
    // backtrace signature -> (count, bucket). Grouping by the whole chain
    // distinguishes distinct allocation paths that share generic frames.
    let mut paths: BTreeMap<alloc::vec::Vec<usize>, (usize, usize)> = BTreeMap::new();
    let mut total = 0usize;
    for slot in &PROF_SAMPLES {
        let len = slot.len.load(Ordering::Acquire);
        if len == 0 {
            continue;
        }
        let bucket = slot.bucket.load(Ordering::Relaxed);
        total += 1;
        let mut sig = alloc::vec::Vec::with_capacity(len);
        for i in 0..len.min(PROF_DEPTH) {
            let ip = slot.frames[i].load(Ordering::Relaxed);
            if ip != 0 {
                sig.push(ip);
            }
        }
        if !sig.is_empty() {
            let entry = paths.entry(sig).or_insert((0, bucket));
            entry.0 += 1;
        }
    }
    let mut ranked: alloc::vec::Vec<(alloc::vec::Vec<usize>, (usize, usize))> =
        paths.into_iter().collect();
    ranked.sort_by_key(|entry| core::cmp::Reverse(entry.1.0));
    kprintln!(
        "[allocprof] samples={total} distinct_paths={}",
        ranked.len()
    );
    for (sig, (count, bucket)) in ranked.iter().take(12) {
        let ips: alloc::vec::Vec<alloc::string::String> =
            sig.iter().map(|ip| alloc::format!("{ip:#x}")).collect();
        kprintln!(
            "[allocprof] path bucket={} count={count} chain={}",
            1usize << bucket,
            ips.join(" ")
        );
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PSI stall accounting and averaging.
//!
//! Stall time is pushed in by the integration through [`record_stall`] (from
//! scheduler, page-fault and reclaim hooks). [`update`] folds the accumulated
//! totals into Linux-style 10s/60s/300s fixed-point averages once per sample
//! period and evaluates registered triggers. Reads ([`format()`], [`total_us`],
//! [`avg_fixed`]) are lock-free snapshots of atomics.
//!
//! # Concurrency
//!
//! [`record_stall`] is a relaxed atomic add and is safe from any context,
//! including IRQ. [`update`] serializes per-resource sampling under a mutex
//! and must run in task/worker context (it may wake poll waiters). Trigger
//! lists are guarded separately; see [`crate::trigger`].

use alloc::{format, string::String, sync::Arc};
use core::{
    array,
    sync::atomic::{AtomicU64, Ordering},
};

use klazy::Lazy;
use kpoll::{PollContext, PollRegisterError};
use ksync::Mutex;

use crate::trigger::{self, TriggerSource};

/// Fixed-point unit: an average of `FIXED_1` means 100% stalled.
pub const FIXED_1: u64 = 2048;
/// Decay factor for the 10s window (`1/exp(5/10)` in fixed point, as Linux).
pub const EXP_10S: u64 = 1884;
/// Decay factor for the 60s window.
pub const EXP_60S: u64 = 2037;
/// Decay factor for the 300s window.
pub const EXP_300S: u64 = 2047;
/// Averaging sample period: Linux folds averages every 2 seconds.
pub const SAMPLE_PERIOD_NS: u64 = 2_000_000_000;

const EXP: [u64; 3] = [EXP_10S, EXP_60S, EXP_300S];

/// A pressure resource reported under `/proc/pressure`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resource {
    /// Memory pressure (reclaim, refault, swap).
    Memory,
    /// CPU pressure (runnable but not running).
    Cpu,
    /// I/O pressure (waiting on block I/O).
    Io,
}

impl Resource {
    /// All resources, in `/proc/pressure` order.
    pub const ALL: [Resource; 3] = [Resource::Memory, Resource::Cpu, Resource::Io];

    /// Index into the per-resource state array.
    pub fn index(self) -> usize {
        match self {
            Resource::Memory => 0,
            Resource::Cpu => 1,
            Resource::Io => 2,
        }
    }

    /// The `/proc/pressure/<name>` file name.
    pub fn name(self) -> &'static str {
        match self {
            Resource::Memory => "memory",
            Resource::Cpu => "cpu",
            Resource::Io => "io",
        }
    }
}

/// Which stall population a sample or trigger refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StallKind {
    /// At least one task stalled while others could still run.
    Some,
    /// All non-idle tasks stalled simultaneously.
    Full,
}

impl StallKind {
    /// Index into the per-kind arrays.
    pub fn index(self) -> usize {
        match self {
            StallKind::Some => 0,
            StallKind::Full => 1,
        }
    }

    /// The token used in `/proc/pressure` output and trigger commands.
    pub fn name(self) -> &'static str {
        match self {
            StallKind::Some => "some",
            StallKind::Full => "full",
        }
    }
}

/// Per-resource accounting state.
pub(crate) struct ResourceState {
    /// Stall totals, trigger list and wake source shared with the triggers.
    pub source: Arc<TriggerSource>,
    /// Averaging windows and sampling cursor.
    pub averager: Averager,
}

impl ResourceState {
    fn new() -> Self {
        Self {
            source: Arc::new(TriggerSource::new()),
            averager: Averager::new(),
        }
    }
}

/// Linux-style 10s/60s/300s fixed-point averaging over a pair of stall totals.
///
/// Shared by the global per-resource state and per-cgroup pressure nodes so the
/// decay math has one implementation. [`Averager::fold`] serializes sampling
/// under a mutex and must run in task/worker context.
pub(crate) struct Averager {
    /// Fixed-point averages, indexed by `kind.index() * 3 + window`.
    avg: [AtomicU64; 6],
    /// Sampling cursor, serialized under a mutex.
    sample: Mutex<Sample>,
}

impl Averager {
    pub(crate) fn new() -> Self {
        Self {
            avg: array::from_fn(|_| AtomicU64::new(0)),
            sample: Mutex::new(Sample {
                last_ns: 0,
                last_total_ns: [0, 0],
            }),
        }
    }

    /// Folds the accumulated `total_ns` into the averaging windows, returning
    /// whether a sample was taken. Calls closer together than
    /// [`SAMPLE_PERIOD_NS`] are ignored and return `false`. `total_ns` is
    /// indexed by [`StallKind::index`].
    pub(crate) fn fold(&self, total_ns: &[AtomicU64; 2], now_ns: u64) -> bool {
        let mut sample = self.sample.lock();
        if now_ns.saturating_sub(sample.last_ns) < SAMPLE_PERIOD_NS {
            return false;
        }
        for kind in [StallKind::Some, StallKind::Full] {
            let ki = kind.index();
            let total = total_ns[ki].load(Ordering::Acquire);
            let running = total > sample.last_total_ns[ki];
            for (window, &exp) in EXP.iter().enumerate() {
                let idx = ki * 3 + window;
                let prev = self.avg[idx].load(Ordering::Relaxed);
                self.avg[idx].store(decay_avg(prev, exp, running), Ordering::Relaxed);
            }
            sample.last_total_ns[ki] = total;
        }
        sample.last_ns = now_ns;
        true
    }

    /// Fixed-point average for one window (0 = 10s, 1 = 60s, 2 = 300s).
    pub(crate) fn avg_fixed(&self, kind: StallKind, window: usize) -> u64 {
        self.avg[kind.index() * 3 + window].load(Ordering::Relaxed)
    }
}

/// The global PSI system.
pub(crate) struct System {
    pub resources: [ResourceState; 3],
}

impl System {
    fn new() -> Self {
        Self {
            resources: array::from_fn(|_| ResourceState::new()),
        }
    }
}

pub(crate) static SYSTEM: Lazy<System> = Lazy::new(System::new);

struct Sample {
    last_ns: u64,
    last_total_ns: [u64; 2],
}

/// Returns the trigger source of a global resource.
pub fn trigger_source(resource: Resource) -> Arc<TriggerSource> {
    SYSTEM.resources[resource.index()].source.clone()
}

/// Records `duration_ns` of stall time for `resource`/`kind`.
///
/// Called by the integration's stall sampling hooks. This is a relaxed atomic
/// add: it never blocks, allocates, or takes a lock, so it is safe from IRQ
/// context. A zero duration is a no-op.
pub fn record_stall(resource: Resource, kind: StallKind, duration_ns: u64) {
    SYSTEM.resources[resource.index()]
        .source
        .record(kind, duration_ns);
}

/// Current monotonic time in nanoseconds, for trigger window bookkeeping.
pub fn now_ns() -> u64 {
    ktime::realtime_and_monotonic().1.as_nanos_u64_saturating()
}

/// Folds accumulated stall time into the averaging windows and evaluates
/// triggers. The integration calls this periodically (Linux uses a 2s tick).
///
/// Must run in task/worker context: it takes mutexes and may wake poll waiters.
/// Calls closer together than [`SAMPLE_PERIOD_NS`] are ignored.
pub fn update(now_ns: u64) {
    for resource in Resource::ALL {
        update_resource(resource, now_ns);
    }
}

fn update_resource(resource: Resource, now_ns: u64) {
    let res = &SYSTEM.resources[resource.index()];
    if res.averager.fold(&res.source.total_ns, now_ns) {
        trigger::evaluate(resource, now_ns);
    }
}

/// One exponential-decay step of the fixed-point average.
///
/// `running` selects whether the resource was stalled during the sample; a
/// continuously stalled resource converges to [`FIXED_1`] (100%), an idle one
/// to zero.
pub fn decay_avg(prev_fixed: u64, exp: u64, running: bool) -> u64 {
    let active = if running { FIXED_1 } else { 0 };
    (prev_fixed * exp + active * (FIXED_1 - exp)) / FIXED_1
}

/// Converts a fixed-point average to a percentage scaled by 100 (two decimals).
pub fn fixed_to_pct_x100(fixed: u64) -> u64 {
    fixed * 10000 / FIXED_1
}

/// Cumulative stall time in microseconds, as `/proc/pressure` `total=` reports.
pub fn total_us(resource: Resource, kind: StallKind) -> u64 {
    SYSTEM.resources[resource.index()].source.total_us(kind)
}

/// Fixed-point average for one window (0 = 10s, 1 = 60s, 2 = 300s).
pub fn avg_fixed(resource: Resource, kind: StallKind, window: usize) -> u64 {
    SYSTEM.resources[resource.index()]
        .averager
        .avg_fixed(kind, window)
}

/// Renders the `/proc/pressure/<resource>` text: one `some` and one `full` line.
pub fn format(resource: Resource) -> String {
    let res = &SYSTEM.resources[resource.index()];
    format_from(&res.source, &res.averager)
}

/// Renders the two-line pressure text from a source and its averager.
///
/// Shared by the global `/proc/pressure/*` files and per-cgroup
/// `memory.pressure` so the layout has one implementation.
pub(crate) fn format_from(source: &TriggerSource, averager: &Averager) -> String {
    let mut out = String::new();
    for kind in [StallKind::Some, StallKind::Full] {
        let a10 = fixed_to_pct_x100(averager.avg_fixed(kind, 0));
        let a60 = fixed_to_pct_x100(averager.avg_fixed(kind, 1));
        let a300 = fixed_to_pct_x100(averager.avg_fixed(kind, 2));
        out.push_str(&format!(
            "{} avg10={}.{:02} avg60={}.{:02} avg300={}.{:02} total={}\n",
            kind.name(),
            a10 / 100,
            a10 % 100,
            a60 / 100,
            a60 % 100,
            a300 / 100,
            a300 % 100,
            source.total_us(kind),
        ));
    }
    out
}

/// Registers a poll wait on the resource's trigger wake source.
pub fn register_poll(
    resource: Resource,
    context: &mut PollContext<'_>,
) -> Result<(), PollRegisterError> {
    context.register(&SYSTEM.resources[resource.index()].source.poll_set)
}
unittest::path_mod_test!(tests, "../ut-tests/account.rs");

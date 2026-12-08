// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pollable PSI stall triggers.
//!
//! A trigger is created by writing `some <threshold_us> <window_us>` (or
//! `full ...`) to a `/proc/pressure/*` file. It fires when the cumulative stall
//! time grows by at least `threshold_us` within a sliding `window_us`. Firing
//! sets a one-shot event that `poll`/`epoll` reports as `EPOLLPRI | EPOLLERR`
//! and wakes waiters on the resource's [`kpoll::PollSet`].
//!
//! Each trigger belongs to one open file description: the procfs adapter holds
//! the returned `Arc<Trigger>` in the file's private data, and dropping it
//! (close, or a replacement write) unregisters it.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use kerrno::{KError, KResult};
use kpoll::PollSet;
use ksync::Mutex;

use crate::account::{self, Resource, SYSTEM, StallKind};

/// Minimum trigger window: 500 ms, as Linux `psi_trigger_create`.
pub const WINDOW_MIN_US: u64 = 500_000;
/// Maximum trigger window: 10 s, as Linux `psi_trigger_create`.
pub const WINDOW_MAX_US: u64 = 10_000_000;
/// Resource-exhaustion hardening: at most this many triggers per open file.
///
/// Linux accumulates one trigger per write to a pressure file; an unbounded
/// list would let a single file description pin arbitrary kernel memory. This
/// conservative cap bounds it. A write beyond the cap is rejected.
pub const TRIGGERS_PER_FILE_MAX: usize = 8;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The stall totals, trigger list and wake source a trigger observes.
///
/// Both the global per-resource state and each per-cgroup pressure node own one
/// of these, so a trigger is source-agnostic: it reads whichever totals it was
/// created against and unregisters from that same list on drop.
pub struct TriggerSource {
    /// Cumulative stall time in nanoseconds, indexed by [`StallKind::index`].
    pub(crate) total_ns: [AtomicU64; 2],
    /// Registered triggers, evaluated on each sample.
    pub(crate) triggers: Mutex<Vec<Arc<Trigger>>>,
    /// Broadcast wake source for trigger poll waiters.
    pub(crate) poll_set: PollSet,
}

impl TriggerSource {
    /// Creates an empty source with zero totals.
    pub fn new() -> Self {
        Self {
            total_ns: [AtomicU64::new(0), AtomicU64::new(0)],
            triggers: Mutex::new(Vec::new()),
            poll_set: PollSet::new(),
        }
    }

    /// Accumulates `duration_ns` of stall for `kind`. Relaxed atomic add: safe
    /// from any context, including IRQ; a zero duration is a no-op.
    pub fn record(&self, kind: StallKind, duration_ns: u64) {
        if duration_ns == 0 {
            return;
        }
        self.total_ns[kind.index()].fetch_add(duration_ns, Ordering::Relaxed);
    }

    /// Cumulative stall time in microseconds for `kind`.
    pub fn total_us(&self, kind: StallKind) -> u64 {
        self.total_ns[kind.index()].load(Ordering::Relaxed) / 1000
    }
}

impl Default for TriggerSource {
    fn default() -> Self {
        Self::new()
    }
}

/// One registered stall trigger.
pub struct Trigger {
    id: u64,
    source: Arc<TriggerSource>,
    kind: StallKind,
    threshold_ns: u64,
    window_ns: u64,
    event: AtomicU32,
    state: Mutex<TriggerState>,
}

struct TriggerState {
    last_value_ns: u64,
    last_update_ns: u64,
}

impl Trigger {
    /// Consumes a pending fire event, returning whether one was set.
    ///
    /// The procfs `poll` calls this so the event is reported once per wakeup,
    /// matching Linux's `cmpxchg(&t->event, 1, 0)` in `psi_trigger_poll`.
    pub fn take_event(&self) -> bool {
        self.event.swap(0, Ordering::AcqRel) == 1
    }
}

impl Drop for Trigger {
    fn drop(&mut self) {
        self.source.triggers.lock().retain(|t| t.id != self.id);
    }
}

/// Validates and registers a trigger against a global resource's totals.
///
/// `threshold_us` must be strictly below `window_us`, and `window_us` must lie
/// in [`WINDOW_MIN_US`]..=[`WINDOW_MAX_US`]. Dropping the handle unregisters it.
pub fn create(
    resource: Resource,
    kind: StallKind,
    threshold_us: u64,
    window_us: u64,
) -> KResult<Arc<Trigger>> {
    create_in(
        account::trigger_source(resource),
        kind,
        threshold_us,
        window_us,
    )
}

/// Validates and registers a trigger against an explicit [`TriggerSource`].
///
/// Used by both the global resource wrapper and per-cgroup pressure nodes.
pub fn create_in(
    source: Arc<TriggerSource>,
    kind: StallKind,
    threshold_us: u64,
    window_us: u64,
) -> KResult<Arc<Trigger>> {
    validate(threshold_us, window_us)?;
    let now_ns = account::now_ns();
    let last_value_ns = source.total_ns[kind.index()].load(Ordering::Acquire);
    let trigger = Arc::new(Trigger {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        source: source.clone(),
        kind,
        threshold_ns: threshold_us * 1000,
        window_ns: window_us * 1000,
        event: AtomicU32::new(0),
        state: Mutex::new(TriggerState {
            last_value_ns,
            last_update_ns: now_ns,
        }),
    });
    source.triggers.lock().push(trigger.clone());
    Ok(trigger)
}

/// Checks the Linux trigger bounds without registering anything.
pub fn validate(threshold_us: u64, window_us: u64) -> KResult<()> {
    if !(WINDOW_MIN_US..=WINDOW_MAX_US).contains(&window_us) {
        return Err(KError::InvalidInput);
    }
    if threshold_us >= window_us {
        return Err(KError::InvalidInput);
    }
    Ok(())
}

/// Parses a `some|full <threshold_us> <window_us>` command and validates it.
///
/// Accepts one trailing newline/NUL and ASCII whitespace between tokens; any
/// extra token, non-numeric value, or out-of-range bound is `EINVAL`.
pub fn parse_trigger_command(data: &[u8]) -> KResult<(StallKind, u64, u64)> {
    let text = core::str::from_utf8(data).map_err(|_| KError::InvalidInput)?;
    let text = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    let mut parts = text.split_ascii_whitespace();
    let kind = match parts.next() {
        Some("some") => StallKind::Some,
        Some("full") => StallKind::Full,
        _ => return Err(KError::InvalidInput),
    };
    let threshold_us = parts
        .next()
        .ok_or(KError::InvalidInput)
        .and_then(parse_u64)?;
    let window_us = parts
        .next()
        .ok_or(KError::InvalidInput)
        .and_then(parse_u64)?;
    if parts.next().is_some() {
        return Err(KError::InvalidInput);
    }
    validate(threshold_us, window_us)?;
    Ok((kind, threshold_us, window_us))
}

fn parse_u64(token: &str) -> KResult<u64> {
    if token.is_empty() {
        return Err(KError::InvalidInput);
    }
    let mut value: u64 = 0;
    for byte in token.bytes() {
        if !byte.is_ascii_digit() {
            return Err(KError::InvalidInput);
        }
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or(KError::InvalidInput)?;
    }
    Ok(value)
}

/// Evaluates every trigger of a global resource against the current totals.
///
/// Called by [`account::update`] once per sample period.
pub(crate) fn evaluate(resource: Resource, now_ns: u64) {
    evaluate_source(&SYSTEM.resources[resource.index()].source, now_ns);
}

/// Evaluates every trigger registered against `source`.
///
/// A trigger whose window has elapsed fires when its stall growth reached the
/// threshold, then starts a fresh window. Any fire wakes the source's poll
/// waiters. Called once per sample period by the owner of the source.
pub(crate) fn evaluate_source(source: &TriggerSource, now_ns: u64) {
    let triggers = source.triggers.lock();
    let mut fired = false;
    for trigger in triggers.iter() {
        let total_ns = source.total_ns[trigger.kind.index()].load(Ordering::Acquire);
        let mut state = trigger.state.lock();
        if now_ns.saturating_sub(state.last_update_ns) < trigger.window_ns {
            continue;
        }
        let growth_ns = total_ns.saturating_sub(state.last_value_ns);
        if growth_ns >= trigger.threshold_ns {
            trigger.event.store(1, Ordering::Release);
            fired = true;
        }
        state.last_value_ns = total_ns;
        state.last_update_ns = now_ns;
    }
    drop(triggers);
    if fired {
        source.poll_set.wake();
    }
}
unittest::path_mod_test!(tests, "../ut-tests/trigger.rs");

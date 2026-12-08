// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-cgroup memory pressure: the data plane behind cgroup-v2 `memory.pressure`.
//!
//! Linux exposes each memory cgroup's stall time through `memory.pressure` in
//! cgroupfs. This module owns the per-memcg accounting and averaging; the
//! cgroupfs file node that reads/writes/polls it lives in `cgroup2fs` (see
//! `WIRING.md`). `memacct` cannot depend on `kpsi` (`kpsi -> memacct` already),
//! so the state is keyed here by [`MemcgId`] rather than embedded in the node.
//!
//! # What is attributed
//!
//! A memcg's `some` time is the stall time of tasks acting on that cgroup's
//! memory. The per-task Memory-stall producer this kernel has is the fault-path
//! `memory.high` direct-reclaim throttle ([`crate::direct_reclaim`]); it calls
//! [`attribute`] with the faulting task's node, and the span is billed to that
//! node **and every ancestor**, so a parent's `memory.pressure` includes its
//! descendants, as Linux's hierarchical pressure does.
//!
//! `full` is reported as zero: a per-cgroup `full` needs a memcg-scoped stall
//! population in the scheduler sampler (`ktask` ownership), which does not exist
//! yet. Reporting zero rather than deriving it from `some` avoids fabricating a
//! classification the kernel cannot measure.
//!
//! # Lifetime
//!
//! The registry holds an `Arc` per memcg that has been observed. A cgroupfs open
//! keeps its own `Arc` (via [`get_or_create`]) for the life of the file
//! description. The periodic [`update`] prunes an entry once its cgroup is gone
//! from `memacct`, no trigger remains, and the registry is the only holder, so a
//! retired cgroup cannot pin memory indefinitely. Identities are never reused
//! (`memacct`), so a late lookup cannot alias a newer cgroup.

use alloc::{collections::BTreeMap, string::String, sync::Arc};

use kerrno::{KError, KResult};
use klazy::Lazy;
use kpoll::{PollContext, PollRegisterError};
use ksync::Mutex;
use memacct::{Memcg, MemcgId};

use crate::{
    account::{self, Averager, StallKind},
    trigger::{self, Trigger, TriggerSource},
};

/// One memory cgroup's pressure state: stall totals, triggers and averaging.
pub struct MemcgPressure {
    source: Arc<TriggerSource>,
    averager: Averager,
}

impl MemcgPressure {
    fn new() -> Self {
        Self {
            source: Arc::new(TriggerSource::new()),
            averager: Averager::new(),
        }
    }

    /// Renders the `memory.pressure` text: one `some` and one `full` line.
    pub fn format(&self) -> String {
        account::format_from(&self.source, &self.averager)
    }

    /// Cumulative stall time in microseconds for `kind`.
    pub fn total_us(&self, kind: StallKind) -> u64 {
        self.source.total_us(kind)
    }

    /// Registers a stall trigger against this cgroup's totals.
    ///
    /// Dropping the returned handle unregisters it. The per-open file cap is
    /// enforced by the cgroupfs node, not here.
    pub fn create_trigger(
        &self,
        kind: StallKind,
        threshold_us: u64,
        window_us: u64,
    ) -> KResult<Arc<Trigger>> {
        trigger::create_in(self.source.clone(), kind, threshold_us, window_us)
    }

    /// Registers a poll wait on this cgroup's trigger wake source.
    pub fn register_poll(&self, context: &mut PollContext<'_>) -> Result<(), PollRegisterError> {
        context.register(&self.source.poll_set)
    }
}

static REGISTRY: Lazy<Mutex<BTreeMap<u32, Arc<MemcgPressure>>>> =
    Lazy::new(|| Mutex::new(BTreeMap::new()));

/// Returns the pressure state for `id`, creating it on first use.
///
/// `None` for [`MemcgId::NONE`]. A cgroupfs open stores the returned `Arc` in
/// its private data so the state outlives the registry's pruning for as long as
/// the file is open.
pub fn get_or_create(id: MemcgId) -> Option<Arc<MemcgPressure>> {
    if id.is_none() {
        return None;
    }
    let mut registry = REGISTRY.lock();
    Some(
        registry
            .entry(id.as_u32())
            .or_insert_with(|| Arc::new(MemcgPressure::new()))
            .clone(),
    )
}

/// Returns the pressure state for `id` without creating it.
fn get(id: MemcgId) -> Option<Arc<MemcgPressure>> {
    if id.is_none() {
        return None;
    }
    REGISTRY.lock().get(&id.as_u32()).cloned()
}

/// Bills `duration_ns` of memory stall to `node` and every ancestor.
///
/// Called by the direct-reclaim throttle in sleepable task context. A zero
/// duration is a no-op. Each ancestor's `some` total grows by the same span, so
/// hierarchical pressure includes descendant stalls.
pub fn attribute(node: &Arc<Memcg>, kind: StallKind, duration_ns: u64) {
    if duration_ns == 0 {
        return;
    }
    let mut current = Some(node.clone());
    while let Some(n) = current {
        if let Some(pressure) = get_or_create(n.id()) {
            pressure.source.record(kind, duration_ns);
        }
        current = n.parent().cloned();
    }
}

/// Folds averages, evaluates triggers and prunes retired cgroups.
///
/// Called by the periodic PSI worker once per sample period, in task context.
/// An entry is removed only when its cgroup is gone from `memacct`, it has no
/// registered trigger, and the registry is its sole holder.
pub fn update(now_ns: u64) {
    let mut registry = REGISTRY.lock();
    registry.retain(|&id, pressure| {
        if pressure.averager.fold(&pressure.source.total_ns, now_ns) {
            trigger::evaluate_source(&pressure.source, now_ns);
        }
        let gone = memacct::get(MemcgId::from_raw(id)).is_none();
        let unheld = Arc::strong_count(pressure) == 1;
        let idle = pressure.source.triggers.lock().is_empty();
        !(gone && unheld && idle)
    });
}

/// Reads the `memory.pressure` text for `id`, or an all-zero report when the
/// cgroup has never been observed. Convenience for a read path that does not
/// hold a per-open `Arc`.
pub fn format(id: MemcgId) -> String {
    static ZERO_TEXT: Lazy<String> = Lazy::new(|| MemcgPressure::new().format());
    match get(id) {
        Some(pressure) => pressure.format(),
        None => ZERO_TEXT.clone(),
    }
}

/// Registers a trigger for `id`, creating its state on first use.
///
/// `None`-identity is `EINVAL`. The per-open cap is the caller's responsibility.
pub fn create_trigger(
    id: MemcgId,
    kind: StallKind,
    threshold_us: u64,
    window_us: u64,
) -> KResult<Arc<Trigger>> {
    let pressure = get_or_create(id).ok_or(KError::InvalidInput)?;
    pressure.create_trigger(kind, threshold_us, window_us)
}

unittest::path_mod_test!(tests, "../ut-tests/memcg.rs");

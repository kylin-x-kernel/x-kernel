// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Enumeration context for bus backends.
//!
//! Bus backends use [`EnumerationContext`] while emitting discovery-stage
//! descriptors. Matching/probing is run after enumeration through the current
//! `drvcore` compatibility bridge.

use alloc::vec::Vec;

use driver_base::DriverResult;
use drvcore::{DeviceDesc, DeviceDescId, DeviceDescSpec, ProbeOutcome};

use crate::bus::{backend::SlotOutcome, slot_evidence::LedgerKey};

/// A booked slot occupant: the object to unbind and the descriptor to
/// unregister. Managed removal alone only requeues the descriptor to
/// `Pending` — it stays in the registry snapshot and would occupy the slot
/// forever, so true detachment is unbind-then-unregister.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BookedObject {
    /// Object identity (unbind target).
    pub(crate) device: drvcore::DeviceId,
    /// Descriptor identity (unregister target).
    pub(crate) desc: DeviceDescId,
}

/// Publication work deferred off the bus lock by the endpoint publication
/// gate: detaching the slot's booked objects, then — and only if every
/// detach succeeded — publishing the fresh descriptor. The deferral exists
/// because device removal must not run while the bus manager lock is held;
/// the decision itself is made inline at the birthplace.
pub(crate) struct PublicationDeferral {
    /// Objects to detach first (duplicates or the previous generation).
    pub(crate) remove: Vec<BookedObject>,
    /// Descriptor to publish once the slot is clear; `None` means the
    /// existing generation is reused and only duplicates go away.
    pub(crate) spawn: Option<DeviceDescSpec>,
}

/// Context used while bus backends enumerate device descriptors.
///
/// Bus backends use [`EnumerationContext`] while emitting discovery-stage
/// descriptors. Matching/probing is run after enumeration through the current
/// `drvcore` compatibility bridge.
pub struct EnumerationContext {
    pending: Vec<DeviceDesc>,
    unclaimed: Vec<DeviceDesc>,
    registered_count: usize,
    publication_deferrals: Vec<PublicationDeferral>,
    // Observation-only channels: the rescan reporting path records slot
    // views here; no consumer reads them until the teardown executor lands.
    slots: Vec<(LedgerKey, SlotOutcome)>,
    transient_slots: Vec<LedgerKey>,
}

/// Slot observation channels on the enumeration context.
///
/// First report per slot wins, and the rule must stay one-directional:
/// a later partial or degraded reading may not overwrite an earlier
/// definite one (a `Present` followed by `Unresponsive` is scan degradation
/// noise; an `Unresponsive` followed by `Present` would double-vote).
/// First-seen-is-final keeps the round's judgement monotone.
///
/// Transient markers are the non-outcome channel: a slot whose read failed
/// in a way that proves neither presence nor absence is recorded there,
/// never as a `SlotOutcome` — absence of a vote is decided by the ledger
/// against the books, not by a backend guessing.
impl EnumerationContext {
    /// Record one slot observation for this round.
    pub(crate) fn record_slot(&mut self, key: LedgerKey, outcome: SlotOutcome) {
        if self.slots.iter().any(|(seen, _)| *seen == key) {
            return;
        }
        self.slots.push((key, outcome));
    }

    /// Record a slot whose read this round was a transient failure.
    pub(crate) fn record_transient(&mut self, key: LedgerKey) {
        if !self.transient_slots.contains(&key) {
            self.transient_slots.push(key);
        }
    }

    /// This round's slot reports, in recording order.
    pub(crate) fn slots(&self) -> &[(LedgerKey, SlotOutcome)] {
        &self.slots
    }

    /// Slots marked transient this round.
    pub(crate) fn transient_slots(&self) -> &[LedgerKey] {
        &self.transient_slots
    }
}

impl EnumerationContext {
    /// Create an empty enumeration context.
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            unclaimed: Vec::new(),
            registered_count: 0,
            slots: Vec::new(),
            transient_slots: Vec::new(),
            publication_deferrals: Vec::new(),
        }
    }

    /// Record an enumerated descriptor that remains unclaimed after probing.
    pub fn add_unclaimed(&mut self, desc: DeviceDesc) {
        log::debug!("unclaimed device descriptor: {:?}", desc);
        self.unclaimed.push(desc);
    }

    /// Add one finalized discovery result to the shared device core.
    ///
    /// The specification is consumed as-is. Registration stores the descriptor
    /// copy that later probe attempts rebuild from, so a retried probe keeps
    /// the same firmware-node association.
    pub fn register_device(&mut self, spec: DeviceDescSpec) -> DriverResult<DeviceDescId> {
        let desc = drvcore::device_desc_add(spec)?;
        let id = desc.id();
        self.registered_count += 1;
        self.pending.push(desc);
        Ok(id)
    }

    /// Probe every descriptor registered during this enumeration pass.
    pub fn probe_pending(&mut self) -> usize {
        let pending = core::mem::take(&mut self.pending);
        let mut activated = 0usize;

        for desc in pending {
            match drvcore::probe_device_desc(desc.id()) {
                Ok(ProbeOutcome::Activated) => activated += 1,
                Ok(ProbeOutcome::Skipped | ProbeOutcome::Deferred) => {}
                Ok(ProbeOutcome::Unmatched | ProbeOutcome::Unclaimed) => self.add_unclaimed(desc),
                Ok(ProbeOutcome::Busy) => {
                    // Same-context re-entry means a probe path tried to bind
                    // the descriptor it is already handling. The descriptor
                    // remains Pending and a later pass can retry it.
                    log::warn!(
                        "descriptor {:?} is already being bound on this task",
                        desc.id()
                    );
                    self.add_unclaimed(desc);
                }
                Err(err) => {
                    log::warn!(
                        "failed to probe descriptor {:?} ({:?} at {:?}): {:?}",
                        desc.id(),
                        desc.identity(),
                        desc.location(),
                        err
                    );
                    self.add_unclaimed(desc);
                }
            }
        }

        activated
    }

    /// Iterate over all enumerated descriptors that were not immediately terminal.
    pub fn unclaimed(&self) -> &[DeviceDesc] {
        &self.unclaimed
    }

    /// Number of descriptors emitted in this enumeration pass.
    pub fn registered_count(&self) -> usize {
        self.registered_count
    }

    /// Defer publication work (detach, then optionally publish) until the
    /// bus lock is released. The removal machinery may sleep and must never
    /// run under the bus manager lock, so the birthplace only queues here.
    pub(crate) fn defer_publication(&mut self, deferral: PublicationDeferral) {
        self.publication_deferrals.push(deferral);
    }

    /// Take the queued publication work for execution outside the bus lock.
    pub(crate) fn take_publication_deferrals(&mut self) -> Vec<PublicationDeferral> {
        core::mem::take(&mut self.publication_deferrals)
    }

    /// Number of enumerated descriptors that were not immediately terminal.
    pub fn unclaimed_count(&self) -> usize {
        self.unclaimed.len()
    }
}

impl Default for EnumerationContext {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(enumeration_unittest, "../ut-tests/enumeration_unittest.rs");
// These regressions spawn real kernel tasks and use `ksync` semaphores, so they
// need the task-layer feature rather than whichever driver feature happens to
// pull it in.
unittest::path_mod_test!(
    #[cfg(feature = "unittest-threads")]
    mod descriptor_binding_unittest,
    "../ut-tests/descriptor_binding_unittest.rs"
);

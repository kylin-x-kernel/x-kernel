// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Disappearance ledger: a pure decision core for PCI slot observations.
//!
//! The ledger turns one rescan round's slot reports, the registry's current
//! on-book objects, and the parent edges into per-slot verdicts
//! ([`ledger_update`]). It never touches hardware, never takes a registry
//! lock, and never executes anything: callers assemble [`RoundInput`]
//! outside the `bus_mgr` lock, apply the returned [`MissingLedger`], and
//! hand the [`RoundVerdict`] to the teardown executor. A teardown verdict
//! names objects; it does not remove them.
//!
//! Keys are slot *addresses* (`BusId` + BDF); the double-dword config reads
//! in [`SlotOutcome::Present`] are the device *identity*. The two are
//! different axes: a card swap keeps the address and changes the identity,
//! and the ledger must not carry a stale object set across that boundary.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

use kdevice::{BusId, DeviceId};
use smallvec::SmallVec;

use super::backend::{SlotIdentity, SlotOutcome};

/// PCI slot address: segment/bus/device/function. A ledger key, not a
/// device — the same address may hold a different card after a swap.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct PciSlot {
    /// PCI segment (domain) number.
    pub(crate) segment: u16,
    /// Bus number within the segment.
    pub(crate) bus: u8,
    /// Device number on the bus.
    pub(crate) device: u8,
    /// Function number.
    pub(crate) function: u8,
}

/// A ledger key: bus instance plus slot address. The bus id is part of the
/// key so multiple backends cannot alias each other's slots.
pub(crate) type LedgerKey = (BusId, PciSlot);

/// How many consecutive disappearance-implicating rounds a slot must accrue
/// before the ledger escalates it to a teardown verdict. Shared by the
/// weak evidence (`Unresponsive`) and the inconclusive evidence (no
/// report): a weak reading and a missing reading are both "could not
/// confirm", and neither may act alone. One round means one explicit rescan
/// pass.
const MISS_THRESHOLD: u8 = 2;

/// How a named teardown must be executed. The executor (a later slice)
/// acts on this; the ledger only decides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TeardownChannel {
    /// The device may still answer config/MMIO access: run its driver's
    /// removal path first. Only sound while the readable configuration at
    /// this slot still belongs to the device being removed.
    Graceful,
    /// Detach without touching the slot: the endpoint is silent, the
    /// evidence is stale, or the address may already hold another card.
    Hard,
}

/// One slot escalated this round: every on-book object at the address plus
/// the channel the executor must use. `devices` is the full fan-out —
/// naming a subset would strand the rest on a dead slot.
#[derive(Clone, Debug)]
pub(crate) struct TeardownOrder {
    /// Slot being torn down.
    pub(crate) key: LedgerKey,
    /// Every device object registered at this slot (fan-out, never a
    /// subset).
    pub(crate) devices: SmallVec<[DeviceId; 2]>,
    /// Execution channel decided from the slot's last confirmed reading.
    pub(crate) channel: TeardownChannel,
}

/// One over-count reclaim: a slot holds more than one on-book object while
/// present. All but one current-generation descriptor are detached —
/// same-generation duplicates of the same physical function (E1) and,
/// after a card swap, the dead generation's leftovers below the floor
/// alike.
#[derive(Clone, Debug)]
pub(crate) struct ReclaimOrder {
    /// Slot with duplicate registrations.
    pub(crate) key: LedgerKey,
    /// The kept object: the lowest current-generation `DeviceId` (at or
    /// above the slot's generation floor; first registration wins).
    pub(crate) keep: DeviceId,
    /// Duplicates to detach. Never reappears in a same-round
    /// [`TeardownOrder::devices`] for this key.
    pub(crate) victims: SmallVec<[DeviceId; 2]>,
}

/// Everything one round should see. Assembled by the caller outside the
/// registry lock; the ledger only reads it.
pub(crate) struct RoundInput<'a> {
    /// This round's slot reports, first report per slot winning. Slots a
    /// backend could not read at all are absent — their absence is judged
    /// against the books, not treated as evidence.
    pub(crate) reports: &'a BTreeMap<LedgerKey, SlotOutcome>,
    /// Slots whose read this round was a transient failure (e.g. a device
    /// mid-reset): the header was unreadable in a way that neither proves
    /// presence nor disproves it. These accrue no misses and escalate no
    /// verdict; they only keep the slot under observation.
    pub(crate) invalid: &'a BTreeSet<LedgerKey>,
    /// Current registry objects grouped by PCI slot address, duplicates
    /// included. A booked slot must also be votable by the backend that
    /// reports into `reports`: bridge slots qualify (the PCI backend reads
    /// their headers every pass), while hosts and any non-PCI-shaped
    /// descriptor never belongs here at all — a booked slot no report can
    /// ever reach would escalate on silence alone.
    pub(crate) on_book: &'a BTreeMap<LedgerKey, SmallVec<[DeviceId; 2]>>,
    /// Parent edge for every on-book object, used to propagate a teardown
    /// to the devices hanging below it (bridge culpability). An object with
    /// no entry is a root.
    pub(crate) parent_of: &'a BTreeMap<DeviceId, DeviceId>,
    /// Boot pass or first explicit rescan: the ledger records what it sees
    /// and never dismantles on the first sight of anything (a cold
    /// registry may simply not be populated yet).
    pub(crate) first_pass: bool,
}

/// What one round decided. Consumed by the teardown executor (a later
/// slice); until then it is observable only.
#[derive(Clone, Debug, Default)]
pub(crate) struct RoundVerdict {
    /// Slots escalated to teardown this round, ordered leaf-up: closure
    /// descendants before their ancestors (depth descending), ties broken
    /// by slot address for determinism.
    pub(crate) teardown: Vec<TeardownOrder>,
    /// Duplicate registrations to reclaim, in slot order.
    pub(crate) reclaim: Vec<ReclaimOrder>,
}

/// The last kind a slot actually reported, once remembered. Drives the
/// teardown channel: a slot last seen answering may still run a driver
/// removal; a slot last read silent or never confirmed does not get
/// touched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LastReading {
    Present,
    Unresponsive,
    Absent,
}

/// Per-slot ledger record.
#[derive(Clone, Debug)]
struct SlotEntry {
    /// Consecutive disappearance-implicating rounds (weak or absent),
    /// saturating at the escalation point.
    misses: u8,
    /// Last confirmed reading kind, if any was ever confirmed.
    last: Option<LastReading>,
    /// Identity from the last `Present`, compared against the next one to
    /// catch a card swap.
    identity: Option<SlotIdentity>,
    /// True while the most recent read was a transient failure that neither
    /// proves presence nor disproves it.
    invalid_probe: bool,
    /// Objects the ledger saw at this slot, kept so an escalation can fan
    /// out even if the caller's book snapshot missed a duplicate. After a
    /// card swap this is the CURRENT generation only.
    devices: SmallVec<[DeviceId; 2]>,
    /// Set when a card swap changed the slot's generation: the lowest
    /// object id of the new card's generation. Book ids below it are
    /// dead-generation leftovers awaiting teardown execution, never
    /// survivors — descriptor ids are allocated monotonically, so the
    /// old card's objects always sort first.
    generation_floor: Option<DeviceId>,
}

/// The disappearance ledger: slot address to accrued evidence. Cheap to
/// clone (it is rewritten wholesale from `ledger_update`'s output), so the
/// pure function returns a new one instead of mutating in place.
#[derive(Clone, Debug, Default)]
pub(crate) struct MissingLedger {
    entries: BTreeMap<LedgerKey, SlotEntry>,
}

impl MissingLedger {
    /// An empty ledger.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Test/observability view of one slot's full record.
    #[cfg(unittest)]
    pub(crate) fn probe(
        &self,
        key: LedgerKey,
    ) -> Option<(u8, bool, Option<LastReading>, Option<SlotIdentity>)> {
        self.entries.get(&key).map(|entry| {
            (
                entry.misses,
                entry.invalid_probe,
                entry.last,
                entry.identity,
            )
        })
    }
}

/// Mutable round state shared by the report arms.
struct RoundState<'a> {
    input: &'a RoundInput<'a>,
    /// The live-object universe for GC hygiene: an object that appears at
    /// no slot anymore was removed by some other path, and an accrual
    /// about it is stale bookkeeping, not evidence.
    live_ids: BTreeSet<DeviceId>,
    next: MissingLedger,
    verdict: RoundVerdict,
}

/// Decide one rescan round against the ledger.
///
/// Returns the verdict and the next ledger state. Both derive from the same
/// single pass so a caller cannot interleave them.
///
/// Rules, one line each (the per-rule pins live in the ledger's test file):
/// - Present clears accrual; an identity change is a card swap: the objects
///   remembered for the OLD identity tear down hard, the new generation
///   records a floor, and cross-generation objects are never reclaimed as
///   same-function duplicates.
/// - Absent is authoritative: it escalates immediately, except on the first
///   pass, where it only records.
/// - `Unresponsive` and "no report" are weak evidence: two rounds before
///   escalation, channel chosen by the last confirmed reading.
/// - A transient read suspends accrual for that round in both directions.
/// - Duplicates on a present slot are reclaimed every round until gone
///   (keep = lowest current-generation id); reclaimed objects never also
///   appear in a same-round teardown fan-out.
/// - A teardown propagates along parent edges: descendants are torn down in
///   the same round, leaf-up.
pub(crate) fn ledger_update(
    ledger: &MissingLedger,
    input: &RoundInput<'_>,
) -> (RoundVerdict, MissingLedger) {
    let live_ids: BTreeSet<DeviceId> = input.on_book.values().flatten().copied().collect();
    let mut state = RoundState {
        input,
        live_ids,
        next: ledger.clone(),
        verdict: RoundVerdict::default(),
    };

    // The universe for this round: anything with a report, an accrual, or
    // an on-book object. Slots outside all three are not judged.
    let mut keys: BTreeSet<LedgerKey> = BTreeSet::new();
    keys.extend(state.input.reports.keys().copied());
    keys.extend(state.next.entries.keys().copied());
    keys.extend(state.input.on_book.keys().copied());

    for key in keys {
        let book: SmallVec<[DeviceId; 2]> =
            state.input.on_book.get(&key).cloned().unwrap_or_default();
        match state.input.reports.get(&key) {
            Some(SlotOutcome::Present { identity }) => on_present(&mut state, key, book, identity),
            Some(SlotOutcome::Unresponsive) => on_unresponsive(&mut state, key, book),
            Some(SlotOutcome::Absent) => on_absent(&mut state, key, book),
            None => on_silent(&mut state, key, book),
        }
    }

    // Bridge culpability: an object torn down below a slot that is itself
    // being torn down loses its access path, so it goes in the same round.
    // Descendants inherit their ancestor's channel; the executor runs the
    // list leaf-up so every graceful path is still alive when used.
    propagate_parent_closure(&mut state);
    // Reclaimed duplicates must not also ride a same-round teardown.
    strip_reclaimed_from_teardown(&mut state.verdict);

    (state.verdict, state.next)
}

/// Present clears every accrual and refreshes the slot's identity memory.
///
/// The entry is kept (not dropped) even though the slot is healthy: the
/// remembered identity is what makes a later card swap visible. A changed
/// identity outranks everything else: the readable configuration at this
/// address now belongs to the NEW card, so a graceful removal of the old
/// driver would write reset commands to hardware the old device no longer
/// owns — unsound by construction, in both the removed-and-swapped and the
/// never-removed worlds.
///
/// The swap round is generation-aware in both directions. The teardown
/// names ONLY the objects the ledger remembers for the old identity: the
/// book already holds the new card's objects this round (enumeration
/// registers before the ledger runs), and tearing the whole book down
/// would kill the very card whose arrival was just detected. The survivors
/// start a new generation, and `generation_floor` (their lowest id —
/// descriptor ids are allocated monotonically) marks the boundary forever:
/// book ids below it are dead-generation leftovers awaiting teardown
/// execution, never reclaim survivors.
fn on_present(
    state: &mut RoundState<'_>,
    key: LedgerKey,
    book: SmallVec<[DeviceId; 2]>,
    identity: &SlotIdentity,
) {
    let recorded = state.next.entries.get(&key).map(|entry| {
        (
            entry.identity,
            entry.devices.clone(),
            entry.generation_floor,
        )
    });
    let previous = recorded.as_ref().and_then(|(id, ..)| *id);
    let old_devices: SmallVec<[DeviceId; 2]> = recorded
        .as_ref()
        .map(|(_, devices, _)| devices.clone())
        .unwrap_or_default();
    let floor = recorded.as_ref().and_then(|(_, _, floor)| *floor);
    if previous.is_some_and(|seen| seen != *identity) {
        state.verdict.teardown.push(TeardownOrder {
            key,
            devices: old_devices.clone(),
            channel: TeardownChannel::Hard,
        });
        // Generation boundary: the new card's objects are exactly the
        // booked ones the ledger does NOT remember for the old identity.
        let survivors: SmallVec<[DeviceId; 2]> = book
            .iter()
            .copied()
            .filter(|id| !old_devices.contains(id))
            .collect();
        let floor = survivors.iter().copied().min();
        state.next.entries.insert(
            key,
            SlotEntry {
                misses: 0,
                last: Some(LastReading::Present),
                identity: Some(*identity),
                invalid_probe: false,
                devices: survivors.clone(),
                generation_floor: floor,
            },
        );
        if survivors.len() > 1 {
            reclaim_duplicates(&mut state.verdict, key, &survivors, floor);
        }
        return;
    }
    // Same identity (or a slot seen for the first time): zero misses and
    // fresh identity memory. A remembered generation floor survives — the
    // leftovers below it are still the dead card's objects, and reclaim
    // must never promote them to keep.
    state.next.entries.insert(
        key,
        SlotEntry {
            misses: 0,
            last: Some(LastReading::Present),
            identity: Some(*identity),
            invalid_probe: false,
            devices: book.clone(),
            generation_floor: floor,
        },
    );
    if book.len() > 1 {
        reclaim_duplicates(&mut state.verdict, key, &book, floor);
    }
}

/// `Unresponsive` is weak evidence: a dead card and a held-reset live card
/// read the same all-ones, so one round never acts.
fn on_unresponsive(state: &mut RoundState<'_>, key: LedgerKey, book: SmallVec<[DeviceId; 2]>) {
    let (misses, identity, devices, floor) = match state.next.entries.get(&key) {
        Some(old) => (
            old.misses.saturating_add(1),
            old.identity,
            union_ids(&old.devices, &book),
            old.generation_floor,
        ),
        None => (1, None, book.clone(), None),
    };
    if misses >= MISS_THRESHOLD {
        state.next.entries.remove(&key);
        state.verdict.teardown.push(TeardownOrder {
            key,
            devices,
            // Two consecutive all-ones rounds: the slot stopped answering
            // while under observation, so touching it is off the table.
            channel: TeardownChannel::Hard,
        });
    } else {
        state.next.entries.insert(
            key,
            SlotEntry {
                misses,
                last: Some(LastReading::Unresponsive),
                identity,
                invalid_probe: false,
                devices,
                generation_floor: floor,
            },
        );
    }
}

/// Absent is the authoritative negative: reachable, read validly, and
/// trusted information (native hotplug or hypervisor event) says nothing is
/// inserted. It escalates in one round — it is the only reading that
/// actually proves absence — except on the first pass, which only builds
/// books.
fn on_absent(state: &mut RoundState<'_>, key: LedgerKey, book: SmallVec<[DeviceId; 2]>) {
    if state.input.first_pass {
        let entry = state
            .next
            .entries
            .entry(key)
            .or_insert_with(|| fresh_entry(&book));
        entry.last = Some(LastReading::Absent);
        entry.identity = None;
        entry.invalid_probe = false;
        entry.devices = union_ids(&entry.devices, &book);
        return;
    }
    let devices = state
        .next
        .entries
        .get(&key)
        .map_or_else(|| book.clone(), |old| union_ids(&old.devices, &book));
    state.next.entries.remove(&key);
    state.verdict.teardown.push(TeardownOrder {
        key,
        devices,
        // An authoritative negative means the driver's removal path should
        // still run (the device objects are live); the slot itself is
        // reported empty, which is exactly when graceful detach is sound.
        channel: TeardownChannel::Graceful,
    });
}

/// No report at all this round. Absence from the report set is judged
/// against the books, never against the hardware: the backend that could
/// not look says nothing, so the ledger counts against what it knows.
fn on_silent(state: &mut RoundState<'_>, key: LedgerKey, book: SmallVec<[DeviceId; 2]>) {
    if state.input.invalid.contains(&key) {
        // Transient failure: suspends accrual in both directions — it
        // neither proves presence nor counts toward disappearance. A reset
        // window must not burn a slot's budget.
        let entry = state
            .next
            .entries
            .entry(key)
            .or_insert_with(|| fresh_entry(&book));
        entry.invalid_probe = true;
        return;
    }
    let recorded = state.next.entries.get(&key).map(|entry| {
        (
            entry.misses,
            entry.last,
            entry.identity,
            entry.devices.clone(),
            entry.generation_floor,
        )
    });
    let Some((old_misses, old_last, old_identity, old_devices, floor)) = recorded else {
        if !book.is_empty() {
            // On book, never accrued: first sighting of a silent slot
            // starts the count (or only the record, on the first pass).
            let misses = if state.input.first_pass { 0 } else { 1 };
            state.next.entries.insert(
                key,
                SlotEntry {
                    misses,
                    last: None,
                    identity: None,
                    invalid_probe: false,
                    devices: book,
                    generation_floor: None,
                },
            );
        }
        return;
    };
    // GC: none of the entry's objects exist on any slot anymore (removed by
    // another path, or re-registered as a fresh object after a swap). The
    // record is stale bookkeeping, not evidence, and any new card owns the
    // next accrual from the books.
    let stale = old_devices
        .iter()
        .all(|device| !state.live_ids.contains(device));
    if stale && book.is_empty() {
        state.next.entries.remove(&key);
        return;
    }
    let misses = old_misses.saturating_add(1);
    let devices = union_ids(&old_devices, &book);
    if misses >= MISS_THRESHOLD {
        state.next.entries.remove(&key);
        state.verdict.teardown.push(TeardownOrder {
            key,
            devices,
            channel: channel_for(old_last),
        });
    } else {
        state.next.entries.insert(
            key,
            SlotEntry {
                misses,
                last: old_last,
                identity: old_identity,
                invalid_probe: false,
                devices,
                generation_floor: floor,
            },
        );
    }
}

/// Fresh accrual seeded from the current books.
fn fresh_entry(book: &SmallVec<[DeviceId; 2]>) -> SlotEntry {
    SlotEntry {
        misses: 0,
        last: None,
        identity: None,
        invalid_probe: false,
        devices: book.clone(),
        generation_floor: None,
    }
}

/// Channel from the last confirmed reading: only a slot last seen
/// answering (or authoritatively empty) may be touched gracefully; silent
/// or never-confirmed slots are detached without access, the safe default.
fn channel_for(last: Option<LastReading>) -> TeardownChannel {
    match last {
        Some(LastReading::Present) | Some(LastReading::Absent) => TeardownChannel::Graceful,
        Some(LastReading::Unresponsive) | None => TeardownChannel::Hard,
    }
}

/// Keep the lowest-numbered object (first registration wins), name the
/// rest for reclamation.
/// Keep one current-generation object (the lowest id at or above the
/// generation floor), name every other booked id for reclamation —
/// same-generation duplicates AND dead-generation leftovers alike: both
/// are registrations no live driver should keep pointing at.
fn reclaim_duplicates(
    verdict: &mut RoundVerdict,
    key: LedgerKey,
    book: &SmallVec<[DeviceId; 2]>,
    floor: Option<DeviceId>,
) {
    let mut sorted: SmallVec<[DeviceId; 2]> = book.iter().copied().collect();
    sorted.sort();
    let keep = sorted
        .iter()
        .copied()
        .find(|id| floor.is_none_or(|f| *id >= f))
        .unwrap_or(sorted[0]);
    verdict.reclaim.push(ReclaimOrder {
        key,
        keep,
        victims: sorted.iter().copied().filter(|id| *id != keep).collect(),
    });
}

/// Union of two object sets, deduplicated and ordered (deterministic
/// fan-out, never a subset).
fn union_ids(a: &SmallVec<[DeviceId; 2]>, b: &SmallVec<[DeviceId; 2]>) -> SmallVec<[DeviceId; 2]> {
    let mut set: BTreeSet<DeviceId> = a.iter().copied().collect();
    set.extend(b.iter().copied());
    set.into_iter().collect()
}

/// Add every descendant slot of a torn-down object to the same round and
/// order the result leaf-up.
///
/// Walks the parent edges from the doomed objects downward; a slot is only
/// ever added once, so even a malformed (cyclic) parent graph settles. The
/// final order is depth descending (descendants before the ancestors that
/// cut their access path), ties by slot address; directly judged slots sit
/// at depth 0 and run last.
fn propagate_parent_closure(state: &mut RoundState<'_>) {
    let doomed: BTreeSet<DeviceId> = state
        .verdict
        .teardown
        .iter()
        .flat_map(|order| order.devices.iter().copied())
        .collect();
    if doomed.is_empty() {
        return;
    }
    let mut inherited: BTreeMap<LedgerKey, (usize, TeardownChannel)> = BTreeMap::new();
    for (key, devices) in state.input.on_book {
        if state.verdict.teardown.iter().any(|order| order.key == *key) {
            continue;
        }
        for device in devices {
            let Some((depth, ancestor)) = path_to_doomed(&doomed, state.input.parent_of, *device)
            else {
                continue;
            };
            // The channel is inherited from the doomed ancestor's own
            // order: leaf-up execution means a graceful ancestor can
            // still be reached through its (not yet removed) parents.
            let channel = state
                .verdict
                .teardown
                .iter()
                .find(|order| order.devices.contains(&ancestor))
                .map_or(TeardownChannel::Hard, |order| order.channel);
            match inherited.get_mut(key) {
                Some((best, best_channel)) if *best > depth => {
                    *best = depth;
                    *best_channel = channel;
                }
                Some(_) => {}
                None => {
                    inherited.insert(*key, (depth, channel));
                }
            }
        }
    }

    for (key, (_depth, channel)) in inherited {
        let devices = state.input.on_book.get(&key).cloned().unwrap_or_default();
        state.verdict.teardown.push(TeardownOrder {
            key,
            devices,
            channel,
        });
        // The descendant's accrual leaves the ledger with its objects:
        // keeping a record for a slot torn down this round would resurrect
        // stale evidence on the next pass.
        state.next.entries.remove(&key);
    }

    let depths: BTreeMap<LedgerKey, usize> = state
        .verdict
        .teardown
        .iter()
        .map(|order| {
            let depth = order
                .devices
                .iter()
                .filter_map(|device| path_to_doomed(&doomed, state.input.parent_of, *device))
                .map(|(depth, _)| depth)
                .min()
                .unwrap_or(0);
            (order.key, depth)
        })
        .collect();
    state.verdict.teardown.sort_by(|a, b| {
        depths[&b.key]
            .cmp(&depths[&a.key])
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// Walk `device`'s parent chain to the nearest doomed ancestor: returns
/// (hops, doomed ancestor) or `None` when nothing in the chain is doomed.
/// Stops on cycles instead of spinning: a malformed parent graph must not
/// hang the ledger.
fn path_to_doomed(
    doomed: &BTreeSet<DeviceId>,
    parent_of: &BTreeMap<DeviceId, DeviceId>,
    device: DeviceId,
) -> Option<(usize, DeviceId)> {
    let mut current = parent_of.get(&device).copied();
    let mut depth = 0usize;
    let mut seen: BTreeSet<DeviceId> = BTreeSet::new();
    while let Some(parent) = current {
        if !seen.insert(parent) {
            break;
        }
        if doomed.contains(&parent) {
            return Some((depth + 1, parent));
        }
        current = parent_of.get(&parent).copied();
        depth = depth.saturating_add(1);
    }
    None
}

/// A reclaimed duplicate must not also be named for teardown in the same
/// round: the reclaim path detaches it exactly once.
fn strip_reclaimed_from_teardown(verdict: &mut RoundVerdict) {
    let victims: BTreeSet<DeviceId> = verdict
        .reclaim
        .iter()
        .flat_map(|order| order.victims.iter().copied())
        .collect();
    if victims.is_empty() {
        return;
    }
    for order in &mut verdict.teardown {
        order.devices.retain(|device| !victims.contains(device));
    }
}

unittest::path_mod_test!(
    slot_evidence_unittest,
    "../../ut-tests/slot_evidence_unittest.rs"
);

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The disappearance ledger's full decision table (T1-T17) as pins.
//!
//! Every case drives `ledger_update` with a hand-assembled round: reports,
//! books, parent edges, first-pass flag. Nothing here touches hardware or
//! locks — the ledger's purity is what makes the whole table testable on
//! every architecture. Pins assert both halves of the contract: the verdict
//! AND the next ledger state (accrual is as observable as the decision).

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec,
};

use unittest::{assert, assert_eq, def_test};

use super::*;
use crate::enumeration::EnumerationContext;

const BUS: BusId = BusId::new(1);

fn slot(device: u8) -> PciSlot {
    PciSlot {
        segment: 0,
        bus: 0,
        device,
        function: 0,
    }
}

fn key(device: u8) -> LedgerKey {
    (BUS, slot(device))
}

fn dev(raw: u64) -> DeviceId {
    DeviceId::new(raw)
}

fn ids(items: &[u64]) -> SmallVec<[DeviceId; 2]> {
    items.iter().map(|raw| dev(*raw)).collect()
}

fn ident(vendor_device: u32) -> SlotIdentity {
    SlotIdentity {
        vendor_device,
        class_header: 0x0200_0000,
    }
}

fn present(vendor_device: u32) -> SlotOutcome {
    SlotOutcome::Present {
        identity: ident(vendor_device),
    }
}

/// Assemble one round; empty collections stay empty.
struct Round {
    reports: BTreeMap<LedgerKey, SlotOutcome>,
    invalid: BTreeSet<LedgerKey>,
    on_book: BTreeMap<LedgerKey, SmallVec<[DeviceId; 2]>>,
    parent_of: BTreeMap<DeviceId, DeviceId>,
}

impl Round {
    fn new() -> Self {
        Self {
            reports: BTreeMap::new(),
            invalid: BTreeSet::new(),
            on_book: BTreeMap::new(),
            parent_of: BTreeMap::new(),
        }
    }

    fn report(mut self, device: u8, outcome: SlotOutcome) -> Self {
        self.reports.insert(key(device), outcome);
        self
    }

    fn book(mut self, device: u8, objects: &[u64]) -> Self {
        self.on_book.insert(key(device), ids(objects));
        self
    }

    fn mark_invalid(mut self, device: u8) -> Self {
        self.invalid.insert(key(device));
        self
    }

    fn parent(mut self, child: u64, parent: u64) -> Self {
        self.parent_of.insert(dev(child), dev(parent));
        self
    }

    fn input(&self, first_pass: bool) -> RoundInput<'_> {
        RoundInput {
            reports: &self.reports,
            invalid: &self.invalid,
            on_book: &self.on_book,
            parent_of: &self.parent_of,
            first_pass,
        }
    }
}

fn teardown_for(verdict: &RoundVerdict, device: u8) -> Option<&TeardownOrder> {
    verdict.teardown.iter().find(|order| order.key == key(device))
}

/// T1: a Present report clears the accrual of an escalating slot, and the
/// slot keeps a zero-miss identity record instead of vanishing from the
/// books.
#[def_test]
fn present_clears_accrual() {
    let first = Round::new().book(1, &[7]).report(1, SlotOutcome::Unresponsive);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &first.input(false));
    assert_eq!(
        ledger.probe(key(1)).map(|(misses, ..)| misses),
        Some(1),
        "one weak round accrues one miss"
    );

    let second = Round::new().book(1, &[7]).report(1, present(0x1234));
    let (verdict, ledger) = ledger_update(&ledger, &second.input(false));
    assert!(verdict.teardown.is_empty(), "present never tears down");
    assert_eq!(
        ledger.probe(key(1)).map(|(misses, ..)| misses),
        Some(0),
        "present resets the miss count to zero"
    );
    assert_eq!(
        ledger.probe(key(1)).map(|(_, _, last, _)| last),
        Some(Some(LastReading::Present)),
        "the fresh reading is remembered as present"
    );
}

/// T2 (D-4): on the first pass even the authoritative negative only
/// records — a cold registry may simply not be populated yet.
#[def_test]
fn absent_records_without_escalating_on_first_pass() {
    let round = Round::new().book(1, &[7]).report(1, SlotOutcome::Absent);
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(true));
    assert!(
        verdict.teardown.is_empty(),
        "the first pass never dismantles"
    );
    assert_eq!(
        ledger.probe(key(1)).map(|(_, _, last, _)| last),
        Some(Some(LastReading::Absent)),
        "the authoritative negative is recorded"
    );
}

/// T3: after the first pass, Absent escalates in a single round, gracefully
/// (the only reading that proves absence still allows the removal path).
#[def_test]
fn absent_escalates_graceful_after_first_pass() {
    let round = Round::new().book(1, &[7]).report(1, SlotOutcome::Absent);
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    let order = teardown_for(&verdict, 1).expect("absent must tear down in one round");
    assert_eq!(order.channel, TeardownChannel::Graceful);
    assert_eq!(order.devices.as_slice(), &[dev(7)]);
    assert!(ledger.probe(key(1)).is_none(), "escalated slots leave books");
}

/// T4: the first weak round accrues and decides nothing (threshold 2).
#[def_test]
fn unresponsive_first_round_only_accrues() {
    let round = Round::new().book(1, &[7]).report(1, SlotOutcome::Unresponsive);
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert!(
        verdict.teardown.is_empty(),
        "one weak reading must never act"
    );
    assert_eq!(ledger.probe(key(1)).map(|(misses, ..)| misses), Some(1));
}

/// T5: the second weak round tears down hard — two all-ones reads are the
/// strongest removal evidence a plain config read can give.
#[def_test]
fn unresponsive_second_round_tears_hard() {
    let round = Round::new().book(1, &[7]).report(1, SlotOutcome::Unresponsive);
    let (first, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert!(first.teardown.is_empty(), "one weak reading never acts");
    let (verdict, ledger) = ledger_update(&ledger, &round.input(false));
    let order = teardown_for(&verdict, 1).expect("two weak rounds escalate");
    assert_eq!(order.channel, TeardownChannel::Hard);
    assert!(ledger.probe(key(1)).is_none());
}

/// T6: a booked slot with no report starts counting from the books alone;
/// silence is judged against the registry, not against hardware.
#[def_test]
fn silent_booking_starts_the_count() {
    let round = Round::new().book(1, &[7]);
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert!(verdict.teardown.is_empty(), "one silent round is noise");
    assert_eq!(ledger.probe(key(1)).map(|(misses, ..)| misses), Some(1));
}

/// T7: silence escalating after a last-confirmed Present keeps the graceful
/// channel — the driver path was alive at last look.
#[def_test]
fn silent_after_present_tears_graceful() {
    let seen = Round::new().book(1, &[7]).report(1, present(0x1234));
    let (_, ledger) = ledger_update(&MissingLedger::new(), &seen.input(false));
    let gone1 = Round::new().book(1, &[7]);
    let (_, ledger) = ledger_update(&ledger, &gone1.input(false));
    let gone2 = Round::new().book(1, &[7]);
    let (verdict, ledger) = ledger_update(&ledger, &gone2.input(false));
    let order = teardown_for(&verdict, 1).expect("two silent rounds escalate");
    assert_eq!(
        order.channel,
        TeardownChannel::Graceful,
        "last-confirmed present keeps the graceful path"
    );
    assert!(ledger.probe(key(1)).is_none());
}

/// T8: silence escalating after a last-confirmed Unresponsive tears hard —
/// the slot was already not answering.
#[def_test]
fn silent_after_unresponsive_tears_hard() {
    let weak = Round::new().book(1, &[7]).report(1, SlotOutcome::Unresponsive);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &weak.input(false));
    let gone = Round::new().book(1, &[7]);
    let (verdict, _) = ledger_update(&ledger, &gone.input(false));
    let order = teardown_for(&verdict, 1).expect("misses reach the threshold");
    assert_eq!(
        order.channel,
        TeardownChannel::Hard,
        "a slot last read silent is never touched again"
    );
}

/// T9: two silent rounds for a slot that was never confirmed (no last
/// reading at all) take the safe default: hard.
#[def_test]
fn silent_never_confirmed_tears_hard() {
    let first = Round::new().book(1, &[7]);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &first.input(false));
    let second = Round::new().book(1, &[7]);
    let (verdict, _) = ledger_update(&ledger, &second.input(false));
    let order = teardown_for(&verdict, 1).expect("two silent rounds escalate");
    assert_eq!(
        order.channel,
        TeardownChannel::Hard,
        "no confirmed reading means the safe default"
    );
}

/// T10: a transient (invalid-window) mark neither proves presence nor
/// counts toward disappearance — it suspends the round in both directions
/// and flags the entry.
#[def_test]
fn transient_mark_suspends_accrual() {
    let weak = Round::new().book(1, &[7]).report(1, SlotOutcome::Unresponsive);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &weak.input(false));
    let transient = Round::new().book(1, &[7]).mark_invalid(1);
    let (verdict, ledger) = ledger_update(&ledger, &transient.input(false));
    assert!(
        verdict.teardown.is_empty(),
        "a reset window must not burn the budget"
    );
    assert_eq!(
        ledger.probe(key(1)),
        Some((1, true, Some(LastReading::Unresponsive), None)),
        "misses stay, the transient flag is raised"
    );
}

/// T11: the next Present clears the transient flag together with the
/// accrual — recovery closes the window.
#[def_test]
fn present_clears_transient_flag() {
    let transient = Round::new().book(1, &[7]).mark_invalid(1);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &transient.input(false));
    assert_eq!(
        ledger.probe(key(1)).map(|(_, invalid, ..)| invalid),
        Some(true)
    );
    let seen = Round::new().book(1, &[7]).report(1, present(0x1234));
    let (verdict, ledger) = ledger_update(&ledger, &seen.input(false));
    assert!(verdict.teardown.is_empty());
    assert_eq!(
        ledger.probe(key(1)),
        Some((0, false, Some(LastReading::Present), Some(ident(0x1234)))),
        "a recovered slot is a fresh present record"
    );
}

/// T12: a present slot with duplicate registrations reclaims every round
/// until the duplicates are gone: keep the lowest object, name the rest,
/// and never let a victim also ride a same-round teardown.
#[def_test]
fn duplicate_present_reclaims_lowest_wins() {
    let round = Round::new().book(1, &[9, 7]).report(1, present(0x1234));
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert_eq!(verdict.reclaim.len(), 1, "one duplicate slot, one order");
    let order = &verdict.reclaim[0];
    assert_eq!(order.key, key(1));
    assert_eq!(order.keep, dev(7), "lowest registration wins");
    assert_eq!(order.victims.as_slice(), &[dev(9)]);
    for teardown in &verdict.teardown {
        assert!(
            !teardown.devices.contains(&dev(9)),
            "reclaimed objects never appear in a same-round teardown fan-out"
        );
    }
    assert_eq!(
        ledger.probe(key(1)).map(|(misses, ..)| misses),
        Some(0),
        "the over-count slot stays tracked at zero misses"
    );
}

/// T13: escalation of a duplicate slot fans out to every booked object —
/// naming a subset would strand the rest on a dead slot.
#[def_test]
fn escalation_fans_out_all_duplicates() {
    let round = Round::new().book(1, &[7, 9]).report(1, SlotOutcome::Unresponsive);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    let (verdict, _) = ledger_update(&ledger, &round.input(false));
    let order = teardown_for(&verdict, 1).expect("two weak rounds escalate");
    assert_eq!(
        order.devices.as_slice(),
        &[dev(7), dev(9)],
        "the fan-out is the full object set, ordered"
    );
    assert!(
        verdict.reclaim.is_empty(),
        "an escalating slot tears both; there is nothing left to reclaim"
    );
}

/// T14: a teardown propagates to every descendant slot along parent edges,
/// in the same round, leaf-up (descendants before the ancestor that cuts
/// their access path).
#[def_test]
fn teardown_propagates_leaf_up() {
    // chain: dev(3) under dev(2) under dev(1); the child slots are healthy
    // every round, so ONLY the closure can tear them down.
    let round = Round::new()
        .book(1, &[1])
        .book(2, &[2])
        .book(3, &[3])
        .parent(2, 1)
        .parent(3, 2)
        .report(1, SlotOutcome::Unresponsive)
        .report(2, present(0xA2))
        .report(3, present(0xA3));
    let (first, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert!(
        first.teardown.is_empty(),
        "one weak round propagates nothing"
    );
    let (verdict, ledger) = ledger_update(&ledger, &round.input(false));
    assert_eq!(
        verdict.teardown.len(),
        3,
        "the escalating slot pulls its whole subtree"
    );
    let order: Vec<u8> = verdict.teardown.iter().map(|o| o.key.1.device).collect();
    assert_eq!(order, vec![3u8, 2, 1], "leaf-up: deepest slots first");
    assert_eq!(
        verdict.teardown[0].channel,
        TeardownChannel::Hard,
        "descendants inherit the ancestor channel"
    );
    assert_eq!(verdict.teardown[0].devices.as_slice(), &[dev(3)]);
    assert!(
        ledger.probe(key(2)).is_none() && ledger.probe(key(3)).is_none(),
        "closure-added slots leave the ledger too"
    );
}

/// T15: an accrual whose objects no longer exist anywhere on book is stale
/// bookkeeping — garbage-collected without a verdict.
#[def_test]
fn stale_accrual_is_garbage_collected() {
    let first = Round::new().book(1, &[7]);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &first.input(false));
    assert_eq!(ledger.probe(key(1)).map(|(misses, ..)| misses), Some(1));
    // The device was removed by another path; nothing is booked anymore.
    let gone = Round::new();
    let (verdict, ledger) = ledger_update(&ledger, &gone.input(false));
    assert!(
        verdict.teardown.is_empty(),
        "GC names nothing: the objects are already gone"
    );
    assert!(ledger.probe(key(1)).is_none(), "the stale record is dropped");
}

/// T16 (D-4): the first pass that merely finds a booked, unreported slot
/// records it at zero misses — no counting, no verdict.
#[def_test]
fn first_pass_records_silent_bookings_at_zero() {
    let round = Round::new().book(1, &[7]);
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &round.input(true));
    assert!(verdict.teardown.is_empty());
    assert_eq!(
        ledger.probe(key(1)),
        Some((0, false, None, None)),
        "recorded, not counted"
    );
}

/// T17: a Present report whose identity differs from the remembered one is
/// a card swap: the OLD card tears down this round, unconditionally hard
/// (a graceful removal would write to hardware the old device no longer
/// owns), and the new card starts a clean record with its own identity.
#[def_test]
fn card_swap_tears_old_entry_hard() {
    let seen = Round::new().book(1, &[7]).report(1, present(0xAAAA));
    let (_, ledger) = ledger_update(&MissingLedger::new(), &seen.input(false));
    let swapped = Round::new().book(1, &[7]).report(1, present(0xBBBB));
    let (verdict, ledger) = ledger_update(&ledger, &swapped.input(false));
    let order = teardown_for(&verdict, 1).expect("a swap tears the old card down");
    assert_eq!(
        order.channel,
        TeardownChannel::Hard,
        "graceful is undefined once the slot belongs to another card"
    );
    assert!(order.devices.contains(&dev(7)));
    assert_eq!(
        ledger.probe(key(1)),
        Some((0, false, Some(LastReading::Present), Some(ident(0xBBBB)))),
        "the new card owns the next accrual"
    );
}

/// The swap decision needs no weak accrual at all: Present-to-same-Present
/// decides nothing, and a swap back is a swap again.
#[def_test]
fn swap_is_identity_memory_alone() {
    let seen = Round::new().book(1, &[7]).report(1, present(0xAAAA));
    let (first, ledger) = ledger_update(&MissingLedger::new(), &seen.input(false));
    assert!(first.teardown.is_empty(), "same identity is not a swap");
    let swapped = Round::new().book(1, &[7]).report(1, present(0xBBBB));
    let (verdict, ledger) = ledger_update(&ledger, &swapped.input(false));
    assert_eq!(
        verdict.teardown.len(),
        1,
        "the swap decides on identity memory alone"
    );
    assert_eq!(
        teardown_for(&verdict, 1).expect("swapped slot").channel,
        TeardownChannel::Hard
    );
    let settled = Round::new().book(1, &[7]).report(1, present(0xBBBB));
    let (verdict, _) = ledger_update(&ledger, &settled.input(false));
    assert!(
        verdict.teardown.is_empty(),
        "the new card settles; re-confirmation is not a swap"
    );
}

/// Channel contract: the ledger keys reports, books and the universe on the
/// full (BusId, PciSlot) tuple; equal BDFs on different buses never alias.
#[def_test]
fn keys_separate_bus_instances() {
    let other = (BusId::new(2), slot(1));
    let round = Round::new().book(1, &[7]);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &round.input(false));
    assert!(ledger.probe(other).is_none());
    assert!(ledger.probe(key(1)).is_some());
}

/// F1 support: a reclaim victim must never also ride a same-round
/// teardown fan-out. Reachable shape: a duplicate-present slot (reclaim
/// fires) whose booked objects hang below a slot being torn down this
/// round (closure fans the whole book out) — the strip step is what
/// keeps the victim on exactly one list.
#[def_test]
fn reclaim_victim_never_rides_same_round_teardown() {
    // slot 1: duplicate present [7,9] -> reclaim keep 7, victim 9.
    // slot 2: the bridge slot, two weak rounds -> teardown this round.
    // parent edges: BOTH booked objects of slot 1 sit under slot 2's
    // object, so the closure wants to fan [7,9] out as a teardown — and
    // strip must leave only 7 there while 9 stays claimed by reclaim.
    let weak = Round::new()
        .book(1, &[7, 9])
        .book(2, &[5])
        .parent(7, 5)
        .parent(9, 5)
        .report(1, present(0xABCD))
        .report(2, SlotOutcome::Unresponsive);
    let (_, ledger) = ledger_update(&MissingLedger::new(), &weak.input(false));
    let (verdict, _) = ledger_update(&ledger, &weak.input(false));
    let reclaim = verdict
        .reclaim
        .iter()
        .find(|order| order.key == key(1))
        .expect("duplicate slot reclaims");
    assert_eq!(reclaim.keep, dev(7));
    assert_eq!(reclaim.victims.as_slice(), &[dev(9)]);
    let order = teardown_for(&verdict, 1).expect("closure pulls the duplicate slot down too");
    assert!(
        !order.devices.contains(&dev(9)),
        "the reclaim victim was stripped from the same-round fan-out: {:?}",
        order.devices.as_slice()
    );
    assert!(
        order.devices.contains(&dev(7)),
        "the kept object still rides its own closure teardown"
    );
}

/// O2: the swap round must not kill the NEW card. When enumeration has
/// already registered the swapped-in card's object before the ledger
/// round, the book holds old leftover + new object: the teardown names
/// ONLY the objects remembered for the old identity, no reclaim fires
/// (the two objects are not duplicates of one function), and the new
/// generation records its floor.
#[def_test]
fn swap_tears_only_old_generation() {
    let seen = Round::new().book(1, &[7]).report(1, present(0xAAAA));
    let (_, ledger) = ledger_update(&MissingLedger::new(), &seen.input(false));
    // Swap round: same slot answers with a different identity, and the
    // book now carries the old leftover (7) plus the fresh registration
    // (9) of the card that was just inserted.
    let swapped = Round::new().book(1, &[7, 9]).report(1, present(0xBBBB));
    let (verdict, ledger) = ledger_update(&ledger, &swapped.input(false));
    let order = teardown_for(&verdict, 1).expect("a swap tears the old card down");
    assert_eq!(
        order.devices.as_slice(),
        &[dev(7)],
        "the new card's live object must not ride the swap teardown"
    );
    assert_eq!(order.channel, TeardownChannel::Hard);
    assert!(
        verdict.reclaim.is_empty(),
        "cross-generation objects are not same-function duplicates"
    );
    // Later rounds while the executor has not run: the leftover below the
    // floor is a reclaim victim, never the keep — keep must be the new
    // generation's lowest object.
    let settled = Round::new().book(1, &[7, 9]).report(1, present(0xBBBB));
    let (verdict, _) = ledger_update(&ledger, &settled.input(false));
    let reclaim = verdict
        .reclaim
        .iter()
        .find(|order| order.key == key(1))
        .expect("the mixed book is over-counted");
    assert_eq!(reclaim.keep, dev(9), "the new generation's object wins");
    assert_eq!(reclaim.victims.as_slice(), &[dev(7)]);
}

/// Channel: `record_slot` is first-wins, in both directions — a definite
/// reading is never overwritten by a later degraded one, and a silent
/// first vote is not upgraded by a second report in the same round.
#[def_test]
fn record_slot_first_wins() {
    let mut context = EnumerationContext::new();
    context.record_slot(key(1), present(0x1234));
    context.record_slot(key(1), SlotOutcome::Unresponsive);
    context.record_slot(key(2), SlotOutcome::Unresponsive);
    context.record_slot(key(2), present(0x9999));
    let slots = context.slots();
    assert_eq!(slots.len(), 2, "one vote per slot per round");
    assert!(
        matches!(slots[0].1, SlotOutcome::Present { .. }),
        "the first report stands"
    );
    assert!(
        matches!(slots[1].1, SlotOutcome::Unresponsive),
        "monotone in both directions"
    );
}

/// Channel: transient markers are the non-outcome record — the slot gets
/// no vote, only a flag, and repeated marks collapse.
#[def_test]
fn record_transient_is_a_flag_not_a_vote() {
    let mut context = EnumerationContext::new();
    context.record_transient(key(1));
    context.record_transient(key(1));
    assert_eq!(context.slots().len(), 0, "a transient read casts no vote");
    assert_eq!(context.transient_slots(), &[key(1)]);
}

/// The first PCI slice produces no authoritative negatives; assert the
/// ledger does not require one to function (an absent report set alone is
/// a complete round).
#[def_test]
fn empty_reports_are_a_valid_round() {
    let (verdict, ledger) = ledger_update(&MissingLedger::new(), &Round::new().input(false));
    assert!(verdict.teardown.is_empty() && verdict.reclaim.is_empty());
    assert!(
        ledger.probe(key(1)).is_none(),
        "nothing observed, nothing remembered"
    );
}

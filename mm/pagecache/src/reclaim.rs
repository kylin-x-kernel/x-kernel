// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Background reclaim of clean page-cache folios.
//!
//! This is the page-cache side of the PSI reclaim provider: a kswapd-like
//! caller asks for a number of pages and gets back how many were freed. It is
//! not a second writeback path — dirty folios are left for their owner.
//!
//! # What may be reclaimed
//!
//! Only a folio that is simultaneously resident, unlocked, clean and not under
//! writeback is detached. The candidate is re-validated under the mapping index
//! lock after its content lock is taken, which is the same protocol
//! [`crate::MappingPages::invalidate_pages_range`] uses. A folio another task
//! owns is skipped, never waited for: reclaim must not add latency to the
//! owner it is trying to relieve.
//!
//! Unlike a range invalidation, reclaim asserts no byte-range invariant and
//! takes no owner serialization: it detaches individual clean folios, which is
//! what cache eviction means. Detachment releases cache residency and quota;
//! existing pins keep their own backing until they are dropped.
//!
//! # Registration
//!
//! Mappings register a `Weak` to their shared index only after [`enable`] is
//! called, so a kernel without a reclaim consumer never grows the registry.
//! A dropped mapping leaves a dead `Weak` that the next pass prunes.
//!
//! # Ordering and second chance
//!
//! There is no intrusive global LRU: the pass visits mappings in registration
//! order and indexes ascending within a mapping. On top of that it runs a
//! second-chance clock: a folio carries a `REFERENCED` bit set on access
//! (`Folio::mark_referenced`); reclaim clears the bit and skips a
//! marked folio for one pass, evicting it on a later pass only if it was not
//! re-accessed. This approximates least-recently-used eviction without an
//! intrusive list or a hot-path lock, at the cost of one relaxed atomic OR per
//! access. A true LRU (exact ordering, O(1) move-to-front) would still need a
//! folio-lifecycle change; see `WIRING.md`.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use ksync::{Mutex, static_lock};

use crate::{FolioBatch, MappingPages, folio::Folio, mapping_pages::MappingPagesState};

/// Set once a reclaim consumer exists; gates registration and the pass.
static ENABLED: AtomicBool = AtomicBool::new(false);

static_lock! {
    static MAPPINGS: Mutex<Vec<Weak<Mutex<MappingPagesState>>>> = Mutex::new(Vec::new());
}

/// Starts registering mappings for background reclaim.
///
/// Call once from the reclaim consumer's init, before the mappings it should
/// reclaim are created. Mappings that already exist stay unregistered.
pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

/// Returns whether a reclaim consumer has been installed.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Registers one mapping index for reclaim, if a consumer exists.
///
/// Called from mapping construction. The registry keeps only a `Weak`, so it
/// never extends an index's lifetime.
pub(crate) fn register_mapping(state: &Arc<Mutex<MappingPagesState>>) {
    if !enabled() {
        return;
    }
    MAPPINGS.lock().push(Arc::downgrade(state));
}

/// Returns the number of reclaim registrations (live + not-yet-pruned dead).
pub(crate) fn registry_len() -> usize {
    MAPPINGS.lock().len()
}

/// Sums (entries, dirty_marks, writeback_marks, towrite_marks) across live
/// mappings, for leak isolation: marks must stay bounded by the resident folio
/// population; unbounded mark growth with stable folios indicates a derived
/// index that is never pruned.
pub(crate) fn index_totals() -> (usize, usize, usize, usize) {
    let mut totals = (0, 0, 0, 0);
    for state in live_mappings() {
        let s = state.lock();
        totals.0 += s.entries.len();
        totals.1 += s.dirty_marks.len();
        totals.2 += s.writeback_marks.len();
        totals.3 += s.towrite_marks.len();
    }
    totals
}

/// Upgrades the live registrations and prunes the dead ones.
///
/// The registry lock is released before any index is touched, so reclaim never
/// holds it while acquiring a mapping lock.
fn live_mappings() -> Vec<Arc<Mutex<MappingPagesState>>> {
    let mut registry = MAPPINGS.lock();
    let mut live = Vec::new();
    registry.retain(|weak| match weak.upgrade() {
        Some(state) => {
            live.push(state);
            true
        }
        None => false,
    });
    live
}

/// Reclaims up to `target_pages` clean folios, returning the number freed.
///
/// Task context only: it takes mapping index mutexes. Never waits for a folio
/// another task owns, so it cannot block on the I/O it is relieving.
pub fn reclaim(target_pages: u64) -> u64 {
    reclaim_inner(target_pages, false)
}

/// Reclaims clean folios without the second-chance reference grace.
///
/// Under severe byte-heap pressure the background [`reclaim`] clock can keep a
/// continuously-accessed boot working set resident forever (every pass clears
/// `REFERENCED` and skips, but the workload re-marks it before the next pass).
/// This variant evicts an idle, clean, unlocked folio on the first pass,
/// trading refault cost for returning folio metadata and index nodes to the
/// byte heap. It still never touches dirty, locked or writeback folios.
pub fn reclaim_force(target_pages: u64) -> u64 {
    reclaim_inner(target_pages, true)
}

fn reclaim_inner(target_pages: u64, force: bool) -> u64 {
    if !enabled() || target_pages == 0 {
        return 0;
    }
    let mut reclaimed = 0;
    for state in live_mappings() {
        if reclaimed >= target_pages {
            break;
        }
        reclaimed += reclaim_mapping(&state, target_pages - reclaimed, force);
    }
    reclaimed
}

/// Walks one mapping in ascending index order until it yields no more pages.
fn reclaim_mapping(state: &Arc<Mutex<MappingPagesState>>, target_pages: u64, force: bool) -> u64 {
    let mut reclaimed = 0;
    let mut cursor = Some(0);
    let mut batch = FolioBatch::new();
    while reclaimed < target_pages && cursor.is_some() {
        collect_candidates(state, &mut cursor, &mut batch);
        if batch.is_empty() {
            break;
        }
        for candidate in batch.iter() {
            if reclaimed >= target_pages {
                break;
            }
            if discard_if_reclaimable(state, candidate, force) {
                reclaimed += 1;
            }
        }
        batch.clear();
    }
    reclaimed
}

/// Collects the next bounded run of indexes at or after `cursor`.
///
/// Residency is not decided here: the batch only retains references so the
/// folio locks can be taken without holding the index lock.
fn collect_candidates(
    state: &Arc<Mutex<MappingPagesState>>,
    cursor: &mut Option<u64>,
    batch: &mut FolioBatch,
) {
    let Some(start) = *cursor else {
        return;
    };
    let index = state.lock();
    *cursor = None;
    for (&page_index, folio) in index.entries.range(start..) {
        batch.push(folio.clone());
        if batch.is_full() {
            *cursor = page_index.checked_add(1);
            break;
        }
    }
}

/// Detaches one candidate if it is still resident, unlocked, clean and idle.
///
/// Returns whether a page was freed. The content lock is taken first and the
/// index lock second, matching the invalidation protocol; both are re-checked
/// because writeback or a concurrent owner may have changed the folio.
fn discard_if_reclaimable(
    state: &Arc<Mutex<MappingPagesState>>,
    candidate: &Arc<Folio>,
    force: bool,
) -> bool {
    // Second-chance clock: a folio accessed since the last pass is given one
    // pass of grace. Clear its reference and skip it this pass; if it is not
    // re-accessed, the next pass finds it unmarked and evicts it. This is the
    // cheap approximation of LRU that needs no intrusive list or hot-path lock.
    // A forced pass (severe byte-heap pressure) skips the grace and evicts an
    // idle clean folio immediately, accepting the refault cost.
    if candidate.take_referenced() && !force {
        return false;
    }
    let Some(mut folio) = candidate.try_lock() else {
        return false;
    };
    let mut index = state.lock();
    if !index.is_current(folio.index(), candidate) {
        return false;
    }
    if folio.is_under_writeback() || folio.is_dirty() {
        return false;
    }
    MappingPages::discard_folio(&mut index, candidate, &mut folio);
    true
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use alloc::collections::btree_map::BTreeMap;
use core::{
    alloc::Layout,
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};

use backtrace::Backtrace;
use kcpu_slot::cpu_slot_cell;
use kspin::{NoPreemptIrqSave, SpinNoIrq, static_lock};

pub(crate) static TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);

cpu_slot_cell! {
    pub(crate) static IN_GLOBAL_ALLOCATOR: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
}

/// Pins diagnostic tracking to one CPU and restores its recursion marker.
///
/// Tracking deliberately holds IRQs and preemption disabled across the
/// callback. It is a diagnostic-only feature, and this cost avoids migration
/// or interrupt recursion while allocation itself may recursively allocate.
struct TrackingRecursionGuard {
    pin: NoPreemptIrqSave,
}

impl TrackingRecursionGuard {
    fn try_enter() -> Option<Self> {
        let pin = NoPreemptIrqSave::new();
        // The guard fixes the current CPU for the returned reference; the slot
        // contains an atomic, so shared access is valid across readers.
        let marker = IN_GLOBAL_ALLOCATOR.get(&pin);
        (!marker.swap(true, Ordering::AcqRel)).then_some(Self { pin })
    }
}

impl Drop for TrackingRecursionGuard {
    fn drop(&mut self) {
        // `self.pin` still fixes this destructor to the CPU whose marker was
        // set, and the atomic permits shared concurrent access.
        let marker = IN_GLOBAL_ALLOCATOR.get(&self.pin);
        marker.store(false, Ordering::Release);
    }
}

/// Metadata for each allocation made by the global allocator.
#[derive(Debug)]
pub struct AllocationInfo {
    /// Layout of the allocation.
    pub layout: Layout,
    /// Backtrace at the time of allocation.
    pub backtrace: Backtrace,
    /// Generation at which the allocation was made.
    pub generation: u64,
}

pub(crate) struct GlobalState {
    // FIXME: don't know why using HashMap causes crash
    pub map: BTreeMap<usize, AllocationInfo>,
    pub generation: u64,
}

static_lock! {
    static STATE: SpinNoIrq<GlobalState> = SpinNoIrq::new(GlobalState {
        map: BTreeMap::new(),
        generation: 0,
    });
}

/// Enables allocation tracking.
pub fn enable_tracking() {
    TRACKING_ENABLED.store(true, Ordering::SeqCst);
}

/// Disables allocation tracking.
pub fn disable_tracking() {
    TRACKING_ENABLED.store(false, Ordering::SeqCst);
}

/// Returns whether allocation tracking is enabled.
pub fn tracking_enabled() -> bool {
    TRACKING_ENABLED.load(Ordering::SeqCst)
}

pub(crate) fn with_state<R>(f: impl FnOnce(Option<&mut GlobalState>) -> R) -> R {
    if !tracking_enabled() {
        return f(None);
    }
    let Some(_recursion_guard) = TrackingRecursionGuard::try_enter() else {
        return f(None);
    };
    let mut state = STATE.lock();
    f(Some(&mut state))
}

/// Like [`with_state`] but reads the recorded map even when tracking is
/// disabled. Used by the diagnostic dump after a capture window has been
/// closed: with tracking off, other CPUs no longer contend for the tracking
/// lock, so the dump can iterate the map without blocking their allocations.
fn with_state_force<R>(f: impl FnOnce(Option<&mut GlobalState>) -> R) -> R {
    let Some(_recursion_guard) = TrackingRecursionGuard::try_enter() else {
        return f(None);
    };
    let mut state = STATE.lock();
    f(Some(&mut state))
}

/// Drops all recorded allocations. Call after a diagnostic dump so stale
/// entries (whose frees were not observed while tracking was disabled) do not
/// accumulate across windows.
pub fn clear_tracking() {
    with_state_force(|state| {
        if let Some(state) = state {
            state.map.clear();
        }
    });
}

/// Returns the current generation of the global allocator.
///
/// The generation is incremented every time a new allocation is made. It
/// can be utilized to track the changes in the allocation state over time.
///
/// See [`allocations_in`].
pub fn current_generation() -> u64 {
    STATE.lock().generation
}

/// Visits all allocations made by the global allocator within the given
/// generation range.
pub fn allocations_in(range: Range<u64>, visitor: impl FnMut(&AllocationInfo)) {
    with_state(|state| {
        let Some(state) = state else {
            return;
        };
        state
            .map
            .values()
            .filter(move |info| range.contains(&info.generation))
            .for_each(visitor)
    });
}

/// Groups live allocations made within `range` by their raw stack-frame
/// signature and prints the largest categories (bytes, count, raw return
/// addresses to symbolicate offline). Diagnostic aid for locating kernel heap
/// growth.
///
/// The grouping uses a fixed stack table and performs **no heap allocation
/// while holding the tracking lock**: allocating under that IRQ-off lock could
/// request a TLB-shootdown IPI answered by another CPU that is itself spinning
/// on the lock, deadlocking the boot. Requires tracking to have been enabled
/// across the window so the allocations are recorded.
pub fn dump_categories(range: Range<u64>) {
    use alloc::{format, string::String};

    use klogger::kprintln;

    const SLOTS: usize = 64;
    const IPS: usize = 6;
    #[derive(Clone, Copy)]
    struct Group {
        hash: u64,
        bytes: usize,
        count: usize,
        ips: [usize; IPS],
        nips: usize,
    }
    const EMPTY: Group = Group {
        hash: 0,
        bytes: 0,
        count: 0,
        ips: [0; IPS],
        nips: 0,
    };
    let mut groups = [EMPTY; SLOTS];

    with_state_force(|state| {
        let Some(state) = state else {
            return;
        };
        for info in state
            .map
            .values()
            .filter(|info| range.contains(&info.generation))
        {
            // FNV-1a over the raw frame IPs identifies an allocation site.
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            let mut ips = [0usize; IPS];
            let mut nips = 0;
            if let Some(frames) = info.backtrace.raw_frames() {
                for (idx, frame) in frames.iter().enumerate() {
                    hash ^= frame.ip as u64;
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                    if idx < IPS {
                        ips[idx] = frame.ip;
                        nips = idx + 1;
                    }
                }
            }
            if hash == 0 {
                hash = 1;
            }
            let mut slot = (hash as usize) % SLOTS;
            for _ in 0..SLOTS {
                let group = &mut groups[slot];
                if group.hash == 0 {
                    *group = Group {
                        hash,
                        bytes: info.layout.size(),
                        count: 1,
                        ips,
                        nips,
                    };
                    break;
                }
                if group.hash == hash {
                    group.bytes += info.layout.size();
                    group.count += 1;
                    break;
                }
                slot = (slot + 1) % SLOTS;
            }
        }
    });

    // Insertion sort by bytes descending (stack-only, no allocation).
    for i in 1..SLOTS {
        let mut j = i;
        while j > 0 && groups[j - 1].bytes < groups[j].bytes {
            groups.swap(j - 1, j);
            j -= 1;
        }
    }

    kprintln!(
        "=== kalloc live-alloc categories (gen {}..{}) ===",
        range.start,
        range.end
    );
    for group in groups.iter().take(25) {
        if group.count == 0 {
            continue;
        }
        let mut sites = String::new();
        for idx in 0..group.nips {
            if idx > 0 {
                sites.push(' ');
            }
            sites.push_str(&format!("{:#x}", group.ips[idx]));
        }
        if sites.is_empty() {
            sites.push_str("<unknown>");
        }
        kprintln!("  {} bytes, {} allocs, {sites}", group.bytes, group.count);
    }
}

unittest::path_mod_test!(pub mod tests_tracking, "../ut-tests/tracking.rs");

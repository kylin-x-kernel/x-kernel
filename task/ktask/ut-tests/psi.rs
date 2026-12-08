// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Stall-interval classification and billing.
//!
//! These exercise the population math on a local [`Population`] with an
//! explicit non-idle snapshot, so they neither install the global sink nor
//! mutate the global counters that a running kernel samples.

use core::sync::atomic::{AtomicU64, Ordering};

use unittest::{assert, assert_eq, def_test};

use super::*;

/// Recorded deltas indexed by `resource.index() * 2 + population`.
static RECORDED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn record(resource: StallResource, population: StallPopulation, duration_ns: u64) {
    let index = resource.index() * 2
        + match population {
            StallPopulation::Some => 0,
            StallPopulation::Full => 1,
        };
    RECORDED[index].fetch_add(duration_ns, Ordering::Relaxed);
}

fn recorded(resource: StallResource, population: StallPopulation) -> u64 {
    let index = resource.index() * 2
        + match population {
            StallPopulation::Some => 0,
            StallPopulation::Full => 1,
        };
    RECORDED[index].swap(0, Ordering::Relaxed)
}

fn empty_population() -> Population {
    Population {
        nr_stalled: [0; StallResource::COUNT],
        some_since_ns: [0; StallResource::COUNT],
        full_since_ns: [0; StallResource::COUNT],
    }
}

#[def_test]
fn idle_population_arms_nothing() {
    let mut pop = empty_population();
    arm_locked(&mut pop, 1_000, 4);
    assert_eq!(pop.some_since_ns, [0; StallResource::COUNT]);
    assert_eq!(pop.full_since_ns, [0; StallResource::COUNT]);
}

#[def_test]
fn partial_stall_arms_some_only() {
    let mut pop = empty_population();
    pop.nr_stalled[StallResource::Memory.index()] = 1;
    arm_locked(&mut pop, 1_000, 4);
    let memory = StallResource::Memory.index();
    assert_eq!(pop.some_since_ns[memory], 1_000);
    assert_eq!(pop.full_since_ns[memory], 0);
}

#[def_test]
fn whole_machine_stall_arms_both() {
    let mut pop = empty_population();
    pop.nr_stalled[StallResource::Io.index()] = 3;
    arm_locked(&mut pop, 2_000, 3);
    let io = StallResource::Io.index();
    assert_eq!(pop.some_since_ns[io], 2_000);
    assert_eq!(pop.full_since_ns[io], 2_000);
}

#[def_test]
fn no_nonidle_task_is_not_full() {
    // An idle machine has nothing that wants to run, so it is not stalled.
    let mut pop = empty_population();
    pop.nr_stalled[StallResource::Memory.index()] = 0;
    arm_locked(&mut pop, 5_000, 0);
    let memory = StallResource::Memory.index();
    assert_eq!(pop.some_since_ns[memory], 0);
    assert_eq!(pop.full_since_ns[memory], 0);
}

#[def_test]
fn settle_bills_elapsed_then_rearm_restarts_the_interval() {
    // One test owns RECORDED: the harness may run tests in parallel.
    let mut pop = empty_population();
    pop.nr_stalled[StallResource::Memory.index()] = 2;
    arm_locked(&mut pop, 1_000, 2);

    // 500ns of whole-machine memory stall is billed to both populations.
    settle_locked(&pop, 1_500, record);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Some), 500);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Full), 500);

    // Re-arming at the same instant bills nothing further.
    arm_locked(&mut pop, 1_500, 2);
    settle_locked(&pop, 1_500, record);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Some), 0);

    // One task stops stalling: `some` continues, `full` ends.
    pop.nr_stalled[StallResource::Memory.index()] = 1;
    arm_locked(&mut pop, 1_500, 2);
    settle_locked(&pop, 1_800, record);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Some), 300);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Full), 0);

    // The last task stops: neither population accrues any more.
    pop.nr_stalled[StallResource::Memory.index()] = 0;
    arm_locked(&mut pop, 1_800, 2);
    settle_locked(&pop, 2_400, record);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Some), 0);
    assert_eq!(recorded(StallResource::Memory, StallPopulation::Full), 0);
    assert!(pop.some_since_ns.iter().all(|&since| since == 0));
}

#[def_test]
fn resource_bits_are_distinct() {
    let bits = [
        StallResource::Memory.bit(),
        StallResource::Cpu.bit(),
        StallResource::Io.bit(),
    ];
    assert_eq!(bits.iter().fold(0u8, |acc, bit| acc | bit), 0b111);
}

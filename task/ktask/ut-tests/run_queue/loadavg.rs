// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::{assert, assert_eq, def_test};

use super::{History, ONE, PERIOD_NS};

#[def_test]
fn one_active_task_matches_linux_first_sample() {
    let mut history = History::new();
    history.update(PERIOD_NS - 1, 1);
    assert_eq!(history.averages, [0; 3]);
    history.update(PERIOD_NS, 1);
    assert_eq!(history.averages, [164, 34, 11]);
    history.update(PERIOD_NS, 12);
    assert_eq!(history.averages, [164, 34, 11]);
    history.update(2 * PERIOD_NS, 1);
    assert_eq!(history.averages, [315, 68, 22]);
}

#[def_test]
fn missed_idle_samples_decay_before_first_wake() {
    let mut history = History::new();
    history.update(100_000 * PERIOD_NS, 2);
    assert_eq!(history.averages, [2 * ONE; 3]);
    // No timer interrupts while idle. A wake must not backdate its new load.
    history.update(200_000 * PERIOD_NS, 0);
    assert_eq!(history.averages, [0; 3]);
    history.update(200_000 * PERIOD_NS, 1);
    assert_eq!(history.averages, [0; 3]);
    history.update(200_001 * PERIOD_NS, 1);
    assert_eq!(history.averages, [164, 34, 11]);
}

#[def_test]
fn time_correction_cannot_resample_an_old_period() {
    let mut history = History::new();
    history.update(3 * PERIOD_NS, 1);
    let old = history.averages;
    history.update(2 * PERIOD_NS, 9);
    history.update(3 * PERIOD_NS, 9);
    assert_eq!(history.averages, old);
}

#[def_test]
fn duplicate_and_frozen_wake_do_not_transfer_a_blocked_charge() {
    use super::BlockedLoad;
    use crate::TaskState;

    let charge = BlockedLoad::new();
    for state in [TaskState::Blocked, TaskState::BlockedKillable] {
        charge.enter(state, false);
        assert!(charge.is_charged());
        charge.leave();
        charge.leave();
        assert!(!charge.is_charged());
    }
    for (state, idle_wait) in [
        (TaskState::BlockedInterruptible, false),
        (TaskState::Frozen, false),
        (TaskState::Blocked, true),
    ] {
        charge.enter(state, idle_wait);
        assert!(!charge.is_charged());
    }
}

#[def_test]
fn concurrent_sampling_charges_a_boundary_once() {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use kspin::SpinNoIrq;

    let counters = Arc::new((
        AtomicU64::new(PERIOD_NS),
        SpinNoIrq::new(History::new()),
        AtomicUsize::new(0),
    ));
    let worker = |cpu| {
        let counters = counters.clone();
        crate::spawn(move || {
            if kcpu_id_map::nr_cpus() >= 2 {
                let mut mask = crate::KCpuMask::new();
                mask.set(cpu, true);
                crate::set_current_affinity(mask);
            }
            super::sample_if_due(PERIOD_NS, &counters.0, &counters.1, || {
                counters.2.fetch_add(1, Ordering::Relaxed);
                1
            });
        })
    };
    let first = worker(0);
    let second = worker(1);
    assert_eq!(first.join(), 0);
    assert_eq!(second.join(), 0);
    assert_eq!(counters.2.load(Ordering::Relaxed), 1);
    assert_eq!(counters.1.lock().averages, [164, 34, 11]);
}

#[def_test(serial)]
fn composite_signal_wait_excludes_only_its_own_park() {
    use core::future::pending;

    use crate::{
        TaskState,
        future::{block_on, interruptible},
    };

    let waiter = crate::spawn(|| {
        let _ = block_on(interruptible(pending::<()>()));
    });
    for _ in 0..10_000 {
        if waiter.state() == TaskState::Blocked {
            break;
        }
        crate::yield_now();
    }
    let parked = waiter.state() == TaskState::Blocked;
    let was_charged = waiter.uninterruptible_load.is_charged();
    waiter.interrupt();
    assert_eq!(waiter.join(), 0);
    assert!(parked);
    assert!(!was_charged);
}

#[def_test(serial)]
fn uninterruptible_completion_is_charged_until_wake() {
    use alloc::sync::Arc;

    use crate::{TaskState, WaitQueue};

    let event = Arc::new(WaitQueue::new());
    let finished = Arc::new(core::sync::atomic::AtomicBool::new(false));
    let waiter = crate::spawn({
        let event = event.clone();
        let finished = finished.clone();
        move || event.wait_until(|| finished.load(core::sync::atomic::Ordering::Acquire))
    });
    for _ in 0..10_000 {
        if waiter.state() == TaskState::Blocked {
            break;
        }
        crate::yield_now();
    }
    let parked = waiter.state() == TaskState::Blocked;
    let was_charged = waiter.uninterruptible_load.is_charged();
    finished.store(true, core::sync::atomic::Ordering::Release);
    event.notify_all(true);
    assert_eq!(waiter.join(), 0);
    assert!(parked);
    assert!(was_charged);
    assert!(!waiter.uninterruptible_load.is_charged());
}

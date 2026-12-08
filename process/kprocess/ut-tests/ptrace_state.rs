// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::{assert, assert_eq, def_test};

use super::{PtraceState, REG_RIP, REG_RSP, SIGINFO_SLOTS, USER_REGS_SLOTS};

#[def_test]
fn unpublished_snapshot_reads_none() {
    let state = PtraceState::new();
    assert!(state.regs().is_none());
    assert!(state.siginfo().is_none());
    assert_eq!(state.tracer(), 0);
}

#[def_test]
fn published_regs_round_trip_in_user_regs_order() {
    let state = PtraceState::new();
    let mut regs = [0_u64; USER_REGS_SLOTS];
    regs[REG_RIP] = 0x7ffd_3ce8_4dd0;
    regs[REG_RSP] = 0x7fff_ffff_c7a0;
    state.publish_regs(regs);

    let read = state.regs().unwrap();
    assert_eq!(read[REG_RIP], 0x7ffd_3ce8_4dd0);
    assert_eq!(read[REG_RSP], 0x7fff_ffff_c7a0);
}

#[def_test]
fn published_siginfo_round_trips() {
    let state = PtraceState::new();
    let mut siginfo = [0_u64; SIGINFO_SLOTS];
    // slot0 = signo | errno<<32, slot1 = code, slot2 = fault address.
    siginfo[0] = 11; // SIGSEGV
    siginfo[1] = 1; // SEGV_MAPERR
    siginfo[2] = 0; // VA0 null dereference
    state.publish_siginfo(siginfo);

    let read = state.siginfo().unwrap();
    assert_eq!(read[0], 11);
    assert_eq!(read[1], 1);
    assert_eq!(read[2], 0);
}

#[def_test]
fn tracer_attachment_round_trips_and_clears() {
    let state = PtraceState::new();
    state.set_tracer(4242);
    assert_eq!(state.tracer(), 4242);
    state.set_tracer(0);
    assert_eq!(state.tracer(), 0);
}

#[def_test]
fn signal_stop_round_trips_and_clears() {
    let state = PtraceState::new();
    assert_eq!(state.stop_signal(), 0);
    state.set_stop_signal(11); // SIGSEGV
    assert_eq!(state.stop_signal(), 11);
    state.clear_stop_signal();
    assert_eq!(state.stop_signal(), 0);
}

#[def_test]
fn resume_event_wake_is_observable() {
    let state = PtraceState::new();
    // A fresh resume event has no waiters; wake returns 0 and is a no-op.
    assert_eq!(state.resume_event().wake(), 0);
    state.wake_resume();
}
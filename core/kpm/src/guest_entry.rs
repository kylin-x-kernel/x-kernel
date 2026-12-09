// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Credentials for x86 firmware entry and the subsequent AP restart.

use kdevmanager::power::SuspendedDevices;
use kerrno::KResult;
use khal::time::MonotonicSuspendToken;
use kspin::NoPreemptIrqSave;
use ktask::{cpu_park::ParkedCpus, timer_suspend::LocalTimerSuspend};

/// The coordinator keeps its acknowledged remote callbacks, suspended devices,
/// local timer, frozen monotonic clock and IRQ guard alive across firmware.
pub struct QuiescedGuest<'a> {
    _cpus: &'a ParkedCpus,
    _devices: &'a SuspendedDevices<'a>,
    _events: &'a LocalTimerSuspend,
    _clock: &'a MonotonicSuspendToken,
    _critical: &'a NoPreemptIrqSave,
}

/// The boot CPU has returned from firmware; the same exclusions remain live.
pub struct ReturnedGuest<'a> {
    _quiesced: QuiescedGuest<'a>,
}

/// Hardware operations callable only with coordinator-issued phase credentials.
#[kiface::interface]
pub trait GuestEntryIf {
    /// Saves the boot CPU and enters the prepared firmware sleep state.
    fn enter(phase: &mut QuiescedGuest<'_>) -> KResult;
    /// Restarts the saved remote contexts behind their callback barriers.
    fn restart(phase: &mut ReturnedGuest<'_>) -> KResult;
}

pub(super) fn enter_and_restart(
    cpus: &ParkedCpus,
    devices: &SuspendedDevices<'_>,
    events: &LocalTimerSuspend,
    clock: &MonotonicSuspendToken,
    critical: &NoPreemptIrqSave,
) -> KResult {
    let mut phase = QuiescedGuest {
        _cpus: cpus,
        _devices: devices,
        _events: events,
        _clock: clock,
        _critical: critical,
    };
    let entered = GuestEntryIf::enter(&mut phase);
    assert!(
        GuestEntryIf::restart(&mut ReturnedGuest { _quiesced: phase }).is_ok(),
        "guest CPU restoration failed"
    );
    entered
}

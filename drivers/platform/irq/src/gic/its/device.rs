// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! ITS devid/eventid ownership and coarse command-completion state.
//!
//! The teardown sequence is built here so [3] can execute it without
//! re-deriving the order; the property mask/clean step precedes this list.
//!
//! The allocator is the only component allowed to mint a hardware device ID or
//! event ID. Devid 0 is permanently reserved: QEMU's CPU-generated
//! `GITS_TRANSLATER` write uses requester ID 0, so the LPI end-to-end fixture
//! needs it as an explicit test key. The production allocator must never hand
//! it out, and a full-space scan test proves that property mechanically.

/// Maximum devid slots represented by the fixed allocator.
pub(super) const MAX_DEVICES: usize = 256;
/// Maximum event IDs per device; the B2c policy caps vectors at 16.
pub(super) const MAX_EVENTS_PER_DEVICE: usize = 64;
const DEVID_BITSET_WORDS: usize = MAX_DEVICES / 64;

/// Lifecycle state advanced only after the corresponding command completes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DeviceState {
    /// Devid/ITT reserved; MAPD has not completed.
    Reserved,
    /// MAPD and its SYNC completed.
    Bound,
    /// MAPTI and its SYNC completed for at least one event.
    Active,
    /// Device owner stopped; DISCARD/teardown is in progress.
    Quiescing,
}

#[derive(Clone, Copy)]
struct DeviceSlot {
    event_count: usize,
    state: DeviceState,
    used_events: u64,
}

/// Fixed-capacity ITS hardware-key allocator.
pub(super) struct DeviceAllocator {
    max_devices: usize,
    max_vectors: usize,
    devids: [u64; DEVID_BITSET_WORDS],
    slots: [Option<DeviceSlot>; MAX_DEVICES],
}

impl DeviceAllocator {
    /// Creates an allocator with devid 0 permanently reserved.
    pub(super) fn new(max_devices: usize, max_vectors: usize) -> Self {
        assert!(max_devices <= MAX_DEVICES);
        let mut devids = [0u64; DEVID_BITSET_WORDS];
        // Bit 0 is reserved for the explicit QEMU translater fixture. The
        // allocator scan starts at 1 and also asserts this invariant.
        devids[0] = 1;
        Self {
            max_devices,
            max_vectors: max_vectors.min(MAX_EVENTS_PER_DEVICE),
            devids,
            slots: [None; MAX_DEVICES],
        }
    }

    /// Reserves an adapter-selected devid with `event_count` event slots.
    ///
    /// Devid 0 and an already-reserved devid are rejected. The allocator never
    /// chooses a devid itself; msi-map/Requester ID is the owner.
    pub(super) fn reserve_devid(&mut self, devid: u32, event_count: usize) -> bool {
        if devid == 0 || event_count == 0 || event_count > self.max_vectors {
            return false;
        }
        let Ok(index) = usize::try_from(devid) else {
            return false;
        };
        if index >= self.max_devices {
            return false;
        }
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        if self.devids[word] & bit != 0 {
            return false;
        }
        self.devids[word] |= bit;
        self.slots[index] = Some(DeviceSlot {
            event_count,
            state: DeviceState::Reserved,
            used_events: 0,
        });
        true
    }

    /// Claims one event for a bound/active device.
    pub(super) fn bind_event(&mut self, devid: u32, event: u32) -> bool {
        let slot = self.slot_mut(devid);
        let Some(slot) = slot else {
            return false;
        };
        if !matches!(slot.state, DeviceState::Bound | DeviceState::Active) {
            return false;
        }
        let Ok(event) = usize::try_from(event) else {
            return false;
        };
        if event >= slot.event_count || slot.used_events & (1u64 << event) != 0 {
            return false;
        }
        slot.used_events |= 1u64 << event;
        true
    }

    /// Marks a reserved device bound after MAPD+SYNC completes.
    pub(super) fn mark_bound(&mut self, devid: u32) -> bool {
        let Some(slot) = self.slot_mut(devid) else {
            return false;
        };
        if slot.state != DeviceState::Reserved {
            return false;
        }
        slot.state = DeviceState::Bound;
        true
    }

    /// Marks a bound device active after MAPTI+SYNC completes.
    pub(super) fn mark_active(&mut self, devid: u32) -> bool {
        let Some(slot) = self.slot_mut(devid) else {
            return false;
        };
        if !matches!(slot.state, DeviceState::Bound | DeviceState::Active) {
            return false;
        }
        slot.state = DeviceState::Active;
        true
    }

    /// Starts teardown only after the device owner has stopped production.
    #[cfg(unittest)]
    pub(super) fn mark_quiescing(&mut self, devid: u32) -> bool {
        let Some(slot) = self.slot_mut(devid) else {
            return false;
        };
        if !matches!(slot.state, DeviceState::Bound | DeviceState::Active) {
            return false;
        }
        slot.state = DeviceState::Quiescing;
        true
    }

    /// Releases one event only after DISCARD+SYNC completed.
    pub(super) fn release_event(&mut self, devid: u32, event: u32) -> bool {
        let Some(slot) = self.slot_mut(devid) else {
            return false;
        };
        if !matches!(
            slot.state,
            DeviceState::Bound | DeviceState::Active | DeviceState::Quiescing
        ) {
            return false;
        }
        let Some(event) = usize::try_from(event).ok() else {
            return false;
        };
        if event >= slot.event_count || slot.used_events & (1u64 << event) == 0 {
            return false;
        }
        slot.used_events &= !(1u64 << event);
        true
    }

    /// Releases one event and, under the same guard, quiesces the device when
    /// that was the last event. Returns `None` when the event did not belong to
    /// the device, `Some(false)` when siblings remain, `Some(true)` when the
    /// caller must now send MAPD-invalid and release the devid.
    pub(super) fn release_event_and_quiesce_if_last(
        &mut self,
        devid: u32,
        event: u32,
    ) -> Option<bool> {
        if !self.release_event(devid, event) {
            return None;
        }
        let slot = self.slot_mut(devid)?;
        if slot.used_events != 0 {
            return Some(false);
        }
        if !matches!(slot.state, DeviceState::Bound | DeviceState::Active) {
            return None;
        }
        slot.state = DeviceState::Quiescing;
        Some(true)
    }

    /// Rolls back a reservation after MAPD failed before Bound.
    pub(super) fn abort_devid(&mut self, devid: u32) -> bool {
        let Some(slot) = self.slot(devid) else {
            return false;
        };
        if slot.state != DeviceState::Reserved || slot.used_events != 0 {
            return false;
        }
        self.slots[devid as usize] = None;
        let word = devid as usize / 64;
        let bit = 1u64 << (devid as usize % 64);
        self.devids[word] &= !bit;
        true
    }

    /// Releases a devid only after every event has been released and the
    /// trailing MAPD-invalid SYNC has completed.
    pub(super) fn release_devid(&mut self, devid: u32) -> bool {
        let Some(slot) = self.slot_mut(devid) else {
            return false;
        };
        if slot.used_events != 0 || slot.state != DeviceState::Quiescing {
            return false;
        }
        self.slots[devid as usize] = None;
        let word = devid as usize / 64;
        let bit = 1u64 << (devid as usize % 64);
        self.devids[word] &= !bit;
        true
    }

    pub(super) fn state(&self, devid: u32) -> Option<DeviceState> {
        self.slot(devid).map(|slot| slot.state)
    }

    #[cfg(unittest)]
    pub(super) fn has_events(&self, devid: u32) -> bool {
        self.slot(devid).is_some_and(|slot| slot.used_events != 0)
    }

    fn slot(&self, devid: u32) -> Option<&DeviceSlot> {
        let devid = usize::try_from(devid).ok()?;
        if devid == 0 || devid >= self.max_devices {
            return None;
        }
        self.slots[devid].as_ref()
    }

    fn slot_mut(&mut self, devid: u32) -> Option<&mut DeviceSlot> {
        let devid = usize::try_from(devid).ok()?;
        if devid == 0 || devid >= self.max_devices {
            return None;
        }
        self.slots[devid].as_mut()
    }
}

/// Event-level teardown commands after the property byte has been disabled:
/// INV+SYNC, then DISCARD+SYNC. The device MAPD-invalid batch is separate and
/// sent only after the last event is gone.
pub(super) fn event_teardown_commands(
    devid: u32,
    event: u32,
    sync_target: u64,
) -> [arm_gic_driver::v3::ItsCommand; 4] {
    use arm_gic_driver::v3::ItsCommand;
    [
        ItsCommand::inv(devid, event),
        ItsCommand::sync(sync_target),
        ItsCommand::discard(devid, event),
        ItsCommand::sync(sync_target),
    ]
}

/// Device-level MAPD-invalid batch, sent only after the last event is gone.
pub(super) fn device_invalidate_commands(
    devid: u32,
    itt_phys: u64,
    sync_target: u64,
) -> [arm_gic_driver::v3::ItsCommand; 2] {
    use arm_gic_driver::v3::ItsCommand;
    [
        ItsCommand::mapd(devid, itt_phys, 0, false),
        ItsCommand::sync(sync_target),
    ]
}

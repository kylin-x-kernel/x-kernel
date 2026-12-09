// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bus backend abstraction.
//!
//! Each bus instance kind (PCI, platform) implements [`BusBackend`] to
//! enumerate devices into the driver core. Multiple backends
//! can coexist at runtime, replacing the previous compile-time bus selection.

use driver_base::DriverResult;
use kdevice::{BusId, BusTypeId};

use crate::enumeration::EnumerationContext;

/// Raw identity a PCI endpoint reports through its configuration header:
/// the dword at 0x0 (vendor/device) and the dword at 0x8 (class/header).
///
/// This is the *identity* of whatever currently answers at a slot, distinct
/// from the slot's address ([`crate::bus::slot_evidence::PciSlot`]): a card
/// swap keeps the address and changes the identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct SlotIdentity {
    /// Raw config dword at offset 0x0.
    pub(crate) vendor_device: u32,
    /// Raw config dword at offset 0x8.
    pub(crate) class_header: u32,
}

/// One round's observation of one slot, produced by a bus backend during
/// (re)enumeration. Carries facts, not policies: what the slot said, never
/// what should be done about it.
///
/// "No report" is deliberately not a variant — absence from the report set
/// is judged by the ledger, so a backend that read nothing cannot
/// accidentally vote.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SlotOutcome {
    /// Header reads are valid and a device answers; `identity` is the raw
    /// double-dword read this round.
    Present {
        /// Identity read from the config header this round.
        identity: SlotIdentity,
    },
    /// Both config dwords (0x0 and 0x8) agree on all-ones: the slot is
    /// reachable but the endpoint stopped answering — a removal is the
    /// leading explanation, yet a device held in reset reads the same.
    Unresponsive,
    /// Authoritative negative: the slot was reachable, the read was valid,
    /// and trusted information says nothing is inserted. A backend emits
    /// this only with a real source (native hotplug or hypervisor event);
    /// a PCI config read alone never yields `Absent`.
    #[cfg_attr(
        not(unittest),
        expect(
            dead_code,
            reason = "CG-024-lint-exceptions: dead_code: no in-tree event source produces \
                      authoritative negatives yet (native hotplug / hypervisor); the ledger \
                      already consumes the variant (slot_evidence::on_absent), only a constructor \
                      is pending"
        )
    )]
    Absent,
}

/// A bus backend that can enumerate devices.
///
/// Implementations call into the shared device core through [`EnumerationContext`]
/// so discovery emits `DeviceDesc`s; the driver core publishes `DeviceObject`s
/// only after descriptor probe succeeds.
pub trait BusBackend: Send {
    /// Human-readable name of this bus instance (e.g. `"pci"`,
    /// `"platform"`).
    fn name(&self) -> &'static str;

    /// The bus type identifier for driver matching.
    fn bus_type_id(&self) -> BusTypeId;

    /// Optional one-time setup before the first enumeration pass.
    fn early_init(&mut self) -> DriverResult {
        Ok(())
    }

    /// Test hook: driver handles the backend holds for enumeration.
    ///
    /// Only the default PCI backend returns its synthetic host/bridge
    /// handles; every other backend keeps the default. Compiled only for
    /// unit tests so the production trait stays unchanged.
    #[cfg(unittest)]
    fn pci_driver_handles(
        &self,
    ) -> Option<(
        alloc::sync::Arc<kdevice::DriverObject>,
        alloc::sync::Arc<kdevice::DriverObject>,
    )> {
        None
    }

    /// Enumerate devices on this bus and register them in `context`.
    fn enumerate(&mut self, context: &mut EnumerationContext, bus_id: BusId) -> DriverResult;

    /// Re-scan this bus for hot-plugged or removed devices.
    ///
    /// Default behaviour re-runs [`BusBackend::enumerate`]; backends that can
    /// distinguish new arrivals from already-published devices should override
    /// this hook to avoid duplicate descriptors.
    fn rescan(&mut self, context: &mut EnumerationContext, bus_id: BusId) -> DriverResult {
        self.enumerate(context, bus_id)
    }

    /// Tear down this bus instance.
    ///
    /// Default is a no-op so backends opt in to remove support incrementally.
    /// A complete implementation removes every device the backend published,
    /// releases any bus-level resources, and leaves the backend in a state
    /// where [`BusBackend::enumerate`] could be called again from scratch.
    fn remove(&mut self, _bus_id: BusId) -> DriverResult {
        Ok(())
    }

    /// Stop the bus from producing new events (interrupts, hot-plug, etc.).
    ///
    /// Default is a no-op. Backends that drive real hardware controllers
    /// should override this to mask controller interrupts and pause any
    /// background scanners before system shutdown or suspend.
    fn quiesce(&mut self, _bus_id: BusId) -> DriverResult {
        Ok(())
    }
}

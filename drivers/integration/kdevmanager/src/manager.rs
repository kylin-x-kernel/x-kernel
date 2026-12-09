// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Unified device discovery manager.

use alloc::collections::{BTreeMap, BTreeSet};
use core::sync::atomic::{AtomicBool, Ordering};

use driver_base::{DriverError, DriverResult};
use drvcore::{DeviceId, DeviceLocation};
use ksync::Mutex;
use lazyinit::LazyInit;
use smallvec::SmallVec;

use crate::{
    bus::{
        backend::SlotOutcome,
        manager::{BusManager, default_bus_manager},
        slot_evidence::{LedgerKey, MissingLedger, PciSlot, RoundInput, ledger_update},
    },
    driver_registry,
    enumeration::{BookedObject, EnumerationContext},
};

/// Detach one booked slot occupant for good: unbind the object (running the
/// driver's removal path while the hardware is still reachable), then
/// unregister the descriptor. Managed removal alone only requeues the
/// descriptor to `Pending` — it would keep occupying the slot in every
/// later registry snapshot, so the unregister half is what actually frees
/// the slot. `BadState`/`NotFound` on either half mean "already detached",
/// not failure.
fn detach_booked(booked: BookedObject) -> bool {
    match drvcore::remove_device_managed(booked.device) {
        // BadState/InvalidInput cover "never bound", "already requeued" and
        // "already gone" — for all of them the unbind half is satisfied (the
        // executor runs in manager task context after the bus lock dropped,
        // never re-entering a probe on this task). Anything else (a busy
        // object, an in-flight failure) keeps the slot unclean for retry.
        Ok(()) | Err(DriverError::InvalidInput | DriverError::BadState) => {}
        Err(error) => {
            log::error!(
                "publication gate: unbind of {:?} failed: {:?} (slot stays under observation, \
                 retried next round)",
                booked.device,
                error
            );
            return false;
        }
    }
    match drvcore::unregister_device_desc(booked.desc) {
        // InvalidInput = the descriptor is already off the books.
        Ok(()) | Err(DriverError::InvalidInput) => true,
        Err(error) => {
            log::error!(
                "publication gate: unregister of {:?} failed: {:?} (slot stays under observation, \
                 retried next round)",
                booked.desc,
                error
            );
            false
        }
    }
}

static DEVICE_MANAGER: LazyInit<DeviceManager> = LazyInit::new();

/// Long-lived device manager that owns bus instances and registered drivers.
pub struct DeviceManager {
    bus_mgr: Mutex<BusManager>,
    driver_registrar: driver_registry::DriverRegistrar,
    /// Disappearance ledger state (M4-R4). Updated once per rescan round;
    /// never read by anything that executes — the verdicts are observable
    /// only until the teardown executor slice lands.
    slot_ledger: Mutex<MissingLedger>,
    /// Until the first rescan round completes, the ledger builds books but
    /// never dismantles on first sight (the registry may simply not be
    /// populated yet).
    first_slot_pass: AtomicBool,
}

impl DeviceManager {
    /// Create a manager with the default bus instances and built-in drivers.
    pub fn new() -> Self {
        let mut manager = Self {
            bus_mgr: Mutex::new(default_bus_manager()),
            driver_registrar: driver_registry::DriverRegistrar::new(),
            slot_ledger: Mutex::new(MissingLedger::new()),
            first_slot_pass: AtomicBool::new(true),
        };
        manager.register_default_drivers();
        manager
    }

    fn register_default_drivers(&mut self) {
        #[cfg(feature = "virtio")]
        driver_registry::virtio::register_all(&mut self.driver_registrar);

        #[cfg(feature = "char")]
        driver_registry::char::register_all(&mut self.driver_registrar);

        driver_registry::register_platform_drivers(&mut self.driver_registrar);
    }

    /// Discover devices on all buses and run driver matching/probing.
    /// Requires sleepable task context: bus MMIO preparation may complete TLBs.
    pub fn discover_and_probe(&self) -> EnumerationContext {
        let mut context = EnumerationContext::new();
        let active_before = active_device_count();

        {
            let mut bus_mgr = self.bus_mgr.lock();
            bus_mgr.early_init_all();
            bus_mgr.enumerate_all(&mut context);
        }
        self.run_publication_deferrals(&mut context);
        self.run_slot_ledger_round(&context);

        let activated_from_desc = context.probe_pending();

        log::info!(
            "Unified discovery: {} descriptor(s) found on bus",
            context.registered_count()
        );
        for device in context.unclaimed() {
            log::info!(
                "  {:?} at {:?} (origin={:?})",
                device.identity(),
                device.location(),
                device.origin()
            );
        }

        let activated = active_device_count().saturating_sub(active_before);

        log::info!(
            "Unified probe: {} activated ({} from descriptors), {} unmatched",
            activated,
            activated_from_desc,
            context.unclaimed_count()
        );

        context
    }

    /// Re-scan buses and probe newly discovered devices in sleepable task context.
    pub fn rescan(&self) -> EnumerationContext {
        let mut context = EnumerationContext::new();
        let active_before = active_device_count();
        {
            let mut bus_mgr = self.bus_mgr.lock();
            bus_mgr.rescan_all(&mut context);
        }
        self.run_publication_deferrals(&mut context);
        self.run_slot_ledger_round(&context);
        let activated_from_desc = context.probe_pending();
        let activated = active_device_count().saturating_sub(active_before);
        log::info!(
            "Unified rescan: {} activated ({} from descriptors), {} unmatched",
            activated,
            activated_from_desc,
            context.unclaimed_count()
        );
        context
    }

    /// Execute the publication-gate work the enumeration deferred (the
    /// mechanism is bus-neutral; the PCI backend is the producer at the
    /// slot birthplace): detach
    /// the slot's stale objects, then — and only after every detach
    /// succeeded — publish the replacement descriptor. Removal may sleep
    /// and may close driver resources, so it must not run under the bus
    /// manager lock; a partially cleared slot defers its publication to the
    /// next round (design §4-3: the old tears down before the new is born,
    /// never a dual-live window).
    fn run_publication_deferrals(&self, context: &mut EnumerationContext) {
        for deferral in context.take_publication_deferrals() {
            let mut cleared = true;
            for booked in deferral.remove {
                if !detach_booked(booked) {
                    cleared = false;
                }
            }
            if let Some(spec) = deferral.spawn {
                if cleared {
                    if let Err(error) = context.register_device(spec) {
                        log::error!(
                            "publication gate: publishing after slot clear failed: {:?}",
                            error
                        );
                    }
                } else {
                    log::warn!(
                        "publication gate: slot not fully cleared, publication deferred to the \
                         next round"
                    );
                }
            }
        }
    }

    /// Run one disappearance-ledger round against the slot reports this
    /// enumeration recorded.
    ///
    /// The round input is assembled OUTSIDE the bus lock (registry snapshot
    /// plus the context's own report set); the ledger lock only guards the
    /// pure update. Verdicts are logged and dropped — the teardown executor
    /// slice (M4-R4 s3) is their first consumer, so until then a round
    /// changes books, never devices.
    fn run_slot_ledger_round(&self, context: &EnumerationContext) {
        let mut reports: BTreeMap<LedgerKey, SlotOutcome> = BTreeMap::new();
        for (key, outcome) in context.slots() {
            // The channel is first-wins by contract; the map cannot
            // reintroduce a later report.
            reports.entry(*key).or_insert(*outcome);
        }
        let invalid: BTreeSet<LedgerKey> = context.transient_slots().iter().copied().collect();
        // Book snapshot: every PCI-form descriptor, duplicates included.
        let mut on_book: BTreeMap<LedgerKey, SmallVec<[DeviceId; 2]>> = BTreeMap::new();
        let mut parent_of: BTreeMap<DeviceId, DeviceId> = BTreeMap::new();
        for desc in drvcore::device_descs_snapshot() {
            let DeviceLocation::Pci {
                segment,
                bus,
                device,
                function,
            } = desc.location()
            else {
                continue;
            };
            let key = (
                desc.bus_id(),
                PciSlot {
                    segment,
                    bus,
                    device,
                    function,
                },
            );
            on_book.entry(key).or_default().push(desc.device_id());
            if let Some(parent) = desc.parent() {
                parent_of.insert(desc.device_id(), parent);
            }
        }
        let first_pass = self.first_slot_pass.swap(false, Ordering::AcqRel);
        let input = RoundInput {
            reports: &reports,
            invalid: &invalid,
            on_book: &on_book,
            parent_of: &parent_of,
            first_pass,
        };
        let verdict = {
            let mut ledger = self.slot_ledger.lock();
            let (verdict, next) = ledger_update(&ledger, &input);
            *ledger = next;
            verdict
        };
        // Verdict-only observability: name every decision the ledger made,
        // in full, so the first real hardware signal is a boot log nobody
        // has to guess at.
        for order in &verdict.teardown {
            log::warn!(
                "slot ledger: teardown bus {} slot {}:{:02x}:{:02x}.{:x} channel {:?} devices {:?}",
                order.key.0.raw(),
                order.key.1.segment,
                order.key.1.bus,
                order.key.1.device,
                order.key.1.function,
                order.channel,
                order.devices.as_slice()
            );
        }
        for order in &verdict.reclaim {
            log::warn!(
                "slot ledger: reclaim bus {} slot {}:{:02x}:{:02x}.{:x} keep {:?} victims {:?}",
                order.key.0.raw(),
                order.key.1.segment,
                order.key.1.bus,
                order.key.1.device,
                order.key.1.function,
                order.keep,
                order.victims.as_slice()
            );
        }
    }

    /// Quiesce every bus backend so they stop emitting new events.
    ///
    /// Used during system shutdown or suspend prior to draining higher
    /// layers. Requires sleepable task context.
    pub fn quiesce_buses(&self) {
        let mut bus_mgr = self.bus_mgr.lock();
        bus_mgr.quiesce_all();
    }

    /// Tear down every bus backend.
    ///
    /// Intended for orderly shutdown. Each backend reports failures via the
    /// log; the manager keeps draining the rest. Requires sleepable task context.
    pub fn remove_buses(&self) {
        let mut bus_mgr = self.bus_mgr.lock();
        bus_mgr.remove_all();
    }

    /// Mark a device removed through the driver-core remove path.
    pub fn remove_device(&self, id: drvcore::DeviceId) -> DriverResult {
        self.driver_registrar.remove_device(id)?;
        Ok(())
    }

    /// Access the built-in driver registrar facade.
    pub fn driver_registrar(&self) -> &driver_registry::DriverRegistrar {
        &self.driver_registrar
    }
}

impl Default for DeviceManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Acquire the long-lived device manager.
/// Returns the global device manager, initializing it on first call.
///
/// # Panics
///
/// Only if the one-time initialization recorded success but the slot is
/// still empty, which is impossible and would indicate memory corruption.
pub fn device_manager() -> &'static DeviceManager {
    DEVICE_MANAGER.call_once(DeviceManager::new);
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: call_once completed successfully and \
                  permanently published the device manager"
    )]
    DEVICE_MANAGER
        .get()
        .expect("DEVICE_MANAGER call_once succeeded")
}

/// Run the unified discovery pipeline.
///
/// Enumerates devices on all registered bus backends, then runs the
/// driver match -> bind -> activate flow over discovered devices.
pub fn discover_unified() -> EnumerationContext {
    log::info!("Unified device discovery...");
    device_manager().discover_and_probe()
}

fn active_device_count() -> usize {
    drvcore::device_records_snapshot()
        .into_iter()
        .filter(|record| record.state == drvcore::DeviceState::Active)
        .count()
}

unittest::path_mod_test!(manager_unittest, "../ut-tests/manager_unittest.rs");

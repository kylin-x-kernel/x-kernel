// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! PCI bus backend for the unified device model.
//!
//! Enumerates PCI devices, **configures their BARs once** so subsequent
//! activate paths can rely on the recorded resources, then registers each
//! device as a long-lived driver-core object.
//!
//! The activate-side bus access (e.g. `virtio::probe_pci_device`) still
//! re-opens a `PciBus`; this is cheap because `pci::iomap_mmio` is idempotent
//! for the ECAM region and `configure_pci_device_if_needed` is a no-op when
//! BARs are already assigned.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};

use driver_base::DriverResult;
#[cfg(not(target_arch = "x86_64"))]
use driver_os_api::IrqOp;
use drvcore::{
    ActiveDeviceAdoption, BusId, BusTypeId, DeviceDriver, DeviceId, DeviceIdentity, DeviceKind,
    DeviceLocation, DeviceMatcher, DiscoveryOrigin, DriverObject, IoPortRange, MmioRegion,
    NeverMatcher, PciIdentity, PlatformIdentity, ResourceDesc, ResourceSet,
};
use lazyinit::LazyInit;
use pci::{Cam, HeaderType, PciBus, PciConfigAccess, PciConfigSource};
use smallvec::SmallVec;

use super::{
    backend::{BusBackend, SlotIdentity, SlotOutcome},
    pci_support::configure_pci_device_if_needed,
    slot_evidence::PciSlot,
};
use crate::{
    driver_registry::virtio_ids::{VIRTIO_PCI_VENDOR_ID, pci_device_id_to_virtio_type},
    enumeration::{BookedObject, EnumerationContext, PublicationDeferral},
};

/// What the birthplace should do about a slot re-publishing an endpoint.
/// The slot address (bus instance + location) is the key; the descriptor's
/// identity tuple only marks the generation. Two cards of the same model
/// in two slots are therefore two independent `Mint`s (the A4d guard
/// against ever keying bookkeeping on the identity tuple).
#[derive(Clone, Debug, Eq, PartialEq)]
enum PublicationDecision {
    /// Nothing booked here: publish.
    Mint,
    /// The generation being published is already alive here: reuse the
    /// lowest same-identity object and mint nothing — never disturb it,
    /// even when foreign leftovers share the slot. Objects outside that
    /// living generation (`victims`, sorted) are queued for detachment:
    /// extra copies of the same generation (E1 duplicates) and old-
    /// generation leftovers from a swap whose teardown partially failed.
    /// This mirrors the ledger-side generation floor: a teardown set may
    /// never include the generation currently answering.
    Reuse {
        keep: DeviceId,
        victims: Vec<BookedObject>,
    },
    /// No object of this generation is alive here while older ones are:
    /// detach them all and publish the fresh descriptor — but only once
    /// the slot is clear (design §4-3: no dual-live window).
    Replace { remove: Vec<BookedObject> },
}

/// Decide publication from the registry snapshot; pure reads, no mutation,
/// safe under the bus lock. Removal work is deferred by the caller.
fn publication_decision(spec: &drvcore::DeviceDescSpec) -> PublicationDecision {
    let mut same: Vec<BookedObject> = Vec::new();
    let mut other: Vec<BookedObject> = Vec::new();
    for desc in drvcore::device_descs_snapshot() {
        if desc.bus_id() != spec.bus_id || desc.location() != spec.location {
            continue;
        }
        let booked = BookedObject {
            device: desc.device_id(),
            desc: desc.id(),
        };
        if desc.identity() == spec.identity {
            same.push(booked);
        } else {
            other.push(booked);
        }
    }
    if same.is_empty() {
        if other.is_empty() {
            return PublicationDecision::Mint;
        }
        // Only a slot without a living current generation is replaced.
        let mut remove = other;
        remove.sort_by_key(|booked| booked.device);
        return PublicationDecision::Replace { remove };
    }
    // The living generation is never torn down here (same rule as the
    // ledger's generation floor): keep the lowest same-identity object,
    // queue everything else in the slot — foreign leftovers included.
    same.sort_by_key(|booked| booked.device);
    let keep = same.remove(0).device;
    let mut victims = same;
    victims.extend(other);
    victims.sort_by_key(|booked| booked.device);
    PublicationDecision::Reuse { keep, victims }
}

/// Compact `segment:bus:device.function` rendering for gate logs.
fn format_slot(location: &DeviceLocation) -> alloc::string::String {
    match location {
        DeviceLocation::Pci {
            segment,
            bus,
            device,
            function,
        } => alloc::format!("{segment}:{bus:02x}:{device:02x}.{function:x}"),
        other => alloc::format!("{other:?}"),
    }
}

/// A config dword where every bit reads one: the shape of "nothing
/// answered" on an ECAM/CAM reachable bus.
const ALL_ONES: u32 = 0xFFFF_FFFF;

/// The bus instance a slot's ledger key must carry: the same one the
/// registration pass books the object on.
///
/// Bridges — flat or nested at a non-zero BDF bus — are always adopted on
/// the root PCI bus instance; endpoints live on the instance that owns
/// their bus. Keying a bridge report by its child instance would never
/// meet the bridge's book entry, so every rescan round would read as a
/// disappearance and escalate a live switch (subtree included) to teardown.
fn evidence_key_bus(
    root: BusId,
    bus_id_map: &BTreeMap<u8, BusId>,
    bdf_bus: u8,
    is_bridge: bool,
) -> BusId {
    if is_bridge {
        root
    } else {
        bus_id_map.get(&bdf_bus).copied().unwrap_or(root)
    }
}

/// Classify one slot by its raw double-dword config read and vote it into
/// the round's report set.
///
/// The classification is deliberately dumb — facts, not conclusions. Both
/// dwords all-ones is the endpoint-silence signal (`Unresponsive`); one
/// dword all-ones and one not is a read window that proves neither
/// presence nor absence (a device mid-reset reads exactly that), so the
/// slot is marked transient and casts no vote; real values in both are
/// presence, with the raw pair as the identity the ledger remembers
/// against a card swap.
fn report_slot(
    context: &mut EnumerationContext,
    bus_id: BusId,
    bdf: pci::DeviceFunction,
    config: &PciConfigAccess,
) {
    let vendor_device = config.read_word(bdf, 0x0);
    let class_header = config.read_word(bdf, 0x8);
    // Single-segment reality: the backend owns one host bridge and every
    // descriptor it books uses segment 0 (see the registration sites).
    let key = (
        bus_id,
        PciSlot {
            segment: 0,
            bus: bdf.bus,
            device: bdf.device,
            function: bdf.function,
        },
    );
    match (vendor_device == ALL_ONES, class_header == ALL_ONES) {
        (true, true) => context.record_slot(key, SlotOutcome::Unresponsive),
        (false, false) => context.record_slot(
            key,
            SlotOutcome::Present {
                identity: SlotIdentity {
                    vendor_device,
                    class_header,
                },
            },
        ),
        _ => context.record_transient(key),
    }
}

/// Synthetic driver representing a PCI host bridge instance.
///
/// The host bridge is a *platform* device (its config space is reached
/// through firmware-described ECAM, not through itself), so the driver is
/// declared on [`BusTypeId::PLATFORM`]. It is never matched against
/// descriptors ([`NeverMatcher`]); the PCI backend adopts it directly via
/// [`drvcore::adopt_active_device`] so the host bridge appears in the device
/// tree as the parent of every endpoint the backend enumerates, while the
/// PCI [`drvcore::BusInstance`] records it as its `controller`.
struct PciHostDriver;

impl DeviceDriver for PciHostDriver {
    type Data = ();

    // ECAM remains mapped throughout QEMU S3. Endpoint BAR/decode/bus-master
    // state is retained and restored by PowerDevices, not this synthetic node.
    fn supports_suspend(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "pci-host"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Bus
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PLATFORM]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &NeverMatcher
    }

    fn probe_device(&self, _ctx: &drvcore::ProbeContext<'_>) -> DriverResult<()> {
        Ok(())
    }
}

/// Register-once slot for the shared `PciHostDriver` driver object.
static PCI_HOST_DRIVER: LazyInit<Arc<DriverObject>> = LazyInit::new();

fn pci_host_driver() -> Arc<DriverObject> {
    PCI_HOST_DRIVER.call_once(|| {
        drvcore::register_driver_object(drvcore::BoxedDriver::new_adoptable(PciHostDriver))
    });
    PCI_HOST_DRIVER.clone()
}

/// Synthetic driver representing a PCI-to-PCI bridge.
///
/// Like the host bridge, a PCI-to-PCI bridge is adopted directly by the
/// backend (via [`drvcore::adopt_active_device`]) rather than matched
/// through the normal probe pipeline. It uses [`NeverMatcher`] so no
/// endpoint driver will accidentally bind to it.
///
/// The bridge lives on the PCI bus (not the platform bus) because it is a
/// real PCI device with a BDF address.
struct PciBridgeDriver;

impl DeviceDriver for PciBridgeDriver {
    type Data = ();

    fn name(&self) -> &'static str {
        "pci-bridge"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Bus
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PCI]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &NeverMatcher
    }

    fn probe_device(&self, _ctx: &drvcore::ProbeContext<'_>) -> DriverResult<()> {
        Ok(())
    }
}

/// Register-once slot for the shared `PciBridgeDriver` driver object.
static PCI_BRIDGE_DRIVER: LazyInit<Arc<DriverObject>> = LazyInit::new();

fn pci_bridge_driver() -> Arc<DriverObject> {
    PCI_BRIDGE_DRIVER.call_once(|| {
        drvcore::register_driver_object(drvcore::BoxedDriver::new_adoptable(PciBridgeDriver))
    });
    PCI_BRIDGE_DRIVER.clone()
}

/// Snapshot of a PCI-to-PCI bridge discovered during enumeration.
struct BridgeEntry {
    bdf: pci::DeviceFunction,
    info: pci::DeviceFunctionInfo,
    secondary_bus: u8,
    /// Upper bound of bus numbers behind this bridge. Not used by the
    /// current flat scan (`0..=bus_end`), but kept for future recursive
    /// enumeration and range validation.
    #[expect(
        dead_code,
        reason = "CG-024-lint-exceptions: dead_code: Retain the discovered subordinate bus bound \
                  for bridge-range validation"
    )]
    subordinate_bus: u8,
}

/// PCI bus discovery backend.
pub(crate) struct PciBackend {
    cam: Cam,
    host_driver: Arc<DriverObject>,
    bridge_driver: Arc<DriverObject>,
    /// Stable child-bus instances keyed by secondary bus number. A bridge's
    /// secondary bus must map to the SAME `BusId` on every enumeration pass:
    /// slot keys (bus instance + BDF) are the identity of ledger books and
    /// publication-gate lookups, and a fresh instance per pass would orphan
    /// every descriptor booked behind a bridge on the previous pass.
    child_buses: BTreeMap<u8, BusId>,
}

impl PciBackend {
    /// Create a PCI backend with the given CAM type.
    ///
    /// The synthetic host/bridge drivers are registered here, at assembly
    /// time, because `register_driver_object` allocates and may probe pending
    /// descriptors. `BusManager` and `default_bus_manager()` are public and
    /// callers may enumerate without going through `DeviceManager`, so
    /// enumeration itself must never register or acquire these handles
    /// lazily.
    pub(crate) fn new(cam: Cam) -> Self {
        Self {
            cam,
            host_driver: pci_host_driver(),
            bridge_driver: pci_bridge_driver(),
            child_buses: BTreeMap::new(),
        }
    }

    /// Auto-detect the right CAM type based on feature flags.
    pub(crate) fn auto() -> Self {
        Self::new(super::pci_support::pci_cam_kind())
    }
}

impl BusBackend for PciBackend {
    fn name(&self) -> &'static str {
        "pci"
    }

    fn bus_type_id(&self) -> BusTypeId {
        BusTypeId::PCI
    }

    #[cfg(unittest)]
    fn pci_driver_handles(&self) -> Option<(Arc<DriverObject>, Arc<DriverObject>)> {
        Some((self.host_driver.clone(), self.bridge_driver.clone()))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "CG-028-focused-functions: TODO(cg): legacy PCI enumeration; split bus scan, BAR \
                  allocation and device registration"
    )]
    fn enumerate(&mut self, context: &mut EnumerationContext, bus_id: BusId) -> DriverResult {
        let mut bus = match PciBus::new(self.cam) {
            Ok(bus) => bus,
            Err(err) => {
                log::error!("PCI backend: failed to init bus: {:?}", err);
                return Ok(());
            }
        };

        let source = bus.source();
        let origin = match source {
            PciConfigSource::RuntimeOverride | PciConfigSource::Static => {
                DiscoveryOrigin::PlatformStatic
            }
            PciConfigSource::Firmware => match khal::firmware::devices::pci_host_source() {
                Some(khal::firmware::devices::FirmwareSource::Acpi) => DiscoveryOrigin::Acpi,
                // Default to DeviceTree if firmware reported a host but the
                // source enum didn't disambiguate (only DT/ACPI exist today).
                Some(khal::firmware::devices::FirmwareSource::DeviceTree) | None => {
                    DiscoveryOrigin::DeviceTree
                }
            },
        };

        log::info!(
            "PCI backend: source={:?}, ecam={:#x}, bus_end={:#x}",
            source,
            bus.config_base(),
            bus.bus_end()
        );

        // The ACPI AML owner is created once, before any endpoint is
        // registered. Its constructor runs `_PIC`/`_PRT` outside any lock.
        #[cfg(target_arch = "x86_64")]
        if origin == DiscoveryOrigin::Acpi {
            let (_, config) = bus.parts_mut();
            super::acpi_owner::init(*config);
        }

        // The PCI host bridge is a platform device that *owns* the PCI bus.
        // Adopt it on the appropriate platform bus and cross-link with the
        // PCI bus so:
        //   * the bridge's device-tree parent is `None` (it sits at the root
        //     of its platform bus),
        //   * the bridge records `child_bus = pci_bus_id`,
        //   * the PCI `BusInstance` records `controller = bridge`,
        //   * every endpoint's `parent` points at the bridge id.
        //
        // If the upstream platform bus is missing for any reason we fall
        // back to a parentless endpoint layout rather than abort enumeration
        // — endpoints still need to be discovered for the system to boot.
        let host_platform_bus_name = "platform";
        let host_parent: Option<DeviceId> = match drvcore::find_bus_by_name(host_platform_bus_name)
        {
            Some(platform_bus) => match drvcore::adopt_active_device(ActiveDeviceAdoption {
                bus_id: platform_bus.id(),
                parent: None,
                location: DeviceLocation::Bridge { domain: 0 },
                origin,
                identity: DeviceIdentity::Platform(PlatformIdentity {
                    alias: Some("pci-host"),
                    firmware_id: None,
                }),
                transport: None,
                resources: SmallVec::new(),
                // Deliberately None: the host bridge is not a DMA initiator,
                // its consumers read topology. A view here would invite the
                // misreading that the bridge carries the endpoints' DMA
                // window — endpoints own theirs.
                dma: None,
                driver: self.host_driver.clone(),
            }) {
                Ok(host) => {
                    host.set_child_bus(Some(bus_id));
                    if let Some(pci_bus) = drvcore::find_bus(bus_id) {
                        pci_bus.set_controller(Some(host.clone()));
                    }
                    Some(host.id())
                }
                Err(err) => {
                    log::warn!("PCI backend: host bridge adoption failed: {:?}", err);
                    None
                }
            },
            None => {
                log::warn!(
                    "PCI backend: upstream platform bus {:?} not registered; endpoints will not \
                     have a host-bridge parent",
                    host_platform_bus_name
                );
                None
            }
        };

        let pci_bus_end = bus.bus_end();

        // Pass 1: enumerate every BDF on every bus, collecting standard
        // endpoints and PCI-to-PCI bridges separately. Bridges are adopted
        // as device objects so they appear in the topology as parents for
        // their downstream endpoints.
        let mut endpoints: Vec<(pci::DeviceFunction, pci::DeviceFunctionInfo)> = Vec::new();
        let mut bridges: Vec<BridgeEntry> = Vec::new();
        {
            let (root, config) = bus.parts_mut();
            for bus_nr in 0..=pci_bus_end {
                for (bdf, dev_info) in root.enumerate_bus(bus_nr) {
                    log::debug!("PCI backend: bus {} {bdf}: {dev_info}", bus_nr);
                    match dev_info.header_type {
                        HeaderType::Standard => {
                            endpoints.push((bdf, dev_info));
                        }
                        HeaderType::PciPciBridge => {
                            // Type 1 config header, offset 0x18:
                            //   bits  7:0  Primary Bus Number
                            //   bits 15:8  Secondary Bus Number
                            //   bits 23:16 Subordinate Bus Number
                            let word = config.read_word(bdf, 0x18);
                            let secondary = ((word >> 8) & 0xFF) as u8;
                            let subordinate = ((word >> 16) & 0xFF) as u8;
                            log::info!(
                                "PCI backend: bridge {bdf} secondary={:#x} subordinate={:#x}",
                                secondary,
                                subordinate
                            );
                            bridges.push(BridgeEntry {
                                bdf,
                                info: dev_info,
                                secondary_bus: secondary,
                                subordinate_bus: subordinate,
                            });
                        }
                        _ => {
                            log::debug!(
                                "PCI backend: skipping {bdf} (unsupported header type {:?})",
                                dev_info.header_type
                            );
                        }
                    }
                }
            }
        }

        // Pass 2: adopt PCI-to-PCI bridges as device objects.
        //
        // Each bridge is placed on the PCI bus with its host bridge (or
        // parent bridge) as its parent. A new BusInstance is created for
        // the bridge's secondary bus so that downstream endpoints live on
        // their own bus instance (one BusInstance = one physical bus).
        let mut bridge_parent: BTreeMap<u8, DeviceId> = BTreeMap::new();
        let mut bus_id_map: BTreeMap<u8, BusId> = BTreeMap::new();
        // bus_nr 0 belongs to the root PCI bus.
        bus_id_map.insert(0, bus_id);
        for bridge in &bridges {
            match drvcore::adopt_active_device(ActiveDeviceAdoption {
                bus_id,
                parent: host_parent,
                location: DeviceLocation::Pci {
                    segment: 0,
                    bus: bridge.bdf.bus,
                    device: bridge.bdf.device,
                    function: bridge.bdf.function,
                },
                origin,
                identity: DeviceIdentity::Pci(PciIdentity {
                    vendor_id: bridge.info.vendor_id,
                    device_id: bridge.info.device_id,
                    class: bridge.info.class,
                    subclass: bridge.info.subclass,
                    subsystem_vendor_id: bridge.info.subsystem_vendor_id,
                    subsystem_device_id: bridge.info.subsystem_device_id,
                }),
                transport: None,
                resources: SmallVec::new(),
                // Bridges do not initiate DMA; see the host-bridge note
                // above for why None is the decision, not an omission.
                dma: None,
                driver: self.bridge_driver.clone(),
            }) {
                Ok(bridge_dev) => {
                    log::info!(
                        "PCI backend: adopted bridge {:?} (bus {}->{})",
                        bridge.bdf,
                        bridge.bdf.bus,
                        bridge.secondary_bus
                    );
                    bridge_parent.insert(bridge.secondary_bus, bridge_dev.id());

                    // The secondary bus gets a dedicated BusInstance so
                    // downstream devices live on their own bus — created
                    // ONCE and reused on every later pass: re-registering
                    // would hand the same physical bus a new id each round,
                    // orphaning the descriptors booked under the old one
                    // (both the publication gate and the slot ledger key on
                    // the bus instance).
                    if bridge.secondary_bus != 0 {
                        let child_id = match self.child_buses.get(&bridge.secondary_bus) {
                            Some(id) => *id,
                            None => {
                                let secondary_bus = drvcore::register_bus_instance(
                                    BusTypeId::PCI,
                                    // Leak a small string; bus names are
                                    // static in the current model.
                                    "pci-bridge-child",
                                );
                                secondary_bus.set_controller(Some(bridge_dev.clone()));
                                let id = secondary_bus.id();
                                self.child_buses.insert(bridge.secondary_bus, id);
                                id
                            }
                        };
                        bridge_dev.set_child_bus(Some(child_id));
                        bus_id_map.insert(bridge.secondary_bus, child_id);
                    }
                }
                Err(err) => {
                    log::warn!(
                        "PCI backend: bridge {:?} adoption failed: {:?}",
                        bridge.bdf,
                        err
                    );
                }
            }
        }

        // Slot evidence pass (M4-R4 s2). It runs AFTER the bridge pass
        // because a report must carry the same (BusId, slot) key that
        // endpoint registration will use: endpoints behind a PCI-to-PCI
        // bridge are booked on that bridge's child bus instance, and a
        // root-keyed report for their slot could never meet its book —
        // the ledger would escalate a live device on silence alone.
        //
        // The enumeration iterator skips functions whose first dword reads
        // all-ones, so a removed endpoint produces no entry in `endpoints`
        // — the vote comes from a direct double-dword read instead. Every
        // slot that answered votes `Present` with its raw identity; every
        // slot this backend books that did not answer gets one direct
        // re-read to tell the silent shapes apart: consistent all-ones is
        // `Unresponsive` (the ledger's weak evidence), a half all-ones
        // window is a transient read (neither yes nor no), and a device
        // that still reads real values was merely skipped by the iterator
        // and votes `Present` after all.
        {
            let owner_bus = |bus_nr: u8| bus_id_map.get(&bus_nr).copied().unwrap_or(bus_id);
            let mut voted: BTreeSet<(u8, u8, u8)> = BTreeSet::new();
            let (_, config) = bus.parts_mut();
            for (bdf, _) in &endpoints {
                let addr = (bdf.bus, bdf.device, bdf.function);
                if voted.insert(addr) {
                    report_slot(context, owner_bus(bdf.bus), *bdf, config);
                }
            }
            for bridge in &bridges {
                let addr = (bridge.bdf.bus, bridge.bdf.device, bridge.bdf.function);
                if voted.insert(addr) {
                    // Keyed on the ROOT bus instance, not the bridge's own
                    // bus: see [`evidence_key_bus`] — the adoption pass
                    // books every bridge (nested included) on the root.
                    let key_bus = evidence_key_bus(bus_id, &bus_id_map, bridge.bdf.bus, true);
                    report_slot(context, key_bus, bridge.bdf, config);
                }
            }
            for desc in drvcore::device_descs_snapshot() {
                let DeviceLocation::Pci {
                    bus,
                    device,
                    function,
                    ..
                } = desc.location()
                else {
                    continue;
                };
                // A descriptor whose bus id disagrees with this backend's
                // bus map belongs to another host (or was registered on a
                // child bus this pass does not own); its evidence is that
                // owner's job, so it stays out of `voted` and out of here.
                if desc.bus_id() != owner_bus(bus) || voted.contains(&(bus, device, function)) {
                    continue;
                }
                let bdf = pci::DeviceFunction {
                    bus,
                    device,
                    function,
                };
                report_slot(context, desc.bus_id(), bdf, config);
            }
        }

        // Pass 3: configure BARs and gather resources for each endpoint.
        #[cfg(not(target_arch = "x86_64"))]
        let intx_host = super::firmware_host();
        for (bdf, dev_info) in endpoints {
            let mut resources: ResourceSet = SmallVec::new();

            // Configure BARs up front so address==0 unassigned BARs become
            // real addresses before we record them; probe paths can then use
            // the device resources without re-opening the bus for BAR setup.
            //
            // If configuration fails, the device may be left with some BARs
            // assigned and others at zero, and the command register in an
            // inconsistent state. Registering such a device would leak a
            // half-broken object into the driver model — subscribers may try
            // to bind it and dereference invalid MMIO. Skip the device
            // entirely; a subsequent reprobe (after firmware fix or window
            // expansion) can pick it up.
            {
                let (root, _) = bus.parts_mut();
                if let Err(err) = configure_pci_device_if_needed(root, bdf) {
                    log::warn!(
                        "PCI backend: configure {:?} failed: {:?}; skipping device",
                        bdf,
                        err
                    );
                    continue;
                }
            }

            let (root, config) = bus.parts_mut();
            let mut bar_idx = 0u8;
            while bar_idx < 6 {
                let info = match root.bar_info(bdf, bar_idx) {
                    Ok(Some(info)) => info,
                    _ => {
                        bar_idx += 1;
                        continue;
                    }
                };
                // 64-bit Memory BARs occupy two consecutive slots; the upper
                // slot is just the high 32 bits of the address, not a separate
                // BAR. Advance past it so we don't mis-report it as a stray
                // "unassigned 32-bit BAR".
                let advance = if info.takes_two_entries() { 2 } else { 1 };

                match info {
                    pci::BarInfo::Memory { address, size, .. } if size > 0 => {
                        if address == 0 {
                            // Still unassigned (no allocator window). Skip
                            // rather than recording PA:0 which would later
                            // mis-map page zero.
                            log::warn!(
                                "PCI backend: {:?} BAR{} unassigned after configure",
                                bdf,
                                bar_idx
                            );
                        } else {
                            resources.push(ResourceDesc::Mmio(MmioRegion {
                                base: address as usize,
                                size: size as usize,
                            }));
                        }
                    }
                    pci::BarInfo::IO { address, size } if size > 0 && address > 0 => {
                        // PCI IO BARs are 32-bit; `pci::BarInfo::IO::address`
                        // is already in PIO space.
                        let base = (address & 0xffff) as u16;
                        let nports = (size & 0xffff) as u16;
                        resources.push(ResourceDesc::IoPort(IoPortRange { base, size: nports }));
                    }
                    _ => {}
                }

                bar_idx += advance;
            }

            // Legacy INTx routing — only meaningful for devices that have not
            // negotiated MSI/MSI-X. On x86 the route comes from the published
            // ACPI `_PRT`; the discovery result is stored on the descriptor so
            // the probe can tell "no interrupt" from "transport failure".
            #[cfg(target_arch = "x86_64")]
            let intx = match super::intx::resolve(config, bdf, origin) {
                Ok(mapped) => {
                    resources.push(ResourceDesc::Irq(mapped));
                    Some(drvcore::IntxRouteStatus::Routed)
                }
                Err(status) => Some(status),
            };

            #[cfg(not(target_arch = "x86_64"))]
            let intx = {
                if let Some(route) = intx_host
                    .as_ref()
                    .and_then(|host| pci::legacy_interrupt_route(config, bdf, host))
                {
                    let provider = crate::resource::resource_provider();
                    match super::map_pci_legacy_irq(
                        route,
                        |route| provider.map_irq(route),
                        |gsi, trigger| provider.map_gsi(gsi, trigger),
                    ) {
                        Ok(mapped) => resources.push(ResourceDesc::Irq(mapped)),
                        Err(error) => log::warn!(
                            "PCI backend: {bdf:?} INTx mapping failed: {route:?}: {error:?}"
                        ),
                    }
                }
                None
            };

            let location = DeviceLocation::Pci {
                segment: 0,
                bus: bdf.bus,
                device: bdf.device,
                function: bdf.function,
            };

            // Assign the correct parent and bus: if this endpoint lives
            // on a secondary bus behind a PCI-to-PCI bridge, the bridge
            // device is its parent and the secondary BusInstance is its
            // bus; otherwise the host bridge and root PCI bus apply.
            let parent = bridge_parent.get(&bdf.bus).copied().or(host_parent);
            let ep_bus = bus_id_map.get(&bdf.bus).copied().unwrap_or(bus_id);

            // Virtio-over-PCI uses the PCI identity for matching but carries
            // the upper-layer transport descriptor at descriptor level so the
            // PCI identity stays free of upper-layer concerns.
            let transport = match (
                dev_info.vendor_id,
                pci_device_id_to_virtio_type(dev_info.device_id),
            ) {
                (VIRTIO_PCI_VENDOR_ID, Some(device_type)) => {
                    Some(drvcore::TransportInfo::Virtio { device_type })
                }
                _ => None,
            };
            let identity = DeviceIdentity::Pci(PciIdentity {
                vendor_id: dev_info.vendor_id,
                device_id: dev_info.device_id,
                class: dev_info.class,
                subclass: dev_info.subclass,
                subsystem_vendor_id: dev_info.subsystem_vendor_id,
                subsystem_device_id: dev_info.subsystem_device_id,
            });

            // Endpoints carry their resolved DMA view so the virtio glue's
            // device-scoped backend is the only path. `None` here means the
            // firmware read failed (the resolver never guesses); the glue
            // then refuses the load by name — no fallback backend is built.
            let spec = drvcore::DeviceDescSpec {
                bus_id: ep_bus,
                parent,
                location,
                origin,
                identity,
                transport,
                resources,
                dma: crate::firmware_dma::pci_endpoint_dma_view(),
                intx,
                firmware_node: None,
            };
            // The publication gate keys on the slot address with the
            // identity tuple as the generation marker: a re-enumeration of
            // an unchanged slot reuses what is already published instead
            // of minting a second object for the same hardware (the E1
            // duplicate pathologies), and a generation change replaces.
            // Removals never run here — they are deferred off the bus lock.
            match publication_decision(&spec) {
                PublicationDecision::Mint => {
                    context.register_device(spec)?;
                }
                PublicationDecision::Reuse { keep, victims } => {
                    log::debug!(
                        "pci: slot {} generation already published, reusing {:?}",
                        format_slot(&spec.location),
                        keep
                    );
                    if !victims.is_empty() {
                        log::warn!(
                            "pci: slot {} detaches {} duplicate/leftover objects {:?} off-lock; \
                             the live one is untouched",
                            format_slot(&spec.location),
                            victims.len(),
                            victims
                        );
                        context.defer_publication(PublicationDeferral {
                            remove: victims,
                            spawn: None,
                        });
                    }
                }
                PublicationDecision::Replace { remove } => {
                    log::warn!(
                        "pci: slot {} changes generation, detaching {:?} before publishing the \
                         new descriptor off-lock",
                        format_slot(&spec.location),
                        remove
                    );
                    context.defer_publication(PublicationDeferral {
                        remove,
                        spawn: Some(spec),
                    });
                }
            }
        }

        Ok(())
    }
}

unittest::path_mod_test!(
    pci_slot_evidence_unittest,
    "../../ut-tests/pci_slot_evidence_unittest.rs"
);

unittest::path_mod_test!(
    pci_publication_gate_unittest,
    "../../ut-tests/pci_publication_gate_unittest.rs"
);

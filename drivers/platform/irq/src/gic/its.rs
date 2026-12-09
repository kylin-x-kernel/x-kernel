// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! GICv3 ITS discovery, child-domain registration and boot table/queue setup.
//!
//! B2c builds the contiguous command/device/collection/property/pending/ITT
//! capability layer and programs its BASERs. It still allocates no LPI, claims
//! no devid and admits no LPI flow; those remain B2d/e.

use arm_gic_driver::v3::{Its, VirtAddr as ItsVirtAddr};
use fwnode::{FwError, FwNode, FwNodeId};
use kirq::{IrqDomainXlate, IrqHwSpec, IrqTrigger, IrqXlateError};
use lazyinit::LazyInit;
use memaddr::PhysAddr;

const ITS_COMPATIBLE: &str = "arm,gic-v3-its";
mod device;
mod event;
mod queue;
mod runtime;
mod tables;

/// Minimum ITS frame needed to reach `GITS_TRANSLATER` at 0x10040.
const ITS_MIN_FRAME: u64 = 0x10044;
const MSI_CELLS: u32 = 1;
const MAX_CONSUMERS: usize = 8;
const ITS_IOMAP_NAME: &str = "its";

/// A consumer's `msi-parent` reference to one discovered ITS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ItsConsumer {
    /// The node carrying `msi-parent`.
    pub(super) node: FwNodeId,
    /// The single raw spec cell following the phandle; not translated here.
    pub(super) cell: u32,
}

/// Firmware facts for one supported ITS node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ItsDescriptor {
    pub(super) node: FwNodeId,
    pub(super) base: u64,
    pub(super) size_bytes: u64,
    pub(super) gicd: FwNodeId,
    pub(super) msi_cells: u32,
    pub(super) consumers: [Option<ItsConsumer>; MAX_CONSUMERS],
    pub(super) consumer_count: usize,
}

/// A malformed ITS declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsMalformed {
    /// Availability could not be interpreted.
    Availability(FwError),
    /// `reg` could not be read or translated.
    Registers(FwError),
    /// No `reg` property.
    MissingRegisters,
    /// The first `reg` window is too small for the ITS frame.
    InvalidRegisters,
    /// `#msi-cells` could not be read.
    MsiCells(FwError),
    /// `#msi-cells` is absent.
    MissingMsiCells,
    /// `#msi-cells` is not the GICv3 ITS binding's one cell.
    InvalidMsiCells,
    /// An optional `its-node` reference is malformed or does not name a GIC.
    ItsNode(FwError),
    /// A consumer's `msi-parent` reference is malformed.
    Consumer(FwError),
}

/// A recognized ITS shape this first implementation cannot describe.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsUnsupported {
    /// More than one ITS node is present.
    MultipleIts,
    /// No structural or declared GICv3 ancestor was found.
    MissingGicParent,
    /// More `msi-parent` consumers than the fixed declaration can retain.
    TooManyConsumers,
}

/// Three-state discovery result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsDiscovery {
    /// No enabled `arm,gic-v3-its` node.
    Absent,
    /// A recognized node has an invalid declaration.
    Malformed(ItsMalformed),
    /// A recognized node has an unsupported shape.
    Unsupported(ItsUnsupported),
    /// One usable declaration (still not a route).
    Present(ItsDescriptor),
}

/// Read-only ITS capabilities copied out of `CTLR/IIDR/TYPER/CREADR`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ItsCapabilities {
    pub(super) ctlr: u32,
    pub(super) iidr: u32,
    pub(super) typer: u64,
    pub(super) creadr: u64,
    pub(super) product_id: u8,
    pub(super) variant: u8,
    pub(super) revision: u8,
    pub(super) device_id_bits: u8,
    pub(super) event_id_bits: u8,
    pub(super) itt_entry_size: u8,
    pub(super) device_entry_size: u8,
    pub(super) collection_entry_size: u8,
    pub(super) collections: u8,
    pub(super) supports_physical_lpis: bool,
    pub(super) uses_physical_collection_target: bool,
    pub(super) command_queue_stalled: bool,
}

impl ItsCapabilities {
    /// Decodes the read-only register subset.
    ///
    /// `IIDR` follows the Linux GICv3 ITS field layout: ProductID [31:24],
    /// Variant [19:16] and Revision [15:12]. `TYPER` supplies device/event
    /// ID widths, ITT entry width, physical-LPI/PTA support and collection
    /// count. The ITS has no dedicated EROR register; command-queue failure
    /// is represented by `CREADR.Stalled`.
    pub(super) const fn from_registers(ctlr: u32, iidr: u32, typer: u64, creadr: u64) -> Self {
        Self {
            ctlr,
            iidr,
            typer,
            creadr,
            product_id: (iidr >> 24) as u8,
            variant: ((iidr >> 16) & 0xf) as u8,
            revision: ((iidr >> 12) & 0xf) as u8,
            device_id_bits: (((typer >> 13) & 0x1f) + 1) as u8,
            event_id_bits: (((typer >> 8) & 0x1f) + 1) as u8,
            itt_entry_size: (((typer >> 4) & 0xf) + 1) as u8,
            device_entry_size: 0,
            collection_entry_size: 0,
            collections: ((typer >> 24) & 0xff) as u8,
            supports_physical_lpis: typer & 1 != 0,
            uses_physical_collection_target: typer & (1 << 19) != 0,
            command_queue_stalled: creadr & 1 != 0,
        }
    }
}

/// A probe failure after firmware discovery succeeded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsProbeError {
    /// The ITS register frame could not be mapped.
    Mapping,
    /// The ITS did not expose both required device/collection BASER types.
    MissingBaser,
}

/// Read-only probe result plus the kernel mapping used by the runtime owner.
#[derive(Clone, Copy)]
pub(super) struct ItsProbe {
    pub(super) capabilities: ItsCapabilities,
    pub(super) virt_base: usize,
}

fn is_gic_node(node: FwNode<'_>) -> bool {
    node.firmware_ids()
        .any(super::firmware::is_gicv3_compatible)
}

fn read_its_node(node: FwNode<'_>) -> Result<Option<FwNode<'_>>, ItsMalformed> {
    let Some(_) = node.property("its-node").map_err(ItsMalformed::ItsNode)? else {
        return Ok(None);
    };
    let reference = node
        .reference("its-node", 0, 0)
        .map_err(ItsMalformed::ItsNode)?
        .ok_or(ItsMalformed::ItsNode(FwError::InvalidValue))?;
    Ok(Some(reference.node))
}

fn gic_parent(node: FwNode<'_>) -> Option<FwNode<'_>> {
    let mut parent = node.parent();
    while let Some(candidate) = parent {
        if is_gic_node(candidate) {
            return Some(candidate);
        }
        parent = candidate.parent();
    }
    None
}

fn read_consumers(
    its: FwNode<'_>,
    cells: u32,
) -> Result<([Option<ItsConsumer>; MAX_CONSUMERS], usize), ItsMalformed> {
    let mut consumers = [None; MAX_CONSUMERS];
    let mut count = 0;
    let mut error = None;
    let mut visit = |referencer: fwnode::FwReferencer| {
        if error.is_some() {
            return;
        }
        if referencer.args.len() != cells as usize {
            error = Some(ItsMalformed::Consumer(FwError::InvalidValue));
            return;
        }
        if count == MAX_CONSUMERS {
            error = Some(ItsMalformed::Consumer(FwError::BufferTooSmall));
            return;
        }
        consumers[count] = Some(ItsConsumer {
            node: referencer.referrer,
            cell: referencer.args.get(0).unwrap_or(0),
        });
        count += 1;
    };
    let supported = its
        .referencers(its.id(), "msi-parent", cells as usize, &mut visit)
        .map_err(ItsMalformed::Consumer)?;
    if supported.is_none() {
        return Ok((consumers, 0));
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok((consumers, count))
}

/// Discovers the single supported ITS node below `root`.
///
/// A structural GICv3/GICv4 ancestor is the canonical GICD relation. An
/// optional `its-node` phandle, when present, must resolve to the same kind of
/// controller; it is not used for translation.
pub(super) fn discover(root: FwNode<'_>) -> ItsDiscovery {
    let mut enabled = None;
    let mut enabled_count = 0;
    for candidate in root
        .descendants()
        .filter(|node| node.firmware_ids().any(|id| id == ITS_COMPATIBLE))
    {
        match candidate.is_available() {
            Ok(true) => {
                enabled_count += 1;
                enabled.get_or_insert(candidate);
            }
            Ok(false) => {}
            Err(error) => return ItsDiscovery::Malformed(ItsMalformed::Availability(error)),
        }
    }
    let Some(node) = enabled else {
        return ItsDiscovery::Absent;
    };
    if enabled_count > 1 {
        return ItsDiscovery::Unsupported(ItsUnsupported::MultipleIts);
    }

    let registers = match node.mmio_resource(0) {
        Ok(Some(resource)) => resource,
        Ok(None) => return ItsDiscovery::Malformed(ItsMalformed::MissingRegisters),
        Err(error) => return ItsDiscovery::Malformed(ItsMalformed::Registers(error)),
    };
    if registers.size < ITS_MIN_FRAME || registers.base == 0 {
        return ItsDiscovery::Malformed(ItsMalformed::InvalidRegisters);
    }
    let msi_cells = match node.property("#msi-cells") {
        Ok(Some(property)) => match property.as_u32() {
            Ok(MSI_CELLS) => MSI_CELLS,
            Ok(_) => return ItsDiscovery::Malformed(ItsMalformed::InvalidMsiCells),
            Err(error) => return ItsDiscovery::Malformed(ItsMalformed::MsiCells(error)),
        },
        Ok(None) => return ItsDiscovery::Malformed(ItsMalformed::MissingMsiCells),
        Err(error) => return ItsDiscovery::Malformed(ItsMalformed::MsiCells(error)),
    };

    let declared_gic = match read_its_node(node) {
        Ok(Some(gic)) if is_gic_node(gic) => Some(gic),
        Ok(Some(_)) => {
            return ItsDiscovery::Malformed(ItsMalformed::ItsNode(FwError::InvalidValue));
        }
        Err(error) => return ItsDiscovery::Malformed(error),
        Ok(None) => None,
    };
    let Some(gicd) = declared_gic.or_else(|| gic_parent(node)) else {
        return ItsDiscovery::Unsupported(ItsUnsupported::MissingGicParent);
    };
    let (consumers, consumer_count) = match read_consumers(node, msi_cells) {
        Ok(value) => value,
        Err(ItsMalformed::Consumer(FwError::BufferTooSmall)) => {
            return ItsDiscovery::Unsupported(ItsUnsupported::TooManyConsumers);
        }
        Err(error) => return ItsDiscovery::Malformed(error),
    };

    ItsDiscovery::Present(ItsDescriptor {
        node: node.id(),
        base: registers.base,
        size_bytes: registers.size,
        gicd: gicd.id(),
        msi_cells,
        consumers,
        consumer_count,
    })
}

/// Maps one discovered ITS, copies its read-only capability registers and
/// probes the device/collection BASER entry sizes.
///
/// B2c later owns this mapping and builds the contiguous tables. This probe
/// itself allocates no LPI, sends no command and publishes no domain state.
pub(super) fn probe(descriptor: &ItsDescriptor) -> Result<ItsProbe, ItsProbeError> {
    let size_bytes = usize::try_from(descriptor.size_bytes).map_err(|_| ItsProbeError::Mapping)?;
    let base = memspace::iomap_device(
        PhysAddr::from_usize(descriptor.base as usize),
        size_bytes,
        ITS_IOMAP_NAME,
    )
    .map_err(|_| ItsProbeError::Mapping)?;
    // SAFETY: `iomap_device` returned a live mapping of the discovered ITS
    // frame. `discover` established that the `reg` base is nonzero, the window
    // is at least `ITS_MIN_FRAME` (covering `GITS_TRANSLATER`), and the node
    // matched `arm,gic-v3-its`; `iomap_device` owns the page mapping for the
    // kernel lifetime. `Its::new` only builds a typed register view over that
    // mapping, and this probe performs reads only.
    let its = unsafe { Its::new(ItsVirtAddr::new(base.into()), descriptor.base) };
    let mut capabilities =
        ItsCapabilities::from_registers(its.ctlr(), its.iidr(), its.typer(), its.creadr());
    let mut has_device = false;
    let mut has_collection = false;
    for index in 0..8 {
        match its.baser_type(index) {
            Some(arm_gic_driver::v3::ItsTableType::Device) => {
                has_device = true;
                capabilities.device_entry_size = its.baser_entry_size(index) as u8;
            }
            Some(arm_gic_driver::v3::ItsTableType::Collection) => {
                has_collection = true;
                capabilities.collection_entry_size = its.baser_entry_size(index) as u8;
            }
            _ => {}
        }
    }
    if !has_device || !has_collection {
        return Err(ItsProbeError::MissingBaser);
    }
    Ok(ItsProbe {
        capabilities,
        virt_base: base.into(),
    })
}

/// Probes and logs the ITS declaration without making it routable.
pub(super) fn discover_and_report(root: FwNode<'_>) {
    match discover(root) {
        ItsDiscovery::Absent => khal::kprintln!("ITS: absent"),
        ItsDiscovery::Malformed(error) => {
            khal::kprintln!("ITS: malformed declaration: {error:?}")
        }
        ItsDiscovery::Unsupported(error) => {
            khal::kprintln!("ITS: unsupported declaration: {error:?}")
        }
        ItsDiscovery::Present(descriptor) => match probe(&descriptor) {
            Ok(probe) => {
                let capabilities = probe.capabilities;
                ITS_BOOT.init_once(ItsBoot {
                    descriptor,
                    capabilities,
                    virt_base: probe.virt_base,
                });
                khal::kprintln!(
                    "ITS: TYPER raw={:#x} devbits={} evtbits={} itt_entry={} collections={} \
                     physical_lpi={} pta={}",
                    capabilities.typer,
                    capabilities.device_id_bits,
                    capabilities.event_id_bits,
                    capabilities.itt_entry_size,
                    capabilities.collections,
                    capabilities.supports_physical_lpis,
                    capabilities.uses_physical_collection_target,
                );
                khal::kprintln!(
                    "ITS: base={:#x} devbits={} evtbits={} nodes={} product={} variant={} \
                     revision={} collections={} itt_entry={} physical_lpi={} pta={} stalled={}",
                    descriptor.base,
                    capabilities.device_id_bits,
                    capabilities.event_id_bits,
                    descriptor.consumer_count,
                    capabilities.product_id,
                    capabilities.variant,
                    capabilities.revision,
                    capabilities.collections,
                    capabilities.itt_entry_size,
                    capabilities.supports_physical_lpis,
                    capabilities.uses_physical_collection_target,
                    capabilities.command_queue_stalled,
                );
            }
            Err(error) => khal::kprintln!(
                "ITS: base={:#x} nodes={} probe failed: {error:?}",
                descriptor.base,
                descriptor.consumer_count
            ),
        },
    }
}

/// Boot-cached ITS facts. Discovery runs before the allocator; registration is
/// deferred until the boot orchestration layer has an allocator.
#[derive(Clone, Copy)]
struct ItsBoot {
    descriptor: ItsDescriptor,
    capabilities: ItsCapabilities,
    virt_base: usize,
}

static ITS_BOOT: LazyInit<ItsBoot> = LazyInit::new();
static ITS_XLATE: LazyInit<ItsXlate> = LazyInit::new();
static ITS_DOMAIN: LazyInit<ItsDomain> = LazyInit::new();

const LPI_BASE: usize = 8192;

/// Failure while creating the ITS child domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItsDomainError {
    /// No usable ITS declaration was cached during GIC discovery.
    Absent,
    /// The GIC root domain was not registered before ITS registration.
    MissingGicDomain,
    /// The ITS firmware node is no longer reachable from the published root.
    MissingItsNode,
    /// The event-ID width cannot describe a non-empty LPI range above 8192.
    UnsupportedLpiRange,
    /// A physical LPI is required for the ITS domain.
    UnsupportedPhysicalLpi,
    /// The domain was already registered.
    AlreadyRegistered,
    /// The IRQ-domain registry rejected the child domain.
    Registration(kirq::IrqDomainRegisterError),
}

/// Coarse B2b devid lifecycle shell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsDomainState {
    Unbound,
    Bound { devid: u32 },
    Active,
    Teardown,
}

/// Rejected lifecycle transition in the B2b state shell.
#[cfg(unittest)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ItsDomainStateError {
    /// The requested transition is not valid from the current state.
    InvalidTransition,
}

/// B2b ITS domain object. No command queue, ITT or LPI pool is owned here yet.
pub(super) struct ItsDomain {
    domain: kirq::IrqDomainId,
    lpi_end: usize,
    /// Packed lifecycle state (high 32 bits) and devid (low 32 bits).
    ///
    /// One atomic publishes both fields: `bind` transitions Unbound to
    /// Bound{devid} with one compare-exchange, and `state` observes them with
    /// one Acquire load. There is no window where Bound is visible before its
    /// devid.
    state: core::sync::atomic::AtomicU64,
}

impl ItsDomain {
    #[cfg(unittest)]
    pub(super) fn domain_id(&self) -> kirq::IrqDomainId {
        self.domain
    }

    fn state_value(&self) -> (u8, u32) {
        let packed = self.state.load(core::sync::atomic::Ordering::Acquire);
        ((packed >> 32) as u8, packed as u32)
    }

    pub(super) fn state(&self) -> ItsDomainState {
        let (state, devid) = self.state_value();
        match state {
            0 => ItsDomainState::Unbound,
            1 => ItsDomainState::Bound { devid },
            2 => ItsDomainState::Active,
            _ => ItsDomainState::Teardown,
        }
    }

    #[cfg(unittest)]
    pub(super) fn bind(&self, devid: u32) -> Result<(), ItsDomainStateError> {
        self.state
            .compare_exchange(
                0,
                (1u64 << 32) | u64::from(devid),
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| ItsDomainStateError::InvalidTransition)
    }

    #[cfg(unittest)]
    pub(super) fn activate(&self) -> Result<(), ItsDomainStateError> {
        let (state, devid) = self.state_value();
        if state != 1 {
            return Err(ItsDomainStateError::InvalidTransition);
        }
        self.state
            .compare_exchange(
                (1u64 << 32) | u64::from(devid),
                (2u64 << 32) | u64::from(devid),
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| ItsDomainStateError::InvalidTransition)
    }

    #[cfg(unittest)]
    pub(super) fn teardown(&self) -> Result<(), ItsDomainStateError> {
        let (state, devid) = self.state_value();
        if state != 2 {
            return Err(ItsDomainStateError::InvalidTransition);
        }
        self.state
            .compare_exchange(
                (2u64 << 32) | u64::from(devid),
                (3u64 << 32) | u64::from(devid),
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| ItsDomainStateError::InvalidTransition)
    }
}

/// Raw evtid translator for the ITS child domain.
#[derive(Clone, Copy)]
pub(super) struct ItsXlate {
    lpi_end: usize,
}

impl ItsXlate {
    #[cfg(unittest)]
    pub(super) const fn for_test(lpi_end: usize) -> Self {
        Self { lpi_end }
    }
}

impl IrqDomainXlate for ItsXlate {
    fn translate(&self, params: &[u32]) -> Result<IrqHwSpec, IrqXlateError> {
        let &[event_id] = params else {
            return Err(IrqXlateError::Malformed);
        };
        let hwirq = LPI_BASE
            .checked_add(event_id as usize)
            .filter(|hwirq| *hwirq < self.lpi_end)
            .ok_or(IrqXlateError::InvalidHwirq)?;
        Ok(IrqHwSpec {
            hwirq,
            trigger: IrqTrigger::Unknown(0),
        })
    }
}

fn lpi_end(event_id_bits: u8) -> Option<usize> {
    let end = 1usize.checked_shl(event_id_bits as u32)?;
    (end > LPI_BASE).then_some(end)
}

/// Registers the single ITS child domain after the allocator and GIC root exist.
///
/// Called by the boot orchestration sequence, not by kdevmanager. The parent is the
/// already-registered GIC root; a missing GIC domain, unusable event width,
/// multiple/absent ITS or any registry rejection leaves the system without an
/// ITS domain (fail closed).
pub fn register_domain() -> Result<(), ItsDomainError> {
    if ITS_DOMAIN.get().is_some() {
        return Err(ItsDomainError::AlreadyRegistered);
    }
    let boot = *ITS_BOOT.get().ok_or(ItsDomainError::Absent)?;
    if !boot.capabilities.supports_physical_lpis {
        return Err(ItsDomainError::UnsupportedPhysicalLpi);
    }
    let parent = super::GIC_DOMAIN
        .get()
        .copied()
        .ok_or(ItsDomainError::MissingGicDomain)?;
    let lpi_end =
        lpi_end(boot.capabilities.event_id_bits).ok_or(ItsDomainError::UnsupportedLpiRange)?;
    let root = khal::firmware::fwnode_root().ok_or(ItsDomainError::MissingItsNode)?;
    let its_node = root
        .descendants()
        .find(|node| node.id() == boot.descriptor.node)
        .ok_or(ItsDomainError::MissingItsNode)?;
    ITS_XLATE.init_once(ItsXlate { lpi_end });
    let xlate: &'static dyn IrqDomainXlate =
        ITS_XLATE.get().ok_or(ItsDomainError::UnsupportedLpiRange)?;
    let domain = kirq::register_irq_domain(
        kirq::IrqDomainTarget::NewChild {
            kind: kirq::IrqController::Msi,
            parent,
            space: kirq::HwirqSpace::new(LPI_BASE, lpi_end),
        },
        its_node,
        xlate,
    )
    .map_err(ItsDomainError::Registration)?;
    let its_domain = ItsDomain {
        domain,
        lpi_end,
        state: core::sync::atomic::AtomicU64::new(0),
    };
    khal::kprintln!(
        "ITS: domain={:?} lpi_range={:#x}..{:#x}",
        its_domain.domain,
        LPI_BASE,
        its_domain.lpi_end
    );
    khal::kprintln!("ITS: initial state={:?}", its_domain.state());
    ITS_DOMAIN.init_once(its_domain);
    match runtime::init(boot) {
        Ok(()) => {}
        Err(error) => khal::kprintln!("ITS: runtime tables unavailable: {error:?}"),
    }
    Ok(())
}

#[cfg(unittest)]
pub fn declared() -> bool {
    ITS_BOOT.get().is_some()
}

#[cfg(unittest)]
pub fn registered() -> bool {
    ITS_DOMAIN.get().is_some()
}

#[cfg(unittest)]
pub(super) fn registered_domain() -> Option<&'static ItsDomain> {
    ITS_DOMAIN.get()
}

/// Failure from the adapter-facing ITS binding API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ItsBindingError {
    /// The ITS runtime has not been published.
    NotReady,
    /// The devid/event/LPI key is not usable.
    InvalidKey,
    /// The KIRQ event ID has not been allocated.
    EventNotAllocated,
    /// The event/LPI is already bound, including a second devid.
    EventConflict,
    /// A command or property update failed; no successful completion is claimed.
    Hardware,
}

fn map_bind_error(error: runtime::BindError) -> ItsBindingError {
    match error {
        runtime::BindError::NotReady => ItsBindingError::NotReady,
        runtime::BindError::InvalidKey => ItsBindingError::InvalidKey,
        runtime::BindError::EventNotAllocated => ItsBindingError::EventNotAllocated,
        runtime::BindError::EventConflict => ItsBindingError::EventConflict,
        runtime::BindError::Command(_) | runtime::BindError::Property => ItsBindingError::Hardware,
    }
}

/// Binds one already-allocated event ID to `devid` and collection `icid`.
///
/// This is the `ItsDomain` binding API: devid stops at this boundary and does
/// not enter KIRQ. The flow gate stays closed until the MAPTI binding and
/// property enable complete.
pub fn bind(devid: u32, eventid: u32, icid: u16) -> Result<(), ItsBindingError> {
    runtime::bind_event(devid, eventid, icid).map_err(map_bind_error)
}

/// Tears down one binding through the fixed mask/INV/DISCARD/MAPD chain.
pub fn teardown(devid: u32, eventid: u32) -> Result<(), ItsBindingError> {
    runtime::teardown_event(devid, eventid).map_err(map_bind_error)
}

/// Failure while resolving a PCI `msi-map` entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MsiMapError {
    /// Firmware property access failed.
    Firmware(FwError),
    /// `msi-map-mask` or the map tuple is malformed.
    InvalidEncoding,
    /// The consumer has no usable `msi-parent` collection reference.
    MissingParent,
    /// The map target differs from the consumer's `msi-parent`.
    TargetMismatch,
    /// More than one map entry matches the masked RID.
    Ambiguous,
    /// `#msi-cells` is not the ITS binding's one event cell.
    UnsupportedCells(u32),
}

/// One resolved consumer RID to ITS devid/event/collection binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsiMapTarget {
    /// ITS firmware node selected by `msi-parent`.
    pub its: FwNodeId,
    /// Device ID from the matching `msi-map` entry.
    pub devid: u32,
    /// Event ID from the matching `msi-map` entry.
    pub eventid: u32,
    /// Collection ID from the consumer's `msi-parent` argument.
    pub icid: u16,
}

/// Resolves `rid` through a consumer's `msi-map` and `msi-parent` properties.
///
/// The consumer owns RID/mask policy; this function does not translate an ITS
/// event and does not allocate a devid or eventid. `msi-map-mask` is supported
/// with its 16-bit default and rejects malformed/ambiguous entries.
pub fn map_msi(
    consumer: FwNode<'_>,
    rid: u16,
    msi_cells: u32,
) -> Result<Option<MsiMapTarget>, MsiMapError> {
    if msi_cells != 1 {
        return Err(MsiMapError::UnsupportedCells(msi_cells));
    }
    let parent = consumer
        .reference("msi-parent", 0, 1)
        .map_err(MsiMapError::Firmware)?
        .ok_or(MsiMapError::MissingParent)?;
    let icid = parent
        .args
        .as_slice()
        .first()
        .copied()
        .ok_or(MsiMapError::MissingParent)?;
    let icid = u16::try_from(icid).map_err(|_| MsiMapError::InvalidEncoding)?;
    let mask = match consumer.property("msi-map-mask") {
        Ok(Some(property)) => {
            let value = property.as_u32().map_err(MsiMapError::Firmware)?;
            if value > u32::from(u16::MAX) {
                return Err(MsiMapError::InvalidEncoding);
            }
            value as u16
        }
        Ok(None) => u16::MAX,
        Err(error) => return Err(MsiMapError::Firmware(error)),
    };
    let mut found = None;
    consumer
        .map_entries("msi-map", 1, 2, &mut |entry| {
            if found.is_some() {
                return;
            }
            let Some(base) = entry.before.as_slice().first().copied() else {
                return;
            };
            let Some(devid) = entry.after.as_slice().first().copied() else {
                return;
            };
            let Some(eventid) = entry.after.as_slice().get(1).copied() else {
                return;
            };
            if base & u32::from(mask) != u32::from(rid) & u32::from(mask) {
                return;
            }
            if entry.target.id() != parent.node.id() {
                return;
            }
            found = Some(MsiMapTarget {
                its: entry.target.id(),
                devid,
                eventid,
                icid,
            });
        })
        .map_err(MsiMapError::Firmware)?;
    Ok(found)
}

/// Allocates one event ID for the aarch64 MSI backend.
pub(super) fn alloc_event_id() -> Option<u32> {
    runtime::alloc_event_id()
}

/// Releases one event ID after binding teardown.
pub(super) fn free_event_id(event: u32) -> bool {
    runtime::free_event_id(event)
}

/// Composes the shared GITS_TRANSLATER MSI message for an event ID.
pub(super) fn compose_msi(event: u32) -> Option<kirq::MsiMessage> {
    Some(kirq::MsiMessage::new(runtime::translater_address()?, event))
}

/// Whether `hwirq` is inside the registered ITS child's LPI range.
pub(super) fn is_lpi(hwirq: usize) -> bool {
    ITS_DOMAIN
        .get()
        .is_some_and(|domain| (LPI_BASE..domain.lpi_end).contains(&hwirq))
}

/// Domain source for a claim: the ITS child for an LPI, otherwise the GIC root.
pub(super) fn claim_domain(hwirq: usize) -> Option<kirq::IrqDomainId> {
    ITS_DOMAIN
        .get()
        .filter(|domain| (LPI_BASE..domain.lpi_end).contains(&hwirq))
        .map(|_| kirq::MSI_DOMAIN)
}

/// Returns the LPI Fasteoi flow only after MAPTI has published a binding.
///
/// This is the same-commit flow gate: an ITS LPI without a completed binding
/// remains `UnsupportedFlow`, so a number can never map without a chip.
pub(super) fn select_lpi_flow(desc: kirq::IrqDesc) -> Option<kirq::IrqFlow> {
    let domain = ITS_DOMAIN.get()?;
    if !(LPI_BASE..domain.lpi_end).contains(&desc.hwirq) {
        return None;
    }
    // The generic alloc_msix publication happens before the adapter can bind a
    // devid, so an MSI_DOMAIN LPI gets the chip at publication. The ITS-domain
    // path remains binding-gated.
    if desc.domain == Some(kirq::MSI_DOMAIN) {
        return Some(kirq::IrqFlow::Fasteoi(runtime::lpi_chip()));
    }
    if desc.domain != Some(domain.domain) {
        return None;
    }
    runtime::lpi_flow(desc.hwirq)
}

unittest::path_mod_test!(tests, "../../ut-tests/gic_its.rs");
unittest::path_mod_test!(device_tests, "../../ut-tests/gic_its_device.rs");
unittest::path_mod_test!(queue_tests, "../../ut-tests/gic_its_queue.rs");
unittest::path_mod_test!(table_tests, "../../ut-tests/gic_its_tables.rs");
unittest::path_mod_test!(runtime_tests, "../../ut-tests/gic_its_runtime.rs");

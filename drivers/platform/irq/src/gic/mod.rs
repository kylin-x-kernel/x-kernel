// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! GIC interrupt controller integration for AArch64 platforms.

use core::{fmt, sync::atomic::Ordering};

mod firmware;
pub use firmware::{GicConfigError, GicSelection};
mod xlate;
use xlate::GIC_XLATE;
pub use xlate::{GicCellError, GicXlate, is_gic_compatible};

mod gicv2;
mod gicv3;
pub mod its;
pub(super) mod lpi;
mod spi;

use kirq::TargetCpu;
use lazyinit::LazyInit;
use memaddr::{PhysAddr, VirtAddr};
use memspace::iomap_device;

const GICD_NAME: &str = "gicd";
const GICC_NAME: &str = "gicc";
const GICR_NAME: &str = "gicr";
/// MMIO frame span of one GICv3 redistributor.
const GICR_FRAME_SIZE: usize = 0x2_0000;
static GIC_INFO: LazyInit<GicConfig> = LazyInit::new();
static ACTIVE_GIC: LazyInit<GicVersion> = LazyInit::new();
static STANDARD_INTID_LIMIT: LazyInit<usize> = LazyInit::new();
/// Domain returned when the firmware-described GIC was registered. Firmware
/// consumers always use this instance's namespace; the well-known root remains
/// the fallback for platform-static boot paths that never registered one.
static GIC_DOMAIN: LazyInit<kirq::IrqDomainId> = LazyInit::new();

fn standard_intid_limit(typer: u32) -> usize {
    // ITLinesNumber includes the private prefix. IDbits also covers other
    // INTID classes and cannot bound the standard distributor register banks.
    (((typer as usize & 0x1f) + 1) * 32).min(1020)
}

fn remember_standard_intid_limit(typer: u32) {
    STANDARD_INTID_LIMIT.init_once(standard_intid_limit(typer));
}

fn select_gic_flow(
    desc: kirq::IrqDesc,
    limit: Option<usize>,
) -> Result<kirq::IrqFlow, kirq::IrqDescError> {
    use kirq::{IrqController, IrqDescError, IrqFlow, IrqTrigger};

    if desc.domain.is_none() && desc.controller == IrqController::Unknown && desc.hwirq < 32 {
        return Ok(IrqFlow::PerCpu);
    }

    // ITS LPIs have no GIC distributor line. B2d admits one only after its
    // MAPTI binding exists; otherwise the child domain's number stays an
    // explicit UnsupportedFlow rather than becoming a GIC SPI.
    if desc.controller == IrqController::Msi {
        return its::select_lpi_flow(desc)
            .ok_or(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }

    // External sources require an explicit GIC identity: either a controller
    // family on the descriptor or a registered domain owned by a GIC instance.
    if desc.domain.is_some() && !is_gic_domain(desc.domain) {
        return Err(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }
    if desc.domain.is_none() && desc.controller != IrqController::Gic {
        return Err(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }
    if !matches!(desc.controller, IrqController::Unknown | IrqController::Gic)
        || limit.is_none_or(|limit| desc.hwirq >= limit)
    {
        return Err(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }
    // Linux gic_set_type rejects negative-polarity SPI requests rather than
    // silently programming their positive counterpart. Private sources retain
    // their separate contract; unspecified triggers do not program ICFGR.
    if desc.hwirq >= 32 && matches!(desc.trigger, IrqTrigger::EdgeFalling | IrqTrigger::LevelLow) {
        return Err(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }
    // Like Linux gic_irq_domain_map, SGIs and PPIs use local control slots.
    // NMI preparation and forwarding remain separate PPI-only capabilities.
    if desc.hwirq < 32 {
        return Ok(IrqFlow::PerCpu);
    }
    let ordinary_flags = kirq::IrqFlags::SHARED | kirq::IrqFlags::WAKEUP_SOURCE;
    if !(desc.flags - ordinary_flags).is_empty()
        || desc.polarity == kirq::IrqPolarity::Low
        || desc.affinity != kirq::IrqAffinity::Any
    {
        return Err(IrqDescError::UnsupportedFlow { hwirq: desc.hwirq });
    }
    Ok(IrqFlow::Fasteoi(&spi::CHIP))
}

kcpu_slot::cpu_slot! {
    static LOCAL_INIT_STARTED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
}

unittest::path_mod_test!(tests, "../../ut-tests/gic.rs");
unittest::path_mod_test!(firmware_tests, "../../ut-tests/gic_firmware.rs");

/// Well-known domain reserved for the first firmware-registered GIC.
pub const GIC_ROOT_DOMAIN: kirq::IrqDomainId = kirq::GIC_ROOT_DOMAIN;

/// Domain used for claims on this GIC instance.
///
/// `init_from_fwnode` records the identifier returned by registration. The
/// well-known root keeps platform-static boot paths that initialize the GIC
/// without firmware working under the same namespace.
/// Domain for a claimed hardware number: ITS child for an LPI, GIC root else.
fn claim_domain(hwirq: usize) -> kirq::IrqDomainId {
    its::claim_domain(hwirq).unwrap_or_else(gic_domain)
}

fn gic_domain() -> kirq::IrqDomainId {
    GIC_DOMAIN.get().copied().unwrap_or(GIC_ROOT_DOMAIN)
}

/// Whether `domain` is the namespace owned by this GIC instance.
///
/// This driver is the singleton backend for one initialized controller; it
/// accesses that controller's registers through `desc.hwirq` alone. Accepting
/// any domain of the GIC family would therefore admit a second instance's
/// sources while programming the first instance. Family membership is not
/// instance ownership; additional instances need their own controller backend
/// and register access before they can be admitted here.
fn is_gic_domain(domain: Option<kirq::IrqDomainId>) -> bool {
    domain == Some(gic_domain())
}

pub const fn irq_desc(hwirq: usize, trigger: kirq::IrqTrigger) -> kirq::IrqDesc {
    kirq::gic_irq_desc(hwirq, trigger)
}

pub const fn level_irq_desc(hwirq: usize) -> kirq::IrqDesc {
    kirq::gic_level_irq_desc(hwirq)
}

pub const fn edge_irq_desc(hwirq: usize) -> kirq::IrqDesc {
    kirq::gic_edge_irq_desc(hwirq)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GicVersion {
    V2,
    V3,
}

impl fmt::Display for GicVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::V2 => "GICv2",
            Self::V3 => "GICv3",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GicMmioRegion {
    pub paddr: PhysAddr,
    pub size: usize,
}

/// Maximum number of disjoint GICv3 redistributor regions carried by
/// [`GicConfig`].
pub const MAX_GICR_REGIONS: usize = 8;

/// Firmware-described GICv3 redistributor layout.
///
/// Device tree may describe multiple GICR regions and an explicit
/// redistributor stride. The current arm-gic-driver backend walks one
/// contiguous frame array, so [`init`] accepts this description only when the
/// regions are contiguous and the stride is the architectural default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GicRedistributorConfig {
    /// Regions in firmware order; only the first `count` entries are used.
    pub regions: [Option<GicMmioRegion>; MAX_GICR_REGIONS],
    /// Number of valid entries in `regions`.
    pub count: usize,
    /// Firmware-declared redistributor stride, or zero for the default.
    pub stride: usize,
}

impl GicRedistributorConfig {
    /// Iterates the valid redistributor regions in firmware order.
    pub fn regions(&self) -> impl Iterator<Item = GicMmioRegion> + '_ {
        self.regions
            .iter()
            .take(self.count)
            .filter_map(|region| *region)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GicConfig {
    pub version: GicVersion,
    pub gicd: GicMmioRegion,
    pub gicc: Option<GicMmioRegion>,
    pub gicr: Option<GicRedistributorConfig>,
    pub gich: Option<GicMmioRegion>,
    pub gicv: Option<GicMmioRegion>,
}

impl GicConfig {
    fn map_gicd(self) -> VirtAddr {
        map_mmio_region(self.gicd, GICD_NAME)
    }

    fn map_gicc(self) -> VirtAddr {
        map_mmio_region(
            #[expect(
                clippy::expect_used,
                reason = "CG-021-no-panic-on-reachable-failure: Fatal boot: GICv2 has no \
                          CPU-interface region; interrupt-controller initialization has no error \
                          return or recovery"
            )]
            self.gicc.expect("missing GICC region"),
            GICC_NAME,
        )
    }

    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: init validates the GICv3 redistributor \
                  layout before mapping, so the configuration and its first region are present"
    )]
    fn map_gicr(self) -> VirtAddr {
        let gicr = self.gicr.expect("missing GICR configuration");
        let first = gicr.regions().next().expect("missing GICR region");
        // The backend maps one contiguous frame array, so adjacent declared
        // regions are mapped as their combined span.
        let end = gicr
            .regions()
            .map(|region| region.paddr.as_usize() + region.size)
            .max()
            .expect("missing GICR region");
        map_mmio_region(
            GicMmioRegion {
                paddr: first.paddr,
                size: end - first.paddr.as_usize(),
            },
            GICR_NAME,
        )
    }
}

#[expect(
    clippy::panic,
    reason = "CG-021-no-panic-on-reachable-failure: Fatal boot: a firmware-described GIC register \
              region cannot be mapped; interrupt-controller initialization has no error return or \
              recovery"
)]
fn map_mmio_region(region: GicMmioRegion, name: &'static str) -> VirtAddr {
    iomap_device(region.paddr, region.size, name)
        .unwrap_or_else(|err| panic!("failed to map {name}: {err:?}"))
}

fn guest_interface(config: GicConfig) -> Option<kirq::GuestIrqInterface> {
    if config.version != GicVersion::V2 {
        return None;
    }
    let control = config.gich?;
    let cpu = config.gicv?;
    let regions = [config.gicd, config.gicc?, control, cpu];
    for (index, region) in regions.iter().enumerate() {
        let start = region.paddr.as_usize();
        let end = start.checked_add(region.size)?;
        if !start.is_multiple_of(4096) || region.size == 0 {
            return None;
        }
        for other in &regions[..index] {
            let other_start = other.paddr.as_usize();
            let other_end = other_start.checked_add(other.size)?;
            if start < other_end && other_start < end {
                return None;
            }
        }
    }
    if control.size < 0x1000 || cpu.size < 0x2000 {
        return None;
    }
    Some(kirq::GuestIrqInterface::GicV2 {
        control_paddr: control.paddr.as_usize(),
        cpu_paddr: cpu.paddr.as_usize(),
    })
}

fn remember_config(config: GicConfig) {
    if let Some(saved) = GIC_INFO.get() {
        assert_eq!(*saved, config, "GIC config changed after initialization");
    } else {
        GIC_INFO.init_once(config);
    }
}

pub fn set_config(config: GicConfig) {
    remember_config(config);
}

pub fn active_version() -> GicVersion {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: GIC initialization records its \
                  configuration before publishing interrupt operations"
    )]
    ACTIVE_GIC
        .get()
        .copied()
        .or_else(|| GIC_INFO.get().copied().map(|config| config.version))
        .expect("GIC config not initialized")
}

/// Failure to initialize the GIC or one CPU's interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GicInitError {
    /// A GICv2 configuration describes a redistributor.
    UnexpectedRedistributor,
    /// A GICv3 configuration lacks a redistributor.
    MissingRedistributor,
    /// The GICv3 redistributor region count is zero or exceeds the backend limit.
    InvalidRedistributorCount,
    /// The declared GICv3 redistributor region count differs from the regions present.
    RedistributorCountMismatch,
    /// The GICv3 redistributor stride is not the architected frame size.
    UnsupportedRedistributorStride,
    /// A GICv3 redistributor region is not a whole number of frames.
    UnalignedRedistributorRegion,
    /// GICv3 redistributor regions are not contiguous.
    DiscontiguousRedistributorRegions,
    /// A GICv3 redistributor region end overflows the address space.
    RedistributorRegionOverflow,
    /// The firmware description of the controller is malformed.
    InvalidFirmwareConfig(GicConfigError),
    /// The firmware description has no available supported controller.
    NoController,
    /// The controller node could not be associated with its IRQ domain.
    DomainRegistration(kirq::IrqDomainRegisterError),
    /// Local initialization was entered with IRQ delivery enabled.
    LocalIrqsEnabled,
    /// Local initialization was already attempted on this CPU.
    LocalInitAlreadyAttempted,
    /// The GICv2 controller has not been initialized.
    NotInitialized,
    /// The GICv2 logical CPU exceeds the CPU-interface range.
    LogicalCpuOutOfRange,
    /// The GICv2 CPU target is not one implemented CPU-interface bit.
    InvalidCpuTarget,
    /// The GICv2 CPU target conflicts with an established association.
    ConflictingCpuTarget,
    /// The current CPU has no hardware identity.
    MissingHardwareCpuId,
    /// The boot CPU's GICv2 target could not be discovered.
    BootCpuTargetDiscovery,
    /// The current CPU's GICv2 target could not be discovered.
    CurrentCpuTargetDiscovery,
    /// The GICv3 CPU interface failed to initialize.
    CpuInterface {
        /// Backend diagnostic.
        reason: &'static str,
    },
}

impl fmt::Display for GicInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedRedistributor => {
                f.write_str("GICv2 configuration carries a redistributor")
            }
            Self::MissingRedistributor => f.write_str("GICv3 configuration lacks a redistributor"),
            Self::InvalidRedistributorCount => {
                f.write_str("invalid GICv3 redistributor region count")
            }
            Self::RedistributorCountMismatch => {
                f.write_str("GICv3 redistributor region count mismatch")
            }
            Self::UnsupportedRedistributorStride => {
                f.write_str("unsupported GICv3 redistributor stride")
            }
            Self::UnalignedRedistributorRegion => {
                f.write_str("GICv3 redistributor region is not frame-aligned")
            }
            Self::DiscontiguousRedistributorRegions => {
                f.write_str("discontiguous GICv3 redistributor regions are unsupported")
            }
            Self::RedistributorRegionOverflow => {
                f.write_str("GICv3 redistributor region overflows")
            }
            Self::InvalidFirmwareConfig(error) => {
                write!(f, "invalid GIC firmware configuration: {error:?}")
            }
            Self::NoController => {
                f.write_str("no available supported GIC controller in firmware description")
            }
            Self::DomainRegistration(error) => {
                write!(f, "failed to register GIC IRQ domain: {error:?}")
            }
            Self::LocalIrqsEnabled => f.write_str("local GIC initialization requires IRQs masked"),
            Self::LocalInitAlreadyAttempted => {
                f.write_str("local GIC initialization already attempted")
            }
            Self::NotInitialized => f.write_str("GICv2 is not initialized"),
            Self::LogicalCpuOutOfRange => {
                f.write_str("GICv2 logical CPU exceeds the CPU-interface range")
            }
            Self::InvalidCpuTarget => {
                f.write_str("GICv2 CPU target is not one implemented CPU-interface bit")
            }
            Self::ConflictingCpuTarget => f.write_str("conflicting GICv2 CPU target association"),
            Self::MissingHardwareCpuId => f.write_str("GICv2 CPU has no hardware identity"),
            Self::BootCpuTargetDiscovery => f.write_str("failed to discover boot GICv2 CPU target"),
            Self::CurrentCpuTargetDiscovery => {
                f.write_str("failed to discover current GICv2 CPU target")
            }
            Self::CpuInterface { reason } => {
                write!(f, "GICv3 CPU interface initialization failed: {reason}")
            }
        }
    }
}

/// Validates the firmware-described layout against the current backend.
fn validate_config(config: GicConfig) -> Result<(), GicInitError> {
    match config.version {
        GicVersion::V2 => {
            if config.gicr.is_some() {
                return Err(GicInitError::UnexpectedRedistributor);
            }
            Ok(())
        }
        GicVersion::V3 => {
            let gicr = config.gicr.ok_or(GicInitError::MissingRedistributor)?;
            if gicr.count == 0 || gicr.count > MAX_GICR_REGIONS {
                return Err(GicInitError::InvalidRedistributorCount);
            }
            if gicr
                .regions
                .iter()
                .filter(|region| region.is_some())
                .count()
                != gicr.count
            {
                return Err(GicInitError::RedistributorCountMismatch);
            }
            if gicr.stride != 0 && gicr.stride != GICR_FRAME_SIZE {
                return Err(GicInitError::UnsupportedRedistributorStride);
            }
            let mut previous_end = None;
            for region in gicr.regions() {
                if region.size == 0 || !region.size.is_multiple_of(GICR_FRAME_SIZE) {
                    return Err(GicInitError::UnalignedRedistributorRegion);
                }
                let start = region.paddr.as_usize();
                if let Some(end) = previous_end
                    && end != start
                {
                    return Err(GicInitError::DiscontiguousRedistributorRegions);
                }
                previous_end = Some(
                    start
                        .checked_add(region.size)
                        .ok_or(GicInitError::RedistributorRegionOverflow)?,
                );
            }
            Ok(())
        }
    }
}

/// Initializes the controller and the primary CPU interface.
///
/// Call during boot with local CPU IRQ delivery masked and before activating
/// interrupt sources. This includes the local setup described by
/// [`init_current_cpu`]; it is not a runtime reinitialization operation.
///
/// # Errors
/// Returns an error when the firmware-described register layout is not
/// supported by this backend, GICv2 cannot discover or publish a consistent
/// boot CPU-interface target, or a local CPU initialization or boot-context
/// error occurs. GICv2 target discovery precedes its distributor reset, so
/// that failure leaves the controller untouched; failures after setup may
/// leave global effects in place because boot has no rollback path.
///
/// # Panics
/// Panics on conflicting configuration, invalid MMIO configuration or a fatal
/// controller-wide initialization failure.
pub fn init(config: GicConfig) -> Result<(), GicInitError> {
    validate_config(config)?;
    remember_config(config);
    if let Some(active) = ACTIVE_GIC.get() {
        assert_eq!(
            *active, config.version,
            "GIC version changed after initialization"
        );
    } else {
        ACTIVE_GIC.init_once(config.version);
    }

    match config.version {
        GicVersion::V2 => gicv2::init(config.map_gicd(), config.map_gicc())?,
        GicVersion::V3 => gicv3::init(config.map_gicd(), config.map_gicr()),
    }

    init_current_cpu()
}

/// Discovers the GIC through a firmware-node backend and initializes it for
/// the primary CPU.
///
/// The caller supplies the root published by the active device-description
/// backend (device tree, ACPI, or static configuration). Requires the same
/// masked boot context as [`init`]. The selected controller node must outlive
/// the kernel because it becomes the identity under which consumers map
/// firmware interrupts. Register mapping and hardware setup remain here,
/// independent of how the facts were obtained.
///
/// # Errors
/// Returns an error if the selected node's status or translated register
/// resources are invalid, no supported controller is available, the
/// firmware-described layout is unsupported, the controller node cannot be
/// associated with its IRQ domain, or CPU setup fails.
///
/// # Panics
/// Has the same controller-wide failure conditions as [`init`].
pub fn init_from_fwnode(root: fwnode::FwNode<'static>) -> Result<(), GicInitError> {
    let GicSelection { config, controller } = GicConfig::from_fwnode(root)
        .map_err(|error| {
            error!("invalid GIC firmware configuration: {error:?}");
            GicInitError::InvalidFirmwareConfig(error)
        })?
        .ok_or(GicInitError::NoController)?;
    init(config)?;
    // Probe and cache the firmware-declared ITS after the GIC is usable.
    // This function publishes no domain, LPI or route; boot orchestration later
    // registers the child domain from the cache, and the descriptor remains
    // private to irq-driver.
    its::discover_and_report(root);
    // Boot wiring explicitly keeps the primary GIC on the legacy root. A future
    // second hardware instance must choose `IrqDomainTarget::New` on its own
    // initialization path instead of relying on family-based root selection.
    let domain = kirq::register_irq_domain(
        kirq::IrqDomainTarget::Existing(GIC_ROOT_DOMAIN),
        controller,
        &GIC_XLATE,
    )
    .map_err(|error| {
        error!("failed to register GIC IRQ domain: {error:?}");
        GicInitError::DomainRegistration(error)
    })?;
    GIC_DOMAIN.init_once(domain);
    Ok(())
}

/// Initializes this CPU's GIC interface during bring-up.
///
/// Keep local CPU IRQ delivery masked throughout this call and do not migrate
/// execution. In pseudo-NMI builds, DAIF.I must still be set on entry; this call
/// establishes PMR masking but does not enable IRQ delivery.
///
/// [`init`] (including [`init_from_fwnode`]) already calls this for the
/// primary CPU. Secondary CPUs call it once before activating local sources.
/// This is not an idempotent readiness check: it resets interface priorities
/// and private interrupt enable/active state. GICv2 SGI enable bits may be
/// read-as-one/write-ignored; CPU IRQ masking protects the preparation phase.
///
/// # Errors
/// On GICv3, returns a CPU-interface initialization error before setting EOI
/// mode or publishing PMR readiness. On GICv2, returns an error when the local
/// CPU-interface target cannot be discovered or recorded consistently; that
/// check precedes the destructive local reset. Partial hardware setup is not
/// rolled back; callers must not activate sources or continue CPU bring-up
/// after failure. Also rejects IRQ-enabled entry or a repeated initialization
/// attempt before touching local controller registers, including retries after
/// failure.
///
/// # Panics
/// Panics if global controller initialization has not run.
pub fn init_current_cpu() -> Result<(), GicInitError> {
    let version = active_version();
    if karch::local_irq_enabled() {
        return Err(GicInitError::LocalIrqsEnabled);
    }
    // The boot caller excludes migration. Claim before any destructive MMIO;
    // an unsuccessful attempt stays claimed because hardware is not rolled back.
    if LOCAL_INIT_STARTED
        .current_shared()
        .swap(true, Ordering::Relaxed)
    {
        return Err(GicInitError::LocalInitAlreadyAttempted);
    }
    match version {
        GicVersion::V2 => gicv2::init_current_cpu()?,
        GicVersion::V3 => {
            gicv3::init_current_cpu()?;
            // PMR (ICC_PMR_EL1) only exists on GICv3; on a degraded build
            // (GICv2) it must never be touched, so only mark the CPU
            // interface PMR-ready here, after its initialization guard is gone.
            #[cfg(feature = "nmi-pseudo")]
            karch::pmr::initialize_masked();
        }
    }
    Ok(())
}

pub fn set_trigger(interrupt_id: usize, edge: bool) {
    if its::is_lpi(interrupt_id) {
        return;
    }
    match active_version() {
        GicVersion::V2 => gicv2::set_trigger(interrupt_id, edge),
        GicVersion::V3 => gicv3::set_trigger(interrupt_id, edge),
    }
}

pub fn enable(irq: usize, enabled: bool) {
    if its::is_lpi(irq) {
        return;
    }
    match active_version() {
        GicVersion::V2 => gicv2::enable(irq, enabled),
        GicVersion::V3 => gicv3::enable(irq, enabled),
    }
}

/// Claim, classify, and dispatch an interrupt taken from an IRQ-on context.
///
/// GICv3 uses the post-ack running priority, or the hardware-NMI acknowledge
/// register, to select kirq's generic IRQ or NMI handler. GICv2 always uses the
/// generic IRQ handler. The return value is resolved normal-IRQ metadata for
/// the outer deferred hook, not a claim classification.
/// # Safety
/// The caller must uphold [`kirq::IntrManagerIf::dispatch_irq`]'s contract.
unsafe fn gic_dispatch_irq_from_irqson(_unused: usize) -> Option<kirq::Virq> {
    match active_version() {
        // SAFETY: the provider forwards the ordinary entry contract on this CPU.
        GicVersion::V2 => unsafe { gicv2::dispatch_irq_from_irqson() },
        // SAFETY: the provider forwards the ordinary entry contract on this CPU.
        GicVersion::V3 => unsafe { gicv3::dispatch_irq_from_irqson() },
    }
}

/// Dispatch an NMI taken from a context with IRQs **disabled**.
///
/// Mirrors Linux `__gic_handle_irq_from_irqsoff`.  Dispatches to the
/// version‑specific irqsoff backend.  GICv3 saves/lowers/restores PMR around
/// the ack; GICv2 merely acks (no pseudo‑NMI support). It does **not** open the
/// NMI window. A valid claim is dispatched and completed through kirq's generic
/// NMI helper before this function returns.
/// # Safety
/// The caller must uphold [`kirq::IntrManagerIf::dispatch_nmi`]'s contract.
unsafe fn gic_dispatch_nmi_from_irqsoff(_unused: usize) {
    let claim = match active_version() {
        GicVersion::V2 => gicv2::dispatch_irq_from_irqsoff(),
        GicVersion::V3 => gicv3::dispatch_irq_from_irqsoff(),
    };
    if let Some((hwirq, completion_cookie)) = claim {
        // SAFETY: the acknowledged claim is unique and consumed on this CPU
        // before returning to the caller's IRQ-masked NMI entry.
        let pending = unsafe {
            kirq::PendingIrq::new(
                kirq::IrqRef::Domain(claim_domain(hwirq), hwirq),
                completion_cookie,
            )
        };
        kirq::generic_handle_nmi(pending);
    }
}

/// Deactivate a previously dispatched interrupt.
/// PMR is restored by the exception exit path (saved at entry).
/// # Safety
/// The caller must uphold [`kirq::IntrManagerIf::complete_irq`]'s contract.
unsafe fn complete_irq(completion_cookie: usize) {
    match active_version() {
        GicVersion::V2 => gicv2::complete_irq(completion_cookie),
        GicVersion::V3 => gicv3::complete_irq(completion_cookie),
    }
}

pub fn notify_cpu(interrupt_id: usize, target: TargetCpu) {
    match active_version() {
        GicVersion::V2 => gicv2::notify_cpu(interrupt_id, target),
        GicVersion::V3 => gicv3::notify_cpu(interrupt_id, target),
    }
}

/// Runs a bounded, non-blocking test action while the real GICv3 lock is held.
///
/// Requires initialized GIC and local irq_work readiness. The action may submit
/// irq_work or arrange an NMI, but must not wait for the ordinary IRQ to drain
/// while this lock masks it. Returns `false` without running the action on GICv2.
#[cfg(unittest)]
pub fn with_irq_work_gic_lock_for_test(action: impl FnOnce()) -> bool {
    match active_version() {
        GicVersion::V2 => false,
        GicVersion::V3 => {
            gicv3::with_irq_work_gic_lock_for_test(action);
            true
        }
    }
}

/// Samples the current CPU's GICv2 PPI for kernel integration tests.
/// Returns `(enabled, active, forwarded)`, or `None` for other controllers/IDs.
#[cfg(unittest)]
pub fn local_ppi_state_for_test(irq: usize) -> Option<(bool, bool, bool)> {
    if ACTIVE_GIC.get() != Some(&GicVersion::V2) || !(16..32).contains(&irq) {
        return None;
    }
    Some(gicv2::local_ppi_state_for_test(irq))
}

/// Pends a GICv2 PPI on the executing CPU for kernel integration tests.
/// Returns `false` for other controllers or non-PPI IDs.
///
/// # Safety
/// The caller owns this source, has stopped its producer, and excludes local
/// IRQs and migration. It must drain delivery and restore source state before
/// relinquishing that ownership.
#[cfg(unittest)]
pub unsafe fn pend_local_ppi_for_test(irq: usize) -> bool {
    if ACTIVE_GIC.get() != Some(&GicVersion::V2) || !(16..32).contains(&irq) {
        return false;
    }
    gicv2::pend_local_ppi_for_test(irq);
    true
}

pub fn set_prio(irq: usize, priority: u8) {
    // NMI classification relies on the invariant that only NMI sources live
    // below IRQ_THRESHOLD: excp routes IRQs taken with PMR <= NMI_ONLY to the
    // NMI path, and GICv3 treats RPR == 0 as NMI.  Programming a normal IRQ
    // into that range would silently drop it as an "Unhandled NMI" whenever
    // it fires inside a critical section.
    assert!(
        priority == 0 || priority >= karch::pmr::IRQ_THRESHOLD,
        "set_prio({irq}, {priority:#x}): non-NMI priority must be >= {:#x}",
        karch::pmr::IRQ_THRESHOLD
    );
    match active_version() {
        GicVersion::V2 => gicv2::set_prio(irq, priority),
        GicVersion::V3 => gicv3::set_prio(irq, priority),
    }
}

/// Return whether the active GIC advertises GICv3.3 NMI support.
#[cfg(feature = "nmi-hardware")]
pub fn supports_hardware_nmi() -> bool {
    match active_version() {
        GicVersion::V2 => false,
        GicVersion::V3 => gicv3::supports_hardware_nmi(),
    }
}

/// Set or clear the GICv3.3 NMI attribute for an interrupt line.
///
/// Returns `false` when the active GIC cannot program the attribute for
/// this line (GICv2, unsupported INTID, or missing redistributor frame).
#[cfg(feature = "nmi-hardware")]
pub fn set_nmi_attr(irq: usize, nmi: bool) -> bool {
    match active_version() {
        GicVersion::V2 => {
            warn!("hardware NMI is not supported on GICv2");
            false
        }
        GicVersion::V3 => gicv3::set_nmi_attr(irq, nmi),
    }
}

#[kiface::provide]
impl kirq::IntrManagerIf {
    fn deferred_affinity(_desc: kirq::IrqDesc) -> Option<&'static kirq::IrqDeferredAffinityChip> {
        None
    }

    fn immediate_affinity(desc: kirq::IrqDesc) -> Option<&'static kirq::IrqAffinityChip> {
        let version = ACTIVE_GIC.get()?;
        if !(32..1020).contains(&desc.hwirq)
            || !matches!(
                select_gic_flow(desc, STANDARD_INTID_LIMIT.get().copied()),
                Ok(kirq::IrqFlow::Fasteoi(_))
            )
        {
            return None;
        }
        match version {
            GicVersion::V2 => Some(&gicv2::AFFINITY),
            GicVersion::V3 => Some(&gicv3::AFFINITY),
        }
    }

    fn percpu_nmi(desc: kirq::IrqDesc) -> Option<&'static kirq::PerCpuNmiChip> {
        #[cfg(any(feature = "nmi-pseudo", feature = "nmi-hardware"))]
        if ACTIVE_GIC.get() == Some(&GicVersion::V3)
            && is_gic_domain(desc.domain)
            && matches!(
                select_gic_flow(desc, STANDARD_INTID_LIMIT.get().copied()),
                Ok(kirq::IrqFlow::PerCpu)
            )
            && (16..32).contains(&desc.hwirq)
            && kplat::nm_irq::NmiMechanismIf::mode() != kplat::nm_irq::NmiMode::None
        {
            return Some(&gicv3::nmi::CHIP);
        }
        let _ = desc;
        None
    }

    fn guest_interface() -> Option<kirq::GuestIrqInterface> {
        if ACTIVE_GIC.get() != Some(&GicVersion::V2) {
            return None;
        }
        guest_interface(*GIC_INFO.get()?)
    }

    fn percpu_forwarding(desc: kirq::IrqDesc) -> Option<&'static kirq::PerCpuForwardingChip> {
        (ACTIVE_GIC.get() == Some(&GicVersion::V2)
            && is_gic_domain(desc.domain)
            && (16..32).contains(&desc.hwirq)
            && select_gic_flow(desc, STANDARD_INTID_LIMIT.get().copied())
                == Ok(kirq::IrqFlow::PerCpu))
        .then_some(&gicv2::FORWARDING)
    }

    fn select_flow(desc: kirq::IrqDesc) -> Result<kirq::IrqFlow, kirq::IrqDescError> {
        select_gic_flow(desc, STANDARD_INTID_LIMIT.get().copied())
    }

    fn prepare_local_irq_work() -> Option<fn()> {
        match active_version() {
            GicVersion::V2 => None,
            GicVersion::V3 => gicv3::prepare_local_irq_work(),
        }
    }

    fn configure(desc: kirq::IrqDesc) -> Result<(), kirq::IrqDescError> {
        if its::is_lpi(desc.hwirq) {
            return Ok(());
        }
        match active_version() {
            GicVersion::V2 => gicv2::configure(desc),
            GicVersion::V3 => gicv3::configure(desc),
        }
    }

    fn enable(desc: kirq::IrqDesc, enabled: bool) {
        crate::gic::enable(desc.hwirq, enabled);
    }

    /// IRQ path: IRQs were enabled → may be IRQ or NMI.
    ///
    /// The GIC owns claim-time IRQ/NMI classification and invokes the matching
    /// generic handler before returning to the common IRQ-entry tail.
    /// # Safety
    /// The caller must uphold [`kirq::IntrManagerIf::dispatch_irq`]'s contract.
    unsafe fn dispatch_irq(irq: usize) -> Option<kirq::Virq> {
        // SAFETY: the facade caller supplies the ordinary IRQ entry contract.
        unsafe { crate::gic::gic_dispatch_irq_from_irqson(irq) }
    }

    /// NMI path: IRQs were disabled → no lock, no NMI window, PMR protected.
    /// # Safety
    /// The caller must uphold [`kirq::IntrManagerIf::dispatch_nmi`]'s contract.
    unsafe fn dispatch_nmi(irq: usize) {
        // SAFETY: the facade caller supplies the dedicated NMI entry contract.
        unsafe { crate::gic::gic_dispatch_nmi_from_irqsoff(irq) };
    }

    /// Deactivate the interrupt.  PMR is restored by exception exit.
    /// # Safety
    /// The caller must uphold [`kirq::IntrManagerIf::complete_irq`]'s contract.
    unsafe fn complete_irq(completion_cookie: usize) {
        // SAFETY: the facade caller retains the original claim and CPU exclusion.
        unsafe { crate::gic::complete_irq(completion_cookie) };
    }

    fn notify_cpu(interrupt_id: usize, target: kirq::TargetCpu) {
        crate::gic::notify_cpu(interrupt_id, target);
    }

    fn set_prio(irq: usize, priority: u8) {
        crate::gic::set_prio(irq, priority);
    }
}

#[cfg(target_arch = "aarch64")]
#[kiface::provide]
impl kirq::MsiBackendIf {
    fn alloc_msi_vector(
        _token: kirq::MsiBackendToken,
        kind: kirq::MsiKind,
        _affinity: kirq::IrqAffinity,
    ) -> Option<kirq::Hwirq> {
        match kind {
            kirq::MsiKind::PciMsix => its::alloc_event_id().map(|event| 8192 + event as usize),
        }
    }

    fn free_msi_vector(reservation: kirq::MsiReservation) {
        let event = reservation
            .hwirq()
            .checked_sub(8192)
            .and_then(|event| u32::try_from(event).ok());
        assert!(
            event.is_some_and(its::free_event_id),
            "owned ITS event ID must still be allocated"
        );
    }

    fn compose_msi_message(
        _token: kirq::MsiBackendToken,
        hwirq: kirq::Hwirq,
        _affinity: kirq::IrqAffinity,
    ) -> Option<kirq::MsiMessage> {
        its::compose_msi(u32::try_from(hwirq.checked_sub(8192)?).ok()?)
    }
}

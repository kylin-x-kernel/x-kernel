// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Firmware-described **device** abstraction.
//!
//! This module is the single seam between firmware-table parsers (DT / ACPI)
//! and consumers that need to know what hardware exists and how to reach it
//! (e.g. `drivers/integration/kdevmanager` bus backends,
//! `drivers/platform/pci` host detection, `drivers/devices/virtio` interrupt routing).
//!
//! Layering rationale
//! ------------------
//! The device-tree and `acpi` parsers are *raw firmware-table readers*. Higher layers
//! should not couple to a particular firmware flavor. Instead they call the
//! flavor-neutral entries here, which try Device Tree first and fall back to
//! ACPI where applicable. New firmware sources (UEFI device-paths, SMBIOS,
//! platform-static tables) plug in by extending the helpers in this file
//! without touching the consumers.
//!
//! Re-exports
//! ----------
//! Firmware-neutral PCI host/window types come from `pci-base`; the remaining
//! interrupt description types are provided by the firmware seam until the
//! INTx production switch removes them.

pub use fwnode::{
    FwDmaError, FwDmaRange, FwDmaRanges, FwDmaWindow, FwError, FwIrqSpec, FwMmioResource, FwNode,
    FwNodeId, FwNodeOps, FwProperty, FwPropertyValue, FwReference, FwSource,
};
pub use pci_base::{
    PciBusRange, PciConfigWindow, PciHostBridge, PciHostCam, PciHostSource, PciWindow, PciWindows,
};

pub use super::pci::PciIntxSpec;

/// Which firmware table the device description was read from.
///
/// Kept as a flat enum here (rather than borrowing `kdevmanager`'s
/// `DiscoveryOrigin`) so this layer stays free of driver-framework deps.
/// Callers that need to record the origin can map this 1:1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirmwareSource {
    /// Flattened Device Tree.
    DeviceTree,
    /// ACPI tables.
    Acpi,
}

/// One device described by firmware, normalized for the kernel driver
/// framework.
///
/// `firmware_id` is the matched raw firmware identity string (a DT
/// `compatible` today; ACPI `_HID/_CID` in the future). Consumers keep this
/// raw identifier and let the driver registry perform Linux-style matching
/// against per-driver firmware ID tables. Resources are optional because not
/// every firmware node carries them. `source` records which firmware table the
/// description came from so consumers do not have to hard-code an origin.
///
/// Resources are normalized here; firmware-specific interpretation stays
/// behind the neutral `node` handle. Ancestor translation, the device DMA
/// mask, coherency defaults and IOMMU routing remain integration policy.
#[derive(Clone, Copy, Debug)]
pub struct FirmwareDevice {
    pub firmware_id: &'static str,
    pub source: FirmwareSource,
    /// Backend-neutral handle to the matched firmware node.
    ///
    /// Consumers that need more than the normalized resources below — for
    /// example the resolved DMA window and effective coherency — query this
    /// handle rather than depending on a concrete firmware parser.
    pub node: FwNode<'static>,
    /// The node's first MMIO range, normalized for this target.
    ///
    /// `Ok(None)` means the node declares no first MMIO range; a declaration
    /// that cannot be read or represented as `usize` is reported instead of
    /// being folded into "absent". Consumers must distinguish the two, exactly
    /// as they do for `irq`.
    pub mmio: Result<Option<MmioResource>, FwError>,
    /// The node's first interrupt declaration, still carrying its exact
    /// controller node and complete binding cells. A malformed declaration is
    /// reported, not silently treated as "no interrupt": downstream mapping
    /// must distinguish the two. `Ok(None)` means the node declares none.
    pub irq: Result<Option<FwIrqSpec<'static>>, FwError>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MmioResource {
    pub base: usize,
    pub size: usize,
}

/// Returns `true` if any firmware device description (DT or ACPI) has been
/// initialized.
///
/// Used by platform-static fallback backends to decide whether to register
/// hard-coded peripherals (which would otherwise duplicate firmware-described
/// nodes).
pub fn has_device_description() -> bool {
    if rs_fdtree::boot::fdt().is_some() {
        return true;
    }
    #[cfg(target_arch = "x86_64")]
    if acpi::desc().is_some() {
        return true;
    }
    false
}

/// Locate the primary PCI host bridge.
///
/// Tries Device Tree (`pci-host-(e)cam-generic`) first, then ACPI MCFG. Only
/// segment 0 is considered. Callers that need caching should cache the result
/// themselves.
pub fn pci_host() -> Option<PciHostBridge> {
    if let Some(fdt) = rs_fdtree::boot::fdt()
        && let Some(host) = super::pci::host_info(fdt)
    {
        return Some(host);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if let Some(mcfg) = acpi::find_mcfg_from_init()
            && mcfg.pci_segment == 0
        {
            return Some(PciHostBridge {
                host_id: None,
                source: PciHostSource::Acpi,
                cam: PciHostCam::Ecam,
                config: PciConfigWindow {
                    base: mcfg.base_address,
                    size: ((mcfg.end_bus as u64).saturating_sub(mcfg.start_bus as u64) + 1) << 20,
                },
                bus: PciBusRange {
                    start: mcfg.start_bus,
                    end: mcfg.end_bus,
                },
                windows: PciWindows::new(),
                swizzle_irq: None,
            });
        }
    }

    None
}

/// Returns the firmware source that described the primary PCI host bridge,
/// or `None` if no firmware-described host was found.
///
/// Mirrors the discovery priority used by [`pci_host`]: Device Tree first,
/// then ACPI MCFG. Useful for callers that need to record provenance (e.g.
/// the device-database `DiscoveryOrigin`) without re-doing the table walk.
pub fn pci_host_source() -> Option<FirmwareSource> {
    if rs_fdtree::boot::fdt()
        .and_then(super::pci::host_info)
        .is_some()
    {
        return Some(FirmwareSource::DeviceTree);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if let Some(mcfg) = acpi::find_mcfg_from_init()
            && mcfg.pci_segment == 0
        {
            return Some(FirmwareSource::Acpi);
        }
    }

    None
}

/// Returns the first non-prefetchable PCI memory range from firmware.
///
/// Tries Device Tree first; on x86 falls back to a best-effort byte scan of
/// the ACPI DSDT `_CRS` resource template (see
/// [`acpi::find_pci_host_mem_window_from_init`]). Callers that need caching
/// should cache the result themselves.
pub fn pci_bar_range() -> Option<PciWindow> {
    if let Some(range) = rs_fdtree::boot::fdt().and_then(super::pci::non_prefetchable_mem_range) {
        return Some(range);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if let Some(window) = acpi::find_pci_host_mem_window_from_init() {
            return Some(window);
        }
    }

    None
}

/// Return the raw legacy INTx binding for a PCI BDF/pin from DT.
///
/// The caller must interpret the controller cells through the owning
/// controller driver. DT-only; ACPI legacy routing comes from `_PRT`.
pub fn pci_legacy_spec(bus: u8, device: u8, function: u8, pin: u8) -> Option<PciIntxSpec> {
    super::pci::legacy_interrupt(rs_fdtree::boot::fdt()?, bus, device, function, pin)
}

/// Iterate firmware-described devices, mapping each node to a driver-visible
/// firmware identity via the caller-provided `matcher`.
///
/// `matcher` is invoked once per *firmware compatible string* on each node;
/// returning `Some(firmware_id)` selects the node and stops checking that
/// node's remaining compatibles. The visitor then receives the matched raw
/// firmware ID plus the node's primary MMIO / IRQ resources, if present.
///
/// Nodes that firmware marks unavailable (`status` absent means available;
/// only `"okay"`/`"ok"` mean enabled) are skipped: a disabled node is not a
/// device, and handing one to a driver makes probe run against hardware that
/// was deliberately left unconfigured.
///
/// Today this walks the published firmware-node root. ACPI `_HID/_CID` walks
/// can be added here without touching callers — the matcher signature stays
/// string-based and firmware-neutral.
pub fn for_each_compatible(
    mut matcher: impl FnMut(&str) -> Option<&'static str>,
    mut visitor: impl FnMut(FirmwareDevice),
) {
    let Some(root) = crate::firmware::fwnode_root() else {
        return;
    };

    for node in root.descendants() {
        // `of_device_is_available()`: an absent `status` means available, and
        // only "okay"/"ok" mean enabled. A disabled node is not a device —
        // creating a descriptor for one hands a driver a firmware entry whose
        // hardware was deliberately left unconfigured, and the driver's probe
        // runs against registers that answer nothing. An unreadable status is
        // treated as unavailable for the same reason.
        if !node.is_available().unwrap_or(false) {
            continue;
        }
        let Some(firmware_id) = node.firmware_ids().find_map(&mut matcher) else {
            continue;
        };

        visitor(firmware_device_from_node(node, firmware_id));
    }
}

/// Build the normalized description of one firmware node.
///
/// Resource reads stay fallible: an unreadable declaration is preserved as an
/// error, and `u64 -> usize` conversion is checked rather than truncated.
fn firmware_device_from_node(node: FwNode<'static>, firmware_id: &'static str) -> FirmwareDevice {
    let mmio = match node.mmio_resource(0) {
        Ok(None) => Ok(None),
        Ok(Some(resource)) => usize::try_from(resource.base)
            .and_then(|base| usize::try_from(resource.size).map(|size| MmioResource { base, size }))
            .map(Some)
            .map_err(|_| FwError::InvalidValue),
        Err(error) => Err(error),
    };
    let irq = node.irq_spec(0);

    FirmwareDevice {
        firmware_id,
        source: FirmwareSource::DeviceTree,
        node,
        mmio,
        irq,
    }
}

unittest::path_mod_test!(
    firmware_devices_unittest,
    "../../ut-tests/firmware_devices.rs"
);

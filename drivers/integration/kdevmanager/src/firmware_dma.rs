// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Compose firmware DMA facts into one device DMA view.
//!
//! Firmware interpretation — the DMA-parent walk, ancestor translation,
//! `dma-ranges` and coherency inheritance, and interconnect/IOMMU rejection —
//! belongs to the firmware backend and is reached only through the neutral
//! [`FwNode`] queries. This module owns the integration policy on top of those
//! facts: the device's own DMA mask, the single-window restriction, the
//! platform coherency default and the scoped QEMU virt exception. It never
//! treats a missing `dma-ranges` as an unlimited window, never uses a firmware
//! window as a device mask, and never invents coherency.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use driver_os_api::{DmaInfo, DmaWindow};
use khal::firmware::devices::{FirmwareDevice, FwDmaError, FwDmaWindow, FwError, FwNode};

const VIRTIO_MMIO_COMPATIBLE: &str = "virtio,mmio";
/// Root `compatible` values of the QEMU machines whose virtio-mmio devices sit
/// directly in the CPU address space.
const QEMU_VIRT_ROOTS: [&str; 2] = ["linux,dummy-virt", "riscv-virtio"];

/// Why firmware and platform facts do not produce a device DMA view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DmaConfigurationError {
    /// Reading firmware itself failed; no platform fallback may erase it.
    Firmware(FwError),
    /// No nonempty DMA declaration was found on the DMA-parent path.
    MissingWindow,
    /// Neither the device nor an ancestor declares cache coherency.
    MissingCoherency,
    /// The device mask is not a contiguous set of low address bits.
    InvalidMask,
    /// The resolved window is empty, ambiguous or overflows an address space.
    InvalidWindow,
    /// The device declares multiple DMA windows.
    UnsupportedMultiWindow,
    /// The declared window cannot be translated to the CPU address space.
    UnsupportedTranslation,
    /// A firmware interconnect overrides the structural DMA parent.
    UnsupportedDmaParent,
    /// An IOMMU or IOMMU map controls this device's addresses.
    UnsupportedIommu,
    /// The node is not the scoped QEMU Arm virt MMIO device.
    UnsupportedPlatformPolicy,
    /// Firmware RAM is not one unambiguous nonempty interval.
    MissingPlatformRam,
}

/// Resolve an explicit firmware DMA view for `device`.
///
/// `mask` is the device's own address capability, supplied by its driver or
/// bus policy; it is never derived from the firmware window. Both pieces are
/// validated independently and retained as-is in the returned view.
///
/// # Errors
/// Returns firmware errors unchanged and rejects missing, malformed,
/// multi-window or untranslatable declarations instead of defaulting them.
pub(crate) fn from_firmware(
    device: &FirmwareDevice,
    mask: u64,
) -> Result<DmaInfo, DmaConfigurationError> {
    if !valid_mask(mask) {
        return Err(DmaConfigurationError::InvalidMask);
    }
    let window = device
        .node
        .dma_window()
        .map_err(map_dma_window_error)?
        .ok_or(DmaConfigurationError::MissingWindow)?;
    let coherent = device
        .node
        .dma_effective_coherency()
        .map_err(DmaConfigurationError::Firmware)?
        .ok_or(DmaConfigurationError::MissingCoherency)?;
    build(mask, window, coherent)
}

/// Apply the explicit QEMU virt direct-MMIO platform policy if needed.
///
/// Firmware facts and errors take precedence. Only an available `virtio,mmio`
/// device in a recognized QEMU `virt` machine may substitute the single
/// firmware-described RAM interval when no DMA window is declared, or use the
/// architecture's default coherency when no `dma-coherent` declaration exists.
/// These are machine-scoped platform facts, not a fallback for a missing
/// property in general: the same absences on any other platform remain errors.
/// The caller's device mask stays independent; this policy does not authorize
/// DMA outside that RAM interval.
///
/// # Errors
/// Returns [`from_firmware`] results unchanged, or rejects an unrelated
/// topology or ambiguous RAM description.
pub(crate) fn from_firmware_with_qemu_virt_mmio_policy(
    device: &FirmwareDevice,
    mask: u64,
) -> Result<DmaInfo, DmaConfigurationError> {
    match from_firmware(device, mask) {
        Ok(info) => return Ok(info),
        Err(DmaConfigurationError::MissingWindow | DmaConfigurationError::MissingCoherency) => {}
        Err(error) => return Err(error),
    }

    let window = device.node.dma_window().map_err(map_dma_window_error)?;
    qemu_virt_mmio_scope(device.node)?;
    let window = match window {
        Some(window) => window,
        None => qemu_virt_mmio_window(device.node)?,
    };
    let coherent = match device
        .node
        .dma_effective_coherency()
        .map_err(DmaConfigurationError::Firmware)?
    {
        Some(coherent) => coherent,
        None => qemu_virt_default_coherency()?,
    };
    build(mask, window, coherent)
}

fn map_dma_window_error(error: FwDmaError) -> DmaConfigurationError {
    match error {
        FwDmaError::Firmware(error) => DmaConfigurationError::Firmware(error),
        FwDmaError::MultiWindow => DmaConfigurationError::UnsupportedMultiWindow,
        FwDmaError::UnsupportedParent => DmaConfigurationError::UnsupportedDmaParent,
        FwDmaError::Iommu => DmaConfigurationError::UnsupportedIommu,
        FwDmaError::UnsupportedTranslation => DmaConfigurationError::UnsupportedTranslation,
        FwDmaError::InvalidWindow => DmaConfigurationError::InvalidWindow,
    }
}

/// Coherency default for the scoped QEMU machine.
///
/// Linux selects `CONFIG_ARCH_DMA_DEFAULT_COHERENT` per architecture and falls
/// back to it in `of_dma_is_coherent()`. RISC-V selects it, so a QEMU
/// `riscv-virtio` device with no declaration is coherent. Arm64 does not, so
/// the same absence remains [`DmaConfigurationError::MissingCoherency`] there.
fn qemu_virt_default_coherency() -> Result<bool, DmaConfigurationError> {
    if cfg!(target_arch = "riscv64") {
        Ok(true)
    } else {
        Err(DmaConfigurationError::MissingCoherency)
    }
}

fn build(mask: u64, window: FwDmaWindow, coherent: bool) -> Result<DmaInfo, DmaConfigurationError> {
    let window = DmaWindow::new(window.cpu_addr, window.bus_addr, window.size)
        .map_err(|_| DmaConfigurationError::InvalidWindow)?;
    DmaInfo::new(mask, window, coherent).map_err(|_| DmaConfigurationError::InvalidMask)
}

const fn valid_mask(mask: u64) -> bool {
    mask & mask.wrapping_add(1) == 0
}

/// Restrict the platform policy to a QEMU `virt` machine.
///
/// Arm places `virtio,mmio` nodes directly under the machine root; RISC-V
/// places them under a `simple-bus` `soc` container. Both are accepted, and
/// nothing else between the device and the root is: the chain may only cross
/// available `simple-bus` nodes, and the root itself must be recognizable and
/// have no parent.
fn qemu_virt_mmio_scope(node: FwNode<'_>) -> Result<(), DmaConfigurationError> {
    if !cfg!(any(target_arch = "aarch64", target_arch = "riscv64"))
        || !node.firmware_ids().any(|id| id == VIRTIO_MMIO_COMPATIBLE)
        || !node
            .is_available()
            .map_err(DmaConfigurationError::Firmware)?
    {
        return Err(DmaConfigurationError::UnsupportedPlatformPolicy);
    }

    let mut current = node
        .parent()
        .ok_or(DmaConfigurationError::UnsupportedPlatformPolicy)?;
    loop {
        if !current
            .is_available()
            .map_err(DmaConfigurationError::Firmware)?
        {
            return Err(DmaConfigurationError::UnsupportedPlatformPolicy);
        }
        if current
            .firmware_ids()
            .any(|id| QEMU_VIRT_ROOTS.contains(&id))
        {
            return if current.parent().is_none() {
                Ok(())
            } else {
                Err(DmaConfigurationError::UnsupportedPlatformPolicy)
            };
        }
        let parent = current
            .parent()
            .ok_or(DmaConfigurationError::UnsupportedPlatformPolicy)?;
        if !current.firmware_ids().any(|id| id == "simple-bus") {
            return Err(DmaConfigurationError::UnsupportedPlatformPolicy);
        }
        current = parent;
    }
}

fn qemu_virt_mmio_window(node: FwNode<'_>) -> Result<FwDmaWindow, DmaConfigurationError> {
    qemu_virt_mmio_scope(node)?;
    let ram = khal::mem::boot_ram_regions().ok_or(DmaConfigurationError::MissingPlatformRam)?;
    let [(start, size)] = ram else {
        return Err(DmaConfigurationError::MissingPlatformRam);
    };
    if *size == 0 {
        return Err(DmaConfigurationError::MissingPlatformRam);
    }
    let start = u64::try_from(*start).map_err(|_| DmaConfigurationError::InvalidWindow)?;
    let size = u64::try_from(*size).map_err(|_| DmaConfigurationError::InvalidWindow)?;
    Ok(FwDmaWindow {
        bus_addr: start,
        cpu_addr: start,
        size,
    })
}

/// Coherency fallback for PCI endpoints, decided by platform policy.
///
/// `true` is only allowed where a proof exists. x86 qualifies architecturally
/// — PCI Express transactions are snooped by the host bridge, so endpoint DMA
/// is cache-coherent with CPU memory by the bus definition and no per-board
/// evidence is needed. Every other machine keeps `n`: a wrong `true` risks
/// corruption, a wrong `false` only performs extra cache maintenance. A board
/// whose DTS carries no `dma-coherent` therefore defaults to non-coherent;
/// flipping it needs a DT declaration or board-validated evidence, never a
/// silent edit.
const PCI_DMA_PLATFORM_DEFAULT: bool = cfg!(feature = "pci-dma-default-coherent");

/// DT generic PCI host-bridge compatibles. Vendor-specific host nodes (for
/// example a SoC-native controller without a generic compatible) are not
/// matched: no matched node is the `Undeclared` outcome, which lands on the
/// fail-safe default rather than guessing from a binding we cannot read.
const PCI_HOST_COMPATIBLES: [&str; 2] = ["pci-host-ecam-generic", "pci-host-cam-generic"];

/// Outcome of the Device Tree stage of the PCI endpoint coherency chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PciCoherencyResolution {
    /// A matched host bridge declares coherency explicitly; the firmware
    /// query already folds in ancestor inheritance up to the root.
    Declared(bool),
    /// Firmware is present but no matched host node carries a declaration.
    Undeclared,
    /// Reading the matched host node's coherency failed; no default may
    /// erase a firmware error (module rule).
    FirmwareError(FwError),
    /// No firmware device description at all (for example ACPI platforms).
    NoFirmware,
}

static PCI_DMA_FALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);
static PCI_DMA_FALLBACK_WARNED: AtomicBool = AtomicBool::new(false);

/// Resolve the DMA view carried by every PCI endpoint descriptor.
///
/// The window is the explicit 64-bit identity policy — no IOMMU translation
/// exists today, and [`DmaWindow::IDENTITY`] is a stated policy, never a
/// missing-data default. The mask is DMA64: modern virtio endpoints drive
/// full-width addresses. Coherency resolves through the chain documented on
/// [`PCI_DMA_PLATFORM_DEFAULT`]: a DT declaration wins, then the platform
/// Kconfig default, then the fail-safe non-coherent value.
///
/// `None` means the endpoint has no drivable view; the virtio consumer arms
/// refuse the load by name rather than falling back to a legacy backend.
pub(crate) fn pci_endpoint_dma_view() -> Option<DmaInfo> {
    pci_endpoint_dma_view_from(resolve_pci_coherency())
}

/// Decision half, split from the firmware walk so tests pin every branch on
/// all architectures. A fallback use increments the telemetry counter and,
/// warn-once, names the path and the value taken: on real hardware this one
/// log line must answer which coherency assumption the boot relied on.
fn pci_endpoint_dma_view_from(resolution: PciCoherencyResolution) -> Option<DmaInfo> {
    let coherent = match resolution {
        PciCoherencyResolution::Declared(value) => value,
        PciCoherencyResolution::Undeclared | PciCoherencyResolution::NoFirmware => {
            PCI_DMA_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            if !PCI_DMA_FALLBACK_WARNED.swap(true, Ordering::Relaxed) {
                let path = match resolution {
                    PciCoherencyResolution::NoFirmware => "no firmware description (ACPI)",
                    _ => "no dma-coherent declaration",
                };
                let proof = if PCI_DMA_PLATFORM_DEFAULT {
                    "Kconfig:KFEAT_PCI_DMA_DEFAULT_COHERENT=y (x86 architectural guarantee)"
                } else {
                    "Kconfig unset: fail-safe hard default, extra cache maintenance over an \
                     unproven coherent"
                };
                log::warn!(
                    "virtio DMA view: PCI endpoint coherency fallback path={path} \
                     value={PCI_DMA_PLATFORM_DEFAULT} [{proof}]"
                );
            }
            PCI_DMA_PLATFORM_DEFAULT
        }
        PciCoherencyResolution::FirmwareError(error) => {
            // A firmware read failure is never erased by a default (module
            // rule): leave the endpoint without a view to the defensive arm.
            log::warn!("virtio DMA view: PCI host coherency read failed: {error:?}");
            return None;
        }
    };
    DmaInfo::new(u64::MAX, DmaWindow::IDENTITY, coherent).ok()
}

/// DT stage: the first matched PCI host bridge with an explicit declaration
/// wins (single-host reality). A later multi-host platform must key this by
/// the endpoint's own bridge; that belongs with the IOMMU/identity-gate
/// work, not to a guessed tie-break here.
fn resolve_pci_coherency() -> PciCoherencyResolution {
    let Some(root) = khal::firmware::fwnode_root() else {
        return PciCoherencyResolution::NoFirmware;
    };
    scan_host_nodes(root)
}

fn scan_host_nodes(root: FwNode<'_>) -> PciCoherencyResolution {
    for node in root.descendants() {
        // A disabled host bridge describes hardware the OS must not use;
        // its declaration must not decide coherency for the live one. An
        // unreadable status counts as unavailable, the same convention the
        // compatible-driven discovery walk uses.
        if !node.is_available().unwrap_or(false) {
            continue;
        }
        if !node
            .firmware_ids()
            .any(|id| PCI_HOST_COMPATIBLES.contains(&id))
        {
            continue;
        }
        match node.dma_effective_coherency() {
            Ok(Some(value)) => return PciCoherencyResolution::Declared(value),
            Ok(None) => {}
            Err(error) => return PciCoherencyResolution::FirmwareError(error),
        }
    }
    PciCoherencyResolution::Undeclared
}

/// Telemetry: how many endpoint views were built on the platform fallback.
#[cfg(unittest)]
pub(crate) fn pci_dma_fallback_count() -> usize {
    PCI_DMA_FALLBACK_COUNT.load(Ordering::Relaxed)
}

#[cfg(unittest)]
pub(crate) fn reset_pci_dma_fallbacks() {
    PCI_DMA_FALLBACK_COUNT.store(0, Ordering::Relaxed);
    PCI_DMA_FALLBACK_WARNED.store(false, Ordering::Relaxed);
}

unittest::path_mod_test!(tests, "../ut-tests/firmware_dma.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Neutral PCI host-bridge facts.
//!
//! This crate owns bus types and the host registry only. Firmware backends
//! fill these types; it intentionally has no dependency on khal, ACPI, the
//! platform PCI controller crate or an irqchip driver.

#![no_std]

pub use fwnode::FwNodeId;
pub use irq_types::{IrqController, IrqTrigger};

/// Configuration access mechanism of a generic PCI host bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciHostCam {
    /// Legacy memory-mapped config access (256 bytes per device function).
    Cam,
    /// PCI Express enhanced configuration access mechanism (4 KiB per device).
    Ecam,
    /// Legacy x86 port-I/O config access (0xCF8 address / 0xCFC data).
    ///
    /// Used by i440fx-style machines (e.g. the Android emulator `ranchu`
    /// board) that expose no MCFG/ECAM memory window. Configuration space is
    /// reached through I/O ports rather than a memory-mapped window.
    PortIo,
}

/// ECAM/CAM config-space window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciConfigWindow {
    /// Physical base of the configuration space window.
    pub base: u64,
    /// Size of the configuration space window in bytes.
    pub size: u64,
}

/// Inclusive bus-number range of one host bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciBusRange {
    /// First bus number.
    pub start: u8,
    /// Last bus number.
    pub end: u8,
}

/// One CPU-visible PCI memory window.
///
/// `prefetchable` is a firmware window attribute used for diagnostics and
/// future IORESOURCE_PREFETCH integration; it is not a BAR-width decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciWindow {
    /// CPU physical base address of the window.
    pub cpu_base: u64,
    /// Window length in bytes.
    pub size: u64,
    /// Whether firmware marks the window prefetchable.
    pub prefetchable: bool,
}

/// Fixed-capacity window list for one host bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciWindows {
    entries: [PciWindow; Self::CAPACITY],
    len: usize,
}

impl PciWindows {
    /// Maximum windows retained per host bridge.
    pub const CAPACITY: usize = 8;

    /// Creates an empty window list.
    pub const fn new() -> Self {
        Self {
            entries: [PciWindow {
                cpu_base: 0,
                size: 0,
                prefetchable: false,
            }; Self::CAPACITY],
            len: 0,
        }
    }

    /// Appends one window, returning `false` when the fixed capacity is full.
    pub fn push(&mut self, window: PciWindow) -> bool {
        if self.len == Self::CAPACITY {
            return false;
        }
        self.entries[self.len] = window;
        self.len += 1;
        true
    }

    /// Returns the windows in insertion order.
    pub fn as_slice(&self) -> &[PciWindow] {
        &self.entries[..self.len]
    }
}

impl Default for PciWindows {
    fn default() -> Self {
        Self::new()
    }
}

/// Firmware source that filled a host bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciHostSource {
    /// Device tree.
    DeviceTree,
    /// ACPI.
    Acpi,
}

/// One legacy PCI INTx lookup key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciIntxKey {
    /// PCI bus number.
    pub bus: u8,
    /// PCI device number.
    pub device: u8,
    /// PCI function number.
    pub function: u8,
    /// INTx pin, 1..=4.
    pub pin: u8,
}

/// The controller-local or platform-wide identity of a legacy route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciIntxRouteKind {
    /// Controller-local hardware IRQ.
    Hwirq {
        /// Hardware IRQ number.
        hwirq: usize,
        /// Controller family.
        controller: IrqController,
    },
    /// ACPI platform GSI.
    Gsi {
        /// Global system interrupt number.
        gsi: u32,
    },
}

/// One decoded legacy INTx route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciIntxRoute {
    /// Route identity, including its DT/ACPI source shape.
    pub kind: PciIntxRouteKind,
    /// Decoded trigger mode.
    pub trigger: IrqTrigger,
}

/// Host-specific legacy INTx swizzle.
///
/// Linux models this as `pci_host_bridge.swizzle_irq`; keeping a function
/// pointer here avoids a bus-core dependency on any irqchip driver.
///
/// Contract for an installed hook:
///
/// - it is called once per [`PciIntxKey`] and owns controller selection and
///   trigger interpretation for that key;
/// - it is read-only and non-blocking: no allocation, sleeping, locking or
///   mutation of the host bridge;
/// - `Some(route)` must be a fully resolved route; callers do not reinterpret
///   its controller or trigger;
/// - `None` is an explicit "no route for this key", which callers treat as a
///   failure rather than silently trying another decoder.
///
/// The type is a capture-free function pointer, so installing it cannot extend
/// the lifetime of any registration-local state.
pub type PciSwizzleIrq = fn(&PciHostBridge, PciIntxKey) -> Option<PciIntxRoute>;

/// One PCI host bridge.
#[derive(Clone, Copy, Debug)]
pub struct PciHostBridge {
    /// Firmware node identity; `None` for ACPI MCFG.
    pub host_id: Option<FwNodeId>,
    /// Firmware source.
    pub source: PciHostSource,
    /// Config access mechanism.
    pub cam: PciHostCam,
    /// Config space window.
    pub config: PciConfigWindow,
    /// Bus-number range.
    pub bus: PciBusRange,
    /// CPU-visible memory windows.
    pub windows: PciWindows,
    /// Host-specific INTx swizzle hook.
    ///
    /// Firmware fillers leave this `None`. The integrating PCI host owner may
    /// install one hook before the bridge is used; it is then immutable for
    /// that bridge's lifetime. `None` never means "fall back to another
    /// decoder": callers must fail closed at the point where an INTx route is
    /// required.
    pub swizzle_irq: Option<PciSwizzleIrq>,
}

/// Failure while publishing a host bridge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciHostRegistryError {
    /// The fixed registry capacity is exhausted.
    Full,
    /// The same non-empty `host_id` was registered twice.
    DuplicateHost,
}

/// Fixed-capacity host-bridge registry.
///
/// The integration layer owns the instance; this type performs no global
/// lookup and applies no firmware policy.
#[derive(Clone, Copy, Debug)]
pub struct PciHostRegistry {
    hosts: [Option<PciHostBridge>; Self::CAPACITY],
    len: usize,
}

impl PciHostRegistry {
    /// Maximum number of host bridges.
    pub const CAPACITY: usize = 4;

    /// Creates an empty registry.
    pub const fn new() -> Self {
        Self {
            hosts: [None; Self::CAPACITY],
            len: 0,
        }
    }

    /// Registers one host bridge.
    ///
    /// # Errors
    ///
    /// Returns [`PciHostRegistryError::Full`] at capacity or
    /// [`PciHostRegistryError::DuplicateHost`] for a repeated `host_id`.
    pub fn register(&mut self, host: PciHostBridge) -> Result<(), PciHostRegistryError> {
        if self.len == Self::CAPACITY {
            return Err(PciHostRegistryError::Full);
        }
        if let Some(id) = host.host_id
            && self
                .hosts
                .iter()
                .flatten()
                .any(|candidate| candidate.host_id == Some(id))
        {
            return Err(PciHostRegistryError::DuplicateHost);
        }
        self.hosts[self.len] = Some(host);
        self.len += 1;
        Ok(())
    }

    /// Returns the first registered host bridge.
    pub fn primary(&self) -> Option<PciHostBridge> {
        self.hosts[..self.len].iter().flatten().next().copied()
    }

    /// Iterates registered host bridges in registration order.
    pub fn iter(&self) -> impl Iterator<Item = PciHostBridge> + '_ {
        self.hosts[..self.len].iter().flatten().copied()
    }
}

impl Default for PciHostRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Constructs a swizzle hook from a function pointer.
pub const fn swizzle_hook(hook: PciSwizzleIrq) -> Option<PciSwizzleIrq> {
    Some(hook)
}

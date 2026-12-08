// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Legacy x86 port-I/O PCI configuration access mechanism (CAM).
//!
//! i440fx-style machines — including the Android emulator `ranchu` board —
//! expose PCI configuration space through the legacy `0xCF8` (address) /
//! `0xCFC` (data) I/O ports rather than a memory-mapped ECAM window. This
//! module implements [`ConfigurationAccess`] over those ports so the generic
//! [`PciRoot`](virtio_drivers::transport::pci::bus::PciRoot) enumeration and
//! BAR logic can run unchanged on such machines.
//!
//! # Concurrency
//!
//! Each configuration access is a two-step address-then-data port sequence.
//! Concurrent CPUs must not interleave those steps, so every access holds a
//! global mutex for the duration of the address/data pair.

use ksync::{Mutex, static_lock};
use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction};

/// PCI configuration address port (write the BDF + register address here).
const PCI_CONFIG_ADDR: u16 = 0xCF8;
/// PCI configuration data port (read/write the selected dword here).
const PCI_CONFIG_DATA: u16 = 0xCFC;
/// Address-port enable bit (bit 31) required for a configuration cycle.
const PCI_ADDR_ENABLE: u32 = 0x8000_0000;

static_lock! {
    /// Serializes the address/data port pair across CPUs.
    static PORT_IO_LOCK: Mutex<()> = Mutex::new(());
}

/// Builds the `0xCF8` address dword for a device function and register.
///
/// Layout: enable | bus[23:16] | device[15:11] | function[10:8] | reg[7:2].
/// The register offset is dword-aligned (low two bits cleared) because the
/// data port always transfers a full 32-bit word.
pub const fn config_address(device_function: DeviceFunction, register_offset: u8) -> u32 {
    PCI_ADDR_ENABLE
        | ((device_function.bus as u32) << 16)
        | ((device_function.device as u32) << 11)
        | ((device_function.function as u32) << 8)
        | ((register_offset as u32) & 0xFC)
}

/// Writes a 32-bit value to an x86 I/O port.
///
/// # Safety
///
/// The caller must own the target I/O port range and have permission to
/// perform the access; `port` must be a valid device register.
#[inline]
unsafe fn outl(port: u16, value: u32) {
    // SAFETY: the caller promised ownership of `port`; `out dx, eax` only
    // writes the addressed I/O port and clobbers no memory.
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Reads a 32-bit value from an x86 I/O port.
///
/// # Safety
///
/// The caller must own the target I/O port range and have permission to
/// perform the access; `port` must be a valid device register.
#[inline]
unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    // SAFETY: the caller promised ownership of `port`; `in eax, dx` only
    // reads the addressed I/O port and clobbers no memory.
    unsafe {
        core::arch::asm!(
            "in eax, dx",
            in("dx") port,
            lateout("eax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Port-I/O configuration access mechanism for i440fx-style PCI host bridges.
///
/// Zero-sized: the address/data ports are fixed by the x86 architecture.
#[derive(Clone, Copy, Debug, Default)]
pub struct PortIoCam;

impl PortIoCam {
    /// Creates a port-I/O CAM handle.
    pub const fn new() -> Self {
        Self
    }

    /// Probes whether a port-I/O PCI host bridge is present.
    ///
    /// Reads the vendor ID of bus 0, device 0, function 0 (the host bridge).
    /// A value of `0xFFFF` or `0x0000` means no device responded, i.e. no
    /// port-I/O PCI host bridge is decoded at the legacy ports.
    pub fn probe_present() -> bool {
        let host = DeviceFunction {
            bus: 0,
            device: 0,
            function: 0,
        };
        let vendor_word = PortIoCam.read_word(host, 0);
        let vendor = (vendor_word & 0xFFFF) as u16;
        vendor != 0xFFFF && vendor != 0x0000
    }
}

impl ConfigurationAccess for PortIoCam {
    fn read_word(&self, device_function: DeviceFunction, register_offset: u8) -> u32 {
        let _guard = PORT_IO_LOCK.lock();
        let address = config_address(device_function, register_offset);
        // SAFETY: this CAM owns the legacy PCI configuration address port; the
        // address/data pair is serialized by PORT_IO_LOCK.
        unsafe { outl(PCI_CONFIG_ADDR, address) };
        // SAFETY: this CAM owns the legacy PCI configuration data port; the
        // address was just selected under PORT_IO_LOCK.
        unsafe { inl(PCI_CONFIG_DATA) }
    }

    fn write_word(&mut self, device_function: DeviceFunction, register_offset: u8, data: u32) {
        let _guard = PORT_IO_LOCK.lock();
        let address = config_address(device_function, register_offset);
        // SAFETY: this CAM owns the legacy PCI configuration address port; the
        // address/data pair is serialized by PORT_IO_LOCK.
        unsafe { outl(PCI_CONFIG_ADDR, address) };
        // SAFETY: this CAM owns the legacy PCI configuration data port; the
        // address was just selected under PORT_IO_LOCK.
        unsafe { outl(PCI_CONFIG_DATA, data) };
    }

    unsafe fn unsafe_clone(&self) -> Self {
        *self
    }
}

// SAFETY: `&PortIoCam` only performs port reads under the global address/data
// lock, which is safe to share across CPUs.
unsafe impl Sync for PortIoCam {}

unittest::path_mod_test!(tests, "../ut-tests/portio.rs");

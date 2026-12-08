// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Boot wiring for the ranchu goldfish-pipe host transport (G25).
//!
//! The Android emulator's ranchu x86 machine creates the goldfish devices at
//! **fixed platform MMIO addresses** (QEMU `hw/i386/pc_piix.c` +
//! `include/hw/acpi/goldfish_defs.h`), not via PCI or a setup_data device tree.
//! `goldfish_pipe` lives at [`RANCHU_PIPE_BASE`] with IRQ 18. This module maps
//! that window once the runtime is up and registers the live
//! [`crate::pipe_transport`] device, after which the devfs `/dev/goldfish_pipe`
//! node (which delegates to [`crate::pipe_transport::pipe_device`]) reaches the
//! host gfxstream renderer over the `opengles` pipe.
//!
//! Only the emulator host (`android.qemud=1` on the kernel cmdline) provides the
//! host pipe backend; plain QEMU q35 has no device at this address, so the
//! wiring stays inert there. The transport polls the shared command status word
//! for completion, so the IRQ is an optimization, not a prerequisite.
//!
//! The hook runs at `init_array` time (after `memspace` is up, before PID 1), so
//! `iomap_device` is available and the registration precedes any userspace open
//! of `/dev/goldfish_pipe`. It deliberately avoids `kruntime` (which would form
//! a `devfs -> kgoldfish -> kruntime -> fs_boot -> devfs` dependency cycle).

#[cfg(not(unittest))]
use log::{info, warn};

#[cfg(not(unittest))]
use crate::pipe_v2::{self, reg};

/// Ranchu x86 `goldfish_pipe` MMIO base (`GOLDFISH_PIPE_IOMEM_BASE`).
#[cfg(not(unittest))]
const RANCHU_PIPE_BASE: usize = 0xff00_1000;
/// Ranchu x86 `goldfish_pipe` MMIO size (`GOLDFISH_PIPE_IOMEM_SIZE`).
#[cfg(not(unittest))]
const RANCHU_PIPE_SIZE: usize = 0x2000;

/// Maps the ranchu goldfish-pipe window and registers the host transport.
///
/// Skipped under unittest so the test boot does not map device windows.
#[cfg(not(unittest))]
#[macros::register_init]
fn register_goldfish_pipe() {
    // The host pipe backend only exists under the Android emulator ranchu
    // machine, which advertises `android.qemud=1`. Plain QEMU boots (including
    // the q35 bring-up path) do not, and have no goldfish device to map.
    if !khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "android.qemud=1")
    {
        return;
    }
    match register_ranchu_pipe() {
        Ok(()) => info!("kgoldfish: ranchu goldfish-pipe host transport registered"),
        Err(error) => warn!("kgoldfish: goldfish-pipe host transport unavailable: {error:?}"),
    }
}

#[cfg(not(unittest))]
fn register_ranchu_pipe() -> kvfs::VfsResult<()> {
    let vaddr = memspace::iomap_device(
        memaddr::PhysAddr::from(RANCHU_PIPE_BASE),
        RANCHU_PIPE_SIZE,
        "goldfish_pipe",
    )
    .map_err(|_| kvfs::VfsError::Io)?;
    let base = vaddr.as_mut_ptr() as usize;

    // Probe the version handshake before publishing any shared page: a missing
    // device reads back all-ones, so an absent backend fails gracefully here
    // rather than ringing a nonexistent host. The ranchu device selects the v2
    // protocol only after the driver version is written, so write then read.
    // SAFETY: `iomap_device` returned a mapped device window of at least
    // `RANCHU_PIPE_SIZE` bytes; `reg::VERSION` (36) lies inside it and the
    // accesses are 4-byte aligned.
    unsafe {
        core::ptr::write_volatile(
            (base + reg::VERSION as usize) as *mut u32,
            pipe_v2::PIPE_DRIVER_VERSION,
        );
        let version = core::ptr::read_volatile((base + reg::VERSION as usize) as *const u32);
        if version < pipe_v2::PIPE_CURRENT_DEVICE_VERSION {
            return Err(kvfs::VfsError::Io);
        }
    }

    // SAFETY: `base` is the mapped, exclusive goldfish-pipe v2 register window
    // that stays valid for the kernel lifetime (the iomap reference is retained
    // for the process lifetime and never released).
    unsafe { crate::pipe_transport::register_mmio_pipe_device(base) }
}

/// Ranchu `goldfish_address_space` PCI identity (slot 11, function 0).
#[cfg(not(unittest))]
const AS_VENDOR_DEVICE: u32 = 0xF153_607D;
/// Ranchu `goldfish_address_space` area BAR size (QEMU `AREA_SIZE` = 16 GiB).
#[cfg(not(unittest))]
const AS_AREA_SIZE: u64 = 16u64 << 30;

/// Maps the goldfish_address_space control BAR and registers the device +
/// `/dev/goldfish_address_space` misc node (G25b). The graphics HALs' host
/// memory allocator opens this node to claim host-visible buffers.
#[cfg(not(unittest))]
#[macros::register_init]
fn register_goldfish_address_space() {
    if !khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "android.qemud=1")
    {
        return;
    }
    match register_ranchu_address_space() {
        Ok(()) => info!("kgoldfish: ranchu goldfish_address_space registered"),
        Err(error) => warn!("kgoldfish: goldfish_address_space unavailable: {error:?}"),
    }
}

#[cfg(all(not(unittest), not(target_arch = "x86_64")))]
fn register_ranchu_address_space() -> kvfs::VfsResult<()> {
    // ranchu goldfish_address_space PCI discovery uses x86 port-I/O CAM only.
    Err(kvfs::VfsError::NoSuchDevice)
}

#[cfg(all(not(unittest), target_arch = "x86_64"))]
fn register_ranchu_address_space() -> kvfs::VfsResult<()> {
    use alloc::sync::Arc;

    use kvfs::{DeviceId, cdev_add_named};

    let cfg = pci::PciConfigAccess::new_portio(0);
    let bdf = pci::DeviceFunction {
        bus: 0,
        device: 11,
        function: 0,
    };
    if cfg.read_word(bdf, 0) != AS_VENDOR_DEVICE {
        return Err(kvfs::VfsError::NoSuchDevice);
    }
    // BAR0: 32-bit control MMIO. BAR1/BAR2: 64-bit area memory BAR.
    let control_phys = (cfg.read_word(bdf, 0x10) & !0xF) as usize;
    let area_low = (cfg.read_word(bdf, 0x14) & !0xF) as u64;
    let area_high = cfg.read_word(bdf, 0x18) as u64;
    let area_phys = area_low | (area_high << 32);
    if control_phys == 0 || area_phys == 0 {
        return Err(kvfs::VfsError::NoSuchDevice);
    }

    let vaddr = memspace::iomap_device(
        memaddr::PhysAddr::from(control_phys),
        0x1000,
        "goldfish_address_space",
    )
    .map_err(|_| kvfs::VfsError::Io)?;
    let base = vaddr.as_mut_ptr() as usize;

    // SAFETY: `base` is the mapped, exclusive control register window that stays
    // valid for the kernel lifetime (the iomap reference is retained).
    unsafe {
        crate::address_space::register_mmio_address_space_device(
            base,
            memaddr::PhysAddr::from(area_phys as usize),
            AS_AREA_SIZE,
        )
    }?;

    let dev = crate::address_space::address_space_device().ok_or(kvfs::VfsError::NoSuchDevice)?;
    // Named misc node so sysfs projects it and ueventd recreates
    // /dev/goldfish_address_space after init's tmpfs overmount of /dev.
    // Minor 57 (not 61): misc 10:61 is `/dev/ashmem`; sharing it made the
    // ashmem registration fail ResourceBusy and hid /dev/ashmem (G25/FMQ).
    cdev_add_named(
        DeviceId::new(10, 57),
        "goldfish_address_space".into(),
        "misc".into(),
        Arc::clone(&dev),
    )?;
    Ok(())
}

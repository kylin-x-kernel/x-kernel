// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use lazyinit::LazyInit;

use super::{BOOTCONFIG_BUF_SIZE, CMDLINE_BUF_SIZE};

static CMDLINE: LazyInit<([u8; CMDLINE_BUF_SIZE], usize)> = LazyInit::new();
static RAMDISK: LazyInit<(usize, usize)> = LazyInit::new();
static BOOTCONFIG: LazyInit<([u8; BOOTCONFIG_BUF_SIZE], usize)> = LazyInit::new();

/// Android bootconfig text (`/proc/bootconfig`), if handed off or extracted
/// from the initramfs trailer.
pub fn bootconfig() -> Option<&'static str> {
    let (buf, len) = BOOTCONFIG.get()?;
    if *len == 0 {
        return None;
    }
    core::str::from_utf8(&buf[..*len]).ok()
}

#[cfg(target_os = "none")]
pub(super) fn init_bootconfig(buf: [u8; BOOTCONFIG_BUF_SIZE], len: usize) {
    BOOTCONFIG.init_once((buf, len));
}

/// Boot ramdisk (initrd/initramfs) direct-map address and size, if handed off.
///
/// The bytes are immutable boot handoff data; the kernel must unpack them
/// before the page allocator reuses those pages (the memory source reserves
/// them as `Initrd`).
pub fn ramdisk() -> Option<(usize, usize)> {
    RAMDISK
        .get()
        .copied()
        .filter(|(addr, size)| *addr != 0 && *size != 0)
}

#[cfg(target_os = "none")]
pub(super) fn init_ramdisk(addr: usize, size: usize) {
    RAMDISK.init_once((addr, size));
}

pub fn cmdline() -> Option<&'static str> {
    if let Some((buf, len)) = CMDLINE.get() {
        if *len > 0 {
            return core::str::from_utf8(&buf[..*len]).ok();
        }
        return None;
    }
    rs_fdtree::boot::fdt().and_then(|tree| tree.chosen_bootargs())
}

/// Log level requested by the device tree (`/chosen/x-kernel,log-level`).
///
/// Unvalidated on purpose: the logger owns the level vocabulary, and this
/// layer only knows the firmware transport.
pub fn dt_log_level() -> Option<&'static str> {
    rs_fdtree::boot::fdt()
        .and_then(|tree| tree.chosen())
        .and_then(|chosen| chosen.x_kernel_log_level())
}

/// Returns the validated device-tree blob.
pub fn dtb_bytes() -> Option<&'static [u8]> {
    Some(rs_fdtree::boot::fdt()?.as_bytes())
}

#[cfg(target_os = "none")]
pub(super) fn init_cmdline(buf: [u8; CMDLINE_BUF_SIZE], len: usize) {
    CMDLINE.init_once((buf, len));
}

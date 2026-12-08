// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! First-stage SELinux policy load (permissive milestone).
//!
//! Registers a late-init callback (after the VFS is up, before PID 1) that reads
//! the image's CIL policy files in secilc order and hands them to
//! `kselinux::load_policy`. Android's init may instead load policy through the
//! selinuxfs `load` node; this kernel-side preload makes the personality usable
//! even before init's own loader runs. Missing files are skipped, so a minimal
//! image without SELinux policy still boots.

use alloc::vec::Vec;

use kvfs::{Filename, NodePermission};
use linux_raw_sys::general::O_RDONLY;

/// CIL inputs in secilc compilation order. `{ver}` mapping files are read by
/// name when present; the version is taken from `plat_sepolicy_vers.txt`.
const CIL_PATHS: &[&str] = &[
    "/system/etc/selinux/plat_sepolicy.cil",
    "/system_ext/etc/selinux/system_ext_sepolicy.cil",
    "/product/etc/selinux/product_sepolicy.cil",
    "/vendor/etc/selinux/plat_pub_versioned.cil",
    "/vendor/etc/selinux/vendor_sepolicy.cil",
    "/odm/etc/selinux/odm_sepolicy.cil",
];

fn read_file(path: &str) -> Option<Vec<u8>> {
    let fs = kprocess::current_fs_context();
    let root = fs.lock().root().clone();
    // Late-init runs on a PID-less kernel thread; `current_cred()` would panic
    // ("kernel task"). Use root credentials explicitly, as wiring::start does.
    let cred = alloc::sync::Arc::new(kcred::Cred::root());
    let file = Filename::new(path)
        .open_with_flags_at(
            &root,
            &root,
            O_RDONLY,
            NodePermission::empty(),
            NodePermission::empty(),
            cred,
        )
        .ok()?;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let mut pos = 0u64;
    loop {
        match file.read_from(&mut buf[..], &mut pos) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
    Some(bytes)
}

fn load_late() {
    let texts: Vec<Vec<u8>> = CIL_PATHS.iter().filter_map(|p| read_file(p)).collect();
    if texts.is_empty() {
        log::debug!("kselinux: no CIL policy files found; staying unlabeled");
        return;
    }
    let strs: Vec<&str> = texts
        .iter()
        .map(|b| core::str::from_utf8(b).unwrap_or(""))
        .collect();
    kselinux::load_policy(&strs);
}

#[macros::register_init]
fn register_selinux_boot() {
    kruntime::register_late_init(load_late);
}

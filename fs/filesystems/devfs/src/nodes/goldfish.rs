// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android emulator goldfish / ranchu and legacy ION nodes.
//!
//! devfs owns the node projection; the device-op state belongs to the
//! `kgoldfish` crate. `goldfish_pipe` is also reachable through the conventional
//! `android_pipe` / `qemu_pipe` symlinks. These are bring-up stubs (see
//! `kgoldfish` docs); ION is a real shim onto the dma-heap allocator.

use alloc::sync::Arc;

use kvfs::{DeviceId, DirMapping, SimpleFs, SimpleFsNode, cdev_add_named};
use log::warn;

use crate::{DeviceFile, add_device_entry};

/// `/dev/goldfish_pipe` (misc major 10, minor 58).
const GOLDFISH_PIPE: DeviceId = DeviceId::new(10, 58);
/// `/dev/goldfish_sync` (misc major 10, minor 59).
const GOLDFISH_SYNC: DeviceId = DeviceId::new(10, 59);
/// `/dev/ion` (misc major 10, minor 60).
const ION: DeviceId = DeviceId::new(10, 60);
/// `/dev/qemu_trace` (misc major 10, minor 62).
const QEMU_TRACE: DeviceId = DeviceId::new(10, 62);

pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    // Register goldfish_pipe as a named misc character device so sysfs projects
    // `/sys/devices/virtual/misc/goldfish_pipe/{dev,uevent}` and ueventd
    // recreates `/dev/goldfish_pipe` after init overmounts `/dev` with tmpfs.
    // Without the named identity the node is hidden by the overmount and the
    // ranchu graphics HALs (allocator/composer) fail to open it (G25).
    match cdev_add_named(
        GOLDFISH_PIPE,
        "goldfish_pipe".into(),
        "misc".into(),
        Arc::new(kgoldfish::GoldfishPipe::new()),
    ) {
        Ok(registration) => add_device_entry(
            root,
            "goldfish_pipe",
            DeviceFile::from_registration(fs.clone(), &registration),
        ),
        Err(error) => warn!("devtmpfs: cannot register goldfish_pipe: {error:?}"),
    }
    // The conventional Android userspace names for the pipe node.
    for alias in ["android_pipe", "qemu_pipe"] {
        let link = SimpleFsNode::new_symlink_inode(fs.clone(), "goldfish_pipe");
        root.add_child(alias, move |lookup, name| {
            Ok(lookup.file_from_inode(name, link.clone()))
        });
    }
    add_device_entry(
        root,
        "goldfish_sync",
        DeviceFile::new_character(
            fs.clone(),
            GOLDFISH_SYNC,
            Arc::new(kgoldfish::GoldfishSync::new()),
        ),
    );
    add_device_entry(
        root,
        "ion",
        DeviceFile::new_character(fs.clone(), ION, Arc::new(kgoldfish::IonDevice::new())),
    );
    add_device_entry(
        root,
        "qemu_trace",
        DeviceFile::new_character(fs, QEMU_TRACE, Arc::new(kgoldfish::QemuTrace::new())),
    );
}

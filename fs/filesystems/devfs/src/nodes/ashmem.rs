// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/ashmem` — Android shared-memory node.
//!
//! devfs owns the node projection; the per-open region state and ioctl surface
//! belong to the `kashmem` crate.

use alloc::sync::Arc;

use kvfs::{DeviceId, DirMapping, SimpleFs, cdev_add_named};
use log::warn;

use crate::{DeviceFile, add_device_entry};

/// Misc major 10, minor 61 (`/dev/ashmem`).
const ASHMEM: DeviceId = DeviceId::new(10, 61);

pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    // Register ashmem as a named misc character device so sysfs projects
    // `/sys/devices/virtual/misc/ashmem/{dev,uevent}` and ueventd recreates
    // `/dev/ashmem` after init overmounts `/dev` with tmpfs. Without the named
    // identity the node is hidden by the overmount, `ashmem_create_region`
    // fails to open it, and libfmq grantors put fd=-1 into the FMQ
    // grantorDescriptor (grantees then mmap(-1) -> EBADF, "FMQ mmap failed: 9").
    match cdev_add_named(
        ASHMEM,
        "ashmem".into(),
        "misc".into(),
        Arc::new(kashmem::AshmemDevice::new()),
    ) {
        Ok(registration) => add_device_entry(
            root,
            "ashmem",
            DeviceFile::from_registration(fs, &registration),
        ),
        Err(error) => warn!("devtmpfs: cannot register ashmem: {error:?}"),
    }
}

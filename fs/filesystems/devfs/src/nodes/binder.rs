// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/binder`, `/dev/hwbinder`, `/dev/vndbinder` — Android Binder IPC nodes.
//!
//! devfs owns the node projection; the Binder state and `DeviceFileOps`
//! adapter belong to the `kbinder` crate. Each node is a separate binder
//! context with its own context manager, as on Linux.

use alloc::sync::Arc;

use kvfs::{DeviceId, DirMapping, SimpleFs};

use crate::{DeviceFile, add_device_entry};

/// Misc major 10, minor 54 (`/dev/binder`).
const BINDER: DeviceId = DeviceId::new(10, 54);
/// Misc major 10, minor 55 (`/dev/hwbinder`).
const HWBINDER: DeviceId = DeviceId::new(10, 55);
/// Misc major 10, minor 56 (`/dev/vndbinder`).
const VNDBINDER: DeviceId = DeviceId::new(10, 56);

pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    add_device_entry(
        root,
        "binder",
        DeviceFile::new_character(fs.clone(), BINDER, Arc::new(kbinder::BinderDevice::new(0))),
    );
    add_device_entry(
        root,
        "hwbinder",
        DeviceFile::new_character(
            fs.clone(),
            HWBINDER,
            Arc::new(kbinder::BinderDevice::new(1)),
        ),
    );
    add_device_entry(
        root,
        "vndbinder",
        DeviceFile::new_character(fs, VNDBINDER, Arc::new(kbinder::BinderDevice::new(2))),
    );
}

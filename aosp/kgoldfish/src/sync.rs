// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/goldfish_sync` bring-up stub.
//!
//! The node exists so `ueventd` creates it and the hardware composer can open
//! it. Real fence creation/merge needs the dma-fence / sync_file infrastructure
//! in `io/drmdevice`, whose constructors are currently crate-private; exposing a
//! public "create signaled sync_file" helper is the follow-up (see `WIRING.md`).
//! Until then every fence ioctl answers `ENODEV`. Graphics is deferred to the
//! Cuttlefish `guest_swiftshader` path, so this stub only needs to let opens
//! succeed for adb-shell bring-up.
//!
//! # Execution context
//!
//! `open`/`ioctl` are entered from the syscall path (sleepable task context).
//! IRQ/softirq context must not reach them.

use kvfs::{DeviceFileOps, VfsError, VfsFile, VfsResult};
use log::debug;

/// The `/dev/goldfish_sync` stub device. One instance serves every open.
pub struct GoldfishSync;

impl GoldfishSync {
    /// Creates the stub device.
    pub fn new() -> Self {
        Self
    }
}

impl Default for GoldfishSync {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceFileOps for GoldfishSync {
    fn ioctl(
        &self,
        _file: &VfsFile,
        _cred: &kcred::Cred,
        cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        // No host fence backend yet: fence create/merge/info fail with ENODEV.
        debug!("goldfish_sync: no host fence backend, ioctl {cmd:#010x} -> ENODEV");
        Err(VfsError::NoSuchDevice)
    }
}

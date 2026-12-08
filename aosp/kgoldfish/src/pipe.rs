// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/goldfish_pipe` device node.
//!
//! The node exists so `ueventd` creates it (and the `android_pipe`/`qemu_pipe`
//! symlinks resolve) and init services can open it. When the integration glue
//! has registered a live v2 host transport ([`crate::pipe_transport`]), every
//! operation is delegated to it; until then opening succeeds but transport
//! operations answer `ENODEV`, which init/HAL transport code treats as
//! "service unavailable".
//!
//! # Execution context
//!
//! `open`/`ioctl`/`read`/`write`/`release`/`poll` are entered from the syscall
//! path (sleepable task context). IRQ/softirq context must not reach them.

use kvfs::{DeviceFileOps, VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult};
use log::debug;

use crate::pipe_transport::pipe_device;

/// The `/dev/goldfish_pipe` node. Delegates to the registered v2 host transport
/// when present, otherwise answers `ENODEV`.
pub struct GoldfishPipe;

impl GoldfishPipe {
    /// Creates the device node.
    pub fn new() -> Self {
        Self
    }
}

impl Default for GoldfishPipe {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceFileOps for GoldfishPipe {
    fn open(&self, inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        match pipe_device() {
            Some(dev) => dev.open(inode, file),
            None => Ok(()),
        }
    }

    fn ioctl(&self, file: &VfsFile, cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        match pipe_device() {
            Some(dev) => dev.ioctl(file, cred, cmd, arg),
            None => {
                debug!("goldfish_pipe: no host backend, ioctl {cmd:#010x} -> ENODEV");
                Err(VfsError::NoSuchDevice)
            }
        }
    }

    fn supports_read(&self) -> bool {
        true
    }

    fn supports_write(&self) -> bool {
        true
    }

    fn read(&self, file: &VfsFile, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        match pipe_device() {
            Some(dev) => dev.read(file, buf, offset),
            None => Err(VfsError::NoSuchDevice),
        }
    }

    fn write(&self, file: &VfsFile, buf: &[u8], offset: u64) -> VfsResult<usize> {
        match pipe_device() {
            Some(dev) => dev.write(file, buf, offset),
            None => Err(VfsError::NoSuchDevice),
        }
    }

    fn poll(&self, file: &VfsFile) -> Option<kpoll::IoEvents> {
        pipe_device().and_then(|dev| dev.poll(file))
    }

    fn release(&self, inode: &VfsInode, file: &VfsFile) -> VfsResult<()> {
        match pipe_device() {
            Some(dev) => dev.release(inode, file),
            None => Ok(()),
        }
    }
}

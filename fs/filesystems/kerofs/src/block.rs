// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bridge from a parsed EROFS byte device to a read-only block device.
//!
//! `kerofs::image` produces extent-mapped [`Device`]s for Android logical
//! partitions and APEX payloads. The VFS mount path consumes
//! [`block::BlockDevice`]s. This module wraps a [`Device`] as a
//! [`fs_block::loopdev::LoopBacking`] and publishes it through the read-only
//! extent-loop adapter, so `mount -t erofs /dev/<name>` works without a real
//! loop file or device-mapper target.

use alloc::{string::String, sync::Arc};

use block::{BlockDevice, DriverResult};
use fs_block::loopdev::{self, LoopBacking};
use kerrno::{KError, KResult};

use crate::{dev::Device, error::ErofsError};

/// Adapts a parsed EROFS byte device to the extent-loop backing trait.
pub struct ErofsLoop(pub Device);

impl LoopBacking for ErofsLoop {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        self.0.read_exact_at(offset, buf).map_err(map_erofs_error)
    }
}

fn map_erofs_error(error: ErofsError) -> KError {
    match error {
        ErofsError::OutOfRange | ErofsError::InvalidData | ErofsError::BadMagic => {
            KError::InvalidInput
        }
        ErofsError::Unsupported => KError::OperationNotSupported,
        ErofsError::Device => KError::Io,
        ErofsError::NoMemory => KError::NoMemory,
    }
}

/// Publishes `dev` as a read-only block device named `name`.
///
/// The caller mounts it with `mount -t erofs /dev/<name> <target>`. The device
/// is registered under the extended block major and projected by devfs.
///
/// # Errors
///
/// Propagates the extent-loop adapter's publication errors (empty backing,
/// invalid name, name/minor conflict).
pub fn to_block_device(name: String, dev: Device) -> DriverResult<Arc<BlockDevice>> {
    loopdev::add_extent_loop(name, Arc::new(ErofsLoop(dev)))
}

unittest::path_mod_test!(block_tests, "../ut-tests/block.rs");

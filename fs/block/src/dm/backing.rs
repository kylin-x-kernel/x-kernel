// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Byte-backing adapters for device-mapper targets.
//!
//! dm targets read through [`LoopBacking`] (byte granularity). Real backing
//! devices are [`block::BlockDevice`]s (sector granularity); [`BlockBacking`]
//! bridges them with sector-aligned bounce reads so a target can read arbitrary
//! byte ranges.

use alloc::{string::String, sync::Arc};

use block::BlockDevice;
use kdevice::DeviceNumber;
use kerrno::{KError, KResult};

use crate::loopdev::LoopBacking;

/// Largest single direct read issued by [`BlockBacking::read_at`]; bounds one
/// bio so it stays within typical queue transfer limits.
const MAX_DIRECT_READ_BYTES: usize = 256 * 1024;

/// Read-only byte backing over a block device.
pub struct BlockBacking {
    device: Arc<BlockDevice>,
}

impl BlockBacking {
    /// Wraps a block device.
    pub fn new(device: Arc<BlockDevice>) -> Self {
        Self { device }
    }
}

impl LoopBacking for BlockBacking {
    fn len(&self) -> u64 {
        self.device.size()
    }

    fn block_device_name(&self) -> Option<String> {
        Some(String::from(self.device.name()))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let bs = self.device.block_size() as u64;
        if bs == 0 {
            return Err(KError::InvalidInput);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(KError::InvalidInput)?;
        if end > self.device.size() {
            return Err(KError::InvalidInput);
        }
        let block = bs as usize;
        let mut done = 0usize;
        let mut pos = offset;
        // Whole aligned blocks go straight into the caller's buffer as one
        // multi-sector bio per chunk. Reading one 512-byte block per request
        // through a fresh bounce buffer made every dm-linear read (all of
        // system/vendor/system_ext, every APEX) cost one device round trip per
        // sector: ~1 MB/s instead of the device's real throughput.
        while done < buf.len() {
            let within = (pos % bs) as usize;
            let remaining = buf.len() - done;
            if within == 0 && remaining >= block {
                let whole = (remaining / block * block).min(MAX_DIRECT_READ_BYTES);
                self.device
                    .read_block(pos / bs, &mut buf[done..done + whole])
                    .map_err(|_| KError::Io)?;
                done += whole;
                pos += whole as u64;
                continue;
            }
            // Unaligned head or partial tail: bounce one block.
            let mut bounce = alloc::vec![0u8; block];
            self.device
                .read_block(pos / bs, &mut bounce)
                .map_err(|_| KError::Io)?;
            let n = (block - within).min(remaining);
            buf[done..done + n].copy_from_slice(&bounce[within..within + n]);
            done += n;
            pos += n as u64;
        }
        Ok(())
    }
}

/// Resolves a dm table device reference to a byte backing.
///
/// Supports `major:minor` dev_t strings and registered device-mapper names.
/// Path-based resolution (`/dev/…`) is supplied by the devfs wiring layer, which
/// can look up the inode's `rdev`; this helper covers the dev_t and dm-name forms
/// that libdm emits.
pub fn resolve_device_ref(name: &str) -> Option<Arc<dyn LoopBacking>> {
    if let Some(device) = super::dm_lookup(name) {
        return Some(Arc::new(BlockBacking::new(device)));
    }
    let (major, minor) = name.split_once(':')?;
    let major = major.parse::<u32>().ok()?;
    let minor = minor.parse::<u32>().ok()?;
    let number = DeviceNumber::new(major, minor);
    let device = block::lookup_block_device(number)?;
    Some(Arc::new(BlockBacking::new(device)))
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/backing.rs");

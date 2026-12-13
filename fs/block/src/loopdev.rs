// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read-only extent-mapped loop adapter (dm-linear equivalent).
//!
//! Android `super` logical partitions and APEX payloads are parsed into
//! byte-granular extent maps (`kerofs::image`), not block devices. This adapter
//! wraps any [`LoopBacking`] byte device as a read-only [`block::BlockDevice`]
//! so the normal `mount -t erofs` path can consume it.
//!
//! It is the read-only counterpart of Linux `dm-linear` / `loop`: logical
//! 512-byte sectors map onto the backing byte device, reads past the backing
//! length return zeroes, and writes are rejected. The device is published
//! under the extended block major (259) with a dynamically allocated minor;
//! devfs projects it as `/dev/<name>` through the block inventory subscriber,
//! so `get_tree_bdev` can resolve the mount source.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc};
use core::sync::atomic::{AtomicU32, Ordering};

use block::{
    Bio, BioOperation, BioOperations, BlockDevice, BlockDeviceOperations, DriverError,
    DriverResult, Gendisk, add_disk,
};
use kerrno::KResult;

/// Extended block major used for extent-mapped read-only devices.
///
/// Major 7 is owned by the devfs loop driver; using 259 avoids minor-range
/// conflicts with it and with real hardware disks.
const EXTENT_MAJOR: u32 = 259;
/// Sector size of the published block device.
const SECTOR: u64 = 512;

static NEXT_MINOR: AtomicU32 = AtomicU32::new(0);

ksync::static_lock! {
    /// Backing file path of each bound `/dev/loopN`, keyed by disk name.
    static LOOP_BACKING_FILES: ksync::Mutex<BTreeMap<String, String>> =
        ksync::Mutex::new(BTreeMap::new());
}

/// Records (or clears, with `None`) the backing file of a loop disk.
///
/// The loop driver lives in devfs; sysfs projects the path as
/// `/sys/block/<disk>/loop/backing_file`, which apexd reads to map an APEX
/// mount back to its package file when it rebuilds its database from mounts.
pub fn set_loop_backing_file(disk_name: &str, path: Option<String>) {
    let mut files = LOOP_BACKING_FILES.lock();
    match path {
        Some(path) => {
            files.insert(String::from(disk_name), path);
        }
        None => {
            files.remove(disk_name);
        }
    }
}

/// Returns the backing file path of a bound loop disk.
pub fn loop_backing_file(disk_name: &str) -> Option<String> {
    LOOP_BACKING_FILES.lock().get(disk_name).cloned()
}

/// A read-only byte backing for an extent-mapped block device.
///
/// Implementations must be safe to call from sleepable task context. The
/// adapter never writes through this trait.
pub trait LoopBacking: Send + Sync {
    /// Total addressable length in bytes.
    fn len(&self) -> u64;

    /// Whether the backing addresses zero bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads exactly `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Returns an error when the range exceeds [`Self::len`] or the backing
    /// store fails. The adapter clamps reads to the backing length and
    /// zero-fills the tail, so a short read is not expected here.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()>;

    /// Block device name of the backing, when it is a published disk.
    ///
    /// Device-mapper projects these as `/sys/block/dm-<minor>/slaves/<name>`;
    /// apexd walks that link to the loop device backing an APEX mount.
    fn block_device_name(&self) -> Option<String> {
        None
    }
}

/// Read-only block device over a [`LoopBacking`] byte device.
pub struct ExtentLoop {
    backing: Arc<dyn LoopBacking>,
    len: u64,
}

impl ExtentLoop {
    /// Wraps a backing byte device.
    pub fn new(backing: Arc<dyn LoopBacking>) -> Self {
        let len = backing.len();
        Self { backing, len }
    }
}

impl BlockDeviceOperations for ExtentLoop {
    fn num_blocks(&self) -> u64 {
        self.len.div_ceil(SECTOR)
    }

    fn block_size(&self) -> usize {
        SECTOR as usize
    }

    fn is_inherently_read_only(&self) -> bool {
        true
    }
}

impl BioOperations for ExtentLoop {
    fn submit_bio(&self, mut bio: Bio) {
        let result = (|| -> DriverResult {
            match bio.operation() {
                BioOperation::Read => {}
                BioOperation::Write => return Err(DriverError::ReadOnly),
                BioOperation::Flush => return Ok(()),
            }
            let mut offset = bio
                .sector()
                .checked_mul(SECTOR)
                .ok_or(DriverError::InvalidInput)?;
            for mut vector in bio.vectors_mut() {
                let buf = vector.bytes_mut()?;
                let n = buf.len();
                if offset >= self.len {
                    buf.fill(0);
                } else {
                    let avail = (self.len - offset) as usize;
                    let read = n.min(avail);
                    self.backing
                        .read_at(offset, &mut buf[..read])
                        .map_err(|_| DriverError::Io)?;
                    if read < n {
                        buf[read..].fill(0);
                    }
                }
                offset = offset
                    .checked_add(n as u64)
                    .ok_or(DriverError::InvalidInput)?;
            }
            Ok(())
        })();
        bio.end_io(result);
    }
}

/// Publishes a read-only extent-mapped block device named `name`.
///
/// The device is registered under major 259 with a fresh minor and returned as
/// the canonical whole-disk view. devfs projects `/dev/<name>` through the
/// block inventory subscriber.
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for an empty backing or an invalid
/// name, and [`DriverError::AlreadyExists`] when the name or minor range is
/// already published.
pub fn add_extent_loop(
    name: String,
    backing: Arc<dyn LoopBacking>,
) -> DriverResult<Arc<BlockDevice>> {
    if backing.is_empty() {
        return Err(DriverError::InvalidInput);
    }
    let minor = NEXT_MINOR.fetch_add(1, Ordering::Relaxed);
    let disk = Gendisk::alloc(
        name,
        EXTENT_MAJOR,
        minor,
        1,
        Box::new(ExtentLoop::new(backing)),
    )?;
    add_disk(disk)
}

/// Publishes a block device with caller-supplied operations under the extended
/// block major (259) with a fresh minor.
///
/// Unlike [`add_extent_loop`], the operations may be writable: GPT partitions
/// over a writable disk inherit the disk's writability (Linux partition devices
/// are not inherently read-only; read-only is a mount property). The caller
/// owns the read/write/flush geometry.
///
/// # Errors
///
/// Returns [`DriverError::AlreadyExists`] when the name or minor range is
/// already published, and propagates registration failures.
pub fn add_partition_device(
    name: String,
    operations: Box<dyn BioOperations>,
) -> DriverResult<Arc<BlockDevice>> {
    let minor = NEXT_MINOR.fetch_add(1, Ordering::Relaxed);
    let disk = Gendisk::alloc(name, EXTENT_MAJOR, minor, 1, operations)?;
    add_disk(disk)
}

unittest::path_mod_test!(tests, "../ut-tests/loopdev.rs");

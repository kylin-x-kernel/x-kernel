// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! GPT partition scanning and Linux-style `by-name` partition identity.
//!
//! Android first-stage init resolves its fstab entries through
//! `/dev/block/by-name/<PARTNAME>` symlinks (`super`, `metadata`, `vendor`,
//! `boot`, `vbmeta`, …). Linux creates those links from partition uevents that
//! carry `PARTNAME`; the kernel must therefore scan the GUID partition table of
//! each whole disk, publish a block device per partition, and emit a
//! `SUBSYSTEM=block, DEVTYPE=partition, PARTNAME=<name>` uevent.
//!
//! This module owns the scan and the partition identity registry. Each GPT
//! partition is published as a read-only extent-loop block device named
//! `<disk><index>` (`vda1`, `vda2`, `vdd1`, …) over the parent disk's byte
//! window, so opening the partition node reads exactly the partition contents.
//! devfs subscribes to the registry to project `/dev/block/<name>` nodes and
//! `/dev/block/by-name/<PARTNAME>` symlinks; the uevent is published for
//! userspace `ueventd`. Because devfs builds the links from the persistent
//! registry, they exist at coldboot regardless of when userspace starts.
//!
//! The block core only creates whole-disk views, so partition views are built
//! with the [`crate::loopdev`] extent adapter rather than a block-core partition
//! object. The partition device uses the extended major (259); init resolves the
//! `by-name` path and opens the node, so the major number is transparent to it.

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use block::{
    Bio, BioOperation, BioOperations, BlockDevice, BlockDeviceOperations, DriverError, DriverResult,
};
use kdevice::DeviceNumber;
use kerrno::{KError, KResult};
use ksync::{Mutex, static_lock};

use crate::{SeekableDisk, loopdev::add_partition_device};

/// GPT logical sector size in bytes.
const SECTOR: u64 = 512;
/// GPT header signature at LBA 1.
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
/// Minimum size of one GPT partition entry.
const MIN_ENTRY_SIZE: usize = 128;
/// Extended block major used by extent-loop and device-mapper devices; disks
/// using it are mapped devices, not whole disks to scan for a partition table.
const EXTENT_MAJOR: u32 = 259;

/// One parsed GPT partition entry.
#[derive(Clone, Debug)]
pub struct GptEntry {
    /// Partition name (UTF-16LE decoded lossily), the Linux `PARTNAME`.
    pub name: String,
    /// First logical sector of the partition (inclusive).
    pub first_lba: u64,
    /// Last logical sector of the partition (inclusive).
    pub last_lba: u64,
}

/// Identity of one published GPT partition, used to build `by-name` links.
#[derive(Clone, Debug)]
pub struct PartitionInfo {
    /// GPT partition name (`PARTNAME`), e.g. `super`.
    pub partname: String,
    /// Published partition device name, e.g. `vda2`.
    pub devname: String,
    /// Parent whole-disk name, e.g. `vda`.
    pub disk_name: String,
    /// 1-based partition index on the parent disk.
    pub index: usize,
    /// Device number of the published partition block device.
    pub device_number: DeviceNumber,
}

static_lock! {
    /// Published partitions keyed by their device number.
    static PARTITIONS: Mutex<BTreeMap<DeviceNumber, PartitionInfo>> = Mutex::new(BTreeMap::new());
}
static_lock! {
    /// Inventory subscribers notified after the registry changes.
    static SUBSCRIBERS: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(Vec::new());
}
static_lock! {
    /// Whole disks already scanned, so re-notification does not rescan.
    static SCANNED: Mutex<BTreeSet<DeviceNumber>> = Mutex::new(BTreeSet::new());
}

static SCANNER_STARTED: AtomicBool = AtomicBool::new(false);

/// Maps a block driver error to the filesystem error space.
fn map_driver(error: DriverError) -> KError {
    match error {
        DriverError::InvalidInput => KError::InvalidInput,
        DriverError::NoMemory => KError::NoMemory,
        DriverError::AlreadyExists => KError::AlreadyExists,
        DriverError::ReadOnly => KError::ReadOnlyFilesystem,
        _ => KError::Io,
    }
}

/// Reads a little-endian `u32` at `offset`, bounds-checked.
fn le32(buf: &[u8], offset: usize) -> KResult<u32> {
    let bytes = buf.get(offset..offset + 4).ok_or(KError::OutOfRange)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Reads a little-endian `u64` at `offset`, bounds-checked.
fn le64(buf: &[u8], offset: usize) -> KResult<u64> {
    let bytes = buf.get(offset..offset + 8).ok_or(KError::OutOfRange)?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(raw))
}

/// Reads exactly `buf.len()` bytes at `offset` from a whole disk.
fn read_exact_at(disk: &Arc<BlockDevice>, offset: u64, buf: &mut [u8]) -> KResult<()> {
    let mut cursor = SeekableDisk::new(disk.clone())?;
    cursor.set_position(offset).map_err(map_driver)?;
    let read = cursor.read(buf).map_err(map_driver)?;
    if read != buf.len() {
        return Err(KError::Io);
    }
    Ok(())
}

/// Parses the GUID partition table of a whole disk.
///
/// Returns an empty vector when the disk has no valid GPT signature (it may be
/// a bare filesystem or a mapped device). Malformed tables beyond the signature
/// return an error rather than partial partitions.
///
/// # Errors
///
/// Returns [`KError::Io`] on disk read failure and [`KError::InvalidInput`] /
/// [`KError::OutOfRange`] for a malformed table.
pub fn parse_gpt(disk: &Arc<BlockDevice>) -> KResult<Vec<GptEntry>> {
    let mut header = [0u8; 92];
    if read_exact_at(disk, SECTOR, &mut header).is_err() {
        return Ok(Vec::new());
    }
    if header.get(..8) != Some(&GPT_SIGNATURE[..]) {
        return Ok(Vec::new());
    }
    let entries_lba = le64(&header, 72)?;
    let count = le32(&header, 80)? as usize;
    let entry_size = le32(&header, 84)? as usize;
    if entry_size < MIN_ENTRY_SIZE || count == 0 {
        return Err(KError::InvalidInput);
    }
    let table_len = count.checked_mul(entry_size).ok_or(KError::OutOfRange)?;
    let table_off = entries_lba.checked_mul(SECTOR).ok_or(KError::OutOfRange)?;
    let mut table = vec![0u8; table_len];
    read_exact_at(disk, table_off, &mut table)?;

    let mut out = Vec::new();
    for entry in table.chunks_exact(entry_size) {
        // An all-zero type GUID marks an unused entry.
        if entry[..16].iter().all(|&byte| byte == 0) {
            continue;
        }
        let first = le64(entry, 32)?;
        let last = le64(entry, 40)?;
        if last < first {
            return Err(KError::InvalidInput);
        }
        let name_utf16: Vec<u16> = entry[56..128]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|&code| code != 0)
            .collect();
        out.push(GptEntry {
            name: String::from_utf16_lossy(&name_utf16),
            first_lba: first,
            last_lba: last,
        });
    }
    Ok(out)
}

/// Writable block window of a parent whole disk backing one GPT partition.
///
/// Linux partition devices inherit the disk's writability; read-only is a mount
/// property, not a device property. Android `metadata` is mounted writable
/// (`formattable`), so a read-only partition device makes `mount(2)` fail with
/// `EACCES` (`validate_block_device_flags`). This adapter forwards reads, writes
/// and flushes to the parent disk at the partition offset, bouncing one parent
/// logical block at a time so any parent block size / byte alignment works.
struct PartitionDevice {
    disk: Arc<BlockDevice>,
    start: u64,
    len: u64,
}

impl PartitionDevice {
    fn window(&self, offset: u64, n: usize) -> KResult<(u64, u64)> {
        let end = offset.checked_add(n as u64).ok_or(KError::OutOfRange)?;
        if end > self.len {
            return Err(KError::OutOfRange);
        }
        Ok((self.start + offset, self.start + end))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let (abs, _abs_end) = self.window(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let block = self.disk.block_size();
        let bs = block as u64;
        let mut done = 0usize;
        let mut pos = abs;
        // Whole aligned blocks are read straight into the caller's buffer as
        // one multi-sector bio per chunk; only an unaligned head or partial
        // tail goes through a one-block bounce. One request per 512-byte sector
        // capped every partition (super, userdata) at ~1 MB/s.
        while done < buf.len() {
            let within = (pos % bs) as usize;
            let remaining = buf.len() - done;
            if within == 0 && remaining >= block {
                let whole = (remaining / block * block).min(MAX_PARTITION_IO_BYTES);
                self.disk
                    .read_block(pos / bs, &mut buf[done..done + whole])
                    .map_err(map_driver)?;
                done += whole;
                pos += whole as u64;
                continue;
            }
            let mut bounce = vec![0u8; block];
            self.disk
                .read_block(pos / bs, &mut bounce)
                .map_err(map_driver)?;
            let count = (block - within).min(remaining);
            buf[done..done + count].copy_from_slice(&bounce[within..within + count]);
            done += count;
            pos += count as u64;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> KResult<()> {
        let (abs, _abs_end) = self.window(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let block = self.disk.block_size();
        let bs = block as u64;
        let mut done = 0usize;
        let mut pos = abs;
        // Whole aligned blocks are written directly (no read-modify-write);
        // only a partial head/tail block is read first to preserve its bytes.
        while done < buf.len() {
            let within = (pos % bs) as usize;
            let remaining = buf.len() - done;
            if within == 0 && remaining >= block {
                let whole = (remaining / block * block).min(MAX_PARTITION_IO_BYTES);
                self.disk
                    .write_block(pos / bs, &buf[done..done + whole])
                    .map_err(map_driver)?;
                done += whole;
                pos += whole as u64;
                continue;
            }
            let mut bounce = vec![0u8; block];
            self.disk
                .read_block(pos / bs, &mut bounce)
                .map_err(map_driver)?;
            let count = (block - within).min(remaining);
            bounce[within..within + count].copy_from_slice(&buf[done..done + count]);
            self.disk
                .write_block(pos / bs, &bounce)
                .map_err(map_driver)?;
            done += count;
            pos += count as u64;
        }
        Ok(())
    }
}

impl BlockDeviceOperations for PartitionDevice {
    fn num_blocks(&self) -> u64 {
        self.len.div_ceil(SECTOR)
    }

    fn block_size(&self) -> usize {
        SECTOR as usize
    }

    fn is_inherently_read_only(&self) -> bool {
        self.disk.is_read_only()
    }
}

impl BioOperations for PartitionDevice {
    fn submit_bio(&self, mut bio: Bio) {
        let result = (|| -> DriverResult {
            match bio.operation() {
                BioOperation::Flush => {
                    self.disk.flush()?;
                    return Ok(());
                }
                BioOperation::Read | BioOperation::Write => {}
            }
            let write = matches!(bio.operation(), BioOperation::Write);
            let mut offset = bio
                .sector()
                .checked_mul(SECTOR)
                .ok_or(DriverError::InvalidInput)?;
            for mut vector in bio.vectors_mut() {
                let n = if write {
                    // A synchronous write bio carries a shared source borrow
                    // (`Memory::Write`); `bytes_mut` rejects it. Read the source
                    // immutably and copy it into the parent disk's bounce buffer.
                    let buf = vector.bytes();
                    self.write_at(offset, buf).map_err(|_| DriverError::Io)?;
                    buf.len()
                } else {
                    let buf = vector.bytes_mut()?;
                    let n = buf.len();
                    self.read_into(offset, buf)?;
                    n
                };
                offset = offset
                    .checked_add(n as u64)
                    .ok_or(DriverError::InvalidInput)?;
            }
            Ok(())
        })();
        bio.end_io(result);
    }
}

impl PartitionDevice {
    /// Reads a partition-relative byte range into `buf`, zero-filling any tail
    /// beyond the partition window (Linux returns zeroes past the device end).
    fn read_into(&self, offset: u64, buf: &mut [u8]) -> DriverResult {
        if offset >= self.len {
            buf.fill(0);
            return Ok(());
        }
        let avail = (self.len - offset) as usize;
        let read = buf.len().min(avail);
        self.read_at(offset, &mut buf[..read])
            .map_err(|_| DriverError::Io)?;
        if read < buf.len() {
            buf[read..].fill(0);
        }
        Ok(())
    }
}

/// Installs a permanent partition-registry subscriber and snapshots the registry.
///
/// Requires sleepable task context. Notifications run after the registry lock is
/// released. devfs uses this to project `/dev/block/by-name/<PARTNAME>` links.
pub fn subscribe_partitions(subscriber: Arc<dyn Fn() + Send + Sync>) -> Vec<PartitionInfo> {
    let mut subscribers = SUBSCRIBERS.lock();
    subscribers.push(subscriber);
    PARTITIONS.lock().values().cloned().collect()
}

/// Returns a snapshot of all published partitions.
pub fn partitions() -> Vec<PartitionInfo> {
    PARTITIONS.lock().values().cloned().collect()
}

/// Looks up one published partition by its device number.
pub fn partition_info(device_number: DeviceNumber) -> Option<PartitionInfo> {
    PARTITIONS.lock().get(&device_number).cloned()
}

/// Looks up one published partition by its GPT `PARTNAME`.
pub fn partition_by_name(partname: &str) -> Option<PartitionInfo> {
    PARTITIONS
        .lock()
        .values()
        .find(|info| info.partname == partname)
        .cloned()
}

fn notify_subscribers() {
    let subscribers: Vec<_> = SUBSCRIBERS.lock().clone();
    for subscriber in subscribers {
        subscriber();
    }
}

/// Publishes the partition uevent (`SUBSYSTEM=block`, `DEVTYPE=partition`).
fn publish_partition_uevent(info: &PartitionInfo) {
    let number = info.device_number;
    kdevice_uevent::publish_block_uevent(
        kdevice_uevent::UeventAction::Add,
        &info.devname,
        number.major(),
        number.minor(),
        Some(&info.partname),
        &info.disk_name,
    );
}

/// Scans one whole disk's GPT and publishes a block device per partition.
///
/// Each partition is named `<disk><index>` and registered with its `PARTNAME`.
/// A disk without a GPT publishes nothing and returns an empty vector.
///
/// # Errors
///
/// Propagates parse failures and block-device publication errors. Partitions
/// already published (by a prior scan of the same disk) are skipped.
pub fn scan_disk(disk: &Arc<BlockDevice>) -> KResult<Vec<PartitionInfo>> {
    let entries = parse_gpt(disk)?;
    let disk_name = disk.name().to_string();
    let mut published = Vec::new();
    for (position, entry) in entries.iter().enumerate() {
        let index = position + 1;
        let devname = format!("{disk_name}{index}");
        // Skip a partition already published by an earlier scan of this disk.
        if PARTITIONS
            .lock()
            .values()
            .any(|info| info.devname == devname)
        {
            continue;
        }
        let start = entry
            .first_lba
            .checked_mul(SECTOR)
            .ok_or(KError::OutOfRange)?;
        let sectors = entry
            .last_lba
            .checked_sub(entry.first_lba)
            .and_then(|delta| delta.checked_add(1))
            .ok_or(KError::OutOfRange)?;
        let len = sectors.checked_mul(SECTOR).ok_or(KError::OutOfRange)?;
        let device = add_partition_device(
            devname.clone(),
            Box::new(PartitionDevice {
                disk: disk.clone(),
                start,
                len,
            }),
        )
        .map_err(map_driver)?;
        let info = PartitionInfo {
            partname: entry.name.clone(),
            devname,
            disk_name: disk_name.clone(),
            index,
            device_number: device.device_number(),
        };
        PARTITIONS.lock().insert(info.device_number, info.clone());
        publish_partition_uevent(&info);
        published.push(info);
    }
    if !published.is_empty() {
        notify_subscribers();
    }
    Ok(published)
}

/// Starts automatic GPT scanning of whole disks as they are published.
///
/// Subscribes to the block inventory and scans each real whole disk once. Mapped
/// devices (extent-loop / device-mapper, major 259) are not partition tables and
/// are skipped, which also prevents the scan from recursing into the partition
/// devices it creates. Idempotent: only the first call installs the subscriber.
pub fn init_scanner() {
    if SCANNER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let callback = Arc::new(|| {
        // Collect disks to scan without holding the lock across scan I/O.
        let to_scan: Vec<Arc<BlockDevice>> = {
            let mut scanned = SCANNED.lock();
            block::block_devices()
                .into_iter()
                .filter(|disk| {
                    let number = disk.device_number();
                    if number.major() == EXTENT_MAJOR || scanned.contains(&number) {
                        return false;
                    }
                    scanned.insert(number);
                    true
                })
                .collect()
        };
        for disk in to_scan {
            if let Err(error) = scan_disk(&disk) {
                log::warn!("gpt: scan of {} failed: {error:?}", disk.name());
            }
        }
    });
    // Scan the disks already present, then keep scanning future publications.
    let initial = block::subscribe_block_devices(callback.clone());
    let to_scan: Vec<Arc<BlockDevice>> = {
        let mut scanned = SCANNED.lock();
        initial
            .into_iter()
            .filter(|disk| {
                let number = disk.device_number();
                number.major() != EXTENT_MAJOR && scanned.insert(number)
            })
            .collect()
    };
    for disk in to_scan {
        if let Err(error) = scan_disk(&disk) {
            log::warn!("gpt: scan of {} failed: {error:?}", disk.name());
        }
    }
}

unittest::path_mod_test!(tests, "../ut-tests/gpt.rs");

/// Largest single partition transfer; bounds one bio within typical queue
/// transfer limits.
const MAX_PARTITION_IO_BYTES: usize = 256 * 1024;

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device-mapper core for Android dynamic partitions and verified boot.
//!
//! Android `super` logical partitions (`system`, `vendor`, `product`,
//! `system_ext`) are dm-linear maps over the `super` block device; verified
//! partitions add a dm-verity hash tree described by AVB `vbmeta`. First-stage
//! init expects these as `/dev/block/mapper/<name>` nodes before it can mount
//! them. This module provides the mapped-device core: a table of targets
//! (linear / zero / verity) presented as a read-only [`block::BlockDevice`].
//!
//! The control plane (`/dev/mapper/control` ioctl) lives in [`control`]; the
//! Linux table-string parser in [`table`]; AVB `vbmeta` parsing in [`vbmeta`].
//!
//! Bring-up posture: `veritymode=disabled` skips hash verification but still
//! publishes the mapper node, `/data` is left unencrypted, and zram is not
//! created. The targets keep their real structure so verification can be
//! enabled later without reshaping the map.

pub mod backing;
pub mod control;
pub mod linear;
pub mod table;
pub mod vbmeta;
pub mod verity;

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use block::{
    Bio, BioOperation, BioOperations, BlockDevice, BlockDeviceOperations, DriverError,
    DriverResult, Gendisk, add_disk, del_gendisk,
};
use ksync::{Mutex, static_lock};

/// Extended block major for device-mapper devices.
///
/// Major 7 belongs to the devfs loop driver and 259 is shared with the
/// extent-loop adapter; device-mapper uses its own minor range under 259 so it
/// never conflicts with loop or real hardware disks. Linux assigns dm a dynamic
/// major (commonly 253); a fixed extended major keeps devfs projection simple.
const DM_MAJOR: u32 = 259;
/// Sector size of the published mapped device.
const SECTOR: u64 = 512;
/// First minor reserved for device-mapper, above the extent-loop range.
const DM_MINOR_BASE: u32 = 4096;

static NEXT_MINOR: AtomicU32 = AtomicU32::new(DM_MINOR_BASE);

static_lock! {
    /// Named mapper devices, keyed by the Android partition name.
    static DM_DEVICES: Mutex<BTreeMap<String, DmInfo>> = Mutex::new(BTreeMap::new());
}

static_lock! {
    /// Non-empty dm UUID → Android partition name, for `by-uuid` resolution.
    static DM_UUIDS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
}

/// Identity of one published device-mapper device.
///
/// Linux names the block disk `dm-<minor>` and keeps the Android partition name
/// (`system`, `vendor`, …) and the optional UUID in the dm registry. init's
/// `FindDmDevice` matches the `devices/virtual/block/dm-<minor>` DEVPATH and
/// reads `/sys/block/dm-<minor>/dm/{name,uuid}`; `by-uuid` links resolve through
/// the UUID index.
#[derive(Clone)]
pub struct DmInfo {
    /// Android partition name (the `DM_DEV_CREATE` name).
    pub name: String,
    /// Optional dm UUID (the `DM_DEV_CREATE` uuid field); empty when unset.
    pub uuid: String,
    /// The published whole-disk block device, named `dm-<minor>`.
    pub device: Arc<BlockDevice>,
    /// Device-mapper minor under [`DM_MAJOR`].
    pub minor: u32,
    /// Block device names the table reads from (`/sys/block/dm-<minor>/slaves`).
    pub slaves: Vec<String>,
}

impl DmInfo {
    /// The Linux disk name (`dm-<minor>`) used for `/dev/block` and sysfs.
    pub fn disk_name(&self) -> String {
        alloc::format!("dm-{}", self.minor)
    }
}

/// One mapping target covering a contiguous logical byte range.
///
/// Targets translate a logical byte offset (relative to the target start) into
/// backing reads. They are read-only for bring-up; a writable target would add
/// `write_at` and relax [`MappedDevice`]'s read-only posture.
pub trait DmTarget: Send + Sync {
    /// Length of the logical range this target covers, in bytes.
    fn len_bytes(&self) -> u64;

    /// Whether the target addresses zero bytes.
    fn is_empty(&self) -> bool {
        self.len_bytes() == 0
    }

    /// Reads exactly `buf.len()` bytes at logical `offset` within the target.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidInput`] when the range exceeds the target
    /// length, [`DriverError::Io`] on backing failure, and
    /// [`DriverError::Io`] on a verity hash mismatch (when verification is on).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> DriverResult<()>;

    /// A short human-readable target kind for `DM_TABLE_STATUS` (`linear`,
    /// `zero`, `verity`).
    fn kind(&self) -> &'static str;
}

/// A loaded device-mapper table: an ordered, non-overlapping set of targets
/// covering `[0, len_bytes)`.
pub struct DmTable {
    /// `(logical_start_byte, target)` pairs, sorted by start, contiguous.
    targets: Vec<(u64, Arc<dyn DmTarget>)>,
    len: u64,
    /// Block device names the targets read from (Linux `slaves/`).
    slaves: Vec<String>,
}

impl DmTable {
    /// Records the block devices the targets read from, for sysfs `slaves/`.
    pub fn set_slaves(&mut self, slaves: Vec<String>) {
        self.slaves = slaves;
    }

    /// Builds a table from `(start_byte, target)` pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidInput`] when the targets are empty,
    /// overlap, leave a gap, or do not start at zero.
    pub fn new(mut targets: Vec<(u64, Arc<dyn DmTarget>)>) -> DriverResult<Self> {
        if targets.is_empty() {
            return Err(DriverError::InvalidInput);
        }
        targets.sort_by_key(|(start, _)| *start);
        let mut cursor = 0u64;
        for (start, target) in &targets {
            if *start != cursor || target.is_empty() {
                return Err(DriverError::InvalidInput);
            }
            cursor = cursor
                .checked_add(target.len_bytes())
                .ok_or(DriverError::InvalidInput)?;
        }
        Ok(Self {
            targets,
            len: cursor,
            slaves: Vec::new(),
        })
    }

    /// Total logical length in bytes.
    pub fn len_bytes(&self) -> u64 {
        self.len
    }

    /// Whether the table maps zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads `buf` at logical byte `offset`, dispatching across targets.
    ///
    /// The caller guarantees `offset + buf.len() <= len_bytes()`; the mapped
    /// device clamps and zero-fills the tail before calling this.
    fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> DriverResult<()> {
        // Locate the first target covering `offset`.
        let mut idx = match self
            .targets
            .binary_search_by_key(&offset, |(start, _)| *start)
        {
            Ok(i) => i,
            Err(0) => return Err(DriverError::InvalidInput),
            Err(i) => i - 1,
        };
        while !buf.is_empty() {
            let (start, target) = &self.targets[idx];
            let within = offset - start;
            let avail = target.len_bytes() - within;
            let n = (buf.len() as u64).min(avail) as usize;
            let (head, tail) = buf.split_at_mut(n);
            target.read_at(within, head)?;
            offset += n as u64;
            buf = tail;
            idx += 1;
            if idx >= self.targets.len() && !buf.is_empty() {
                return Err(DriverError::InvalidInput);
            }
        }
        Ok(())
    }

    /// Renders the table as Linux `DM_TABLE_STATUS` lines.
    pub fn status_lines(&self) -> String {
        let mut out = String::new();
        for (start, target) in &self.targets {
            let sectors = target.len_bytes() / SECTOR;
            out.push_str(&alloc::format!(
                "{} {} {} {}\n",
                start / SECTOR,
                sectors,
                target.kind(),
                target_status_args(target.as_ref()),
            ));
        }
        out
    }
}

/// Per-target status arguments (best-effort; the core only needs the kind).
fn target_status_args(_target: &dyn DmTarget) -> &'static str {
    ""
}

/// A read-only block device presented through a device-mapper table.
pub struct MappedDevice {
    table: DmTable,
}

impl MappedDevice {
    /// Wraps a loaded table.
    pub fn new(table: DmTable) -> Self {
        Self { table }
    }
}

impl BlockDeviceOperations for MappedDevice {
    fn num_blocks(&self) -> u64 {
        self.table.len_bytes().div_ceil(SECTOR)
    }

    fn block_size(&self) -> usize {
        SECTOR as usize
    }

    fn is_inherently_read_only(&self) -> bool {
        true
    }
}

impl BioOperations for MappedDevice {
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
                if offset >= self.table.len_bytes() {
                    buf.fill(0);
                } else {
                    let avail = (self.table.len_bytes() - offset) as usize;
                    let read = n.min(avail);
                    self.table.read_at(offset, &mut buf[..read])?;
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

/// Publishes a named device-mapper device and registers it for lookup.
///
/// Convenience wrapper over [`add_dm_device_with_uuid`] with an empty UUID (the
/// boot pre-mount path does not carry a UUID).
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for an empty table or name, and
/// [`DriverError::AlreadyExists`] when the name is already mapped.
pub fn add_dm_device(name: String, table: DmTable) -> DriverResult<Arc<BlockDevice>> {
    add_dm_device_with_uuid(name, String::new(), table)
}

/// Publishes a device-mapper device with an Android name and optional UUID.
///
/// The block disk is named `dm-<minor>` (Linux convention) so init's
/// `FindDmDevice` matches `/devices/virtual/block/dm-<minor>` and ueventd builds
/// `/dev/block/dm-<minor>`. The Android name and UUID stay in the registry for
/// `/dev/block/mapper/<name>`, `/dev/block/mapper/by-uuid/<uuid>` and
/// `/sys/block/dm-<minor>/dm/{name,uuid}`. An `add` uevent carrying
/// `DM_NAME`/`DM_UUID` is published so ueventd can rebuild the links after init
/// overlays `/dev` with tmpfs.
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for an empty table or name, and
/// [`DriverError::AlreadyExists`] when the name is already mapped.
pub fn add_dm_device_with_uuid(
    name: String,
    uuid: String,
    table: DmTable,
) -> DriverResult<Arc<BlockDevice>> {
    if name.is_empty() {
        return Err(DriverError::InvalidInput);
    }
    {
        let devices = DM_DEVICES.lock();
        if devices.contains_key(&name) {
            return Err(DriverError::AlreadyExists);
        }
    }
    let minor = NEXT_MINOR.fetch_add(1, Ordering::Relaxed);
    let disk_name = alloc::format!("dm-{minor}");
    let slaves = table.slaves.clone();
    let disk = Gendisk::alloc(
        disk_name.clone(),
        DM_MAJOR,
        minor,
        1,
        Box::new(MappedDevice::new(table)),
    )?;
    let device = add_disk(disk)?;
    let number = device.device_number();
    {
        let mut devices = DM_DEVICES.lock();
        devices.insert(
            name.clone(),
            DmInfo {
                name: name.clone(),
                uuid: uuid.clone(),
                device: device.clone(),
                minor,
                slaves,
            },
        );
    }
    if !uuid.is_empty() {
        DM_UUIDS.lock().insert(uuid.clone(), name.clone());
    }
    publish_dm_uevent(
        "add",
        &disk_name,
        number.major(),
        number.minor(),
        &name,
        &uuid,
    );
    Ok(device)
}

/// Publishes the dm block uevent with `DM_NAME`/`DM_UUID` so ueventd builds
/// `/dev/block/mapper/<name>` and `by-uuid/<uuid>` after init overlays `/dev`.
fn publish_dm_uevent(
    action: &str,
    disk_name: &str,
    major: u32,
    minor: u32,
    name: &str,
    uuid: &str,
) {
    let path = kdevice_uevent::block_devpath(disk_name, disk_name);
    let mut properties = alloc::vec![
        ("MAJOR".to_string(), major.to_string()),
        ("MINOR".to_string(), minor.to_string()),
        ("DEVNAME".to_string(), disk_name.to_string()),
        ("DEVTYPE".to_string(), "disk".to_string()),
        ("DM_NAME".to_string(), name.to_string()),
    ];
    if !uuid.is_empty() {
        properties.push(("DM_UUID".to_string(), uuid.to_string()));
    }
    let action = if action == "remove" {
        kdevice_uevent::UeventAction::Remove
    } else {
        kdevice_uevent::UeventAction::Add
    };
    kdevice_uevent::publish_raw(action, &path, "block", &properties);
}

/// Looks up a mapped device by its Android partition name.
pub fn dm_lookup(name: &str) -> Option<Arc<BlockDevice>> {
    DM_DEVICES.lock().get(name).map(|info| info.device.clone())
}

/// Returns the full identity (name/uuid/device/minor) of a mapped device.
pub fn dm_info(name: &str) -> Option<DmInfo> {
    DM_DEVICES.lock().get(name).cloned()
}

/// Returns the identity of the mapped device with this device number, if any.
pub fn dm_info_by_number(number: kdevice::DeviceNumber) -> Option<DmInfo> {
    DM_DEVICES
        .lock()
        .values()
        .find(|info| info.device.device_number() == number)
        .cloned()
}

/// Looks up a mapped device by its dm UUID.
pub fn dm_lookup_uuid(uuid: &str) -> Option<Arc<BlockDevice>> {
    let name = DM_UUIDS.lock().get(uuid).cloned()?;
    dm_lookup(&name)
}

/// Returns `(uuid, disk_name)` for every mapped device with a non-empty UUID,
/// sorted by UUID, for the `by-uuid` directory projection.
pub fn dm_uuid_entries() -> Vec<(String, String)> {
    let devices = DM_DEVICES.lock();
    let mut out: Vec<(String, String)> = DM_UUIDS
        .lock()
        .iter()
        .filter_map(|(uuid, name)| {
            devices
                .get(name)
                .map(|info| (uuid.clone(), info.disk_name()))
        })
        .collect();
    out.sort();
    out
}

/// Removes a mapped device by name, unpublishing its block node.
///
/// Returns the removed device, or `None` when the name is not mapped.
pub fn dm_remove(name: &str) -> Option<Arc<BlockDevice>> {
    let info = DM_DEVICES.lock().remove(name)?;
    if !info.uuid.is_empty() {
        DM_UUIDS.lock().remove(&info.uuid);
    }
    let number = info.device.device_number();
    publish_dm_uevent(
        "remove",
        &info.disk_name(),
        number.major(),
        number.minor(),
        &info.name,
        &info.uuid,
    );
    del_gendisk(number);
    Some(info.device)
}

/// Returns the registered mapper names, sorted.
pub fn dm_names() -> Vec<String> {
    DM_DEVICES.lock().keys().cloned().collect()
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/mod.rs");

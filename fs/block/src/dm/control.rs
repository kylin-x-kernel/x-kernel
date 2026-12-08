// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/mapper/control` — the device-mapper control ioctl.
//!
//! Implements the subset of Linux `DM_*` ioctls Android first-stage init / libdm
//! needs to create dynamic-partition maps: `DM_VERSION`, `DM_DEV_CREATE`,
//! `DM_TABLE_LOAD`, `DM_DEV_SUSPEND` (resume publishes the map), `DM_DEV_REMOVE`,
//! `DM_DEV_STATUS`, `DM_TABLE_STATUS`, `DM_LIST_VERSIONS`.
//!
//! The `dm_ioctl` header is parsed as a byte buffer (its layout is the Linux
//! UAPI). A created device is held pending until a table is loaded and the
//! device is resumed; resume publishes the mapped block device through
//! [`super::add_dm_device`]. Device references in a table are resolved by an
//! injected resolver (dev_t / dm-name by default; the devfs wiring adds paths).

use alloc::{collections::BTreeMap, format, string::String, sync::Arc};

use ksync::Mutex;
use kvfs::{DeviceFileOps, VfsError, VfsFile, VfsResult};
use posix_types::UserPtr;

use super::{
    DmTable, add_dm_device_with_uuid, dm_lookup, dm_remove,
    table::{build_table, parse_table},
};

/// `dm_ioctl` header size (Linux UAPI).
const DM_IOCTL_SIZE: usize = 312;
/// Maximum ioctl buffer accepted (header + table/status payload).
const DM_MAX_BUFFER: usize = 64 * 1024;
/// Device-mapper ioctl type byte.
const DM_TYPE: u8 = 0xfd;

/// `DM_SUSPEND_FLAG`: suspend rather than resume.
const DM_SUSPEND_FLAG: u32 = 1;
/// `DM_EXISTS_FLAG`: device exists (status output).
const DM_EXISTS_FLAG: u32 = 4;

// Header field offsets.
const OFF_VERSION: usize = 0;
const OFF_DATA_SIZE: usize = 12;
const OFF_DATA_START: usize = 16;
const OFF_TARGET_COUNT: usize = 20;
const OFF_FLAGS: usize = 28;
const OFF_DEV: usize = 40;
const OFF_NAME: usize = 48;
const NAME_LEN: usize = 128;
/// `uuid` field offset (`name[128]` follows `name` at 48).
const OFF_UUID: usize = OFF_NAME + NAME_LEN;
/// `DM_UUID_LEN` (Linux UAPI).
const UUID_LEN: usize = 129;

/// `_IOWR(DM_TYPE, nr, dm_ioctl)`.
const fn dm_cmd(nr: u8) -> u32 {
    (3 << 30) | ((DM_IOCTL_SIZE as u32) << 16) | ((DM_TYPE as u32) << 8) | nr as u32
}

// Command numbers from Linux include/uapi/linux/dm-ioctl.h (DM_*_CMD).
const DM_VERSION: u32 = dm_cmd(0);
const DM_DEV_CREATE: u32 = dm_cmd(3);
const DM_DEV_REMOVE: u32 = dm_cmd(4);
const DM_DEV_SUSPEND: u32 = dm_cmd(6);
const DM_DEV_STATUS: u32 = dm_cmd(7);
const DM_TABLE_LOAD: u32 = dm_cmd(9);
const DM_TABLE_STATUS: u32 = dm_cmd(12);
const DM_LIST_VERSIONS: u32 = dm_cmd(13);

/// A created-but-not-yet-published device.
struct Pending {
    table: Option<DmTable>,
    uuid: String,
}

/// The control device state.
/// Resolves a device reference (major:minor or dm-name) to a byte backing.
pub type DeviceResolver =
    Arc<dyn Fn(&str) -> Option<Arc<dyn crate::loopdev::LoopBacking>> + Send + Sync>;

pub struct DmControl {
    pending: Mutex<BTreeMap<String, Pending>>,
    resolve: DeviceResolver,
    verify: bool,
}

impl DmControl {
    /// Creates the control device with a device-reference resolver.
    ///
    /// `verify` enables dm-verity verification (bring-up: false).
    pub fn new(resolve: DeviceResolver, verify: bool) -> Self {
        Self {
            pending: Mutex::new(BTreeMap::new()),
            resolve,
            verify,
        }
    }

    fn handle(&self, cmd: u32, arg: usize) -> VfsResult<usize> {
        let ptr = UserPtr::<u8>::from(arg);
        let header = ptr
            .load_vm_vec(DM_IOCTL_SIZE)
            .map_err(|_| VfsError::BadAddress)?;
        let data_size = read_u32(&header, OFF_DATA_SIZE) as usize;
        if !(DM_IOCTL_SIZE..=DM_MAX_BUFFER).contains(&data_size) {
            return Err(VfsError::InvalidInput);
        }
        // Read the full buffer when there is a payload beyond the header.
        let mut buffer = if data_size > DM_IOCTL_SIZE {
            ptr.load_vm_vec(data_size)
                .map_err(|_| VfsError::BadAddress)?
        } else {
            header.clone()
        };
        let name = read_name(&header);
        let result = match cmd {
            DM_VERSION => self.version(&mut buffer),
            DM_DEV_CREATE => self.create_with_uuid(&name, read_uuid(&header)),
            DM_DEV_REMOVE => self.remove(&name),
            DM_DEV_SUSPEND => self.suspend(&name, read_u32(&header, OFF_FLAGS)),
            DM_TABLE_LOAD => self.table_load(&name, &buffer, &header),
            DM_DEV_STATUS => self.dev_status(&name, &mut buffer),
            DM_TABLE_STATUS => self.table_status(&name, &mut buffer),
            DM_LIST_VERSIONS => self.list_versions(&mut buffer),
            _ => Err(VfsError::NotATty),
        };
        result?;
        // Write back the (possibly updated) header/payload.
        let out_len = read_u32(&buffer, OFF_DATA_SIZE) as usize;
        let out_len = out_len.min(buffer.len()).max(DM_IOCTL_SIZE);
        ptr.write_vm_slice(&buffer[..out_len])
            .map_err(|_| VfsError::BadAddress)?;
        Ok(0)
    }

    fn version(&self, buffer: &mut [u8]) -> VfsResult<()> {
        write_u32(buffer, OFF_VERSION, 4);
        write_u32(buffer, OFF_VERSION + 4, 47);
        write_u32(buffer, OFF_VERSION + 8, 0);
        write_u32(buffer, OFF_DATA_SIZE, DM_IOCTL_SIZE as u32);
        write_u32(buffer, OFF_DATA_START, DM_IOCTL_SIZE as u32);
        Ok(())
    }

    #[cfg_attr(
        not(unittest),
        expect(
            dead_code,
            reason = "CG-024-lint-exceptions: empty-UUID create convenience is exercised by unit \
                      tests"
        )
    )]
    fn create(&self, name: &str) -> VfsResult<()> {
        self.create_with_uuid(name, String::new())
    }

    fn create_with_uuid(&self, name: &str, uuid: String) -> VfsResult<()> {
        if name.is_empty() {
            return Err(VfsError::InvalidInput);
        }
        let mut pending = self.pending.lock();
        if pending.contains_key(name) || dm_lookup(name).is_some() {
            return Err(VfsError::ResourceBusy);
        }
        pending.insert(name.into(), Pending { table: None, uuid });
        Ok(())
    }

    fn remove(&self, name: &str) -> VfsResult<()> {
        self.pending.lock().remove(name);
        dm_remove(name);
        Ok(())
    }

    fn table_load(&self, name: &str, buffer: &[u8], header: &[u8]) -> VfsResult<()> {
        let data_start = read_u32(header, OFF_DATA_START) as usize;
        let data_size = read_u32(header, OFF_DATA_SIZE) as usize;
        if data_start < DM_IOCTL_SIZE || data_size > buffer.len() || data_start > data_size {
            return Err(VfsError::InvalidInput);
        }
        let target_count = read_u32(header, OFF_TARGET_COUNT) as usize;
        // Linux DM_TABLE_LOAD carries a binary `struct dm_target_spec` array,
        // not a text table. Reconstruct the canonical text lines and reuse the
        // text parser/builder.
        let text = parse_target_specs(&buffer[..data_size], data_start, target_count)?;
        self.load_table_text(name, &text)
    }

    /// Parses and attaches a table string to a pending device.
    fn load_table_text(&self, name: &str, text: &str) -> VfsResult<()> {
        let lines = parse_table(text).map_err(|_| VfsError::InvalidInput)?;
        let table =
            build_table(&lines, &*self.resolve, self.verify).map_err(|_| VfsError::InvalidInput)?;
        let mut pending = self.pending.lock();
        let entry = pending.get_mut(name).ok_or(VfsError::NoSuchDevice)?;
        entry.table = Some(table);
        Ok(())
    }

    fn suspend(&self, name: &str, flags: u32) -> VfsResult<()> {
        if flags & DM_SUSPEND_FLAG != 0 {
            // Suspend: keep the pending entry; a published device stays live
            // (bring-up does not quiesce I/O).
            return Ok(());
        }
        // Resume: publish the loaded table (capacity is fixed at add_disk).
        let (table, uuid) = {
            let mut pending = self.pending.lock();
            let entry = pending.get_mut(name).ok_or(VfsError::NoSuchDevice)?;
            let table = entry.table.take().ok_or(VfsError::InvalidInput)?;
            (table, entry.uuid.clone())
        };
        add_dm_device_with_uuid(name.into(), uuid, table).map_err(|_| VfsError::ResourceBusy)?;
        self.pending.lock().remove(name);
        Ok(())
    }

    fn dev_status(&self, name: &str, buffer: &mut [u8]) -> VfsResult<()> {
        // A created-but-not-yet-resumed device still exists: Linux DM_DEV_CREATE
        // makes it visible to DM_DEV_STATUS immediately (suspended, zero sectors
        // until a table is loaded). Report it from the pending entry so apexd's
        // create→status→table-load→resume flow does not see NoSuchDevice and
        // retry DM_DEV_CREATE into EBUSY on the stale pending entry.
        let (number, uuid) = match super::dm_info(name) {
            Some(info) => (info.device.device_number(), info.uuid.clone()),
            None => {
                let pending = self.pending.lock();
                let entry = pending.get(name).ok_or(VfsError::NoSuchDevice)?;
                (kdevice::DeviceNumber::new(0, 0), entry.uuid.clone())
            }
        };
        write_u64(buffer, OFF_DEV, number.0);
        write_u32(buffer, OFF_FLAGS, DM_EXISTS_FLAG);
        write_u32(buffer, OFF_TARGET_COUNT, 1);
        write_u32(buffer, OFF_DATA_SIZE, DM_IOCTL_SIZE as u32);
        write_u32(buffer, OFF_DATA_START, DM_IOCTL_SIZE as u32);
        // Echo the UUID back so libdm can correlate the created device.
        let uuid = uuid.as_bytes();
        let n = uuid.len().min(UUID_LEN - 1);
        buffer[OFF_UUID..OFF_UUID + n].copy_from_slice(&uuid[..n]);
        buffer[OFF_UUID + n] = 0;
        Ok(())
    }

    fn table_status(&self, name: &str, buffer: &mut [u8]) -> VfsResult<()> {
        let device = dm_lookup(name).ok_or(VfsError::NoSuchDevice)?;
        // The mapped device does not expose its table directly; report a single
        // linear-equivalent status line sized to the device. A full per-target
        // status is a later refinement.
        let sectors = device.num_sectors();
        let text = alloc::format!("0 {sectors} linear \n");
        let payload = text.as_bytes();
        let data_start = DM_IOCTL_SIZE;
        let needed = data_start + payload.len() + 1;
        if needed > buffer.len() {
            return Err(VfsError::InvalidInput);
        }
        buffer[data_start..data_start + payload.len()].copy_from_slice(payload);
        buffer[data_start + payload.len()] = 0;
        write_u32(buffer, OFF_DATA_SIZE, needed as u32);
        write_u32(buffer, OFF_DATA_START, data_start as u32);
        write_u32(buffer, OFF_TARGET_COUNT, 1);
        write_u32(buffer, OFF_FLAGS, DM_EXISTS_FLAG);
        Ok(())
    }

    fn list_versions(&self, buffer: &mut [u8]) -> VfsResult<()> {
        // Report the supported target names as null-separated strings.
        let names = b"linear\0zero\0verity\0";
        let data_start = DM_IOCTL_SIZE;
        let needed = data_start + names.len();
        if needed > buffer.len() {
            return Err(VfsError::InvalidInput);
        }
        buffer[data_start..needed].copy_from_slice(names);
        write_u32(buffer, OFF_DATA_SIZE, needed as u32);
        write_u32(buffer, OFF_DATA_START, data_start as u32);
        Ok(())
    }
}

impl DeviceFileOps for DmControl {
    fn ioctl(
        &self,
        _file: &VfsFile,
        _cred: &kcred::Cred,
        cmd: u32,
        arg: usize,
    ) -> VfsResult<usize> {
        self.handle(cmd, arg)
    }
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn read_name(header: &[u8]) -> String {
    let raw = &header[OFF_NAME..OFF_NAME + NAME_LEN];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn read_uuid(header: &[u8]) -> String {
    let raw = &header[OFF_UUID..OFF_UUID + UUID_LEN];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(UUID_LEN);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// `struct dm_target_spec` size (Linux UAPI): sector_start u64, length u64,
/// status s32, next u32, target_type char[16].
const DM_TARGET_SPEC_SIZE: usize = 40;

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// Decodes the binary `dm_target_spec` array of a `DM_TABLE_LOAD` payload into
/// canonical table text lines (`start len target_type params`).
///
/// Each spec is 40 bytes; `next` is the byte offset from the start of this spec
/// to the next one (0 for the last). The target-specific params string follows
/// the fixed spec at offset 40 and runs to the next spec (or the payload end).
fn parse_target_specs(buf: &[u8], data_start: usize, target_count: usize) -> VfsResult<String> {
    let data_size = buf.len();
    let mut pos = data_start;
    let mut lines = String::new();
    let mut count = 0usize;
    while pos + DM_TARGET_SPEC_SIZE <= data_size {
        let sector_start = read_u64(buf, pos);
        let length = read_u64(buf, pos + 8);
        let next = read_u32(buf, pos + 20) as usize;
        let tt_raw = &buf[pos + 24..pos + 40];
        let tt_end = tt_raw.iter().position(|&b| b == 0).unwrap_or(16);
        let target_type =
            core::str::from_utf8(&tt_raw[..tt_end]).map_err(|_| VfsError::InvalidInput)?;
        let params_end = if next > 0 { pos + next } else { data_size };
        if params_end > data_size || params_end < pos + DM_TARGET_SPEC_SIZE {
            return Err(VfsError::InvalidInput);
        }
        let params_raw = &buf[pos + DM_TARGET_SPEC_SIZE..params_end];
        let nul = params_raw
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(params_raw.len());
        let params = core::str::from_utf8(&params_raw[..nul])
            .map_err(|_| VfsError::InvalidInput)?
            .trim();
        if !lines.is_empty() {
            lines.push('\n');
        }
        lines.push_str(&format!("{sector_start} {length} {target_type} {params}"));
        count += 1;
        if next == 0 {
            break;
        }
        if next < DM_TARGET_SPEC_SIZE {
            return Err(VfsError::InvalidInput);
        }
        pos += next;
    }
    if count == 0 || (target_count != 0 && count != target_count) {
        return Err(VfsError::InvalidInput);
    }
    Ok(lines)
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/control.rs");

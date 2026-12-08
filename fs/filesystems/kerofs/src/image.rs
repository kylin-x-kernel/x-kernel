// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android image-chain parsing helpers: GPT, dynamic-partition `super` (LP
//! metadata), logical partitions, and APEX zip archives.
//!
//! Every layer is presented as an [`ErofsDevice`], so the EROFS core can sit on
//! a raw partition, a GPT window, an LP extent map, or a decompressed APEX
//! payload without knowing the difference. Format references: zeroemu
//! `src/image/{gpt,lp,zip}.rs` (Apache-2.0, commit 752b8ca9) and AOSP
//! `system/core/fs_mgr/liblp/include/liblp/metadata_format.h`.
//!
//! These helpers only *parse*; mounting the resulting devices is `fs_boot`
//! integration, described in `WIRING.md`.

use alloc::{string::String, sync::Arc, vec, vec::Vec};

use crate::{
    dev::{Device, ExtentDevice, MemDevice, le16, le32, le64},
    error::{ErofsError, ErofsResult},
    inflate::inflate,
};

/// GPT sector size in bytes.
pub const SECTOR: u64 = 512;
/// GPT header signature at LBA 1.
pub const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";

/// A named GPT partition window.
pub struct GptPartition {
    /// Partition name (UTF-16 decoded lossily).
    pub name: String,
    /// The partition's byte window on the disk.
    pub device: Device,
}

/// Parses the GUID partition table of a whole disk image.
pub fn gpt_partitions(disk: &Device) -> ErofsResult<Vec<GptPartition>> {
    let header = disk.read_vec(SECTOR, 92)?;
    if header.get(..8) != Some(&GPT_SIGNATURE[..]) {
        return Err(ErofsError::BadMagic);
    }
    let entries_lba = le64(&header, 72)?;
    let count = le32(&header, 80)? as usize;
    let entry_size = le32(&header, 84)? as usize;
    if entry_size < 128 {
        return Err(ErofsError::InvalidData);
    }
    let table_len = count
        .checked_mul(entry_size)
        .ok_or(ErofsError::OutOfRange)?;
    let table_off = entries_lba
        .checked_mul(SECTOR)
        .ok_or(ErofsError::OutOfRange)?;
    let table = disk.read_vec(table_off, table_len)?;

    let mut out = Vec::new();
    for e in table.chunks_exact(entry_size) {
        if e[..16].iter().all(|&b| b == 0) {
            continue; // unused entry
        }
        let first = le64(e, 32)?;
        let last = le64(e, 40)?;
        if last < first {
            return Err(ErofsError::InvalidData);
        }
        let name_utf16: Vec<u16> = e[56..128]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        let len = (last - first + 1)
            .checked_mul(SECTOR)
            .ok_or(ErofsError::OutOfRange)?;
        out.push(GptPartition {
            name: String::from_utf16_lossy(&name_utf16),
            device: ExtentDevice::slice(disk.clone(), first * SECTOR, len),
        });
    }
    Ok(out)
}

const LP_RESERVED_BYTES: u64 = 4096;
const LP_GEOMETRY_SIZE: u64 = 4096;
const LP_GEOMETRY_MAGIC: u32 = 0x616c_4467;
const LP_HEADER_MAGIC: u32 = 0x414c_5030;
const LP_TARGET_LINEAR: u32 = 0;
const LP_TARGET_ZERO: u32 = 1;
/// `LpMetadataExtent` is 24 bytes: num_sectors u64, target_type u32,
/// target_data u64, target_source u32 (liblp metadata_format.h).
const LP_EXTENT_SIZE: usize = 24;
/// `LpMetadataPartition` is 52 bytes; the name/first/num fields fit in 48.
const LP_PARTITION_MIN_SIZE: usize = 48;

/// A named Android logical partition inside `super`.
pub struct LogicalPartition {
    /// Partition name (e.g. `system`, `vendor`, `product`).
    pub name: String,
    /// Extent-mapped device for the partition's logical address space.
    pub device: Device,
}

/// Parses the LP metadata of a `super` partition (slot 0 primary).
pub fn super_partitions(sup: &Device) -> ErofsResult<Vec<LogicalPartition>> {
    let geo = sup.read_vec(LP_RESERVED_BYTES, 52)?;
    if le32(&geo, 0)? != LP_GEOMETRY_MAGIC {
        return Err(ErofsError::BadMagic);
    }
    let hdr_off = LP_RESERVED_BYTES + LP_GEOMETRY_SIZE * 2;
    let hdr = sup.read_vec(hdr_off, 128)?;
    if le32(&hdr, 0)? != LP_HEADER_MAGIC {
        return Err(ErofsError::BadMagic);
    }
    let header_size = le32(&hdr, 8)? as u64;
    let tables_size = le32(&hdr, 44)? as usize;
    let desc = |i: usize| -> ErofsResult<(usize, usize, usize)> {
        Ok((
            le32(&hdr, 80 + i * 12)? as usize,
            le32(&hdr, 84 + i * 12)? as usize,
            le32(&hdr, 88 + i * 12)? as usize,
        ))
    };
    let (p_off, p_num, p_size) = desc(0)?;
    let (e_off, e_num, e_size) = desc(1)?;
    let (_bd_off, bd_num, _bd_size) = desc(3)?;
    if p_size < LP_PARTITION_MIN_SIZE || e_size < LP_EXTENT_SIZE {
        return Err(ErofsError::InvalidData);
    }
    let tables = sup.read_vec(hdr_off + header_size, tables_size)?;

    // Each extent is a dm target: LINEAR maps `target_data` (a 512-byte sector
    // on the physical `super` partition) for `num_sectors`; ZERO reads as zeroes.
    // `target_source` indexes the block-device table (single `super` device in
    // the emulator/Cuttlefish image chain); validate it rather than trusting it.
    let mut extents: Vec<(u64, u32, u64)> = Vec::with_capacity(e_num);
    for i in 0..e_num {
        let at = e_off + i * e_size;
        let e = tables
            .get(at..at + LP_EXTENT_SIZE)
            .ok_or(ErofsError::InvalidData)?;
        let sectors = le64(e, 0)?;
        let target = le32(e, 8)?;
        let data = le64(e, 12)?;
        let source = le32(e, 20)?;
        match target {
            LP_TARGET_LINEAR => {
                if source as usize >= bd_num {
                    return Err(ErofsError::InvalidData);
                }
            }
            LP_TARGET_ZERO => {
                if data != 0 || source != 0 {
                    return Err(ErofsError::InvalidData);
                }
            }
            _ => return Err(ErofsError::Unsupported),
        }
        extents.push((sectors, target, data));
    }

    let mut out = Vec::new();
    for i in 0..p_num {
        let at = p_off + i * p_size;
        let p = tables.get(at..at + p_size).ok_or(ErofsError::InvalidData)?;
        let name = String::from(String::from_utf8_lossy(&p[..36]).trim_end_matches('\0'));
        let first = le32(p, 40)? as usize;
        let num = le32(p, 44)? as usize;
        let slice = extents
            .get(first..first + num)
            .ok_or(ErofsError::InvalidData)?;
        let mut map = Vec::new();
        let mut logical = 0u64;
        for &(sectors, target, data) in slice {
            let len = sectors.checked_mul(SECTOR).ok_or(ErofsError::OutOfRange)?;
            let phys = match target {
                LP_TARGET_LINEAR => Some(data.checked_mul(SECTOR).ok_or(ErofsError::OutOfRange)?),
                LP_TARGET_ZERO => None,
                _ => return Err(ErofsError::Unsupported),
            };
            map.push((logical, len, phys));
            logical += len;
        }
        out.push(LogicalPartition {
            name,
            device: ExtentDevice::new(sup.clone(), map),
        });
    }
    Ok(out)
}

/// A named partition produced by the Android image chain.
pub struct NamedPartition {
    /// Partition name.
    pub name: String,
    /// Device for the partition contents.
    pub device: Device,
}

/// Walks `disk (GPT) -> super -> logical partitions`.
///
/// Returns the logical partitions (system, vendor, …) ready to be opened as
/// EROFS. If the disk has no GPT but is itself a `super` image, it is parsed
/// directly.
pub fn android_logical_partitions(disk: &Device) -> ErofsResult<Vec<NamedPartition>> {
    let sup = match gpt_partitions(disk) {
        Ok(parts) => parts
            .into_iter()
            .find(|p| p.name == "super")
            .map(|p| p.device)
            .ok_or(ErofsError::BadMagic)?,
        Err(ErofsError::BadMagic) => disk.clone(),
        Err(e) => return Err(e),
    };
    Ok(super_partitions(&sup)?
        .into_iter()
        .map(|p| NamedPartition {
            name: p.name,
            device: p.device,
        })
        .collect())
}

const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATED: u16 = 8;

/// One central-directory entry of a zip archive.
pub struct ZipEntry {
    /// Entry name.
    pub name: String,
    /// Compression method (0 stored, 8 deflated).
    pub method: u16,
    /// CRC-32 of the uncompressed data.
    pub crc32: u32,
    /// Uncompressed size.
    pub size: u64,
    /// Compressed size.
    pub compressed_size: u64,
    /// Absolute offset of the entry data in the archive.
    pub data_offset: u64,
}

/// Parses the central directory of a zip archive.
pub fn zip_entries(zip: &Device) -> ErofsResult<Vec<ZipEntry>> {
    let len = zip.len();
    let tail_len = len.min(65536 + 22) as usize;
    if tail_len < 22 {
        return Err(ErofsError::InvalidData);
    }
    let tail = zip.read_vec(len - tail_len as u64, tail_len)?;
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|&i| &tail[i..i + 4] == b"PK\x05\x06")
        .ok_or(ErofsError::BadMagic)?;
    let count = le16(&tail, eocd + 10)? as usize;
    let cd_size = le32(&tail, eocd + 12)? as usize;
    let cd_off = le32(&tail, eocd + 16)? as u64;
    let cd = zip.read_vec(cd_off, cd_size)?;

    let mut out = Vec::with_capacity(count);
    let mut p = 0usize;
    for _ in 0..count {
        if cd.get(p..p + 4) != Some(&b"PK\x01\x02"[..]) {
            return Err(ErofsError::InvalidData);
        }
        let method = le16(&cd, p + 10)?;
        let crc32 = le32(&cd, p + 16)?;
        let compressed_size = le32(&cd, p + 20)? as u64;
        let size = le32(&cd, p + 24)? as u64;
        let nl = le16(&cd, p + 28)? as usize;
        let el = le16(&cd, p + 30)? as usize;
        let cl = le16(&cd, p + 32)? as usize;
        let local = le32(&cd, p + 42)? as u64;
        let name =
            String::from_utf8_lossy(cd.get(p + 46..p + 46 + nl).ok_or(ErofsError::InvalidData)?)
                .into_owned();
        let lh = zip.read_vec(local, 30)?;
        let data_offset = local + 30 + le16(&lh, 26)? as u64 + le16(&lh, 28)? as u64;
        out.push(ZipEntry {
            name,
            method,
            crc32,
            size,
            compressed_size,
            data_offset,
        });
        p += 46 + nl + el + cl;
    }
    Ok(out)
}

/// Opens a zip entry as a device after verifying its CRC-32.
///
/// Stored entries are read in place; deflated entries are inflated into memory.
pub fn zip_open(zip: &Device, name: &str) -> ErofsResult<Device> {
    let e = zip_entries(zip)?
        .into_iter()
        .find(|e| e.name == name)
        .ok_or(ErofsError::InvalidData)?;
    let dev = match e.method {
        ZIP_METHOD_STORED => ExtentDevice::slice(zip.clone(), e.data_offset, e.size),
        ZIP_METHOD_DEFLATED => {
            let raw = zip.read_vec(e.data_offset, e.compressed_size as usize)?;
            let data = inflate(&raw, e.size as usize)?;
            if data.len() as u64 != e.size {
                return Err(ErofsError::InvalidData);
            }
            MemDevice::new(data)
        }
        _ => return Err(ErofsError::Unsupported),
    };
    let mut crc = Crc32::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < e.size {
        let n = (e.size - off).min(buf.len() as u64) as usize;
        dev.read_exact_at(off, &mut buf[..n])?;
        crc.update(&buf[..n]);
        off += n as u64;
    }
    if crc.finish() != e.crc32 {
        return Err(ErofsError::InvalidData);
    }
    Ok(dev)
}

/// Returns whether a zip archive contains an entry named `name`.
pub fn zip_has_entry(zip: &Device, name: &str) -> ErofsResult<bool> {
    Ok(zip_entries(zip)?.iter().any(|e| e.name == name))
}

/// Incremental CRC-32 (IEEE 802.3 polynomial), used to verify zip entries.
pub struct Crc32 {
    table: [u32; 256],
    value: u32,
}

impl Crc32 {
    /// Builds the lookup table and seeds the register.
    pub fn new() -> Self {
        let mut table = [0u32; 256];
        for (i, t) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *t = c;
        }
        Self { table, value: !0 }
    }

    /// Folds `data` into the running CRC.
    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.value = self.table[((self.value ^ b as u32) & 0xff) as usize] ^ (self.value >> 8);
        }
    }

    /// Finalizes the CRC.
    pub fn finish(&self) -> u32 {
        !self.value
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

/// Opens an APEX file's payload device.
///
/// A flattened APEX stores its filesystem image as a stored zip entry (commonly
/// `apex_payload.img`); a compressed APEX wraps a deflated `original_apex`
/// which is itself a zip. This helper resolves the payload entry by name.
pub fn apex_payload(apex: &Device, payload_name: &str) -> ErofsResult<Device> {
    if zip_has_entry(apex, "original_apex")? {
        let inner = zip_open(apex, "original_apex")?;
        return zip_open(&inner, payload_name);
    }
    zip_open(apex, payload_name)
}

/// Convenience: wrap an `Arc<[u8]>` as a device (used by tests and callers).
pub fn mem_device(bytes: Arc<[u8]>) -> Device {
    Arc::new(MemDevice(bytes))
}

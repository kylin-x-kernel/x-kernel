// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! AVB `vbmeta` parsing for Android verified boot.
//!
//! `vbmeta.img` carries an `AvbVBMetaHeader` followed by an authentication block
//! and an auxiliary block holding descriptors. This module extracts the
//! hashtree descriptors (dm-verity parameters) and hash descriptors so the boot
//! path can build dm-verity / dm-linear tables. Bring-up uses
//! `veritymode=disabled`: the hashtree parameters are parsed but verification is
//! skipped and the partition is mapped linearly.
//!
//! Only the descriptor geometry needed for mapping is parsed; signature
//! verification against a trusted key is a later step (the rollback index and
//! public key are exposed for it).

use alloc::{string::String, sync::Arc, vec::Vec};

use block::{DriverError, DriverResult};

use crate::loopdev::LoopBacking;

/// `AVB_MAGIC` ("AVB0").
const AVB_MAGIC: &[u8; 4] = b"AVB0";
/// VBMeta header size in bytes.
const HEADER_SIZE: u64 = 256;
/// Descriptor tag: hashtree.
const TAG_HASHTREE: u64 = 4;
/// Descriptor tag: hash.
const TAG_HASH: u64 = 2;

fn le32(b: &[u8], off: usize) -> DriverResult<u32> {
    let s = b.get(off..off + 4).ok_or(DriverError::InvalidInput)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], off: usize) -> DriverResult<u64> {
    let s = b.get(off..off + 8).ok_or(DriverError::InvalidInput)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// A parsed hashtree descriptor (dm-verity parameters).
pub struct HashtreeDescriptor {
    /// Partition name (e.g. `system`).
    pub partition_name: String,
    /// Data image size in bytes.
    pub image_size: u64,
    /// Hash-tree offset within the partition, in bytes.
    pub tree_offset: u64,
    /// Hash-tree size in bytes.
    pub tree_size: u64,
    /// Data block size in bytes.
    pub data_block_size: u64,
    /// Hash block size in bytes.
    pub tree_block_size: u64,
    /// Hash algorithm name (e.g. `sha256`).
    pub hash_algorithm: String,
    /// Salt bytes.
    pub salt: Vec<u8>,
    /// Root digest bytes.
    pub root_digest: Vec<u8>,
}

/// A parsed hash descriptor (whole-image digest, e.g. for `boot`).
pub struct HashDescriptor {
    /// Partition name.
    pub partition_name: String,
    /// Image size in bytes.
    pub image_size: u64,
    /// Hash algorithm name.
    pub hash_algorithm: String,
    /// Salt bytes.
    pub salt: Vec<u8>,
    /// Digest bytes.
    pub digest: Vec<u8>,
}

/// The parsed vbmeta contents relevant to mapping.
pub struct VbmetaInfo {
    /// Rollback index (for anti-rollback, later step).
    pub rollback_index: u64,
    /// Hashtree descriptors (verity partitions).
    pub hashtree: Vec<HashtreeDescriptor>,
    /// Hash descriptors (whole-image digests).
    pub hash: Vec<HashDescriptor>,
}

/// Parses a `vbmeta` image from a byte backing.
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for a bad magic, truncated header or
/// descriptor, or an out-of-bounds auxiliary block.
pub fn parse_vbmeta(device: &Arc<dyn LoopBacking>) -> DriverResult<VbmetaInfo> {
    let header = read_vec(device, 0, HEADER_SIZE as usize)?;
    if &header[0..4] != AVB_MAGIC {
        return Err(DriverError::InvalidInput);
    }
    let auth_size = le64(&header, 12)?;
    let aux_size = le64(&header, 20)?;
    let descriptors_offset = le64(&header, 120)?;
    let descriptors_size = le64(&header, 128)?;
    let rollback_index = le64(&header, 136)?;

    let aux_start = HEADER_SIZE
        .checked_add(auth_size)
        .ok_or(DriverError::InvalidInput)?;
    let aux = read_vec(device, aux_start, aux_size as usize)?;
    let desc_start = descriptors_offset as usize;
    let desc_end = desc_start
        .checked_add(descriptors_size as usize)
        .ok_or(DriverError::InvalidInput)?;
    let desc_bytes = aux
        .get(desc_start..desc_end)
        .ok_or(DriverError::InvalidInput)?;

    let mut info = VbmetaInfo {
        rollback_index,
        hashtree: Vec::new(),
        hash: Vec::new(),
    };
    let mut pos = 0usize;
    while pos + 16 <= desc_bytes.len() {
        let tag = le64(desc_bytes, pos)?;
        let follows = le64(desc_bytes, pos + 8)? as usize;
        let payload_start = pos + 16;
        let payload_end = payload_start
            .checked_add(follows)
            .ok_or(DriverError::InvalidInput)?;
        let payload = desc_bytes
            .get(payload_start..payload_end)
            .ok_or(DriverError::InvalidInput)?;
        match tag {
            TAG_HASHTREE => info.hashtree.push(parse_hashtree(payload)?),
            TAG_HASH => info.hash.push(parse_hash(payload)?),
            _ => {}
        }
        // Descriptors are 8-byte aligned.
        let advance = (16 + follows + 7) & !7;
        pos = payload_start + advance - 16;
    }
    Ok(info)
}

fn read_vec(device: &Arc<dyn LoopBacking>, offset: u64, len: usize) -> DriverResult<Vec<u8>> {
    let end = offset
        .checked_add(len as u64)
        .ok_or(DriverError::InvalidInput)?;
    if end > device.len() {
        return Err(DriverError::InvalidInput);
    }
    let mut buf = alloc::vec![0u8; len];
    device
        .read_at(offset, &mut buf)
        .map_err(|_| DriverError::Io)?;
    Ok(buf)
}

fn cstr(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end_matches('\0').into()
}

fn parse_hashtree(p: &[u8]) -> DriverResult<HashtreeDescriptor> {
    if p.len() < 104 {
        return Err(DriverError::InvalidInput);
    }
    let image_size = le64(p, 4)?;
    let tree_offset = le64(p, 12)?;
    let tree_size = le64(p, 20)?;
    let data_block_size = le32(p, 28)? as u64;
    let tree_block_size = le32(p, 32)? as u64;
    let hash_algorithm = cstr(&p[56..88]);
    let name_len = le32(p, 88)? as usize;
    let salt_len = le32(p, 92)? as usize;
    let digest_len = le32(p, 96)? as usize;
    let mut off = 104usize;
    let name = cstr(
        p.get(off..off + name_len)
            .ok_or(DriverError::InvalidInput)?,
    );
    off += name_len;
    let salt = p
        .get(off..off + salt_len)
        .ok_or(DriverError::InvalidInput)?
        .to_vec();
    off += salt_len;
    let root_digest = p
        .get(off..off + digest_len)
        .ok_or(DriverError::InvalidInput)?
        .to_vec();
    Ok(HashtreeDescriptor {
        partition_name: name,
        image_size,
        tree_offset,
        tree_size,
        data_block_size,
        tree_block_size,
        hash_algorithm,
        salt,
        root_digest,
    })
}

fn parse_hash(p: &[u8]) -> DriverResult<HashDescriptor> {
    if p.len() < 56 {
        return Err(DriverError::InvalidInput);
    }
    let image_size = le64(p, 0)?;
    let hash_algorithm = cstr(&p[8..40]);
    let name_len = le32(p, 40)? as usize;
    let salt_len = le32(p, 44)? as usize;
    let digest_len = le32(p, 48)? as usize;
    let mut off = 56usize;
    let name = cstr(
        p.get(off..off + name_len)
            .ok_or(DriverError::InvalidInput)?,
    );
    off += name_len;
    let salt = p
        .get(off..off + salt_len)
        .ok_or(DriverError::InvalidInput)?
        .to_vec();
    off += salt_len;
    let digest = p
        .get(off..off + digest_len)
        .ok_or(DriverError::InvalidInput)?
        .to_vec();
    Ok(HashDescriptor {
        partition_name: name,
        image_size,
        hash_algorithm,
        salt,
        digest,
    })
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/vbmeta.rs");

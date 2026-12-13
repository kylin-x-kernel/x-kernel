// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Linux device-mapper table-string parser.
//!
//! A table is a sequence of lines `start len target_type args…` (sectors). This
//! module parses the text into structured [`TableLine`]s and builds a
//! [`DmTable`] given a backing resolver. Keeping parsing separate from device
//! resolution makes it unit-testable without real block devices.
//!
//! Supported targets for bring-up: `linear`, `zero`, `verity`.

use alloc::{string::String, sync::Arc, vec::Vec};

use block::{DriverError, DriverResult};

use super::{
    DmTable, DmTarget,
    linear::{LinearTarget, ZeroTarget},
    verity::{VerityParams, VerityTarget},
};
use crate::loopdev::LoopBacking;

/// Sector size used by the table string (Linux dm tables are in 512-byte units).
const SECTOR: u64 = 512;

/// One parsed table line.
pub struct TableLine {
    /// Logical start, in sectors.
    pub start: u64,
    /// Length, in sectors.
    pub len: u64,
    /// The target specification.
    pub spec: TargetSpec,
}

/// A parsed target specification.
pub enum TargetSpec {
    /// `linear <device> <physical_offset_sectors>`.
    Linear {
        /// Backing device name/path.
        device: String,
        /// Physical start offset in sectors.
        offset: u64,
    },
    /// `zero`.
    Zero,
    /// `verity <version> <data_dev> <hash_dev> <data_bs> <hash_bs>
    ///  <num_data_blocks> <hash_start> <algo> <root_digest_hex> <salt_hex>`.
    Verity {
        /// Data device name/path.
        data_device: String,
        /// Hash-tree device name/path.
        hash_device: String,
        /// Data block size in bytes.
        data_block_size: u64,
        /// Hash block size in bytes.
        hash_block_size: u64,
        /// Number of data blocks.
        num_data_blocks: u64,
        /// Hash-tree start offset in bytes (the table's block number scaled by
        /// the hash block size).
        hash_start: u64,
        /// Root digest (decoded).
        root_digest: Vec<u8>,
        /// Salt (decoded, may be empty).
        salt: Vec<u8>,
    },
}

/// Parses a dm table string into lines.
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for a malformed line, unknown target,
/// or wrong argument count.
pub fn parse_table(text: &str) -> DriverResult<Vec<TableLine>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let start = next_u64(&mut it)?;
        let len = next_u64(&mut it)?;
        let kind = it.next().ok_or(DriverError::InvalidInput)?;
        let spec = match kind {
            "linear" => {
                let device = it.next().ok_or(DriverError::InvalidInput)?.into();
                let offset = next_u64(&mut it)?;
                TargetSpec::Linear { device, offset }
            }
            "zero" => TargetSpec::Zero,
            "verity" => parse_verity(&mut it)?,
            _ => return Err(DriverError::InvalidInput),
        };
        if it.next().is_some() {
            return Err(DriverError::InvalidInput);
        }
        out.push(TableLine { start, len, spec });
    }
    if out.is_empty() {
        return Err(DriverError::InvalidInput);
    }
    Ok(out)
}

fn next_u64(it: &mut dyn Iterator<Item = &str>) -> DriverResult<u64> {
    it.next()
        .ok_or(DriverError::InvalidInput)?
        .parse::<u64>()
        .map_err(|_| DriverError::InvalidInput)
}

fn parse_verity(it: &mut dyn Iterator<Item = &str>) -> DriverResult<TargetSpec> {
    let _version = next_u64(it)?;
    let data_device = it.next().ok_or(DriverError::InvalidInput)?.into();
    let hash_device = it.next().ok_or(DriverError::InvalidInput)?.into();
    let data_block_size = next_u64(it)?;
    let hash_block_size = next_u64(it)?;
    let num_data_blocks = next_u64(it)?;
    // Linux dm-verity expresses the hash-tree start in units of the hash block
    // size (a block number); libdm emits `tree_offset / hash_block_size`.
    let hash_start = next_u64(it)?
        .checked_mul(hash_block_size)
        .ok_or(DriverError::InvalidInput)?;
    let _algo = it.next().ok_or(DriverError::InvalidInput)?;
    let root_digest = decode_hex(it.next().ok_or(DriverError::InvalidInput)?)?;
    // Salt is optional; "-" means empty (Linux convention).
    let salt = match it.next() {
        None | Some("-") => Vec::new(),
        Some(s) => decode_hex(s)?,
    };
    // Optional parameters section: `[<#opt_params> <opt_params>]`. The count
    // (when present) is the number of following argument tokens, values
    // included. Bring-up reads without verifying, so corruption-mode /
    // zero-block flags are accepted but inert; FEC geometry is parsed and
    // skipped (verification is off).
    if let Some(count_tok) = it.next() {
        let count: usize = count_tok.parse().map_err(|_| DriverError::InvalidInput)?;
        let mut consumed = 0;
        while consumed < count {
            let tok = it.next().ok_or(DriverError::InvalidInput)?;
            consumed += 1;
            match tok {
                "ignore_zero_blocks"
                | "ignore_corruption"
                | "restart_on_corruption"
                | "panic_on_corruption"
                | "check_at_most_once"
                | "restart_on_error"
                | "panic_on_error"
                | "try_verify_in_tasklet" => {}
                "use_fec_from_device" | "root_hash_sig_key_desc" => {
                    let _ = it.next().ok_or(DriverError::InvalidInput)?;
                    consumed += 1;
                }
                "fec_blocks" | "fec_roots" | "fec_start" => {
                    let _ = next_u64(it)?;
                    consumed += 1;
                }
                _ => return Err(DriverError::InvalidInput),
            }
        }
    }
    Ok(TargetSpec::Verity {
        data_device,
        hash_device,
        data_block_size,
        hash_block_size,
        num_data_blocks,
        hash_start,
        root_digest,
        salt,
    })
}

/// Decodes a hex string into bytes.
///
/// # Errors
///
/// Returns [`DriverError::InvalidInput`] for odd length or non-hex digits.
pub fn decode_hex(s: &str) -> DriverResult<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err(DriverError::InvalidInput);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_val(c: u8) -> DriverResult<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(DriverError::InvalidInput),
    }
}

/// Builds a [`DmTable`] from parsed lines, resolving device names to backings.
///
/// `resolve` maps a device name/path to a byte backing. `verify` controls
/// dm-verity verification (bring-up: false).
///
/// # Errors
///
/// Propagates target-construction and table-contiguity errors, and
/// [`DriverError::InvalidInput`] when a device cannot be resolved.
pub fn build_table(
    lines: &[TableLine],
    resolve: &dyn Fn(&str) -> Option<Arc<dyn LoopBacking>>,
    verify: bool,
) -> DriverResult<DmTable> {
    let mut targets: Vec<(u64, Arc<dyn DmTarget>)> = Vec::new();
    let mut slaves: Vec<String> = Vec::new();
    let mut resolve = |name: &str| {
        let backing = resolve(name)?;
        if let Some(slave) = backing.block_device_name()
            && !slaves.contains(&slave)
        {
            slaves.push(slave);
        }
        Some(backing)
    };
    for line in lines {
        let len_bytes = line
            .len
            .checked_mul(SECTOR)
            .ok_or(DriverError::InvalidInput)?;
        let start_bytes = line
            .start
            .checked_mul(SECTOR)
            .ok_or(DriverError::InvalidInput)?;
        let target: Arc<dyn DmTarget> = match &line.spec {
            TargetSpec::Linear { device, offset } => {
                let backing = resolve(device).ok_or(DriverError::InvalidInput)?;
                let phys = offset
                    .checked_mul(SECTOR)
                    .ok_or(DriverError::InvalidInput)?;
                Arc::new(LinearTarget::new(backing, phys, len_bytes)?)
            }
            TargetSpec::Zero => Arc::new(ZeroTarget::new(len_bytes)?),
            TargetSpec::Verity {
                data_device,
                hash_device,
                data_block_size,
                hash_block_size,
                num_data_blocks,
                hash_start,
                root_digest,
                salt,
            } => {
                let data = resolve(data_device).ok_or(DriverError::InvalidInput)?;
                let hash = resolve(hash_device).ok_or(DriverError::InvalidInput)?;
                let params = VerityParams {
                    data_block_size: *data_block_size,
                    hash_block_size: *hash_block_size,
                    data_len: num_data_blocks
                        .checked_mul(*data_block_size)
                        .ok_or(DriverError::InvalidInput)?,
                    root_digest: root_digest.clone(),
                    salt: salt.clone(),
                    verify,
                };
                // The hash-tree backing is offset by hash_start; wrap it so the
                // target sees the tree from its root.
                let tree = OffsetBacking::new(hash, *hash_start);
                Arc::new(VerityTarget::new(data, Arc::new(tree), params)?)
            }
        };
        targets.push((start_bytes, target));
    }
    let mut table = DmTable::new(targets)?;
    table.set_slaves(slaves);
    Ok(table)
}

/// A byte backing shifted by a fixed offset (for the hash-tree region).
struct OffsetBacking {
    inner: Arc<dyn LoopBacking>,
    offset: u64,
}

impl OffsetBacking {
    fn new(inner: Arc<dyn LoopBacking>, offset: u64) -> Self {
        Self { inner, offset }
    }
}

impl LoopBacking for OffsetBacking {
    fn len(&self) -> u64 {
        self.inner.len().saturating_sub(self.offset)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> kerrno::KResult<()> {
        self.inner.read_at(self.offset + offset, buf)
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/table.rs");

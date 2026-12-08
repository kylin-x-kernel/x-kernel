// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! dm-verity target: a read-only data range integrity-checked against a Merkle
//! hash tree described by AVB `vbmeta`.
//!
//! Bring-up uses `veritymode=disabled`: the target reads data without verifying
//! but keeps the real parameter structure (root digest, salt, block sizes) so
//! verification can be enabled later without reshaping the map. When enabled,
//! each data block is checked against its leaf digest and the path to the root
//! is walked and compared to the trusted root digest (SHA-256, salted).
//!
//! Hash-tree layout follows Linux dm-verity: the root block sits at offset 0 of
//! the hash-tree backing, higher levels first, the leaf level (hashing data
//! blocks) last. Each hash block holds `hash_block_size / digest_size` digests.

use alloc::{sync::Arc, vec::Vec};

use block::{DriverError, DriverResult};
use sha2::{Digest, Sha256};

use super::DmTarget;
use crate::loopdev::LoopBacking;

/// SHA-256 digest length in bytes.
const DIGEST_SIZE: usize = 32;

/// Parameters parsed from an AVB hashtree descriptor (or dm table).
#[derive(Clone)]
pub struct VerityParams {
    /// Data block size in bytes (e.g. 4096).
    pub data_block_size: u64,
    /// Hash block size in bytes (e.g. 4096).
    pub hash_block_size: u64,
    /// Number of data bytes covered (the logical data length).
    pub data_len: u64,
    /// Trusted root digest.
    pub root_digest: Vec<u8>,
    /// Salt prepended to every hashed block (may be empty).
    pub salt: Vec<u8>,
    /// Whether to verify reads (`veritymode=disabled` → false).
    pub verify: bool,
}

impl VerityParams {
    /// Digests stored per hash block.
    fn hashes_per_block(&self) -> u64 {
        self.hash_block_size / DIGEST_SIZE as u64
    }

    /// Number of data blocks (rounded up).
    fn num_data_blocks(&self) -> u64 {
        self.data_len.div_ceil(self.data_block_size)
    }

    /// Block counts per hash level, leaf (level 0) first, root last.
    ///
    /// Level 0 hashes the data blocks; each higher level hashes the blocks of
    /// the level below, until a single root block remains.
    fn level_blocks(&self) -> Vec<u64> {
        let mut levels = Vec::new();
        let mut count = self.num_data_blocks().div_ceil(self.hashes_per_block());
        if count == 0 {
            count = 1;
        }
        levels.push(count);
        while count > 1 {
            count = count.div_ceil(self.hashes_per_block());
            levels.push(count);
        }
        levels
    }

    /// Byte offset (within the hash-tree backing) of block `index` at `level`.
    ///
    /// Levels above `level` (closer to the root) are stored first.
    fn hash_block_offset(&self, levels: &[u64], level: usize, index: u64) -> u64 {
        let above: u64 = levels[level + 1..].iter().sum();
        (above + index) * self.hash_block_size
    }
}

/// dm-verity over a data backing and a hash-tree backing.
pub struct VerityTarget {
    data: Arc<dyn LoopBacking>,
    hash_tree: Arc<dyn LoopBacking>,
    params: VerityParams,
}

impl VerityTarget {
    /// Builds a verity target.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError::InvalidInput`] for zero block sizes, a digest
    /// length other than SHA-256, or a data range exceeding the data backing.
    pub fn new(
        data: Arc<dyn LoopBacking>,
        hash_tree: Arc<dyn LoopBacking>,
        params: VerityParams,
    ) -> DriverResult<Self> {
        if params.data_block_size == 0
            || params.hash_block_size == 0
            || params.data_len == 0
            || params.root_digest.len() != DIGEST_SIZE
            || params.data_len > data.len()
            || !params.hash_block_size.is_multiple_of(DIGEST_SIZE as u64)
        {
            return Err(DriverError::InvalidInput);
        }
        Ok(Self {
            data,
            hash_tree,
            params,
        })
    }

    /// Hashes `salt || block` with SHA-256.
    fn hash_block(&self, block: &[u8]) -> [u8; DIGEST_SIZE] {
        let mut hasher = Sha256::new();
        hasher.update(&self.params.salt);
        hasher.update(block);
        let out = hasher.finalize();
        let mut digest = [0u8; DIGEST_SIZE];
        digest.copy_from_slice(&out);
        digest
    }

    /// Reads one hash block from the tree into a buffer.
    fn read_hash_block(&self, offset: u64, buf: &mut [u8]) -> DriverResult<()> {
        self.hash_tree
            .read_at(offset, buf)
            .map_err(|_| DriverError::Io)
    }

    /// Verifies data block `index` against the hash tree, walking to the root.
    fn verify_data_block(&self, index: u64, data_block: &[u8]) -> DriverResult<()> {
        let levels = self.params.level_blocks();
        let mut digest = self.hash_block(data_block);
        let mut block_index = index;
        // Walk from the leaf level (0) up to the root.
        for level in 0..levels.len() {
            let hashes_per_block = self.params.hashes_per_block();
            let hash_block_index = block_index / hashes_per_block;
            let slot = (block_index % hashes_per_block) as usize;
            let offset = self
                .params
                .hash_block_offset(&levels, level, hash_block_index);
            let mut hash_block = alloc::vec![0u8; self.params.hash_block_size as usize];
            self.read_hash_block(offset, &mut hash_block)?;
            let stored = &hash_block[slot * DIGEST_SIZE..(slot + 1) * DIGEST_SIZE];
            if stored != digest {
                return Err(DriverError::Io);
            }
            // The next level verifies this hash block itself.
            digest = self.hash_block(&hash_block);
            block_index = hash_block_index;
        }
        // `digest` is now the root hash; compare to the trusted root.
        if digest[..] != self.params.root_digest[..] {
            return Err(DriverError::Io);
        }
        Ok(())
    }
}

impl DmTarget for VerityTarget {
    fn len_bytes(&self) -> u64 {
        self.params.data_len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> DriverResult<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(DriverError::InvalidInput)?;
        if end > self.params.data_len {
            return Err(DriverError::InvalidInput);
        }
        self.data
            .read_at(offset, buf)
            .map_err(|_| DriverError::Io)?;
        if !self.params.verify {
            return Ok(());
        }
        // Verify every data block touched by this read.
        let dbs = self.params.data_block_size;
        let first = offset / dbs;
        let last = (end - 1) / dbs;
        let mut block = alloc::vec![0u8; dbs as usize];
        for index in first..=last {
            let start = index * dbs;
            let n = (self.params.data_len - start).min(dbs) as usize;
            self.data
                .read_at(start, &mut block[..n])
                .map_err(|_| DriverError::Io)?;
            // Zero-pad a partial trailing block before hashing (Linux pads).
            if n < block.len() {
                block[n..].fill(0);
            }
            self.verify_data_block(index, &block)?;
        }
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "verity"
    }
}

unittest::path_mod_test!(tests, "../../ut-tests/dm/verity.rs");

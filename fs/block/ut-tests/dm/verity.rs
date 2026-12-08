// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! dm-verity tests: a constructed single-level hash tree, verified and tampered.

use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use sha2::{Digest, Sha256};
use unittest::{assert, assert_eq, def_test};

use super::{VerityParams, VerityTarget};
use crate::{dm::DmTarget, loopdev::LoopBacking};

struct MemBacking(Vec<u8>);

impl LoopBacking for MemBacking {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let start = usize::try_from(offset).map_err(|_| KError::InvalidInput)?;
        let end = start.checked_add(buf.len()).ok_or(KError::InvalidInput)?;
        buf.copy_from_slice(self.0.get(start..end).ok_or(KError::InvalidInput)?);
        Ok(())
    }
}

fn hash(salt: &[u8], block: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(block);
    h.finalize().to_vec()
}

/// Builds a 2-data-block image with a single root hash block.
fn fixture() -> (Arc<MemBacking>, Arc<MemBacking>, VerityParams) {
    let dbs = 512u64;
    let hbs = 512u64;
    let salt: Vec<u8> = vec![1, 2, 3, 4];
    let block0: Vec<u8> = (0..512).map(|i| i as u8).collect();
    let block1: Vec<u8> = (0..512).map(|i| (i + 7) as u8).collect();
    let mut data = block0.clone();
    data.extend_from_slice(&block1);

    // One hash block: slot0 = H(block0), slot1 = H(block1), rest zero.
    let mut tree = vec![0u8; hbs as usize];
    let d0 = hash(&salt, &block0);
    let d1 = hash(&salt, &block1);
    tree[0..32].copy_from_slice(&d0);
    tree[32..64].copy_from_slice(&d1);
    let root = hash(&salt, &tree);

    let params = VerityParams {
        data_block_size: dbs,
        hash_block_size: hbs,
        data_len: 1024,
        root_digest: root,
        salt,
        verify: true,
    };
    (
        Arc::new(MemBacking(data)),
        Arc::new(MemBacking(tree)),
        params,
    )
}

#[def_test]
fn verified_read_passes() {
    let (data, tree, params) = fixture();
    let t = VerityTarget::new(data, tree, params).unwrap();
    let mut buf = [0u8; 512];
    t.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0);
    t.read_at(512, &mut buf).unwrap();
    assert_eq!(buf[0], 7);
}

#[def_test]
fn tampered_data_fails_verification() {
    let (data, tree, mut params) = fixture();
    // Corrupt the first data byte.
    let mut bad = data.0.clone();
    bad[0] ^= 0xff;
    let bad = Arc::new(MemBacking(bad));
    params.verify = true;
    let t = VerityTarget::new(bad, tree, params).unwrap();
    let mut buf = [0u8; 512];
    assert!(t.read_at(0, &mut buf).is_err());
}

#[def_test]
fn disabled_mode_reads_without_verify() {
    let (data, tree, mut params) = fixture();
    params.verify = false;
    // Wrong root digest must not matter when verification is disabled.
    params.root_digest = vec![0u8; 32];
    let t = VerityTarget::new(data, tree, params).unwrap();
    let mut buf = [0u8; 512];
    t.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0);
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! AVB vbmeta parser tests with a constructed hashtree descriptor.

use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::parse_vbmeta;
use crate::loopdev::LoopBacking;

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

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Builds a vbmeta image with one hashtree descriptor for `system`.
fn fixture() -> Vec<u8> {
    // Hashtree descriptor payload: 104 fixed + name(6) + salt(0) + digest(32),
    // padded to 8 bytes -> 144.
    let mut payload = vec![0u8; 144];
    put64(&mut payload, 4, 4096); // image_size
    put64(&mut payload, 12, 4096); // tree_offset
    put64(&mut payload, 20, 4096); // tree_size
    put32(&mut payload, 28, 4096); // data_block_size
    put32(&mut payload, 32, 4096); // tree_block_size
    payload[56..62].copy_from_slice(b"sha256");
    put32(&mut payload, 88, 6); // name_len
    put32(&mut payload, 92, 0); // salt_len
    put32(&mut payload, 96, 32); // digest_len
    payload[104..110].copy_from_slice(b"system");
    for b in &mut payload[110..142] {
        *b = 0xab;
    }

    // Descriptor: tag(8) + follows(8) + payload.
    let mut desc = vec![0u8; 16 + payload.len()];
    put64(&mut desc, 0, 4); // TAG_HASHTREE
    put64(&mut desc, 8, payload.len() as u64);
    desc[16..].copy_from_slice(&payload);

    let aux_size = desc.len();
    let mut img = vec![0u8; 256 + aux_size];
    img[0..4].copy_from_slice(b"AVB0");
    put64(&mut img, 12, 0); // auth_size
    put64(&mut img, 20, aux_size as u64);
    put64(&mut img, 120, 0); // descriptors_offset
    put64(&mut img, 128, aux_size as u64); // descriptors_size
    put64(&mut img, 136, 5); // rollback_index
    img[256..].copy_from_slice(&desc);
    img
}

#[def_test]
fn parses_hashtree_descriptor() {
    let img = Arc::new(MemBacking(fixture()));
    let info = parse_vbmeta(&(img as Arc<dyn LoopBacking>)).unwrap();
    assert_eq!(info.rollback_index, 5);
    assert_eq!(info.hashtree.len(), 1);
    let h = &info.hashtree[0];
    assert_eq!(h.partition_name, "system");
    assert_eq!(h.image_size, 4096);
    assert_eq!(h.tree_offset, 4096);
    assert_eq!(h.data_block_size, 4096);
    assert_eq!(h.hash_algorithm, "sha256");
    assert_eq!(h.root_digest.len(), 32);
    assert!(h.root_digest.iter().all(|&b| b == 0xab));
}

#[def_test]
fn rejects_bad_magic() {
    let mut img = fixture();
    img[0] = b'X';
    let img = Arc::new(MemBacking(img));
    assert!(parse_vbmeta(&(img as Arc<dyn LoopBacking>)).is_err());
}

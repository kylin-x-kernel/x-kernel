// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! dm table-string parser tests.

use alloc::vec;
use alloc::{sync::Arc, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{TargetSpec, build_table, decode_hex, parse_table};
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

#[def_test]
fn parse_linear_and_zero() {
    let lines = parse_table("0 8 linear super 0\n8 8 zero\n").unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].start, 0);
    assert_eq!(lines[0].len, 8);
    assert!(matches!(
        lines[0].spec,
        TargetSpec::Linear { offset: 0, .. }
    ));
    assert!(matches!(lines[1].spec, TargetSpec::Zero));
}

#[def_test]
fn parse_rejects_unknown_target() {
    assert!(parse_table("0 8 bogus x 0\n").is_err());
    assert!(parse_table("").is_err());
    assert!(parse_table("0 8 linear super\n").is_err());
}

#[def_test]
fn decode_hex_roundtrip() {
    assert_eq!(decode_hex("00ff10").unwrap(), vec![0x00, 0xff, 0x10]);
    assert!(decode_hex("0").is_err());
    assert!(decode_hex("zz").is_err());
}

#[def_test]
fn build_linear_table_reads() {
    let backing = Arc::new(MemBacking((0..1024).map(|i| i as u8).collect()));
    let resolve = move |name: &str| -> Option<Arc<dyn LoopBacking>> {
        if name == "super" {
            Some(backing.clone())
        } else {
            None
        }
    };
    let lines = parse_table("0 2 linear super 0\n").unwrap();
    let table = build_table(&lines, &resolve, false).unwrap();
    assert_eq!(table.len_bytes(), 1024);
    let mut buf = [0u8; 16];
    table.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0);
    assert_eq!(buf[15], 15);
}

#[def_test]
fn parse_verity_scales_hash_start_and_accepts_opt_params() {
    // libdm emits `<#opt_params> <opt_params>` after the salt, and expresses
    // hash_start in hash-block-size units (here 2 blocks * 4096 = 8192 bytes).
    let root = "0505ad2fd533d622c426dac62c1b43ef7bc8b35028d446f6c0495952e69c40e7";
    let salt = "c7f35ffc1be29773a09f75fb77a835ff8cdac56d35393939cdef2a9dd14bcf76";
    let text = alloc::format!(
        "0 16 verity 1 data hash 4096 4096 2 2 sha256 {root} {salt} \
         10 use_fec_from_device data fec_roots 2 fec_blocks 17 fec_start 17 \
         ignore_corruption ignore_zero_blocks\n"
    );
    let lines = parse_table(&text).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(matches!(
        &lines[0].spec,
        TargetSpec::Verity {
            hash_start: 8192,
            num_data_blocks: 2,
            data_block_size: 4096,
            ..
        }
    ));
}

#[def_test]
fn build_verity_table_reads_data_without_verify() {
    let backing = Arc::new(MemBacking((0..16384).map(|i| (i % 251) as u8).collect()));
    let resolve = move |name: &str| -> Option<Arc<dyn LoopBacking>> {
        if name == "data" || name == "hash" {
            Some(backing.clone())
        } else {
            None
        }
    };
    let root = "00".repeat(32);
    let salt = "11".repeat(32);
    let text = alloc::format!(
        "0 16 verity 1 data hash 4096 4096 2 2 sha256 {root} {salt} 1 ignore_zero_blocks\n"
    );
    let lines = parse_table(&text).unwrap();
    let table = build_table(&lines, &resolve, false).unwrap();
    assert_eq!(table.len_bytes(), 8192);
    let mut buf = [0u8; 16];
    table.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0);
    assert_eq!(buf[15], 15);
}

#[def_test]
fn parse_verity_rejects_wrong_opt_count() {
    let root = "00".repeat(32);
    // Claims 3 optional tokens but only supplies 2.
    let text = alloc::format!(
        "0 16 verity 1 data hash 4096 4096 2 2 sha256 {root} - 3 ignore_corruption ignore_zero_blocks\n"
    );
    assert!(parse_table(&text).is_err());
}

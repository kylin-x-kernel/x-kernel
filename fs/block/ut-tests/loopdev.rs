// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read-only extent-loop adapter tests.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{LoopBacking, add_extent_loop};

struct MemBacking(Vec<u8>);

impl LoopBacking for MemBacking {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let start = usize::try_from(offset).map_err(|_| KError::InvalidInput)?;
        let end = start.checked_add(buf.len()).ok_or(KError::InvalidInput)?;
        let src = self.0.get(start..end).ok_or(KError::InvalidInput)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[def_test]
fn reads_map_backing_bytes() {
    let data = pattern(1024);
    let dev = add_extent_loop("erofs-test-read".into(), Arc::new(MemBacking(data.clone())))
        .expect("loop device must publish");
    let mut buf = [0u8; 512];
    dev.read_block(0, &mut buf).expect("block 0 read");
    assert_eq!(&buf[..], &data[..512]);
    dev.read_block(1, &mut buf).expect("block 1 read");
    assert_eq!(&buf[..], &data[512..1024]);
}

#[def_test]
fn tail_past_backing_length_reads_zero() {
    let data = pattern(600);
    let dev = add_extent_loop("erofs-test-tail".into(), Arc::new(MemBacking(data.clone())))
        .expect("loop device must publish");
    let mut buf = [0u8; 512];
    dev.read_block(1, &mut buf).expect("partial block read");
    assert_eq!(&buf[..88], &data[512..600]);
    assert!(buf[88..].iter().all(|&b| b == 0));
}

#[def_test]
fn writes_are_rejected() {
    let dev = add_extent_loop("erofs-test-write".into(), Arc::new(MemBacking(pattern(512))))
        .expect("loop device must publish");
    let buf = [0u8; 512];
    assert!(dev.write_block(0, &buf).is_err());
}

#[def_test]
fn empty_backing_is_rejected() {
    assert!(add_extent_loop("erofs-test-empty".into(), Arc::new(MemBacking(vec![]))).is_err());
}

#[def_test]
fn capacity_rounds_up_to_sector() {
    let dev = add_extent_loop("erofs-test-cap".into(), Arc::new(MemBacking(pattern(600))))
        .expect("loop device must publish");
    assert_eq!(dev.size(), 1024);
}
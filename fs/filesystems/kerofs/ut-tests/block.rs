// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! EROFS byte-device → block-device bridge tests.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use unittest::{assert, assert_eq, def_test};

use crate::dev::{ExtentDevice, MemDevice};
use crate::block::to_block_device;

#[def_test]
fn extent_window_reads_through_block_device() {
    // Backing disk: 2048 bytes of pattern; logical window [512, 1536).
    let disk = MemDevice::new((0..2048).map(|i| (i % 251) as u8).collect());
    let window = ExtentDevice::slice(disk.clone(), 512, 1024);
    let dev = to_block_device("erofs-bridge-window".into(), window)
        .expect("bridge must publish");
    let mut buf = [0u8; 512];
    dev.read_block(0, &mut buf).expect("read logical block 0");
    // Logical 0 maps to physical 512.
    let expect: Vec<u8> = (512..1024).map(|i| (i % 251) as u8).collect();
    assert_eq!(&buf[..], &expect[..]);
    assert_eq!(dev.size(), 1024);
}

#[def_test]
fn zero_extent_reads_zero() {
    let disk = MemDevice::new(vec![0xff; 4096]);
    // TARGET_ZERO extent: logical [0,512) reads zeroes.
    let zero = ExtentDevice::new(disk, vec![(0, 512, None)]);
    let dev = to_block_device("erofs-bridge-zero".into(), zero).expect("publish");
    let mut buf = [0u8; 512];
    dev.read_block(0, &mut buf).expect("read zero extent");
    assert!(buf.iter().all(|&b| b == 0));
}

#[def_test]
fn mem_device_payload_reads() {
    let payload = MemDevice::new((0..1024).map(|i| (i % 251) as u8).collect());
    let dev = to_block_device("erofs-bridge-mem".into(), payload).expect("publish");
    let mut buf = [0u8; 512];
    dev.read_block(1, &mut buf).expect("read block 1");
    let expect: Vec<u8> = (512..1024).map(|i| (i % 251) as u8).collect();
    assert_eq!(&buf[..], &expect[..]);
}

#[def_test]
fn empty_device_is_rejected() {
    let empty = MemDevice::new(vec![]);
    assert!(to_block_device("erofs-bridge-empty".into(), empty).is_err());
}

#[def_test]
fn arc_device_handle_is_shareable() {
    let payload = MemDevice::new(vec![7u8; 512]);
    let dev = to_block_device("erofs-bridge-share".into(), payload.clone()).expect("publish");
    let mut a = [0u8; 512];
    let mut b = [0u8; 512];
    dev.read_block(0, &mut a).expect("read a");
    dev.read_block(0, &mut b).expect("read b");
    assert_eq!(a, b);
    let _ = Arc::strong_count(&payload);
}
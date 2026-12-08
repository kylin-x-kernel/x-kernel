// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `process_vm_readv`/`process_vm_writev` pure-logic tests.
//!
//! These exercise the iovec validation, the segment cursor and the scatter-gather
//! copy without a current thread or a second address space: the "remote" and
//! "local" sides are modelled by kernel buffers whose addresses are offsets.

use alloc::vec;
use alloc::vec::Vec;

use unittest::{assert, assert_eq, def_test};

use super::*;

fn iov(base: usize, len: usize) -> IoVec {
    IoVec {
        iov_base: base as *mut u8,
        iov_len: len as isize,
    }
}

#[def_test]
fn validate_accepts_and_sums() {
    let iovs = [iov(0, 10), iov(10, 0), iov(20, 5)];
    assert_eq!(validate_iovs(&iovs).unwrap(), 15);
    assert_eq!(validate_iovs(&[]).unwrap(), 0);
}

#[def_test]
fn validate_rejects_negative_length() {
    let iovs = [IoVec {
        iov_base: core::ptr::null_mut(),
        iov_len: -1,
    }];
    assert_eq!(validate_iovs(&iovs), Err(KError::InvalidInput));
}

#[def_test]
fn validate_rejects_total_overflow() {
    let iovs = [iov(0, isize::MAX as usize), iov(0, isize::MAX as usize)];
    assert_eq!(validate_iovs(&iovs), Err(KError::InvalidInput));
}

#[def_test]
fn cursor_skips_empty_segments() {
    let iovs = [iov(0, 0), iov(100, 4), iov(200, 0), iov(300, 2)];
    let mut cursor = IovCursor::new(&iovs);
    let (base, avail) = cursor.peek().unwrap();
    assert_eq!(base as usize, 100);
    assert_eq!(avail, 4);
    cursor.advance(4);
    let (base, avail) = cursor.peek().unwrap();
    assert_eq!(base as usize, 300);
    assert_eq!(avail, 2);
    cursor.advance(2);
    assert!(cursor.peek().is_none());
}

#[def_test]
fn copy_truncates_to_min_total_and_scatters() {
    let src_data: Vec<u8> = (0..64).map(|i| i as u8).collect();
    let mut dst_data = [0u8; 64];
    // Source offers 40 bytes; destination only accepts 30 (with a hole).
    let src_iovs = [iov(0, 20), iov(20, 20)];
    let dst_iovs = [iov(0, 10), iov(10, 10), iov(30, 10)];
    let copied = copy_iovecs(
        30,
        &src_iovs,
        &dst_iovs,
        |addr, buf| {
            buf.copy_from_slice(&src_data[addr..addr + buf.len()]);
            Ok(())
        },
        |addr, buf| {
            dst_data[addr..addr + buf.len()].copy_from_slice(buf);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(copied, 30);
    assert_eq!(&dst_data[0..10], &src_data[0..10]);
    assert_eq!(&dst_data[10..20], &src_data[10..20]);
    assert_eq!(&dst_data[30..40], &src_data[20..30]);
    // The hole and the tail beyond the transferred prefix stay zero.
    assert!(dst_data[20..30].iter().all(|&b| b == 0));
    assert!(dst_data[40..].iter().all(|&b| b == 0));
}

#[def_test]
fn copy_spans_multiple_chunks_within_one_segment() {
    // Larger than CHUNK so a single segment pair needs several bounce rounds.
    let n = CHUNK * 3 + 17;
    let src_data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
    let mut dst_data = vec![0u8; n];
    let iovs = [iov(0, n)];
    let copied = copy_iovecs(
        n,
        &iovs,
        &iovs,
        |addr, buf| {
            buf.copy_from_slice(&src_data[addr..addr + buf.len()]);
            Ok(())
        },
        |addr, buf| {
            dst_data[addr..addr + buf.len()].copy_from_slice(buf);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(copied, n);
    assert_eq!(dst_data, src_data);
}

#[def_test]
fn copy_stops_when_source_exhausts() {
    let src_data = [7u8; 8];
    let mut dst_data = [0u8; 32];
    let src_iovs = [iov(0, 8)];
    let dst_iovs = [iov(0, 32)];
    let copied = copy_iovecs(
        32,
        &src_iovs,
        &dst_iovs,
        |addr, buf| {
            buf.copy_from_slice(&src_data[addr..addr + buf.len()]);
            Ok(())
        },
        |addr, buf| {
            dst_data[addr..addr + buf.len()].copy_from_slice(buf);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(copied, 8);
    assert!(dst_data[..8].iter().all(|&b| b == 7));
    assert!(dst_data[8..].iter().all(|&b| b == 0));
}
// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! LZ4 block and DEFLATE decoder tests.

use alloc::vec::Vec;

use unittest::{assert, assert_eq, def_test};

use crate::{compress::decompress_into, inflate::inflate};

#[def_test]
fn lz4_literals_only() {
    let mut out = Vec::new();
    decompress_into(b"\x50hello", &mut out, 5).unwrap();
    assert_eq!(out, b"hello");
}

#[def_test]
fn lz4_overlapping_match() {
    let src = [0x24, b'a', b'b', 2, 0, 0x10, b'!'];
    let mut out = Vec::new();
    decompress_into(&src, &mut out, 11).unwrap();
    assert_eq!(out, b"ababababab!");
}

#[def_test]
fn lz4_stops_at_requested_length() {
    let src = [0x24, b'a', b'b', 2, 0, 0x10, b'!'];
    let mut out = Vec::new();
    decompress_into(&src, &mut out, 5).unwrap();
    assert_eq!(out, b"ababa");
}

#[def_test]
fn lz4_rejects_bad_offset() {
    let src = [0x14, b'a', 9, 0, 0x00];
    assert!(decompress_into(&src, &mut Vec::new(), 10).is_err());
}

#[def_test]
fn lz4_rejects_truncated() {
    assert!(decompress_into(&[], &mut Vec::new(), 5).is_err());
    assert!(decompress_into(&[0x50, b'h'], &mut Vec::new(), 5).is_err());
}

#[def_test]
fn inflate_stored_block() {
    let src = [0x01, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
    assert_eq!(inflate(&src, 0).unwrap(), b"hello");
}

#[def_test]
fn inflate_fixed_huffman_back_reference() {
    // Raw deflate of b"abcabcabcabc" (zlib wbits=-15, level 9).
    let src = [0x4b, 0x4c, 0x4a, 0x4e, 0x84, 0x21, 0x00];
    assert_eq!(inflate(&src, 0).unwrap(), b"abcabcabcabc");
}

#[def_test]
fn inflate_rejects_truncated() {
    assert!(inflate(&[0x4b, 0x4c], 0).is_err());
}

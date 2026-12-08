// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Initramfs unpack tests: cpio newc parsing, LZ4 block decode, rootfs unpack.

use alloc::{string::String, vec::Vec};

use kvfs::{Mount, SuperBlockFlags};
use unittest::{assert, assert_eq, def_test};

use crate::initramfs::{align4, hex32, lz4_block, lz4_legacy_frame, unpack};

#[def_test]
fn hex32_parses_ascii_fields() {
    let mut header = [0u8; 110];
    header[54..62].copy_from_slice(b"0000000a");
    assert_eq!(hex32(&header, 54), Ok(10));
    header[94..102].copy_from_slice(b"000000FF");
    assert_eq!(hex32(&header, 94), Ok(255));
    header[14..22].copy_from_slice(b"0000zzzz");
    assert!(hex32(&header, 14).is_err());
}

#[def_test]
fn align4_rounds_up() {
    assert_eq!(align4(0), 0);
    assert_eq!(align4(1), 4);
    assert_eq!(align4(4), 4);
    assert_eq!(align4(110), 112);
}

#[def_test]
fn lz4_block_literals_and_match() {
    // Literal-only sequence: token 0x20 (2 literals), then "hi".
    let mut out = Vec::new();
    assert!(lz4_block(&[0x20, b'h', b'i'], &mut out).is_ok());
    assert_eq!(out, b"hi");
    // Match: token 0x11 (1 literal, match len 5), literal 'a', offset 1.
    // Produces "aaaaaa" (1 literal + 5 copied from offset 1).
    let mut out = Vec::new();
    assert!(lz4_block(&[0x11, b'a', 0x01, 0x00], &mut out).is_ok());
    assert_eq!(out, b"aaaaaa");
}

#[def_test]
fn lz4_block_rejects_zero_offset() {
    let mut out = Vec::new();
    assert!(lz4_block(&[0x11, b'a', 0x00, 0x00], &mut out).is_err());
}

/// Builds one cpio newc entry (header + padded name + padded data).
fn cpio_entry(mode: u32, name: &str, data: &[u8]) -> Vec<u8> {
    let mut header = String::from("070701");
    for field in [
        1u32,                    // ino
        mode,                    // mode
        0,                       // uid
        0,                       // gid
        1,                       // nlink
        0,                       // mtime
        data.len() as u32,       // filesize
        0,                       // devmajor
        0,                       // devminor
        0,                       // rdevmajor
        0,                       // rdevminor
        (name.len() + 1) as u32, // namesize (incl NUL)
        0,                       // check
    ] {
        header.push_str(&alloc::format!("{field:08x}"));
    }
    let mut out = header.into_bytes();
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

#[def_test]
fn unpack_creates_dirs_files_and_symlinks() {
    let rootfs = memfs::ramfs::new_rootfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&rootfs).root_path();

    let mut archive = Vec::new();
    archive.extend(cpio_entry(0o040755, "d", b""));
    archive.extend(cpio_entry(0o100644, "d/f", b"hi"));
    archive.extend(cpio_entry(0o120777, "d/link", b"f"));
    archive.extend(cpio_entry(0, "TRAILER!!!", b""));

    assert!(unpack(&root, &archive).is_ok());

    let cred = kcred::initial_cred();
    let file = kvfs::Filename::new("d/f")
        .open_with_flags_at(
            &root,
            &root,
            linux_raw_sys::general::O_RDONLY,
            kvfs::NodePermission::empty(),
            kvfs::NodePermission::empty(),
            cred,
        )
        .unwrap();
    let mut buf = [0u8; 8];
    let n = file.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"hi");
}

#[def_test]
fn unpack_rejects_bad_magic() {
    let rootfs = memfs::ramfs::new_rootfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&rootfs).root_path();
    let bad = [0xFFu8; 110];
    assert!(unpack(&root, &bad).is_err());
}

#[def_test]
fn lz4_legacy_concatenated_frames() {
    // Two concatenated legacy frames, each one literal-only block.
    let mut img = Vec::new();
    for pair in [b"AB", b"CD"] {
        img.extend_from_slice(&[0x02, 0x21, 0x4c, 0x18]);
        let block = [0x20, pair[0], pair[1]];
        img.extend_from_slice(&(block.len() as u32).to_le_bytes());
        img.extend_from_slice(&block);
    }
    let out = lz4_legacy_frame(&img).unwrap();
    assert_eq!(out, b"ABCD");
}

#[def_test]
fn unpack_concatenated_cpio_with_padding() {
    let rootfs = memfs::ramfs::new_rootfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&rootfs).root_path();
    let mut archive = Vec::new();
    archive.extend(cpio_entry(0o040755, "a", b""));
    archive.extend(cpio_entry(0, "TRAILER!!!", b""));
    // zero padding between concatenated archives
    archive.extend_from_slice(&[0u8; 20]);
    archive.extend(cpio_entry(0o100644, "b", b"x"));
    archive.extend(cpio_entry(0, "TRAILER!!!", b""));
    assert!(unpack(&root, &archive).is_ok());
    let cred = kcred::initial_cred();
    let file = kvfs::Filename::new("b")
        .open_with_flags_at(
            &root,
            &root,
            linux_raw_sys::general::O_RDONLY,
            kvfs::NodePermission::empty(),
            kvfs::NodePermission::empty(),
            cred,
        )
        .unwrap();
    let mut buf = [0u8; 4];
    let n = file.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"x");
}

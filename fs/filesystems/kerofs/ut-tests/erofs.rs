// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! EROFS core tests over constructed in-memory images: superblock, inode,
//! directory, flat-plain/flat-inline reads, symlinks and LZ4-compressed reads.

use alloc::{vec, vec::Vec};

use unittest::{assert, assert_eq, def_test};

use crate::{
    dev::{Device, MemDevice},
    inode::{LAYOUT_COMPRESSED_FULL, LAYOUT_FLAT_INLINE, LAYOUT_FLAT_PLAIN},
    superblock::Erofs,
};

const MAGIC: u32 = 0xe0f5_e1e2;
const BS: usize = 4096;

fn put(img: &mut [u8], at: usize, b: &[u8]) {
    img[at..at + b.len()].copy_from_slice(b);
}

/// Writes a compact (32-byte) inode at `meta_base + nid * 32`.
fn inode(img: &mut [u8], nid: usize, mode: u16, size: u32, layout: u8, raw: u32, nlink: u16) {
    let at = BS + nid * 32;
    let format = (layout as u16) << 1; // compact form
    put(img, at, &format.to_le_bytes());
    put(img, at + 2, &0u16.to_le_bytes()); // xattr_icount = 0
    put(img, at + 4, &mode.to_le_bytes());
    put(img, at + 6, &nlink.to_le_bytes());
    put(img, at + 8, &size.to_le_bytes());
    put(img, at + 16, &raw.to_le_bytes());
}

fn superblock(img: &mut [u8], meta_blkaddr: u32, root_nid: u16) {
    put(img, 1024, &MAGIC.to_le_bytes());
    img[1024 + 12] = 12; // blkbits
    put(img, 1024 + 14, &root_nid.to_le_bytes());
    put(img, 1024 + 40, &meta_blkaddr.to_le_bytes());
}

/// Writes one dirent record and returns nothing; names are placed separately.
fn dirent(img: &mut [u8], blk: usize, i: usize, nid: u64, name_off: u16, ft: u8) {
    let at = blk + i * 12;
    put(img, at, &nid.to_le_bytes());
    put(img, at + 8, &name_off.to_le_bytes());
    img[at + 10] = ft;
}

/// root (nid0) -> hello (nid1, flat), link (nid2, symlink), inline (nid3).
fn basic_image() -> Device {
    let mut img = vec![0u8; 6 * BS];
    superblock(&mut img, 1, 0);
    inode(&mut img, 0, 0o040755, BS as u32, LAYOUT_FLAT_PLAIN, 2, 2);
    inode(&mut img, 1, 0o100644, 5, LAYOUT_FLAT_PLAIN, 3, 1);
    inode(&mut img, 2, 0o120777, 5, LAYOUT_FLAT_PLAIN, 4, 1);
    inode(&mut img, 3, 0o100644, 3, LAYOUT_FLAT_INLINE, 0, 1);
    // inline tail just after nid3's 32-byte body
    put(&mut img, BS + 3 * 32 + 32, b"abc");

    // directory data at block 2
    let dir = 2 * BS;
    dirent(&mut img, dir, 0, 0, 60, 2); // .
    dirent(&mut img, dir, 1, 0, 62, 2); // ..
    dirent(&mut img, dir, 2, 1, 65, 1); // hello
    dirent(&mut img, dir, 3, 2, 71, 7); // link
    dirent(&mut img, dir, 4, 3, 76, 1); // inline
    put(&mut img, dir + 60, b".\0");
    put(&mut img, dir + 62, b"..\0");
    put(&mut img, dir + 65, b"hello\0");
    put(&mut img, dir + 71, b"link\0");
    put(&mut img, dir + 76, b"inline\0");

    put(&mut img, 3 * BS, b"hello"); // file data
    put(&mut img, 4 * BS, b"hello"); // symlink target
    MemDevice::new(img)
}

/// root (nid0) -> comp (nid1, LZ4 full-index compressed "ababababab!").
fn compressed_image() -> Device {
    let mut img = vec![0u8; 4 * BS];
    superblock(&mut img, 1, 0);
    inode(&mut img, 0, 0o040755, BS as u32, LAYOUT_FLAT_PLAIN, 3, 2);
    inode(&mut img, 1, 0o100644, 11, LAYOUT_COMPRESSED_FULL, 0, 1);

    // compression map header just after nid1 body (4096 + 32 + 32 = 4160)
    let map = BS + 32 + 32;
    // advise=0, algorithms=0 (LZ4), clusterbits=0
    put(&mut img, map + 6, &[0u8]);
    put(&mut img, map + 7, &[0u8]);
    // full index: 8 reserved bytes, then one 8-byte lcluster (HEAD1, ofs 0, pblk 2)
    let entry = map + 16;
    put(&mut img, entry, &1u16.to_le_bytes()); // kind = HEAD1
    put(&mut img, entry + 2, &0u16.to_le_bytes()); // clusterofs
    put(&mut img, entry + 4, &2u32.to_le_bytes()); // pblk = 2

    // LZ4 block of "ababababab!" at block 2
    put(&mut img, 2 * BS, &[0x24, b'a', b'b', 2, 0, 0x10, b'!']);

    // directory at block 3
    let dir = 3 * BS;
    dirent(&mut img, dir, 0, 0, 24, 2); // .
    dirent(&mut img, dir, 1, 1, 26, 1); // comp
    put(&mut img, dir + 24, b".\0");
    put(&mut img, dir + 26, b"comp\0");
    MemDevice::new(img)
}

#[def_test]
fn opens_and_reports_geometry() {
    let fs = Erofs::open(basic_image()).unwrap();
    assert_eq!(fs.block_size(), BS as u64);
    assert_eq!(fs.root_nid(), 0);
}

#[def_test]
fn rejects_bad_magic() {
    let mut img = vec![0u8; 2 * BS];
    put(&mut img, 1024, &0xdead_beefu32.to_le_bytes());
    img[1024 + 12] = 12;
    assert!(Erofs::open(MemDevice::new(img)).is_err());
}

#[def_test]
fn decodes_inode_metadata() {
    let fs = Erofs::open(basic_image()).unwrap();
    let ino = fs.inode(1).unwrap();
    assert_eq!(ino.size, 5);
    assert_eq!(ino.mode & 0o170000, 0o100000);
    assert_eq!(ino.nlink, 1);
}

#[def_test]
fn reads_flat_plain_file() {
    let fs = Erofs::open(basic_image()).unwrap();
    let ino = fs.inode(1).unwrap();
    assert_eq!(fs.read(&ino).unwrap(), b"hello");
}

#[def_test]
fn reads_flat_inline_tail() {
    let fs = Erofs::open(basic_image()).unwrap();
    let ino = fs.inode(3).unwrap();
    assert_eq!(fs.read(&ino).unwrap(), b"abc");
}

#[def_test]
fn reads_symlink_target() {
    let fs = Erofs::open(basic_image()).unwrap();
    let ino = fs.inode(2).unwrap();
    assert_eq!(fs.read(&ino).unwrap(), b"hello");
}

#[def_test]
fn lookup_finds_and_misses() {
    let fs = Erofs::open(basic_image()).unwrap();
    let root = fs.inode(0).unwrap();
    assert_eq!(fs.lookup(&root, "hello").unwrap(), Some(1));
    assert_eq!(fs.lookup(&root, "link").unwrap(), Some(2));
    assert_eq!(fs.lookup(&root, "missing").unwrap(), None);
}

#[def_test]
fn readdir_lists_entries() {
    let fs = Erofs::open(basic_image()).unwrap();
    let root = fs.inode(0).unwrap();
    let names: Vec<_> = fs
        .readdir(&root)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec![".", "..", "hello", "link", "inline"]);
}

#[def_test]
fn read_range_partial_and_eof() {
    let fs = Erofs::open(basic_image()).unwrap();
    let ino = fs.inode(1).unwrap();
    let mut buf = [0u8; 3];
    assert_eq!(fs.read_range(&ino, 1, &mut buf).unwrap(), 3);
    assert_eq!(&buf, b"ell");
    // offset past EOF reads zero bytes
    assert_eq!(fs.read_range(&ino, 99, &mut buf).unwrap(), 0);
}

#[def_test]
fn reads_lz4_compressed_file() {
    let fs = Erofs::open(compressed_image()).unwrap();
    let nid = fs.lookup(&fs.inode(0).unwrap(), "comp").unwrap().unwrap();
    let ino = fs.inode(nid).unwrap();
    assert_eq!(fs.read(&ino).unwrap(), b"ababababab!");
}

#[def_test]
fn compressed_partial_read() {
    let fs = Erofs::open(compressed_image()).unwrap();
    let ino = fs.inode(1).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(fs.read_range(&ino, 2, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"abab");
}

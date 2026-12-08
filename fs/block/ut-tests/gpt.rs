// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! GPT parsing and partition-publication tests.

use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{parse_gpt, partition_by_name, scan_disk};
use crate::loopdev::{LoopBacking, add_extent_loop};

/// In-memory whole disk used as the GPT scan source.
struct MemDisk(Vec<u8>);

impl LoopBacking for MemDisk {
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

/// Writes a little-endian u64 into `buf` at `offset`.
fn put64(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// Writes a little-endian u32 into `buf` at `offset`.
fn put32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Builds one 128-byte GPT entry with a UTF-16LE name.
fn entry(first_lba: u64, last_lba: u64, name: &str) -> Vec<u8> {
    let mut out = vec![0u8; 128];
    // Non-zero partition type GUID marks a used entry.
    out[0..16].fill(0x11);
    put64(&mut out, 32, first_lba);
    put64(&mut out, 40, last_lba);
    for (i, code) in name.encode_utf16().enumerate() {
        let at = 56 + i * 2;
        out[at..at + 2].copy_from_slice(&code.to_le_bytes());
    }
    out
}

/// Builds a disk image with a two-partition GPT (`super`, `metadata`).
fn gpt_image(super_name: &str, meta_name: &str) -> Vec<u8> {
    let mut image = vec![0u8; 8192];
    // GPT header at LBA 1.
    image[512..520].copy_from_slice(b"EFI PART");
    put64(&mut image, 512 + 72, 2); // partition entry array at LBA 2
    put32(&mut image, 512 + 80, 2); // two entries
    put32(&mut image, 512 + 84, 128); // entry size
    // Entry array at LBA 2.
    let e1 = entry(4, 7, super_name);
    let e2 = entry(8, 11, meta_name);
    image[1024..1024 + 128].copy_from_slice(&e1);
    image[1152..1152 + 128].copy_from_slice(&e2);
    // Distinctive payload inside the first partition (LBA 4..8).
    for (i, byte) in image[2048..4096].iter_mut().enumerate() {
        *byte = ((i + 2048) % 251) as u8;
    }
    image
}

fn publish_disk(name: &str, image: Vec<u8>) -> Arc<block::BlockDevice> {
    add_extent_loop(name.into(), Arc::new(MemDisk(image))).expect("test disk must publish")
}

#[def_test]
fn parses_named_partitions() {
    let disk = publish_disk("gptparse", gpt_image("gptparse-super", "gptparse-meta"));
    let entries = parse_gpt(&disk).expect("GPT must parse");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "gptparse-super");
    assert_eq!(entries[0].first_lba, 4);
    assert_eq!(entries[0].last_lba, 7);
    assert_eq!(entries[1].name, "gptparse-meta");
    assert_eq!(entries[1].first_lba, 8);
}

#[def_test]
fn non_gpt_disk_yields_no_partitions() {
    let disk = publish_disk("gptnogpt", vec![0u8; 4096]);
    let entries = parse_gpt(&disk).expect("absent GPT is not an error");
    assert!(entries.is_empty());
}

#[def_test]
fn scan_publishes_partition_devices_and_identity() {
    let disk = publish_disk("gptscan", gpt_image("gptscan-super", "gptscan-meta"));
    let published = scan_disk(&disk).expect("scan must succeed");
    assert_eq!(published.len(), 2);
    assert_eq!(published[0].devname, "gptscan1");
    assert_eq!(published[0].partname, "gptscan-super");
    assert_eq!(published[1].devname, "gptscan2");

    let by_name = partition_by_name("gptscan-super").expect("partition must be indexed");
    assert_eq!(by_name.devname, "gptscan1");
    assert_eq!(by_name.disk_name, "gptscan");
    assert_eq!(by_name.index, 1);

    // The partition node reads exactly the parent's partition window.
    let part = block::lookup_block_device(by_name.device_number).expect("partition node");
    let mut buf = [0u8; 512];
    part.read_block(0, &mut buf).expect("partition block 0");
    let expected: Vec<u8> = (2048..2560).map(|i| (i % 251) as u8).collect();
    assert_eq!(&buf[..], &expected[..]);
}

#[def_test]
fn rescan_does_not_duplicate_partitions() {
    let disk = publish_disk("gptrescan", gpt_image("gptrescan-super", "gptrescan-meta"));
    let first = scan_disk(&disk).expect("first scan");
    assert_eq!(first.len(), 2);
    let second = scan_disk(&disk).expect("second scan");
    assert!(second.is_empty());
}

#[def_test]
fn partition_write_bio_accepts_shared_source() {
    let disk = publish_disk("gptwrite", gpt_image("gptwrite-super", "gptwrite-meta"));
    scan_disk(&disk).expect("scan must succeed");
    let by_name = partition_by_name("gptwrite-super").expect("partition must be indexed");
    let part = block::lookup_block_device(by_name.device_number).expect("partition node");

    // A synchronous write bio carries a shared source borrow (`Memory::Write`).
    // The partition adapter must read it immutably (`bytes`), not reject it via
    // `bytes_mut` (which returns InvalidInput for shared write sources). The
    // parent extent-loop is read-only, so the write reaches the parent and fails
    // with ReadOnly — proving the source was accepted rather than rejected at
    // the vector accessor (the pre-fix bug that aborted ext4 journal writes).
    let buf = [0xABu8; 512];
    let err = part.write_sectors(0, &buf).unwrap_err();
    assert_eq!(err, block::DriverError::ReadOnly);
}

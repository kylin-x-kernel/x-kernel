// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android image-chain parser tests: CRC-32, GPT, LP `super`, and APEX zip.

use alloc::{vec, vec::Vec};

use unittest::{assert, assert_eq, def_test};

use crate::{
    dev::{Device, MemDevice},
    image::{
        Crc32, android_logical_partitions, gpt_partitions, super_partitions, zip_entries, zip_open,
    },
};

fn put(img: &mut [u8], at: usize, b: &[u8]) {
    img[at..at + b.len()].copy_from_slice(b);
}

#[def_test]
fn crc32_known_value() {
    let mut c = Crc32::new();
    c.update(b"123456789");
    assert_eq!(c.finish(), 0xcbf4_3926);
}

/// A disk with one GPT partition named "super" spanning LBAs 3..=4.
fn gpt_image() -> Device {
    let mut img = vec![0u8; 5 * 512];
    put(&mut img, 512, b"EFI PART");
    put(&mut img, 512 + 72, &2u64.to_le_bytes()); // entries_lba
    put(&mut img, 512 + 80, &1u32.to_le_bytes()); // count
    put(&mut img, 512 + 84, &128u32.to_le_bytes()); // entry_size
    let e = 1024;
    img[e] = 1; // non-zero type GUID => used entry
    put(&mut img, e + 32, &3u64.to_le_bytes()); // first_lba
    put(&mut img, e + 40, &4u64.to_le_bytes()); // last_lba
    // UTF-16LE "super"
    put(
        &mut img,
        e + 56,
        &[b's', 0, b'u', 0, b'p', 0, b'e', 0, b'r', 0],
    );
    MemDevice::new(img)
}

#[def_test]
fn gpt_parses_partition_window() {
    let parts = gpt_partitions(&gpt_image()).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].name, "super");
    assert_eq!(parts[0].device.len(), 2 * 512);
}

#[def_test]
fn gpt_rejects_bad_signature() {
    let img = vec![0u8; 4 * 512];
    assert!(gpt_partitions(&MemDevice::new(img)).is_err());
}

/// A `super` image with one linear logical partition "system" (2 sectors at LBA 1).
/// Uses the real 24-byte `LpMetadataExtent` layout and a block-device table.
fn super_image() -> Device {
    let mut img = vec![0u8; 16384];
    put(&mut img, 4096, &0x616c_4467u32.to_le_bytes()); // geometry magic
    let hdr = 4096 + 4096 * 2;
    put(&mut img, hdr, &0x414c_5030u32.to_le_bytes()); // metadata magic
    put(&mut img, hdr + 8, &128u32.to_le_bytes()); // header_size
    put(&mut img, hdr + 44, &136u32.to_le_bytes()); // tables_size (48 + 24 + 64)
    // partition descriptor: off 0, num 1, size 48
    put(&mut img, hdr + 80, &0u32.to_le_bytes());
    put(&mut img, hdr + 84, &1u32.to_le_bytes());
    put(&mut img, hdr + 88, &48u32.to_le_bytes());
    // extent descriptor: off 48, num 1, size 24
    put(&mut img, hdr + 92, &48u32.to_le_bytes());
    put(&mut img, hdr + 96, &1u32.to_le_bytes());
    put(&mut img, hdr + 100, &24u32.to_le_bytes());
    // block-device descriptor: off 72, num 1, size 64
    put(&mut img, hdr + 116, &72u32.to_le_bytes());
    put(&mut img, hdr + 120, &1u32.to_le_bytes());
    put(&mut img, hdr + 124, &64u32.to_le_bytes());
    let tables = hdr + 128;
    put(&mut img, tables, b"system");
    put(&mut img, tables + 40, &0u32.to_le_bytes()); // first_extent
    put(&mut img, tables + 44, &1u32.to_le_bytes()); // num_extents
    let ext = tables + 48;
    put(&mut img, ext, &2u64.to_le_bytes()); // sectors
    put(&mut img, ext + 8, &0u32.to_le_bytes()); // TARGET_LINEAR
    put(&mut img, ext + 12, &1u64.to_le_bytes()); // target_data: physical sector 1
    put(&mut img, ext + 20, &0u32.to_le_bytes()); // target_source: block device 0
    put(&mut img, 512, b"SYSTEMDATA");
    MemDevice::new(img)
}

#[def_test]
fn super_parses_logical_partition() {
    let parts = super_partitions(&super_image()).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].name, "system");
    assert_eq!(parts[0].device.len(), 2 * 512);
    let mut buf = [0u8; 10];
    parts[0].device.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"SYSTEMDATA");
}

/// Builds a `super` image from `(name, sectors, target_data, target_type)` rows,
/// one 24-byte extent per partition, matching the real emulator LP layout.
fn super_with_extents(rows: &[(&str, u64, u64, u32)]) -> Device {
    let mut img = vec![0u8; 32768];
    put(&mut img, 4096, &0x616c_4467u32.to_le_bytes());
    let hdr = 4096 + 4096 * 2;
    put(&mut img, hdr, &0x414c_5030u32.to_le_bytes());
    put(&mut img, hdr + 8, &128u32.to_le_bytes());
    let n = rows.len() as u32;
    let p_size = 52u32;
    let e_size = 24u32;
    let bd_size = 64u32;
    let p_bytes = n * p_size;
    let e_bytes = n * e_size;
    let tables_size = p_bytes + e_bytes + bd_size;
    put(&mut img, hdr + 44, &tables_size.to_le_bytes());
    put(&mut img, hdr + 80, &0u32.to_le_bytes());
    put(&mut img, hdr + 84, &n.to_le_bytes());
    put(&mut img, hdr + 88, &p_size.to_le_bytes());
    put(&mut img, hdr + 92, &p_bytes.to_le_bytes());
    put(&mut img, hdr + 96, &n.to_le_bytes());
    put(&mut img, hdr + 100, &e_size.to_le_bytes());
    put(&mut img, hdr + 116, &(p_bytes + e_bytes).to_le_bytes());
    put(&mut img, hdr + 120, &1u32.to_le_bytes());
    put(&mut img, hdr + 124, &bd_size.to_le_bytes());
    let tables = hdr + 128;
    for (i, (name, sectors, data, target)) in rows.iter().enumerate() {
        let p = tables + i * p_size as usize;
        put(&mut img, p, name.as_bytes());
        put(&mut img, p + 40, &(i as u32).to_le_bytes());
        put(&mut img, p + 44, &1u32.to_le_bytes());
        let e = tables + p_bytes as usize + i * e_size as usize;
        put(&mut img, e, &sectors.to_le_bytes());
        put(&mut img, e + 8, &target.to_le_bytes());
        put(&mut img, e + 12, &data.to_le_bytes());
        put(&mut img, e + 20, &0u32.to_le_bytes());
    }
    MemDevice::new(img)
}

#[def_test]
fn super_parses_real_emulator_layout() {
    // Mirrors the Android 12 emulator super: four ext4 logical partitions,
    // 24-byte extents, target_data = physical sector on super, source = 0.
    let rows = [
        ("system", 1717984u64, 2048u64, 0u32),
        ("system_ext", 328152, 1720320, 0),
        ("product", 3145640, 2050048, 0),
        ("vendor", 316824, 5195776, 0),
    ];
    let parts = super_partitions(&super_with_extents(&rows)).unwrap();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0].name, "system");
    assert_eq!(parts[0].device.len(), 1717984 * 512);
    assert_eq!(parts[3].name, "vendor");
    assert_eq!(parts[3].device.len(), 316824 * 512);
}

#[def_test]
fn super_zero_extent_reads_zeroes() {
    let rows = [("system", 4u64, 0u64, 1u32)]; // TARGET_ZERO
    let parts = super_partitions(&super_with_extents(&rows)).unwrap();
    assert_eq!(parts[0].device.len(), 4 * 512);
    let mut buf = [0xAAu8; 16];
    parts[0].device.read_exact_at(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
}

#[def_test]
fn super_rejects_unknown_target_type() {
    let rows = [("system", 4u64, 0u64, 7u32)];
    assert!(super_partitions(&super_with_extents(&rows)).is_err());
}

#[def_test]
fn super_rejects_out_of_range_block_device_source() {
    // target_source must index the single block-device entry; 1 is out of range.
    let img = super_with_extents(&[("system", 4u64, 0u64, 0u32)]);
    let mut bytes = vec![0u8; img.len() as usize];
    img.read_exact_at(0, &mut bytes).unwrap();
    let hdr = 4096 + 4096 * 2;
    let tables = hdr + 128;
    let ext = tables + 52; // p_bytes = 1 * 52
    put(&mut bytes, ext + 20, &1u32.to_le_bytes());
    assert!(super_partitions(&MemDevice::new(bytes)).is_err());
}

#[def_test]
fn android_chain_gpt_to_super() {
    // Wrap the super image in a GPT partition named "super".
    let sup = super_image();
    let sup_len = sup.len();
    let mut disk = vec![0u8; 512 * 4 + sup_len as usize];
    put(&mut disk, 512, b"EFI PART");
    put(&mut disk, 512 + 72, &2u64.to_le_bytes());
    put(&mut disk, 512 + 80, &1u32.to_le_bytes());
    put(&mut disk, 512 + 84, &128u32.to_le_bytes());
    let e = 1024;
    disk[e] = 1;
    put(&mut disk, e + 32, &4u64.to_le_bytes()); // first_lba = 4
    let last = 4 + (sup_len / 512) - 1;
    put(&mut disk, e + 40, &last.to_le_bytes());
    put(
        &mut disk,
        e + 56,
        &[b's', 0, b'u', 0, b'p', 0, b'e', 0, b'r', 0],
    );
    let mut sup_bytes = vec![0u8; sup_len as usize];
    sup.read_exact_at(0, &mut sup_bytes).unwrap();
    put(&mut disk, 4 * 512, &sup_bytes);

    let parts = android_logical_partitions(&MemDevice::new(disk)).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].name, "system");
}

/// A zip with one stored entry "apex_payload.img" = "EROFS".
fn zip_image() -> Device {
    let name = b"apex_payload.img";
    let data = b"EROFS";
    let mut crc = Crc32::new();
    crc.update(data);
    let crc = crc.finish();
    let mut img = Vec::new();
    // local file header
    img.extend_from_slice(b"PK\x03\x04");
    img.extend_from_slice(&20u16.to_le_bytes());
    img.extend_from_slice(&0u16.to_le_bytes()); // flags
    img.extend_from_slice(&0u16.to_le_bytes()); // method stored
    img.extend_from_slice(&0u16.to_le_bytes()); // time
    img.extend_from_slice(&0u16.to_le_bytes()); // date
    img.extend_from_slice(&crc.to_le_bytes());
    img.extend_from_slice(&(data.len() as u32).to_le_bytes());
    img.extend_from_slice(&(data.len() as u32).to_le_bytes());
    img.extend_from_slice(&(name.len() as u16).to_le_bytes());
    img.extend_from_slice(&0u16.to_le_bytes()); // extra len
    img.extend_from_slice(name);
    let data_offset = img.len() as u32;
    img.extend_from_slice(data);
    // central directory
    let cd_off = img.len() as u32;
    img.extend_from_slice(b"PK\x01\x02");
    img.extend_from_slice(&20u16.to_le_bytes()); // version made
    img.extend_from_slice(&20u16.to_le_bytes()); // version needed
    img.extend_from_slice(&0u16.to_le_bytes()); // flags
    img.extend_from_slice(&0u16.to_le_bytes()); // method
    img.extend_from_slice(&0u16.to_le_bytes()); // time
    img.extend_from_slice(&0u16.to_le_bytes()); // date
    img.extend_from_slice(&crc.to_le_bytes());
    img.extend_from_slice(&(data.len() as u32).to_le_bytes());
    img.extend_from_slice(&(data.len() as u32).to_le_bytes());
    img.extend_from_slice(&(name.len() as u16).to_le_bytes());
    img.extend_from_slice(&0u16.to_le_bytes()); // extra
    img.extend_from_slice(&0u16.to_le_bytes()); // comment
    img.extend_from_slice(&0u16.to_le_bytes()); // disk
    img.extend_from_slice(&0u16.to_le_bytes()); // internal attr
    img.extend_from_slice(&0u32.to_le_bytes()); // external attr
    img.extend_from_slice(&0u32.to_le_bytes()); // local offset
    img.extend_from_slice(name);
    let cd_size = img.len() as u32 - cd_off;
    // end of central directory
    img.extend_from_slice(b"PK\x05\x06");
    img.extend_from_slice(&0u16.to_le_bytes());
    img.extend_from_slice(&0u16.to_le_bytes());
    img.extend_from_slice(&1u16.to_le_bytes());
    img.extend_from_slice(&1u16.to_le_bytes());
    img.extend_from_slice(&cd_size.to_le_bytes());
    img.extend_from_slice(&cd_off.to_le_bytes());
    img.extend_from_slice(&0u16.to_le_bytes());
    let _ = data_offset;
    MemDevice::new(img)
}

#[def_test]
fn zip_lists_stored_entry() {
    let entries = zip_entries(&zip_image()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "apex_payload.img");
    assert_eq!(entries[0].method, 0);
    assert_eq!(entries[0].size, 5);
}

#[def_test]
fn zip_opens_stored_entry_crc_checked() {
    let dev = zip_open(&zip_image(), "apex_payload.img").unwrap();
    assert_eq!(dev.len(), 5);
    let mut buf = [0u8; 5];
    dev.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"EROFS");
}

#[def_test]
fn zip_missing_entry_is_error() {
    assert!(zip_open(&zip_image(), "absent").is_err());
}

#[def_test]
fn short_file_is_not_a_zip() {
    let short = MemDevice::new(vec![b'P', b'K', 5, 6]);
    assert!(zip_entries(&short).is_err());
}

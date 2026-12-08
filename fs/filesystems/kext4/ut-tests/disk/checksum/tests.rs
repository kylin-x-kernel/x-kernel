// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::def_test;

use super::{bitmap_checksum, crc16, crc32c, group_descriptor_checksum_legacy};

#[def_test]
fn linux_crc32c_golden_vector() {
    assert_eq!(crc32c(u32::MAX, b"123456789"), 0x1cf9_6d7c);
}

#[def_test]
fn bitmap_checksum_matches_linux_seeded_bitmap_crc() {
    let seed = 0x1122_3344;
    let bitmap = [0b1010_0101, 0x5a, 0xff, 0x00];

    assert_eq!(bitmap_checksum(&bitmap, seed), crc32c(seed, &bitmap));
}

/// Bit-at-a-time reference implementation, kept independent of the `crc`
/// crate used by the production path.
fn reference_crc32c(mut crc: u32, bytes: &[u8]) -> u32 {
    const POLYNOMIAL: u32 = 0x82f6_3b78;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (POLYNOMIAL & mask);
        }
    }
    crc
}

#[def_test]
fn crc32c_matches_bitwise_reference_across_lengths_and_seeds() {
    let mut data = [0u8; 1031];
    let mut state = 0x9e37_79b9u32;
    for byte in &mut data {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    for len in [0usize, 1, 2, 3, 7, 8, 9, 16, 31, 255, 256, 511, 1023, 1031] {
        for seed in [0u32, 1, u32::MAX, 0x1122_3344] {
            assert_eq!(
                crc32c(seed, &data[..len]),
                reference_crc32c(seed, &data[..len]),
                "length {len} seed {seed:#x}"
            );
        }
    }
}

#[def_test]
fn crc32c_chained_updates_match_one_shot() {
    let data = b"the quick brown fox jumps over the lazy dog";
    for split in 0..=data.len() {
        let seed = 0x1122_3344;
        let chained = crc32c(crc32c(seed, &data[..split]), &data[split..]);
        assert_eq!(chained, crc32c(seed, data), "split {split}");
    }
}

/// Real on-disk vector from an Android 12 emulator `system.img` (GDT_CSUM /
/// uninit_bg, no metadata_csum): group 0 descriptor prefix + UUID must yield the
/// stored legacy CRC16 0xd29d.
#[def_test]
fn legacy_gdt_csum_matches_android_system_image() {
    let uuid = [
        113, 150, 93, 67, 229, 66, 78, 89, 159, 156, 236, 75, 215, 125, 63, 95,
    ];
    let mut desc = [
        2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 104, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0,
    ];
    // Stored checksum bytes (little-endian 0xd29d) are ignored by the legacy
    // algorithm, which covers only the prefix; set them to prove that.
    desc[30] = 0x9d;
    desc[31] = 0xd2;
    assert_eq!(
        group_descriptor_checksum_legacy(&desc, 0, &uuid),
        Some(0xd29d)
    );
    // A corrupted prefix must change the checksum (verification is real).
    desc[0] ^= 0xff;
    assert_ne!(
        group_descriptor_checksum_legacy(&desc, 0, &uuid),
        Some(0xd29d)
    );
}

#[def_test]
fn crc16_empty_and_single_byte() {
    assert_eq!(crc16(0xffff, &[]), 0xffff);
    // CRC-16/ARC reflected update of one zero byte from 0xffff.
    assert_eq!(crc16(0xffff, &[0]), 0x40bf);
}

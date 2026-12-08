// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::def_test;

use crate::netfilter::compat::iptables_legacy::{
    IptReplace, LegacyTableHandle, TABLE_NAME_LEN,
};

fn name(bytes: &[u8]) -> [u8; TABLE_NAME_LEN] {
    let mut name = [0u8; TABLE_NAME_LEN];
    name[..bytes.len()].copy_from_slice(bytes);
    name
}

#[def_test]
fn aux_tables_report_native_hook_masks_and_echo_blobs() {
    // nat: PREROUTING|INPUT|OUTPUT|POSTROUTING = 0x1b; mangle: all five = 0x1f;
    // raw: PREROUTING|OUTPUT = 0x09. filter stays the three-hook 0x0e mask.
    for (table, mask) in [(b"nat".as_slice(), 0x1b_u32), (b"mangle".as_slice(), 0x1f), (b"raw".as_slice(), 0x09)] {
        let handle = LegacyTableHandle::lookup(&name(table)).unwrap();
        let info = handle.info().unwrap();
        assert_eq!(info.valid_hooks, mask, "table {table:?}");
        assert_eq!(&info.name[..table.len()], table);
        // One ACCEPT policy entry per present hook plus the ERROR tail.
        assert_eq!(info.num_entries, mask.count_ones() + 1);
        let exported = handle.export_entries(info.size).unwrap();
        assert_eq!(exported.entries().len(), info.size as usize);
        assert_eq!(exported.valid_hooks(), mask);
    }
    let filter = LegacyTableHandle::lookup(&name(b"filter")).unwrap();
    assert_eq!(filter.info().unwrap().valid_hooks, 0x0e);
}

#[def_test]
fn aux_replace_accepts_native_blob_and_returns_old_counters() {
    let handle = LegacyTableHandle::lookup(&name(b"nat")).unwrap();
    let info = handle.info().unwrap();
    let blob = handle.export_entries(info.size).unwrap();
    let replacement = IptReplace {
        name: name(b"nat"),
        valid_hooks: info.valid_hooks,
        num_entries: info.num_entries,
        size: info.size,
        hook_entry: info.hook_entry,
        underflow: info.underflow,
        num_counters: info.num_entries,
        counters: 0,
    };
    let old = handle
        .replace(replacement.replacement(blob.entries()))
        .unwrap();
    assert_eq!(old.len(), info.num_entries as usize);
    // A wrong hook mask is rejected without changing the stored blob.
    let bad = IptReplace {
        valid_hooks: 0x0e,
        ..replacement
    };
    assert!(handle.replace(bad.replacement(blob.entries())).is_err());
    assert_eq!(handle.info().unwrap().valid_hooks, 0x1b);
}

#[def_test]
fn aux_export_tolerates_stale_cached_size() {
    let handle = LegacyTableHandle::lookup(&name(b"mangle")).unwrap();
    let info = handle.info().unwrap();
    // A stale (smaller or larger) cached size is resized, never EAGAIN.
    for size in [info.size - 8, info.size, info.size + 64] {
        let exported = handle.export_entries(size).unwrap();
        assert_eq!(exported.entries().len(), size as usize);
    }
}
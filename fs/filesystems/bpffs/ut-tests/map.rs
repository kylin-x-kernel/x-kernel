// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! BPF map storage semantics: array (u32 index) and hash (byte key) models,
//! existence flags, deletion, key iteration and freeze.

use alloc::vec;

use kbpf::uapi::bpf_map_type::{
    BPF_MAP_TYPE_ARRAY, BPF_MAP_TYPE_DEVMAP_HASH, BPF_MAP_TYPE_HASH, BPF_MAP_TYPE_RINGBUF,
};
use kbpf::uapi::bpf_map_update_flags::{BPF_ANY, BPF_EXIST, BPF_NOEXIST};
use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn array_map_indexes_by_u32_and_iterates_keys() {
    let map = BpfMap::new(BPF_MAP_TYPE_ARRAY, 4, 2, 3, 0).unwrap();
    map.update_elem_bytes(&1u32.to_le_bytes(), &[9, 8], u64::from(BPF_ANY)).unwrap();
    let mut value = vec![0u8; 2];
    map.lookup_elem_bytes(&1u32.to_le_bytes(), &mut value).unwrap();
    assert_eq!(value, &[9, 8]);
    // Uninitialized array entries read as zero.
    map.lookup_elem_bytes(&0u32.to_le_bytes(), &mut value).unwrap();
    assert_eq!(value, &[0, 0]);
    // Out-of-range index is rejected.
    assert!(map.lookup_elem_bytes(&3u32.to_le_bytes(), &mut value).is_err());
    // Array entries always exist: BPF_NOEXIST answers EEXIST.
    assert!(map.update_elem_bytes(&0u32.to_le_bytes(), &[1, 2], u64::from(BPF_NOEXIST)).is_err());
    // Key iteration walks 0..max_entries.
    let mut next = vec![0u8; 4];
    map.get_next_key_bytes(None, &mut next).unwrap();
    assert_eq!(next, &0u32.to_le_bytes());
    map.get_next_key_bytes(Some(&0u32.to_le_bytes()), &mut next).unwrap();
    assert_eq!(next, &1u32.to_le_bytes());
    map.get_next_key_bytes(Some(&1u32.to_le_bytes()), &mut next).unwrap();
    assert_eq!(next, &2u32.to_le_bytes());
    assert!(map.get_next_key_bytes(Some(&2u32.to_le_bytes()), &mut next).is_err());
    // Array entries cannot be deleted.
    assert!(map.delete_elem_bytes(&0u32.to_le_bytes()).is_err());
}

#[def_test]
fn hash_map_honors_existence_flags_capacity_and_delete() {
    let map = BpfMap::new(BPF_MAP_TYPE_HASH, 4, 2, 2, 0).unwrap();
    let k0 = 0u32.to_le_bytes();
    let k1 = 1u32.to_le_bytes();
    let k2 = 2u32.to_le_bytes();
    // Absent key: BPF_EXIST fails, BPF_NOEXIST/ANY insert.
    assert!(map.update_elem_bytes(&k0, &[1, 1], u64::from(BPF_EXIST)).is_err());
    map.update_elem_bytes(&k0, &[1, 1], u64::from(BPF_NOEXIST)).unwrap();
    // Present key: BPF_NOEXIST fails, BPF_EXIST/ANY replace.
    assert!(map.update_elem_bytes(&k0, &[2, 2], u64::from(BPF_NOEXIST)).is_err());
    map.update_elem_bytes(&k0, &[2, 2], u64::from(BPF_EXIST)).unwrap();
    map.update_elem_bytes(&k1, &[3, 3], u64::from(BPF_ANY)).unwrap();
    // Capacity reached: a new key is rejected.
    assert!(map.update_elem_bytes(&k2, &[4, 4], u64::from(BPF_ANY)).is_err());
    let mut value = vec![0u8; 2];
    map.lookup_elem_bytes(&k0, &mut value).unwrap();
    assert_eq!(value, &[2, 2]);
    // Lookup of an absent key fails.
    assert!(map.lookup_elem_bytes(&k2, &mut value).is_err());
    // Ordered key iteration: first, next, end.
    let mut next = vec![0u8; 4];
    map.get_next_key_bytes(None, &mut next).unwrap();
    assert_eq!(next, &k0);
    map.get_next_key_bytes(Some(&k0), &mut next).unwrap();
    assert_eq!(next, &k1);
    assert!(map.get_next_key_bytes(Some(&k1), &mut next).is_err());
    // Delete removes the entry and frees capacity.
    map.delete_elem_bytes(&k0).unwrap();
    assert!(map.lookup_elem_bytes(&k0, &mut value).is_err());
    assert!(map.delete_elem_bytes(&k0).is_err());
    map.update_elem_bytes(&k2, &[4, 4], u64::from(BPF_ANY)).unwrap();
}

#[def_test]
fn freeze_blocks_updates_and_devmap_hash_is_supported() {
    let map = BpfMap::new(BPF_MAP_TYPE_DEVMAP_HASH, 4, 4, 4, 0).unwrap();
    let k = 7u32.to_le_bytes();
    map.update_elem_bytes(&k, &[1, 2, 3, 4], u64::from(BPF_ANY)).unwrap();
    map.freeze();
    assert!(map.update_elem_bytes(&k, &[5, 6, 7, 8], u64::from(BPF_ANY)).is_err());
    assert!(map.delete_elem_bytes(&k).is_err());
    let mut value = vec![0u8; 4];
    map.lookup_elem_bytes(&k, &mut value).unwrap();
    assert_eq!(value, &[1, 2, 3, 4]);
}

#[def_test]
fn unsupported_map_type_and_bad_geometry_are_rejected() {
    // RINGBUF is not modelled by the bring-up map store.
    assert!(BpfMap::new(BPF_MAP_TYPE_RINGBUF, 0, 8, 4096, 0).is_err());
    // Array maps require a 4-byte index key.
    assert!(BpfMap::new(BPF_MAP_TYPE_ARRAY, 8, 4, 4, 0).is_err());
    // Zero value/key sizes are rejected.
    assert!(BpfMap::new(BPF_MAP_TYPE_HASH, 4, 0, 4, 0).is_err());
    assert!(BpfMap::new(BPF_MAP_TYPE_HASH, 0, 4, 4, 0).is_err());
}
#[def_test]
fn pin_map_invalidates_cached_negative_dentry() {
    use alloc::sync::Arc;
    use kcred::Cred;
    use kvfs::{Mount, NodeType, SuperBlockFlags};

    let sb = new_bpffs(SuperBlockFlags::empty()).unwrap();
    let mount = Mount::new_root(&sb);
    let root = mount.root_path();
    // An access(F_OK)-style probe leaves a negative dentry for the pin name.
    assert!(root.dentry().lookup("map_pin").is_err());
    let map = BpfMap::new(BPF_MAP_TYPE_HASH, 4, 48, 16, 0).unwrap();
    pin_map(&root, "map_pin", Arc::new(map), &Cred::root()).unwrap();
    // The stale negative dentry must be dropped so the next path walk finds the
    // pin; libbpf_android's chown/chmod after BPF_OBJ_PIN otherwise gets ENOENT
    // and createMaps aborts with -2 (Android boot G19).
    let d = root.dentry().lookup("map_pin").unwrap();
    assert_eq!(d.node_type(), NodeType::RegularFile);
}

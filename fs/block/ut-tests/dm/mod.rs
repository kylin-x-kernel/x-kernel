// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device-mapper core tests: table contiguity, mapped reads, registry.

use alloc::string::ToString;
use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{
    DmTable, add_dm_device, add_dm_device_with_uuid, dm_info, dm_info_by_number, dm_lookup,
    dm_lookup_uuid, dm_remove, dm_uuid_entries,
    linear::{LinearTarget, ZeroTarget},
};
use crate::loopdev::LoopBacking;

pub(crate) struct MemBacking(pub Vec<u8>);

impl LoopBacking for MemBacking {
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

#[def_test]
fn table_rejects_gap() {
    let a = Arc::new(ZeroTarget::new(512).unwrap());
    let b = Arc::new(ZeroTarget::new(512).unwrap());
    // Second target starts at 1024, leaving a gap after the first 512 bytes.
    assert!(DmTable::new(vec![(0, a), (1024, b)]).is_err());
}

#[def_test]
fn table_rejects_empty() {
    assert!(DmTable::new(vec![]).is_err());
}

#[def_test]
fn mapped_read_spans_targets() {
    let data = Arc::new(MemBacking((0..512).map(|i| i as u8).collect()));
    let linear = Arc::new(LinearTarget::new(data, 0, 512).unwrap());
    let zero = Arc::new(ZeroTarget::new(512).unwrap());
    let table = DmTable::new(vec![(0, linear), (512, zero)]).unwrap();
    assert_eq!(table.len_bytes(), 1024);
    let mut buf = [0u8; 1024];
    table.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0);
    assert_eq!(buf[511], 255);
    assert!(buf[512..].iter().all(|&b| b == 0));
}

#[def_test]
fn registry_publish_lookup_remove() {
    let zero = Arc::new(ZeroTarget::new(1024).unwrap());
    let table = DmTable::new(vec![(0, zero)]).unwrap();
    let dev = add_dm_device("dm-test-reg".into(), table).unwrap();
    assert_eq!(dev.size(), 1024);
    assert!(dm_lookup("dm-test-reg").is_some());
    // Duplicate name is rejected.
    let zero2 = Arc::new(ZeroTarget::new(512).unwrap());
    let table2 = DmTable::new(vec![(0, zero2)]).unwrap();
    assert!(add_dm_device("dm-test-reg".into(), table2).is_err());
    assert!(dm_remove("dm-test-reg").is_some());
    assert!(dm_lookup("dm-test-reg").is_none());
}

#[def_test]
fn dm_disk_named_dm_minor_with_uuid() {
    let zero = Arc::new(ZeroTarget::new(1024).unwrap());
    let table = DmTable::new(vec![(0, zero)]).unwrap();
    let dev =
        add_dm_device_with_uuid("dm-test-uuid".into(), "CRYPT-uuid-test".into(), table).unwrap();
    // Linux names the block disk dm-<minor>, not the Android partition name.
    let disk_name = dev.disk().name().to_string();
    assert!(disk_name.starts_with("dm-"), "disk name {disk_name}");
    let info = dm_info("dm-test-uuid").expect("registered");
    assert_eq!(info.name, "dm-test-uuid");
    assert_eq!(info.uuid, "CRYPT-uuid-test");
    assert_eq!(info.disk_name(), disk_name);
    // by-uuid resolution and projection.
    assert!(dm_lookup_uuid("CRYPT-uuid-test").is_some());
    assert!(
        dm_uuid_entries()
            .iter()
            .any(|(uuid, disk)| uuid == "CRYPT-uuid-test" && disk == &disk_name)
    );
    // dm_info_by_number correlates the sysfs device with the registry.
    let by_number = dm_info_by_number(dev.device_number()).expect("by number");
    assert_eq!(by_number.name, "dm-test-uuid");
    dm_remove("dm-test-uuid");
    assert!(dm_lookup_uuid("CRYPT-uuid-test").is_none());
}

#[def_test]
fn empty_uuid_not_indexed() {
    let zero = Arc::new(ZeroTarget::new(512).unwrap());
    let table = DmTable::new(vec![(0, zero)]).unwrap();
    add_dm_device("dm-test-nouuid".into(), table).unwrap();
    let info = dm_info("dm-test-nouuid").expect("registered");
    assert!(info.uuid.is_empty());
    assert!(dm_lookup_uuid("").is_none());
    dm_remove("dm-test-nouuid");
}

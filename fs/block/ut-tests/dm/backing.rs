// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Block-byte backing adapter tests.


use alloc::vec;
use alloc::sync::Arc;

use unittest::{assert, assert_eq, def_test};

use super::{BlockBacking, resolve_device_ref};
use crate::{
    dm::{DmTable, add_dm_device, dm_remove, linear::ZeroTarget},
    loopdev::LoopBacking,
};

#[def_test]
fn resolve_dm_name_reads_backing() {
    let zero = Arc::new(ZeroTarget::new(1024).unwrap());
    let table = DmTable::new(vec![(0, zero)]).unwrap();
    add_dm_device("dm-test-backing".into(), table).unwrap();
    let backing = resolve_device_ref("dm-test-backing").expect("dm name resolves");
    assert_eq!(backing.len(), 1024);
    let mut buf = [0xffu8; 64];
    backing.read_at(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
    dm_remove("dm-test-backing");
}

#[def_test]
fn block_backing_reads_unaligned_range() {
    let zero = Arc::new(ZeroTarget::new(2048).unwrap());
    let table = DmTable::new(vec![(0, zero)]).unwrap();
    let dev = add_dm_device("dm-test-unaligned".into(), table).unwrap();
    let backing = BlockBacking::new(dev);
    let mut buf = [0xffu8; 100];
    // Crosses a 512-byte block boundary at a non-aligned offset.
    backing.read_at(480, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
    assert!(backing.read_at(2000, &mut buf).is_err());
    dm_remove("dm-test-unaligned");
}

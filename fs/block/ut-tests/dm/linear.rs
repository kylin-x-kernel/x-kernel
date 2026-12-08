// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! dm-linear / dm-zero target tests.

use alloc::vec;
use alloc::{sync::Arc, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{LinearTarget, ZeroTarget};
use crate::{dm::DmTarget, loopdev::LoopBacking};

struct MemBacking(Vec<u8>);

impl LoopBacking for MemBacking {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<()> {
        let start = usize::try_from(offset).map_err(|_| KError::InvalidInput)?;
        let end = start.checked_add(buf.len()).ok_or(KError::InvalidInput)?;
        buf.copy_from_slice(self.0.get(start..end).ok_or(KError::InvalidInput)?);
        Ok(())
    }
}

#[def_test]
fn linear_maps_physical_offset() {
    let data = Arc::new(MemBacking((0..1024).map(|i| (i % 251) as u8).collect()));
    let t = LinearTarget::new(data, 512, 512).unwrap();
    assert_eq!(t.len_bytes(), 512);
    let mut buf = [0u8; 64];
    t.read_at(0, &mut buf).unwrap();
    assert_eq!(buf[0], (512 % 251) as u8);
}

#[def_test]
fn linear_rejects_out_of_bounds() {
    let data = Arc::new(MemBacking(vec![0u8; 512]));
    assert!(LinearTarget::new(data.clone(), 256, 512).is_err());
    let t = LinearTarget::new(data, 0, 512).unwrap();
    let mut buf = [0u8; 64];
    assert!(t.read_at(480, &mut buf).is_err());
}

#[def_test]
fn zero_returns_zeroes() {
    let t = ZeroTarget::new(1024).unwrap();
    let mut buf = [0xffu8; 128];
    t.read_at(512, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
    assert!(ZeroTarget::new(0).is_err());
}

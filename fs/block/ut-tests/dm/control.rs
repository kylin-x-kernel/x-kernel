// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Control-device tests: create → table-load → resume publish flow.

use alloc::{sync::Arc, vec, vec::Vec};

use kerrno::{KError, KResult};
use unittest::{assert, assert_eq, def_test};

use super::{DM_EXISTS_FLAG, DM_IOCTL_SIZE, DM_VERSION, DmControl, OFF_FLAGS};
use crate::{
    dm::{dm_lookup, dm_remove},
    loopdev::LoopBacking,
};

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

fn control() -> DmControl {
    let resolve = Arc::new(|name: &str| -> Option<Arc<dyn LoopBacking>> {
        if name == "super" {
            Some(Arc::new(MemBacking(vec![0u8; 4096])) as Arc<dyn LoopBacking>)
        } else {
            None
        }
    });
    DmControl::new(resolve, false)
}

#[def_test]
fn dm_version_ioctl_number_matches_linux() {
    // _IOWR(0xfd, 0, 312) = 0xc138fd00.
    assert_eq!(DM_VERSION, 0xc138_fd00);
}

#[def_test]
fn create_load_resume_publishes() {
    let c = control();
    c.create("dm-ctl-system").unwrap();
    c.load_table_text("dm-ctl-system", "0 8 linear super 0\n")
        .unwrap();
    c.suspend("dm-ctl-system", 0).unwrap();
    let dev = dm_lookup("dm-ctl-system").expect("published");
    assert_eq!(dev.size(), 4096);
    dm_remove("dm-ctl-system");
}

#[def_test]
fn resume_without_table_fails() {
    let c = control();
    c.create("dm-ctl-empty").unwrap();
    assert!(c.suspend("dm-ctl-empty", 0).is_err());
    c.remove("dm-ctl-empty").unwrap();
}

#[def_test]
fn duplicate_create_is_busy() {
    let c = control();
    c.create("dm-ctl-dup").unwrap();
    assert!(c.create("dm-ctl-dup").is_err());
    c.remove("dm-ctl-dup").unwrap();
}

#[def_test]
fn created_device_status_visible_before_resume() {
    // Linux DM_DEV_CREATE makes the device visible to DM_DEV_STATUS immediately
    // (suspended, no table yet). apexd relies on create→status→table-load→resume;
    // reporting NoSuchDevice here made it retry DM_DEV_CREATE into EBUSY.
    let c = control();
    c.create_with_uuid("dm-ctl-status", "CRYPT-ctl-status".into())
        .unwrap();
    let mut buf = [0u8; DM_IOCTL_SIZE];
    c.dev_status("dm-ctl-status", &mut buf).unwrap();
    assert_eq!(super::read_u32(&buf, OFF_FLAGS), DM_EXISTS_FLAG);
    assert_eq!(super::read_uuid(&buf), "CRYPT-ctl-status");
    assert!(dm_lookup("dm-ctl-status").is_none());
    c.remove("dm-ctl-status").unwrap();
}

#[def_test]
fn create_with_uuid_resume_publishes_uuid() {
    let c = control();
    c.create_with_uuid("dm-ctl-uuid", "CRYPT-ctl-uuid".into())
        .unwrap();
    c.load_table_text("dm-ctl-uuid", "0 8 linear super 0\n")
        .unwrap();
    c.suspend("dm-ctl-uuid", 0).unwrap();
    let info = crate::dm::dm_info("dm-ctl-uuid").expect("published");
    assert_eq!(info.uuid, "CRYPT-ctl-uuid");
    assert!(info.disk_name().starts_with("dm-"));
    assert!(crate::dm::dm_lookup_uuid("CRYPT-ctl-uuid").is_some());
    dm_remove("dm-ctl-uuid");
}

#[def_test]
fn read_uuid_parses_header_field() {
    let mut header = [0u8; 312];
    let uuid = b"CRYPT-test-uuid";
    header[176..176 + uuid.len()].copy_from_slice(uuid);
    assert_eq!(super::read_uuid(&header), "CRYPT-test-uuid");
}

/// Writes one binary `dm_target_spec` (40 bytes) + params at `pos`, returning
/// the offset just past the params (the `next` value for a following spec).
fn put_spec(buf: &mut [u8], pos: usize, start: u64, len: u64, kind: &str, params: &str, next: u32) {
    buf[pos..pos + 8].copy_from_slice(&start.to_le_bytes());
    buf[pos + 8..pos + 16].copy_from_slice(&len.to_le_bytes());
    buf[pos + 16..pos + 20].copy_from_slice(&0i32.to_le_bytes());
    buf[pos + 20..pos + 24].copy_from_slice(&next.to_le_bytes());
    let kt = kind.as_bytes();
    buf[pos + 24..pos + 24 + kt.len()].copy_from_slice(kt);
    let pb = params.as_bytes();
    buf[pos + 40..pos + 40 + pb.len()].copy_from_slice(pb);
}

#[def_test]
fn parse_target_specs_decodes_binary_linear_array() {
    // Two linear specs; params run to the next spec (next=64) / payload end.
    let mut buf = vec![0u8; 128];
    put_spec(&mut buf, 0, 0, 8, "linear", "super 0", 64);
    put_spec(&mut buf, 64, 8, 8, "linear", "super 8", 0);
    let text = super::parse_target_specs(&buf, 0, 2).unwrap();
    assert_eq!(text, "0 8 linear super 0\n8 8 linear super 8");
}

#[def_test]
fn parse_target_specs_rejects_truncated_spec() {
    let buf = vec![0u8; 20]; // shorter than one 40-byte spec
    assert!(super::parse_target_specs(&buf, 0, 1).is_err());
}

#[def_test]
fn binary_table_load_resume_publishes() {
    let c = control();
    c.create("dm-ctl-bin").unwrap();
    // header: data_size=112, data_start=312, target_count=1; payload after header.
    let mut buf = vec![0u8; 312 + 64];
    buf[12..16].copy_from_slice(&(312u32 + 64).to_le_bytes()); // data_size
    buf[16..20].copy_from_slice(&312u32.to_le_bytes()); // data_start
    buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // target_count
    put_spec(&mut buf, 312, 0, 8, "linear", "super 0", 0);
    c.table_load("dm-ctl-bin", &buf, &buf[..312]).unwrap();
    c.suspend("dm-ctl-bin", 0).unwrap();
    let dev = dm_lookup("dm-ctl-bin").expect("published");
    assert_eq!(dev.size(), 4096);
    dm_remove("dm-ctl-bin");
}

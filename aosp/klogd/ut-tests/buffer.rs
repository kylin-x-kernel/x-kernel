// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Ring buffer, filter and control-surface tests.

use alloc::{string::ToString, vec::Vec};

use unittest::{assert, assert_eq, def_test};

use super::{BUFFER_SIZE, Logd, RING_CAP};
use crate::entry::{ENTRY_HEADER, PAYLOAD_MAX};

fn datagram(lid: u8, prio: u8, msg: &str) -> Vec<u8> {
    let mut d = alloc::vec![lid];
    d.extend_from_slice(&1u16.to_le_bytes());
    d.extend_from_slice(&[0; 8]);
    d.push(prio);
    d.extend_from_slice(b"t");
    d.push(0);
    d.extend_from_slice(msg.as_bytes());
    d.push(0);
    d
}

#[def_test]
fn ingest_stores_records() {
    let logd = Logd::new();
    assert!(logd.is_empty());
    assert!(logd.ingest(&datagram(0, 4, "hello"), 7, 0, 0).is_some());
    assert_eq!(logd.len(), 1);
    assert_eq!(logd.used(u32::MAX), ENTRY_HEADER + 5);
}

#[def_test]
fn malformed_ingest_ignored() {
    let logd = Logd::new();
    assert!(logd.ingest(&[0; 11], 1, 0, 0).is_none());
    assert!(logd.is_empty());
}

#[def_test]
fn clear_selects_by_lid() {
    let logd = Logd::new();
    logd.ingest(&datagram(0, 4, "a"), 1, 0, 0);
    logd.ingest(&datagram(1, 4, "b"), 1, 0, 0);
    logd.clear(1 << 0);
    assert_eq!(logd.len(), 1);
    assert_eq!(logd.used(1 << 1), ENTRY_HEADER + 1);
}

#[def_test]
fn reader_command_dump_and_close_filters() {
    let logd = Logd::new();
    logd.ingest(&datagram(0, 4, "a"), 1, 0, 0);
    logd.ingest(&datagram(1, 4, "b"), 1, 0, 0);
    let reply = logd.reader_command(b"dumpAndClose lids=0\0");
    assert!(reply.close);
    assert_eq!(reply.packets.len(), 1);
}

#[def_test]
fn reader_command_stream_keeps_open() {
    let logd = Logd::new();
    logd.ingest(&datagram(0, 4, "a"), 1, 0, 0);
    let reply = logd.reader_command(b"stream lids=0\0");
    assert!(!reply.close);
    assert_eq!(reply.filter.lids, 1 << 0);
}

#[def_test]
fn control_commands() {
    let logd = Logd::new();
    logd.ingest(&datagram(0, 4, "a"), 1, 0, 0);
    assert_eq!(logd.control("getLogSize 0"), BUFFER_SIZE.to_string());
    assert_eq!(logd.control("clear 0"), "success");
    assert!(logd.is_empty());
    assert_eq!(logd.control("bogus"), "Invalid");
}

#[def_test]
fn ring_evicts_oldest_over_cap() {
    let logd = Logd::new();
    let msg = "x".repeat(PAYLOAD_MAX - 16);
    let d = datagram(0, 4, &msg);
    let count = RING_CAP / (PAYLOAD_MAX - 16) + 64;
    for _ in 0..count {
        logd.ingest(&d, 1, 0, 0);
    }
    assert!(logd.len() < count);
    assert!(logd.used(u32::MAX) <= RING_CAP + ENTRY_HEADER * logd.len());
}

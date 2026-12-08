// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Record parse / packet / text tests (mirrors zeroemu's logd tests).

use alloc::vec::Vec;

use unittest::{assert, assert_eq, def_test};

use super::{ENTRY_HEADER, Entry, HEADER, LOG_ID_MAX};

/// A liblog datagram: android_log_header_t, then priority, tag, message.
fn datagram(lid: u8, tid: u16, prio: u8, tag: &str, msg: &str) -> Vec<u8> {
    let mut d = alloc::vec![lid];
    d.extend_from_slice(&tid.to_le_bytes());
    d.extend_from_slice(&[0; 8]);
    d.push(prio);
    d.extend_from_slice(tag.as_bytes());
    d.push(0);
    d.extend_from_slice(msg.as_bytes());
    d.push(0);
    d
}

#[def_test]
fn text_renders_like_threadtime() {
    let e = Entry::parse(&datagram(0, 9, 4, "tag", "one\ntwo\n"), 7, 0).unwrap();
    assert_eq!(
        e.text(4).unwrap(),
        "    0.000     7     9 I tag: one\n    0.000     7     9 I tag: two\n"
    );
}

#[def_test]
fn below_level_and_binary_not_printed() {
    let debug = Entry::parse(&datagram(0, 1, 3, "t", "m"), 1, 0).unwrap();
    assert!(debug.text(4).is_none());
    assert!(debug.text(2).is_some());
    let events = Entry::parse(&datagram(2, 1, 4, "t", "m"), 1, 0).unwrap();
    assert!(events.text(0).is_none());
}

#[def_test]
fn malformed_datagrams_ignored() {
    assert!(Entry::parse(&[0; HEADER], 1, 0).is_none());
    assert!(Entry::parse(&datagram(LOG_ID_MAX, 1, 4, "t", "m"), 1, 0).is_none());
}

#[def_test]
fn packet_has_v4_header() {
    let e = Entry::parse(&datagram(0, 9, 4, "tag", "hi"), 7, 1000).unwrap();
    let p = e.packet();
    assert!(p.len() >= ENTRY_HEADER);
    // len field = payload length; hdr_size field = ENTRY_HEADER.
    let len = u16::from_le_bytes([p[0], p[1]]) as usize;
    let hdr = u16::from_le_bytes([p[2], p[3]]) as usize;
    assert_eq!(hdr, ENTRY_HEADER);
    assert_eq!(p.len(), ENTRY_HEADER + len);
    // uid is carried at offset 24.
    let uid = u32::from_le_bytes([p[24], p[25], p[26], p[27]]);
    assert_eq!(uid, 1000);
}

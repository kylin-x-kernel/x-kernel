// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Property-service protocol tests: v1/v2 framing, status replies, prop lines.

use alloc::{string::String, sync::Arc, vec::Vec};

use unittest::{assert, assert_eq, def_test};

use super::{
    PROP_MSG_SETPROP, PROP_MSG_SETPROP2, PROP_MSG_SIZE, PropertyService, apply_prop_lines,
    handle_request, parse_prop_line,
};
use crate::area::{
    MemStore, NoWake, PROP_ERROR_INVALID_NAME, PROP_ERROR_READ_ONLY, PROP_SUCCESS, PropArea,
};

fn area() -> PropArea<MemStore> {
    PropArea::new(MemStore::new()).unwrap()
}

fn v2(name: &str, value: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&PROP_MSG_SETPROP2.to_le_bytes());
    buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
    buf.extend_from_slice(value.as_bytes());
    buf
}

fn v1(name: &str, value: &str) -> Vec<u8> {
    let mut buf = alloc::vec![0u8; PROP_MSG_SIZE];
    buf[..4].copy_from_slice(&PROP_MSG_SETPROP.to_le_bytes());
    buf[4..4 + name.len()].copy_from_slice(name.as_bytes());
    buf[36..36 + value.len()].copy_from_slice(value.as_bytes());
    buf
}

fn reply_status(reply: &[u8]) -> u32 {
    u32::from_le_bytes(reply[..4].try_into().unwrap())
}

fn get_str(area: &PropArea<MemStore>, name: &str) -> Option<String> {
    area.get(name)
        .unwrap()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[def_test]
fn v2_set_returns_success_and_applies() {
    let area = area();
    let mut buf = v2("persist.svc", "hello");
    let reply = handle_request(&area, &NoWake, &mut buf).unwrap();
    assert_eq!(reply_status(&reply), PROP_SUCCESS);
    assert!(buf.is_empty());
    { let v = get_str(&area, "persist.svc"); assert_eq!(v.as_deref(), Some("hello")); }
}

#[def_test]
fn v2_incomplete_waits_without_consuming() {
    let area = area();
    let mut buf = PROP_MSG_SETPROP2.to_le_bytes().to_vec();
    assert!(handle_request(&area, &NoWake, &mut buf).is_none());
    assert_eq!(buf.len(), 4);
}

#[def_test]
fn v1_set_applies_with_empty_reply() {
    let area = area();
    let mut buf = v1("persist.v1", "world");
    let reply = handle_request(&area, &NoWake, &mut buf).unwrap();
    assert!(reply.is_empty());
    assert!(buf.is_empty());
    { let v = get_str(&area, "persist.v1"); assert_eq!(v.as_deref(), Some("world")); }
}

#[def_test]
fn v1_incomplete_waits() {
    let area = area();
    let mut buf = PROP_MSG_SETPROP.to_le_bytes().to_vec();
    assert!(handle_request(&area, &NoWake, &mut buf).is_none());
    assert_eq!(buf.len(), 4);
}

#[def_test]
fn unknown_command_clears_and_reports_invalid_name() {
    let area = area();
    let mut buf = 0xdead_beefu32.to_le_bytes().to_vec();
    buf.extend_from_slice(b"junk");
    let reply = handle_request(&area, &NoWake, &mut buf).unwrap();
    assert_eq!(reply_status(&reply), PROP_ERROR_INVALID_NAME);
    assert!(buf.is_empty());
}

#[def_test]
fn v2_read_only_second_set_reports_read_only() {
    let area = area();
    let mut first = v2("ro.svc", "A");
    let reply = handle_request(&area, &NoWake, &mut first).unwrap();
    assert_eq!(reply_status(&reply), PROP_SUCCESS);
    let mut second = v2("ro.svc", "B");
    let reply = handle_request(&area, &NoWake, &mut second).unwrap();
    assert_eq!(reply_status(&reply), PROP_ERROR_READ_ONLY);
    { let v = get_str(&area, "ro.svc"); assert_eq!(v.as_deref(), Some("A")); }
}

#[def_test]
fn parse_prop_line_skips_comments_and_trims() {
    assert_eq!(parse_prop_line("# comment"), None);
    assert_eq!(parse_prop_line("   "), None);
    assert_eq!(parse_prop_line("import /other.prop"), None);
    assert_eq!(
        parse_prop_line("ro.build.id = ABC "),
        Some(("ro.build.id", "ABC"))
    );
    assert_eq!(parse_prop_line("a=b=c"), Some(("a", "b=c")));
}

#[def_test]
fn apply_prop_lines_first_ro_wins() {
    let area = area();
    let data = b"# header\nro.build.id=ABC\nro.build.id=XYZ\npersist.sys.tz=UTC\n";
    let applied = apply_prop_lines(&area, &NoWake, data);
    // ro.build.id once (second is read-only), persist.sys.tz once.
    assert_eq!(applied, 2);
    { let v = get_str(&area, "ro.build.id"); assert_eq!(v.as_deref(), Some("ABC")); }
    { let v = get_str(&area, "persist.sys.tz"); assert_eq!(v.as_deref(), Some("UTC")); }
}

#[def_test]
fn property_service_endpoint_drives_area() {
    let service = PropertyService::new(Arc::new(area()), Arc::new(NoWake));
    assert_eq!(service.set("persist.ep", "1"), PROP_SUCCESS);
    let mut buf = v2("persist.ep", "2");
    let reply = service.handle(&mut buf).unwrap();
    assert_eq!(reply_status(&reply), PROP_SUCCESS);
    assert_eq!(
        service
            .get("persist.ep")
            .unwrap()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        Some(String::from("2"))
    );
    assert_eq!(service.apply_lines(b"persist.lines=yes\n"), 1);
}

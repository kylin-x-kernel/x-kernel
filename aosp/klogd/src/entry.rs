// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android log record format: `android_log_header_t` (liblog write) and
//! `logger_entry` v4 (logcat read).
//!
//! Mirrors zeroemu's Apache-2.0 `src/kernel/logd.rs` record handling.

use alloc::{string::String, vec::Vec};

/// Number of log buffers (main, system, radio, events, crash, stats, security,
/// kernel).
pub const LOG_ID_MAX: u8 = 8;
/// Buffers with binary payloads (events, stats, security): kept, not printed.
pub const BINARY: u32 = (1 << 2) | (1 << 5) | (1 << 6);
/// `sizeof(android_log_header_t)`: lid u8, tid u16, sec u32, nsec u32.
pub const HEADER: usize = 11;
/// `sizeof(logger_entry)` v4 header readers receive.
pub const ENTRY_HEADER: usize = 28;
/// `LOGGER_ENTRY_MAX_PAYLOAD`.
pub const PAYLOAD_MAX: usize = 4068;

/// One parsed log record.
#[derive(Clone)]
pub struct Entry {
    /// Log buffer id.
    pub lid: u8,
    /// Sender process id.
    pub pid: i32,
    /// Sender thread id.
    pub tid: u32,
    /// Realtime seconds.
    pub sec: u32,
    /// Realtime nanoseconds.
    pub nsec: u32,
    /// Sender uid.
    pub uid: u32,
    /// Sender gid (SCM_CREDENTIALS; not carried in the v4 reader packet).
    pub gid: u32,
    /// Record payload (text: priority u8, tag\0, message\0).
    pub payload: Vec<u8>,
}

fn le32(b: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(..4)?.try_into().ok()?))
}

fn cstr(b: &[u8]) -> (&[u8], &[u8]) {
    match b.iter().position(|&c| c == 0) {
        Some(n) => (&b[..n], &b[n + 1..]),
        None => (b, &[]),
    }
}

impl Entry {
    /// Parses a datagram written to logdw by process `pid`/`uid`.
    ///
    /// Returns `None` for a short header or an out-of-range buffer id.
    pub fn parse(data: &[u8], pid: i32, uid: u32) -> Option<Entry> {
        Self::parse_with_cred(data, pid, uid, 0)
    }

    /// Parses a datagram with the sender's full `SCM_CREDENTIALS` identity.
    pub fn parse_with_cred(data: &[u8], pid: i32, uid: u32, gid: u32) -> Option<Entry> {
        if data.len() <= HEADER || data[0] >= LOG_ID_MAX {
            return None;
        }
        Some(Entry {
            lid: data[0],
            pid,
            tid: u16::from_le_bytes([data[1], data[2]]) as u32,
            sec: le32(&data[3..])?,
            nsec: le32(&data[7..])?,
            uid,
            gid,
            payload: data[HEADER..data.len().min(HEADER + PAYLOAD_MAX)].to_vec(),
        })
    }

    /// Serializes the record as a `logger_entry` v4 packet for logdr readers.
    pub fn packet(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(ENTRY_HEADER + self.payload.len());
        p.extend_from_slice(&(self.payload.len() as u16).to_le_bytes());
        p.extend_from_slice(&(ENTRY_HEADER as u16).to_le_bytes());
        p.extend_from_slice(&self.pid.to_le_bytes());
        p.extend_from_slice(&self.tid.to_le_bytes());
        p.extend_from_slice(&self.sec.to_le_bytes());
        p.extend_from_slice(&self.nsec.to_le_bytes());
        p.extend_from_slice(&(self.lid as u32).to_le_bytes());
        p.extend_from_slice(&self.uid.to_le_bytes());
        p.extend_from_slice(&self.payload);
        p
    }

    /// Renders a text record like `logcat -v threadtime`, or `None` for binary
    /// buffers or a priority below `level`.
    pub fn text(&self, level: u8) -> Option<String> {
        if BINARY & (1 << self.lid) != 0 {
            return None;
        }
        let (&prio, rest) = self.payload.split_first()?;
        if prio < level {
            return None;
        }
        let (tag, rest) = cstr(rest);
        let (msg, _) = cstr(rest);
        let p = b"??VDIWEFS".get(prio as usize).copied().unwrap_or(b'?') as char;
        let tag = String::from_utf8_lossy(tag);
        let msg = String::from_utf8_lossy(msg);
        let millis = self.nsec / 1_000_000;
        let mut out = String::new();
        for line in msg.trim_end_matches('\n').split('\n') {
            out += &alloc::format!(
                "{:5}.{:03} {:5} {:5} {p} {tag}: {line}\n",
                self.sec,
                millis,
                self.pid,
                self.tid
            );
        }
        Some(out)
    }
}

unittest::path_mod_test!(tests, "../ut-tests/entry.rs");

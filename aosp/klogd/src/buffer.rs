// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Log ring buffer, reader filters and the logd control surface.
//!
//! Pure state and parsing, unit-tested without sockets. The socket service
//! layer (`service.rs`) drives these methods. Mirrors zeroemu's Apache-2.0
//! `src/kernel/logd.rs`.

use alloc::{
    collections::VecDeque,
    string::{String, ToString},
    vec::Vec,
};

use ksync::Mutex;

use crate::entry::{ENTRY_HEADER, Entry, LOG_ID_MAX};

/// What each buffer reports as its size; all buffers share one ring of this
/// times the buffer count.
pub const BUFFER_SIZE: usize = 256 << 10;
/// Total ring capacity in payload bytes.
pub const RING_CAP: usize = BUFFER_SIZE * LOG_ID_MAX as usize;

/// A reader's selection criteria.
#[derive(Clone, Copy)]
pub struct Filter {
    /// Bitmask of accepted buffer ids.
    pub lids: u32,
    /// Accepted pid, or 0 for any.
    pub pid: i32,
    /// Earliest accepted (sec, nsec).
    pub start: (u32, u32),
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            lids: u32::MAX,
            pid: 0,
            start: (0, 0),
        }
    }
}

impl Filter {
    /// Whether `e` passes this filter.
    pub fn wants(&self, e: &Entry) -> bool {
        self.lids & (1 << e.lid) != 0
            && (self.pid == 0 || self.pid == e.pid)
            && (e.sec, e.nsec) >= self.start
    }
}

/// The reply to one logdr reader command.
pub struct ReaderReply {
    /// Packets to send immediately (the dump).
    pub packets: Vec<Vec<u8>>,
    /// Whether to close the connection after the dump (`dumpAndClose`).
    pub close: bool,
    /// The filter for live streaming (when not closing).
    pub filter: Filter,
}

struct Inner {
    entries: VecDeque<Entry>,
    bytes: usize,
}

/// The kernel-side logd state: one shared ring buffer.
pub struct Logd {
    inner: Mutex<Inner>,
}

impl Logd {
    /// Creates an empty logd.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: VecDeque::new(),
                bytes: 0,
            }),
        }
    }

    /// Ingests one logdw datagram, returning the parsed record for the tap.
    ///
    /// Malformed datagrams are ignored (`None`). The ring evicts oldest records
    /// once the payload byte cap is exceeded.
    pub fn ingest(&self, data: &[u8], pid: i32, uid: u32, gid: u32) -> Option<Entry> {
        let e = Entry::parse_with_cred(data, pid, uid, gid)?;
        let mut inner = self.inner.lock();
        inner.bytes += e.payload.len();
        inner.entries.push_back(e.clone());
        while inner.bytes > RING_CAP {
            let Some(old) = inner.entries.pop_front() else {
                break;
            };
            inner.bytes -= old.payload.len();
        }
        Some(e)
    }

    /// Handles one logdr reader command, producing the dump packets.
    pub fn reader_command(&self, data: &[u8]) -> ReaderReply {
        let cmd = String::from_utf8_lossy(cstr(data).0).into_owned();
        let mut filter = Filter::default();
        let mut tail = 0usize;
        for word in cmd.split_whitespace() {
            if let Some(v) = word.strip_prefix("lids=") {
                filter.lids = v
                    .split(',')
                    .filter_map(|id| id.parse::<u8>().ok())
                    .filter(|&id| id < LOG_ID_MAX)
                    .fold(0, |m, id| m | (1 << id));
            } else if let Some(v) = word.strip_prefix("tail=") {
                tail = v.parse().unwrap_or(0);
            } else if let Some(v) = word.strip_prefix("pid=") {
                filter.pid = v.parse().unwrap_or(0);
            } else if let Some(v) = word.strip_prefix("start=") {
                let (s, ns) = v.split_once('.').unwrap_or((v, "0"));
                filter.start = (s.parse().unwrap_or(0), ns.parse().unwrap_or(0));
            }
        }
        let inner = self.inner.lock();
        let matching: Vec<&Entry> = inner.entries.iter().filter(|e| filter.wants(e)).collect();
        let skip = if tail > 0 {
            matching.len().saturating_sub(tail)
        } else {
            0
        };
        let packets = matching[skip..].iter().map(|e| e.packet()).collect();
        ReaderReply {
            packets,
            close: cmd.starts_with("dumpAndClose"),
            filter,
        }
    }

    /// Packets matching `filter`, for pushing to live stream readers.
    pub fn matching_packets(&self, filter: &Filter) -> Vec<Vec<u8>> {
        let inner = self.inner.lock();
        inner
            .entries
            .iter()
            .filter(|e| filter.wants(e))
            .map(|e| e.packet())
            .collect()
    }

    /// Clears records whose buffer id is in `lids`.
    pub fn clear(&self, lids: u32) {
        let mut inner = self.inner.lock();
        inner.entries.retain(|e| lids & (1 << e.lid) == 0);
        inner.bytes = inner.entries.iter().map(|e| e.payload.len()).sum();
    }

    /// Bytes used (header + payload) by records whose buffer id is in `lids`.
    pub fn used(&self, lids: u32) -> usize {
        let inner = self.inner.lock();
        inner
            .entries
            .iter()
            .filter(|e| lids & (1 << e.lid) != 0)
            .map(|e| ENTRY_HEADER + e.payload.len())
            .sum()
    }

    /// Number of stored records.
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    /// Whether no records are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Answers one logd control command (NUL-terminated request, NUL-terminated
    /// reply).
    pub fn control(&self, cmd: &str) -> String {
        let mut words = cmd.split_whitespace();
        let verb = words.next().unwrap_or("");
        // Buffer ids are sent as signed numbers; -1 means all of them.
        let lids = match words.next().and_then(|w| w.parse::<i64>().ok()) {
            Some(id) if (0..LOG_ID_MAX as i64).contains(&id) => 1u32 << id,
            _ => u32::MAX,
        };
        match verb {
            "clear" => {
                self.clear(lids);
                "success".to_string()
            }
            "getLogSize" => BUFFER_SIZE.to_string(),
            "getLogSizeUsed" | "getLogSizeReadable" => self.used(lids).to_string(),
            "setLogSize" | "setPruneList" | "reinit" => "success".to_string(),
            "getPruneList" => String::new(),
            "getStatistics" => alloc::format!(
                "klogd: {} bytes in {} entries\n",
                self.used(u32::MAX),
                self.len()
            ),
            _ => "Invalid".to_string(),
        }
    }
}

impl Default for Logd {
    fn default() -> Self {
        Self::new()
    }
}

fn cstr(b: &[u8]) -> (&[u8], &[u8]) {
    match b.iter().position(|&c| c == 0) {
        Some(n) => (&b[..n], &b[n + 1..]),
        None => (b, &[]),
    }
}

unittest::path_mod_test!(tests, "../ut-tests/buffer.rs");

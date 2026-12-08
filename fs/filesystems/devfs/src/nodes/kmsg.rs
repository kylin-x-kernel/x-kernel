// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/kmsg` — the Linux kernel-message device (char 1:11).
//!
//! Android's `init` (and `logd`) write their boot log to `/dev/kmsg` rather than
//! to the `log` crate's macros, so without this node init's messages never reach
//! the serial console and a boot stall is invisible. This node provides the two
//! halves of the Linux `devkmsg` ABI that bring-up needs:
//!
//! * **write** — parse the optional `<pri>` prefix (`facility*8 + level`), record
//!   the message into the kernel log ring, and route it to the console. The
//!   console path is *forced* when the active console filter would otherwise
//!   suppress the record, so init's `KERN_INFO` lines appear on serial even on a
//!   `warn` image (the diagnostic requirement).
//! * **read** — walk the kernel log ring from a per-open sequence cursor and
//!   emit records in the Linux `<pri>,seq,timestamp_usec,flags;message` shape.
//!
//! ## Bring-up limitations (documented, not silent)
//!
//! * The ring stores X-Kernel's own `<level>` numbering and a `[time …]` prefix;
//!   read maps the level back to a Linux priority and keeps the bracketed prefix
//!   as part of the message body. Facility is reported as `0` (the ring does not
//!   track it) and the timestamp as `0` (the ring body carries its own clock).
//! * `poll` readiness is recomputed from the ring's newest sequence number, but
//!   the wake source is only notified on `/dev/kmsg` **writes**; a record emitted
//!   through the kernel's own `log` macros does not yet wake a parked poller
//!   (that needs a log-ring notification hook in `klogger`, outside this node).
//! * `llseek` is not yet wired to the sequence cursor; reads always advance the
//!   per-open cursor. `logd`'s sequential read path works; seek-based replay is a
//!   follow-up.
//! * **Console rate-limiting (G38c).** Userspace daemons can emit the same line
//!   thousands of times (e.g. libselinux's `Unknown class property_service` while
//!   the binary policydb is stored raw and the class tree is empty). At 38400
//!   baud each console line costs ~20 ms, so a flood adds seconds of boot latency
//!   and can trip the system_server Watchdog. The write path therefore forwards
//!   a given message body to the console at most once per [`CONSOLE_WINDOW_NS`],
//!   printing a periodic "repeated N times" summary when the window reopens. The
//!   kernel log ring still captures **every** write (so `logd`/`dmesg` readers
//!   lose nothing); only the serial console forwarding is deduplicated. To make
//!   the ring capture independent of the console filter, the `kmsg` log target
//!   is pinned to `off` (ring-only) and this node owns the console forwarding.
//!   This does not touch SELinux semantics or the kernel's own log macros.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use klazy::Lazy;
use kpoll::{IoEvents, PollContext, PollRegisterError, PollSet};
use ksync::{Mutex, static_lock};
use kvfs::{
    DeviceFileOps, DeviceId, DirMapping, NodeFlags, SimpleFs, VfsError, VfsFile, VfsFileBuilder,
    VfsInode, VfsResult,
};
use log::Level;

use crate::{DeviceFile, add_device_entry};

/// Linux `/dev/kmsg` is character device 1:11.
const KMSG_DEVICE: DeviceId = DeviceId::new(1, 11);

/// Wakes pollers parked on `/dev/kmsg` when a message is written.
static KMSG_POLL: Lazy<PollSet> = Lazy::new(PollSet::new);

/// Newest sequence number observed after a `/dev/kmsg` write, so a poller can
/// tell that a write produced a record without re-reading the ring.
static KMSG_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Console dedup window: a repeated message body is forwarded to the serial
/// console at most once per this interval (nanoseconds).
const CONSOLE_WINDOW_NS: u64 = 5_000_000_000;

/// Number of distinct message bodies the console rate-limiter tracks. A small
/// fixed table is enough: boot spam is a handful of distinct lines repeated.
const CONSOLE_SLOTS: usize = 16;

/// One tracked message body: its content hash, the last console-forward time,
/// and how many repeats were suppressed since then.
#[derive(Clone, Copy)]
struct ConsoleSlot {
    hash: u64,
    last_ns: u64,
    suppressed: u32,
}

impl ConsoleSlot {
    const EMPTY: Self = Self {
        hash: 0,
        last_ns: 0,
        suppressed: 0,
    };
}

// Serial-console rate-limit state for userspace `/dev/kmsg` writes.
static_lock! {
    static CONSOLE_LIMIT: Mutex<[ConsoleSlot; CONSOLE_SLOTS]> =
        Mutex::new([ConsoleSlot::EMPTY; CONSOLE_SLOTS]);
}

/// FNV-1a content hash used to identify a repeated message body.
fn msg_hash(msg: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in msg.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // A zero hash would collide with the empty-slot sentinel; fold it away.
    hash | 1
}

/// Decides whether `msg` may be forwarded to the console now, and returns the
/// number of repeats suppressed since the previous forward (for a summary line).
///
/// The first occurrence forwards immediately; repeats inside the window are
/// suppressed; when the window reopens the next occurrence forwards again and
/// reports how many were suppressed. The ring capture is unaffected.
fn console_allow(msg: &str) -> (bool, u32) {
    let hash = msg_hash(msg);
    let now = khal::time::monotonic_time_nanos();
    let mut slots = CONSOLE_LIMIT.lock();

    if let Some(slot) = slots.iter_mut().find(|slot| slot.hash == hash) {
        if now.saturating_sub(slot.last_ns) < CONSOLE_WINDOW_NS {
            slot.suppressed = slot.suppressed.saturating_add(1);
            return (false, 0);
        }
        let repeats = slot.suppressed;
        slot.last_ns = now;
        slot.suppressed = 0;
        return (true, repeats);
    }

    // New body: claim an empty slot, or evict the least-recently-forwarded one.
    let Some(victim) = slots.iter_mut().min_by_key(|slot| slot.last_ns) else {
        return (true, 0);
    };
    *victim = ConsoleSlot {
        hash,
        last_ns: now,
        suppressed: 0,
    };
    (true, 0)
}

/// Pins the `kmsg` log target to ring-only (`off`) so [`emit`] can capture every
/// record into the ring while owning the console forwarding itself.
///
/// Returns `true` when the target is ring-only. Idempotent and self-healing: a
/// runtime `loglevel=` change drops per-target rules, so the rule is re-added on
/// the next write. Preserves every other target rule and the console default.
fn ensure_kmsg_ring_only() -> bool {
    let mut buf = [0u8; 256];
    let Some(len) = klogger::filter_spec(&mut buf) else {
        return false;
    };
    let Ok(spec) = core::str::from_utf8(&buf[..len]) else {
        return false;
    };
    if spec.split_ascii_whitespace().any(|tok| tok == "kmsg=off") {
        return true;
    }
    let mut next = String::from(spec);
    next.push_str(" kmsg=off");
    klogger::set_filter_spec(&next).is_ok()
}

/// Per-open read cursor: the sequence number of the next record to return.
///
/// `0` means "start from the oldest record still in the ring" (Linux
/// `devkmsg_open` initializes `seq` to 0 and the first read resolves it to the
/// oldest available record).
struct KmsgOpen {
    cursor: ksync::Mutex<u64>,
}

/// Maps a Linux syslog level (`0..=7`, emerg..debug) to the `log` crate level.
fn linux_level_to_log(level: u8) -> Level {
    match level {
        0..=3 => Level::Error, // emerg / alert / crit / err
        4 => Level::Warn,      // warning
        5 | 6 => Level::Info,  // notice / info
        _ => Level::Debug,     // debug
    }
}

/// Maps X-Kernel's ring level numbering (`1..=5`, error..trace) back to a Linux
/// priority for the read path. Facility is 0, so the priority is just the level.
fn xkernel_level_to_linux_pri(xlevel: u8) -> u8 {
    match xlevel {
        1 => 3, // error
        2 => 4, // warn
        3 => 6, // info
        4 => 7, // debug
        _ => 7, // trace -> debug
    }
}

/// The `log::LevelFilter` for a level, to compare against the console default.
fn level_filter_of(level: Level) -> log::LevelFilter {
    match level {
        Level::Error => log::LevelFilter::Error,
        Level::Warn => log::LevelFilter::Warn,
        Level::Info => log::LevelFilter::Info,
        Level::Debug => log::LevelFilter::Debug,
        Level::Trace => log::LevelFilter::Trace,
    }
}

/// Parses an optional leading `<pri>` prefix, returning `(level, rest)`.
///
/// Linux `devkmsg_write` accepts `<N>` (the priority, `facility*8 + level`); a
/// message without one defaults to `KERN_INFO` (6). Anything malformed after the
/// `<` is treated as part of the message, not a prefix.
fn split_prefix(buf: &[u8]) -> (u8, &[u8]) {
    if buf.first() == Some(&b'<') {
        let mut end = 1;
        while end < buf.len() && buf[end].is_ascii_digit() && end <= 4 {
            end += 1;
        }
        if end > 1
            && end < buf.len()
            && buf[end] == b'>'
            && let Ok(text) = core::str::from_utf8(&buf[1..end])
            && let Ok(pri) = text.parse::<u8>()
        {
            return (pri & 7, &buf[end + 1..]);
        }
    }
    (6, buf)
}

/// Records one message into the ring and forwards it to the console, subject to
/// the repeat rate-limit. The ring captures every write; the console is deduped.
fn emit(level: Level, msg: &str) {
    let ring_only = ensure_kmsg_ring_only();

    // Ring capture. When the `kmsg` target is pinned to `off` this records into
    // the ring without touching the console; otherwise it behaves like the
    // kernel's own macros (ring + filtered console).
    log::log!(target: "kmsg", level, "{}", msg);

    if ring_only {
        // This node owns the console forwarding: dedup repeated bodies so a
        // userspace flood cannot stall the serial console (G38c).
        let (allow, repeats) = console_allow(msg);
        if allow {
            if repeats > 0 {
                let _ = klogger::print_fmt(format_args!(
                    "kmsg: last message repeated {repeats} times\n"
                ));
            }
            let _ = klogger::print_fmt(format_args!("{msg}\n"));
        }
    } else if level_filter_of(level) > klogger::current_log_level() {
        // Fallback (filter rule could not be installed): guarantee the console
        // for levels the active filter would suppress, as before.
        let _ = klogger::print_fmt(format_args!("{msg}\n"));
    }

    // Publish a write so a parked poller rechecks readiness.
    let mut probe = [0u8; 512];
    let (_, newest) = klogger::logbuf_read_newest_seq(&mut probe);
    KMSG_WRITE_SEQ.store(newest, Ordering::Release);
    KMSG_POLL.wake();
}

/// The newest record sequence number currently in the ring (0 when empty).
fn newest_seq() -> u64 {
    let mut probe = [0u8; 512];
    klogger::logbuf_read_newest_seq(&mut probe).1
}

struct KmsgNode;

impl DeviceFileOps for KmsgNode {
    fn open(&self, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        file.set_private_data(Arc::new(KmsgOpen {
            cursor: ksync::Mutex::new(0),
        }));
        Ok(())
    }

    fn supports_read(&self) -> bool {
        true
    }

    fn supports_write(&self) -> bool {
        true
    }

    fn read(&self, file: &VfsFile, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        let open = file
            .private_data_get::<KmsgOpen>()
            .ok_or(VfsError::InvalidInput)?;
        if buf.is_empty() {
            return Ok(0);
        }

        // Fetch the newest contiguous window of whole records. The ring keeps
        // bodies only; each record's sequence number is reconstructed from the
        // window's newest sequence (the window is a contiguous run).
        let mut window = alloc::vec![0u8; 16 * 1024];
        let (len, newest) = klogger::logbuf_read_newest_seq(&mut window);
        if len == 0 || newest == 0 {
            return Err(VfsError::from(kerrno::LinuxError::EAGAIN));
        }
        let records: Vec<&[u8]> = window[..len]
            .split(|&b| b == b'\n')
            .filter(|r| !r.is_empty())
            .collect();
        let count = records.len() as u64;
        let oldest = newest + 1 - count;

        let mut cursor = open.cursor.lock();
        let mut start = *cursor;
        if start == 0 || start < oldest {
            start = oldest;
        }
        if start > newest {
            return Err(VfsError::from(kerrno::LinuxError::EAGAIN));
        }

        let mut written = 0usize;
        let mut seq = start;
        while seq <= newest {
            let record = records[(seq - oldest) as usize];
            // Strip X-Kernel's `<level>` prefix; keep the rest as the body.
            let (xlevel, body) = match record.first() {
                Some(b'<') => {
                    let close = record.iter().position(|&b| b == b'>').unwrap_or(0);
                    let lvl = record
                        .get(1..close)
                        .and_then(|d| core::str::from_utf8(d).ok())
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or(3);
                    (lvl, &record[close + 1..])
                }
                _ => (3, record),
            };
            let pri = xkernel_level_to_linux_pri(xlevel);
            // Linux shape: <pri>,seq,timestamp_usec,flags;message\n
            let header = alloc::format!("<{pri},{seq},0,-;");
            let line_len = header.len() + body.len() + 1;
            if written + line_len > buf.len() {
                if written == 0 {
                    // Even one record does not fit: Linux reports EINVAL.
                    return Err(VfsError::InvalidInput);
                }
                break;
            }
            buf[written..written + header.len()].copy_from_slice(header.as_bytes());
            written += header.len();
            buf[written..written + body.len()].copy_from_slice(body);
            written += body.len();
            buf[written] = b'\n';
            written += 1;
            seq += 1;
        }
        *cursor = seq;
        Ok(written)
    }

    fn write(&self, _file: &VfsFile, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (level, rest) = split_prefix(buf);
        // One record per write; drop a trailing newline (the ring adds its own).
        let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
        let msg = core::str::from_utf8(rest).map_err(|_| VfsError::InvalidInput)?;
        emit(linux_level_to_log(level), msg);
        Ok(buf.len())
    }

    fn poll(&self, file: &VfsFile) -> Option<IoEvents> {
        // Writable at all times; readable when a record newer than the cursor
        // exists (a write, or any kernel record still in the ring).
        let mut events = IoEvents::OUT | IoEvents::WRNORM;
        let cursor = file
            .private_data_get::<KmsgOpen>()
            .map(|open| *open.cursor.lock())
            .unwrap_or(0);
        let newest = newest_seq().max(KMSG_WRITE_SEQ.load(Ordering::Acquire));
        if newest > cursor {
            events |= IoEvents::IN | IoEvents::RDNORM;
        }
        Some(events)
    }

    fn register_poll(
        &self,
        _file: &VfsFile,
        context: &mut PollContext<'_>,
        _events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        context.register(&KMSG_POLL)?;
        Ok(())
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
}

pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    add_device_entry(
        root,
        "kmsg",
        DeviceFile::new_character(fs, KMSG_DEVICE, Arc::new(KmsgNode)),
    );
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Gated logd-payload capture for boot-progress diagnosis (`xkernel.g42log=1`).
//!
//! Android's system_server reports boot phases, Watchdog blocked-thread dumps,
//! and monitor-contention warnings through liblog (`writev` to the logd
//! socket), which never reaches the kernel console. This module snapshots the
//! first bytes of user write/writev/sendto payloads and prints the ones that
//! carry boot-progress markers, so a stalled `systemReady` can be localized to
//! the exact Watchdog subject / blocked thread without ptrace.
//!
//! Diagnostic-only: gated off by default (one relaxed load on the write path),
//! read-only with respect to user memory, and bounded to a small per-call copy.

use core::{
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

/// Set once at init from the kernel cmdline; the write path only reads it.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// `xkernel.logtap=<V|D|I|W|E|F>`: decode liblog records written to logd
/// (`writev(logdw, [header, prio, tag, msg], 4)`) and print those at or above
/// the given Android priority to the console — a logcat without adb. 0 = off.
static LOGTAP: AtomicU8 = AtomicU8::new(0);

/// Maximum payload bytes inspected per call. Boot markers (Watchdog subject,
/// boot phase, contention owner) appear within the first line of a log record.
const CAP_BYTES: usize = 4096;

/// Markers that identify boot-progress / stall diagnostics in logd payloads.
const MARKERS: &[&str] = &[
    "Watchdog",
    "Subject:",
    "OnBootPhase",
    "boot_completed",
    "Long monitor",
    "Slow operation",
    "Slow Looper",
    "Blocked",
    "blocked",
    "held by",
    "Waiting",
    "SystemServer",
    "systemReady",
    "installSystemProviders",
    "Fatal",
    "FATAL",
    "am_proc",
    "Boot is finished",
    "Enabled",
    "dex2oat",
    // ART thread-dump lines (Watchdog blocked-thread stacks) and thread
    // headers, so the full dump of a stalled system_server is captured.
    "runtime.cc",
    "prio=",
    "PermissionPolicy",
    "Blocked in handler",
    "waiting to lock",
    "held by thread",
    "locked",
    "main\"",
    "at com.android",
    "at android.",
    "at java.",
    "native:",
    "Sleeping",
    "Waiting on",
    "Waited",
];

/// Arms the capture when `xkernel.g42log=1` is on the kernel cmdline.
#[macros::register_init]
fn register_g42cap() {
    let on = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g42log=1");
    ENABLED.store(on, Ordering::Relaxed);
    let tap = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("xkernel.logtap="))
        .map(|level| match level {
            "V" => 2,
            "D" => 3,
            "I" => 4,
            "E" => 6,
            "F" => 7,
            _ => 5,
        })
        .unwrap_or(0);
    LOGTAP.store(tap, Ordering::Relaxed);
}

/// Decodes a liblog logd record (`[header, prio, tag, msg]`) and prints it
/// when its priority reaches the `xkernel.logtap` threshold.
fn logtap_record(iovs: &[(usize, usize)]) {
    let threshold = LOGTAP.load(Ordering::Relaxed);
    let [_, (prio_ptr, 1), (tag_ptr, tag_len), (msg_ptr, msg_len)] = *iovs else {
        return;
    };
    let mut prio = [MaybeUninit::<u8>::uninit(); 1];
    if !read_user(prio_ptr, &mut prio) {
        return;
    }
    // SAFETY: `read_user` succeeded, initializing the single byte.
    let prio = unsafe { prio[0].assume_init() };
    if prio < threshold {
        return;
    }
    const TAG_MAX: usize = 64;
    const MSG_MAX: usize = 6000;
    let mut tag = [MaybeUninit::<u8>::uninit(); TAG_MAX];
    let mut msg = [MaybeUninit::<u8>::uninit(); MSG_MAX];
    let tn = tag_len.min(TAG_MAX);
    let mn = msg_len.min(MSG_MAX);
    if !read_user(tag_ptr, &mut tag[..tn]) || !read_user(msg_ptr, &mut msg[..mn]) {
        return;
    }
    // SAFETY: both reads succeeded, initializing `tn` / `mn` bytes.
    let tag = unsafe { core::slice::from_raw_parts(tag.as_ptr().cast::<u8>(), tn) };
    // SAFETY: as above.
    let msg = unsafe { core::slice::from_raw_parts(msg.as_ptr().cast::<u8>(), mn) };
    let trim = |b: &[u8]| -> alloc::string::String {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        alloc::string::String::from_utf8_lossy(&b[..end]).replace('\n', " | ")
    };
    let level = match prio {
        2 => 'V',
        3 => 'D',
        4 => 'I',
        5 => 'W',
        6 => 'E',
        7 => 'F',
        _ => '?',
    };
    let tid = kprocess::current_user_tid();
    warn!("LOGTAP {level} {tid} {}: {}", trim(tag), trim(msg));
}

/// Fault-protected read of up to `buf.len()` user bytes.
fn read_user(addr: usize, buf: &mut [MaybeUninit<u8>]) -> bool {
    // `read_vm_bytes` is fault-protected (exception table); on success it
    // initializes exactly `buf.len()` bytes.
    osvm::read_vm_bytes(addr as *const u8, buf).is_ok()
}

/// Prints the payload when it carries a boot-progress marker.
fn report(fd: usize, bytes: &[u8]) {
    let text = match core::str::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => {
            let valid = e.valid_up_to();
            if valid == 0 {
                return;
            }
            // SAFETY: `valid_up_to` guarantees the prefix is valid UTF-8.
            unsafe { core::str::from_utf8_unchecked(&bytes[..valid]) }
        }
    };
    if !MARKERS.iter().any(|m| text.contains(m)) {
        return;
    }
    let tid = kprocess::current_user_tid();
    let end = text.len().min(CAP_BYTES);
    warn!("G42CAP tid={tid} fd={fd} {}", &text[..end]);
}

/// Captures a `write(fd, buf, len)` payload.
pub(crate) fn capture_write(fd: usize, buf: usize, len: usize) {
    if !ENABLED.load(Ordering::Relaxed) || len == 0 {
        return;
    }
    let n = len.min(CAP_BYTES);
    let mut scratch = [MaybeUninit::<u8>::uninit(); CAP_BYTES];
    if read_user(buf, &mut scratch[..n]) {
        // SAFETY: `read_user` succeeded, initializing `scratch[..n]`.
        let bytes = unsafe { core::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), n) };
        report(fd, bytes);
    }
}

/// Captures the first iovecs of a `writev(fd, iov, iovcnt)` payload. liblog
/// may split the record header and message body across separate iovecs, so
/// each of the first few segments is inspected.
pub(crate) fn capture_writev(fd: usize, iov: usize, iovcnt: usize) {
    if iovcnt == 4 && LOGTAP.load(Ordering::Relaxed) != 0 {
        let mut desc = [MaybeUninit::<u8>::uninit(); 16 * 4];
        if read_user(iov, &mut desc) {
            // SAFETY: `read_user` returned true, so it initialized every byte
            // of `desc` (four `iovec { base, len }` pairs).
            let bytes =
                unsafe { core::slice::from_raw_parts(desc.as_ptr().cast::<u8>(), desc.len()) };
            let word = |offset: usize| {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[offset..offset + 8]);
                usize::from_ne_bytes(raw)
            };
            let mut iovs = [(0usize, 0usize); 4];
            for (i, slot) in iovs.iter_mut().enumerate() {
                *slot = (word(i * 16), word(i * 16 + 8));
            }
            logtap_record(&iovs);
        }
    }
    if !ENABLED.load(Ordering::Relaxed) || iovcnt == 0 {
        return;
    }
    capture_iovecs(fd, iov, iovcnt);
}

/// Reads up to 8 iovec descriptors and reports the first 4 non-empty segments.
fn capture_iovecs(fd: usize, iov: usize, iovcnt: usize) {
    // x86_64/aarch64/riscv64/loongarch64 `struct iovec` = { base, len }, 16B.
    let n = iovcnt.min(8);
    let mut desc = [MaybeUninit::<u8>::uninit(); 16 * 8];
    if !read_user(iov, &mut desc[..n * 16]) {
        return;
    }
    for i in 0..n {
        // SAFETY: `read_user` succeeded, initializing `n * 16` bytes; each
        // `iovec` is two pointer-sized fields (`[usize; 2]`).
        let iov_ptr = unsafe { desc.as_ptr().cast::<[usize; 2]>().add(i) };
        // SAFETY: `iov_ptr` addresses an initialized `iovec` slot; read unaligned.
        let pair = unsafe { iov_ptr.read_unaligned() };
        let (base, len) = (pair[0], pair[1]);
        if len > 0 {
            capture_write(fd, base, len);
        }
    }
}

/// Captures a `sendto(fd, buf, len, ...)` payload.
pub(crate) fn capture_sendto(fd: usize, buf: usize, len: usize) {
    capture_write(fd, buf, len);
}

/// Captures a `sendmsg(fd, msghdr, flags)` payload via the message's iovecs.
pub(crate) fn capture_sendmsg(fd: usize, msghdr: usize) {
    if !ENABLED.load(Ordering::Relaxed) || msghdr == 0 {
        return;
    }
    // `struct user_msghdr` (64-bit): msg_name@0, msg_namelen@8, msg_iov@16,
    // msg_iovlen@24, msg_control@32, msg_controllen@40, msg_flags@48.
    let mut hdr = [MaybeUninit::<u8>::uninit(); 32];
    if !read_user(msghdr, &mut hdr) {
        return;
    }
    // SAFETY: `read_user` succeeded, initializing 32 bytes = four pointer-sized
    // fields; `msg_iov`@16 and `msg_iovlen`@24 are fields[2] and fields[3].
    let fields = unsafe { hdr.as_ptr().cast::<[usize; 4]>().read_unaligned() };
    let (iov, iovcnt) = (fields[2], fields[3]);
    if iovcnt > 0 {
        capture_iovecs(fd, iov, iovcnt);
    }
}

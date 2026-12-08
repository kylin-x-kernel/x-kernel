// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Lightweight FATAL-only logd capture (`xkernel.g57cap=1`).
//!
//! G57: the clean-probe `system_server` intermittent Java fatal exit (exit code
//! 256 = `System.exit(1)`) leaves no tombstone (`crash_dump64` needs ptrace,
//! ENOSYS). The full `g42cap` capture inspects *every* `write` of *every*
//! process (a 4 KiB user copy + marker scan), which perturbs the goldfish-pipe
//! graphics command hot path and re-manifests the surfaceflinger registration
//! timing race (the G56 Heisenbug). This module avoids that perturbation:
//!
//! * It hooks only `writev`/`sendto`/`sendmsg` — the socket writes liblog uses
//!   to reach logd — and **never plain `write`**, which is the goldfish-pipe
//!   command path the graphics spin uses. The graphics command hot path is
//!   therefore not instrumented at all.
//! * It scans only a small FATAL/exception marker set, copies at most 2 KiB,
//!   and stops after a bounded number of reports, so steady-state overhead is
//!   one relaxed load once the budget is spent.
//!
//! Diagnostic-only: gated off by default, read-only with respect to user
//! memory, bounded per-call copy.

use core::{
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Remaining report budget; decremented per printed record, capture stops at 0.
static BUDGET: AtomicUsize = AtomicUsize::new(0);
/// Learned `system_server` pid. Plain `write` is only inspected for this pid,
/// so the goldfish-pipe graphics command hot path (surfaceflinger/hwcomposer/
/// RenderEngine, different pids, plain `write`/`read`) is never copied.
static TARGET_PID: AtomicUsize = AtomicUsize::new(0);
/// When set (`xkernel.g57all=1`), print every logd record from the learned
/// system_server pid (no marker filter) to see its full output before a crash.
static ALL: AtomicBool = AtomicBool::new(false);
/// Learned `surfaceflinger` pid. G58: surfaceflinger exits 256 (exit(1)) every
/// boot cycle, starving `DisplayManagerService.<init>` of the
/// `getCompositionColorSpaces` binder reply. Its fatal logd record is a socket
/// write (writev/sendmsg/sendmmsg), NOT the goldfish-pipe plain-`write` command
/// path, so capturing it does not perturb the graphics timing (G56 Heisenbug).
static SF_PID: AtomicUsize = AtomicUsize::new(0);
/// When set (`xkernel.g57sf=1`), print every logd socket-write record from the
/// learned surfaceflinger pid (no marker filter) to capture its exit(1) reason.
static SF: AtomicBool = AtomicBool::new(false);
/// G63: pid armed for dump-all after its first fatal/Watchdog marker, so the
/// multi-record blocked-thread stack trace following the header is captured.
static WD_PID: AtomicUsize = AtomicUsize::new(0);
/// G63: remaining records for the current WD_PID dump-all arm (bounded window).
static WD_BUDGET: AtomicUsize = AtomicUsize::new(0);
/// G63: opt-in plain-`write` capture (`xkernel.g57pw=1`); default off so library
/// string-table blobs do not false-match markers and spend the budget.
static PW: AtomicBool = AtomicBool::new(false);
/// G70: opt-in netfilter/iptables logd capture (`xkernel.g57nf=1`). Dumps every
/// logd socket-write record from a task named `iptables`/`ip6tables`/`netd` so
/// the iptables exit-2 stderr reason is visible (the legacy sockopts all return
/// Ok, so the failure is in libiptc user-space parsing or a /proc read). These
/// are not graphics pids, so this does not perturb the goldfish timing.
static NF: AtomicBool = AtomicBool::new(false);

/// Markers that identify the system_server process so its pid can be learned
/// for the plain-`write` filter. Matched on the socket-write path (writev/
/// sendmsg), which liblog uses once logd is connected.
const LEARN_MARKERS: &[&str] = &[
    "Entered the Android system server",
    "FATAL EXCEPTION IN SYSTEM PROCESS",
];

/// Maximum payload bytes inspected per call. A Java fatal stack's first lines
/// (exception class + message + top frames) fit well within this.
const CAP_BYTES: usize = 2048;
/// Total records printed before the capture disables itself (bounds overhead).
const REPORT_BUDGET: usize = 8192;

/// FATAL / uncaught-exception markers only. Deliberately narrow: broad markers
/// like `com.android.` match routine restorecon/relabel logd traffic and would
/// spend the report budget before the crash. The fatal record carries the
/// exception header + class + message + top frames in one liblog payload.
const MARKERS: &[&str] = &[
    "FATAL EXCEPTION",
    "AndroidRuntime",
    "Caused by:",
    "IllegalState",
    "NullPointer",
    "RuntimeException",
    "Error reporting crash",
    "Fatal signal",
    "Abort message",
    "Runtime aborting",
    "CHECK failed",
    "Check failed",
    "JNI DETECTED",
    "jni_internal",
    "java_vm_ext",
    "Fatal error",
    "Required services",
    "servicesExtension",
    "WATCHDOG KILLING",
    "Subject:",
    "held by",
    "waiting to lock",
];

#[macros::register_init]
fn register_g57cap() {
    let cmdline = khal::cmdline().unwrap_or("");
    let on = cmdline
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g57cap=1");
    ENABLED.store(on, Ordering::Relaxed);
    ALL.store(
        cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g57all=1"),
        Ordering::Relaxed,
    );
    SF.store(
        cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g57sf=1"),
        Ordering::Relaxed,
    );
    PW.store(
        cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g57pw=1"),
        Ordering::Relaxed,
    );
    NF.store(
        cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g57nf=1"),
        Ordering::Relaxed,
    );
    BUDGET.store(REPORT_BUDGET, Ordering::Relaxed);
}

fn read_user(addr: usize, buf: &mut [MaybeUninit<u8>]) -> bool {
    // SAFETY: `read_vm_bytes` is fault-protected (exception table); on success
    // it initializes exactly `buf.len()` bytes.
    osvm::read_vm_bytes(addr as *const u8, buf).is_ok()
}

/// ASCII byte-substring search over the raw payload. liblog records prefix the
/// text with a binary `android_log_header`, so a UTF-8-prefix scan would stop
/// before the message; searching raw bytes finds the marker anywhere.
fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() || haystack.len() < n.len() {
        return false;
    }
    haystack.windows(n.len()).any(|w| w == n)
}

fn report(fd: usize, bytes: &[u8]) {
    // G63: skip large newline-free binary blobs. The ART/linker string tables
    // (libart.so .rodata abort-message strings) are written as one dense blob
    // with NUL separators and no `\n`; they contain marker substrings like
    // "CHECK failed"/"NullPointer" and would spend the report budget before the
    // real crash. Genuine logd records (fatal stacks, abort messages, Watchdog
    // dumps) are multi-line text with `\n`. A small record (<256B) may be a
    // single-line abort, so only filter large newline-free payloads.
    if bytes.len() >= 256 && !bytes.contains(&b'\n') {
        return;
    }
    let pid = kprocess::current_user_pid() as usize;
    // Learn/refresh the system_server pid from its boot/fatal markers, or from
    // the task name when not yet learned (covers plain-write boot logs).
    if LEARN_MARKERS.iter().any(|m| contains_bytes(bytes, m)) {
        TARGET_PID.store(pid, Ordering::Relaxed);
    } else if TARGET_PID.load(Ordering::Relaxed) == 0 {
        let mut name = [0u8; 16];
        let n = ktask::current().copy_name(&mut name);
        if name[..n].starts_with(b"system_server") {
            TARGET_PID.store(pid, Ordering::Relaxed);
        }
    }
    let dump_all = ALL.load(Ordering::Relaxed) && pid == TARGET_PID.load(Ordering::Relaxed);
    // G58: learn the surfaceflinger pid from its task name (once), then dump all
    // of its logd socket-write records when `g57sf=1` to capture the exit(1)
    // reason. Only socket writes reach here for surfaceflinger (the plain-write
    // goldfish command path is filtered to the system_server pid), so this does
    // not perturb the graphics command hot path.
    let sf_on = SF.load(Ordering::Relaxed);
    if sf_on && SF_PID.load(Ordering::Relaxed) == 0 {
        let mut name = [0u8; 16];
        let n = ktask::current().copy_name(&mut name);
        if name[..n].starts_with(b"surfaceflinger") {
            SF_PID.store(pid, Ordering::Relaxed);
        }
    }
    let dump_sf = sf_on && pid != 0 && pid == SF_PID.load(Ordering::Relaxed);
    // G70: dump every logd record from iptables/ip6tables/netd tasks so the
    // exit-2 stderr reason is captured. Match by current task name (iptables
    // spawns many short-lived pids, so a single learned pid would miss them).
    let dump_nf = if NF.load(Ordering::Relaxed) && pid != 0 {
        let mut name = [0u8; 16];
        let n = ktask::current().copy_name(&mut name);
        let name = &name[..n];
        name.starts_with(b"iptables") || name.starts_with(b"ip6tables") || name.starts_with(b"netd")
    } else {
        false
    };
    let matched = MARKERS.iter().any(|m| contains_bytes(bytes, m));
    // G43: the ART abort trigger ("Check failed:" / fatal LOG) is written just
    // before "Runtime aborting..."; dump the sticky recent-logd ring at that
    // marker so the trigger is captured before the all-thread dump that follows
    // floods the ring. dump_ring is a no-op unless the ring holds this pid.
    if matched && contains_bytes(bytes, "Runtime aborting") {
        dump_ring(pid);
    }
    // G63: once a fatal/Watchdog marker is seen from a pid, arm dump-all for that
    // pid so the multi-record stack trace that follows the "Subject:" /
    // "WATCHDOG KILLING" / "FATAL EXCEPTION" header is captured (the blocked
    // main-thread frames are separate logd records the narrow markers skip).
    // Cap each arm to a bounded window so a noisy system_server PackageParsing
    // dump cannot spend the whole global budget before a later netd crash.
    if matched && pid != 0 {
        WD_PID.store(pid, Ordering::Relaxed);
        WD_BUDGET.store(400, Ordering::Relaxed);
    }
    let dump_wd =
        pid != 0 && pid == WD_PID.load(Ordering::Relaxed) && WD_BUDGET.load(Ordering::Relaxed) > 0;
    if dump_wd {
        WD_BUDGET.fetch_sub(1, Ordering::Relaxed);
    }
    if !dump_all && !dump_sf && !dump_nf && !dump_wd && !matched {
        return;
    }
    // Bound the total output; once spent, stop copying/scanning entirely.
    if BUDGET.fetch_sub(1, Ordering::Relaxed) == 0 {
        BUDGET.store(0, Ordering::Relaxed);
        ENABLED.store(false, Ordering::Relaxed);
        return;
    }
    let tid = kprocess::current_user_tid();
    let end = bytes.len().min(CAP_BYTES);
    // Lossy decode so a binary log header does not suppress the message text.
    let text = alloc::string::String::from_utf8_lossy(&bytes[..end]);
    warn!("G57CAP pid={pid} tid={tid} fd={fd} {text}");
}

/// G43: per-pid recent-logd ring so the ART CHECK "Check failed:" message (written
/// to logd just before Runtime aborting) can be dumped at SIGABRT delivery time.
const RING_MSGS: usize = 200;
const RING_MSG_BYTES: usize = 256;
static RING_PID: AtomicUsize = AtomicUsize::new(0);
static RING_IDX: AtomicUsize = AtomicUsize::new(0);
static RING_COUNT: AtomicUsize = AtomicUsize::new(0);
static mut RING: [[u8; RING_MSG_BYTES]; RING_MSGS] = [[0; RING_MSG_BYTES]; RING_MSGS];
static mut RING_LEN: [usize; RING_MSGS] = [0; RING_MSGS];

fn ring_store(pid: usize, bytes: &[u8]) {
    let prev = RING_PID.swap(pid, Ordering::Relaxed);
    if prev != pid {
        RING_IDX.store(0, Ordering::Relaxed);
        RING_COUNT.store(0, Ordering::Relaxed);
    }
    let idx = RING_IDX.load(Ordering::Relaxed) % RING_MSGS;
    let n = bytes.len().min(RING_MSG_BYTES);
    // SAFETY: single-writer syscall context per pid; RING is static mut .bss,
    // indices bounded by RING_MSGS, n bounded by RING_MSG_BYTES.
    // SAFETY: RING is static mut .bss; idx bounded by RING_MSGS, n by RING_MSG_BYTES.
    unsafe {
        RING[idx][..n].copy_from_slice(&bytes[..n]);
    }
    // SAFETY: RING_LEN is static mut .bss; idx bounded by RING_MSGS.
    unsafe {
        RING_LEN[idx] = n;
    }
    RING_IDX.store(idx + 1, Ordering::Relaxed);
    let c = RING_COUNT.load(Ordering::Relaxed);
    if c < RING_MSGS {
        RING_COUNT.store(c + 1, Ordering::Relaxed);
    }
}

/// Dumps the recent logd ring for `pid` (called at fatal SIGABRT delivery).
pub(crate) fn dump_ring(pid: usize) {
    if RING_PID.load(Ordering::Relaxed) != pid {
        return;
    }
    let count = RING_COUNT.load(Ordering::Relaxed).min(RING_MSGS);
    let idx = RING_IDX.load(Ordering::Relaxed);
    warn!("G57RING pid={pid} last {count} logd msgs before fatal:");
    for i in 0..count {
        let slot = (idx + RING_MSGS - count + i) % RING_MSGS;
        // SAFETY: slot bounded by RING_MSGS; RING_LEN[slot] bounded by RING_MSG_BYTES.
        // SAFETY: slot bounded by RING_MSGS; RING is static mut .bss.
        let bytes = unsafe { &RING[slot] };
        // SAFETY: slot bounded by RING_MSGS; RING_LEN is static mut .bss.
        let n = unsafe { RING_LEN[slot] };
        if let Ok(s) = core::str::from_utf8(&bytes[..n]) {
            let s = s.trim_end_matches('\0');
            if !s.is_empty() {
                warn!("G57RING[{i}] {s}");
            }
        }
    }
}

fn capture_buf(fd: usize, buf: usize, len: usize) {
    if !ENABLED.load(Ordering::Relaxed) || len == 0 {
        return;
    }
    let n = len.min(CAP_BYTES);
    let mut scratch = [MaybeUninit::<u8>::uninit(); CAP_BYTES];
    if read_user(buf, &mut scratch[..n]) {
        // SAFETY: `read_user` succeeded, initializing `scratch[..n]`.
        let bytes = unsafe { core::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), n) };
        // G43: keep the recent-logd ring sticky to the learned system_server pid
        // so the ART abort trigger ("Check failed:" / fatal LOG) written just
        // before "Runtime aborting..." is retained even though other pids' logd
        // writes interleave. Without this the per-pid ring swaps on every writer
        // and dump_ring at SIGABRT finds only the last interleaved record.
        let pid = kprocess::current_user_pid() as usize;
        let target = TARGET_PID.load(Ordering::Relaxed);
        if target != 0 && pid == target {
            ring_store(pid, bytes);
        }
        report(fd, bytes);
    }
}

/// Captures a plain `write(fd, buf, len)` payload **only for the learned
/// system_server pid**. The goldfish-pipe graphics command path uses plain
/// `write`/`read` in surfaceflinger/hwcomposer/RenderEngine (different pids),
/// so it is never copied here — avoiding the G56 timing Heisenbug. liblog may
/// fall back to plain `write` (e.g. to /dev/kmsg before logd connects), which
/// is why the fatal record can miss the writev/sendmsg-only hooks.
pub(crate) fn capture_write(fd: usize, buf: usize, len: usize) {
    if !ENABLED.load(Ordering::Relaxed) || len == 0 {
        return;
    }
    // G63: plain-write capture is opt-in (`xkernel.g57pw=1`). By default only
    // socket writes (writev/sendmsg/sendmmsg/sendto) are inspected — that is how
    // liblog reaches logd, so fatal records are still captured. Plain `write`
    // also carries library .rodata string-table blobs (system_server/zygote
    // loading libart/libwebrtc) whose abort-message substrings false-match the
    // markers and spend the budget before the real crash; skipping them by
    // default keeps the capture clean. The graphics goldfish command path uses
    // small plain writes in other pids and is never copied either way.
    if !PW.load(Ordering::Relaxed) {
        return;
    }
    // G43: restrict plain-write capture to the learned system_server pid so the
    // ART abort trigger (LOG(FATAL) also writes to stderr fd=2) is captured
    // without the dex2oat/linker .rodata string-table blobs from other pids that
    // false-match the markers and spend the budget before the real crash.
    let target = TARGET_PID.load(Ordering::Relaxed);
    let pid = kprocess::current_user_pid() as usize;
    if target == 0 || pid != target {
        return;
    }
    capture_buf(fd, buf, len);
}

/// Captures the first iovecs of a `writev(fd, iov, iovcnt)` payload.
pub(crate) fn capture_writev(fd: usize, iov: usize, iovcnt: usize) {
    if !ENABLED.load(Ordering::Relaxed) || iovcnt == 0 {
        return;
    }
    capture_iovecs(fd, iov, iovcnt);
}

fn capture_iovecs(fd: usize, iov: usize, iovcnt: usize) {
    // x86_64/aarch64/riscv64/loongarch64 `struct iovec` = { base, len }, 16B.
    // A Watchdog blocked-thread dump spans many iovecs (one per stack line).
    let n = iovcnt.min(32);
    let mut desc = [MaybeUninit::<u8>::uninit(); 16 * 32];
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
            capture_buf(fd, base, len);
        }
    }
}

/// Captures a `sendto(fd, buf, len, ...)` payload.
pub(crate) fn capture_sendto(fd: usize, buf: usize, len: usize) {
    capture_buf(fd, buf, len);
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

/// Captures a `sendmmsg(fd, mmsghdr*, vlen, flags)` batch. liblog may batch log
/// records to the logd socket with sendmmsg; each `mmsghdr` embeds a
/// `user_msghdr` (msg_iov@16, msg_iovlen@24) followed by `msg_len`.
pub(crate) fn capture_sendmmsg(fd: usize, mmsg: usize, vlen: usize) {
    if !ENABLED.load(Ordering::Relaxed) || mmsg == 0 || vlen == 0 {
        return;
    }
    // `struct mmsghdr` = user_msghdr(56) + msg_len(4) + pad(4) = 64 bytes.
    let n = vlen.min(4);
    let mut hdrs = [MaybeUninit::<u8>::uninit(); 64 * 4];
    if !read_user(mmsg, &mut hdrs[..n * 64]) {
        return;
    }
    for i in 0..n {
        // SAFETY: `read_user` initialized `n * 64` bytes; `i < n` so `i * 64`
        // is within the initialized mmsghdr array.
        let base = unsafe { hdrs.as_ptr().add(i * 64) };
        // SAFETY: `base` points at an initialized mmsghdr whose embedded
        // user_msghdr has msg_iov@16 and msg_iovlen@24 (fields[2]/[3]); read
        // unaligned because the stack buffer is byte-aligned.
        let fields = unsafe { base.cast::<[usize; 4]>().read_unaligned() };
        let (iov, iovcnt) = (fields[2], fields[3]);
        if iovcnt > 0 {
            capture_iovecs(fd, iov, iovcnt);
        }
    }
}

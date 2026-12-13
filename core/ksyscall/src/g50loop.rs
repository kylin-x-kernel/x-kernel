// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Gated syscall busy-loop detector (G50 diagnosis, `xkernel.g50loop=1`).
//!
//! The intermittent post-dexopt guest freeze (guest time stops advancing while
//! qemu burns several hundred percent CPU and healthd keeps firing) looks like a
//! userspace level-triggered `epoll`/`poll` busy-loop on an always-ready fd, or a
//! tight syscall loop. Heavy periodic logging (memtrace/task-snapshot) masks the
//! race (Heisenbug, §63.5/§63.6), so this detector is *event-triggered*: it stays
//! silent until a single thread issues the same syscall an abnormally large
//! number of consecutive times, then reports the syscall number, first argument
//! (the fd for `read`/`write`/`epoll_wait`/`ioctl`), the last return value and the
//! task identity exactly once per loop episode.
//!
//! Default off: one relaxed atomic load per syscall when disabled, zero map
//! traffic. When enabled the per-tid state lives in a small mutex-guarded map
//! touched only on the syscall path (diagnosis builds, not production).

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, Ordering};

use ksync::{Mutex, static_lock};
use linux_sysno::Sysno;

/// Set once at init from the kernel cmdline; the syscall path only reads it.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// G43: arms the per-thread syscall-history ring (`xkernel.g43fault=1` or
/// `xkernel.g50loop=1`). Independent of the busy-loop detector so a fault dump
/// can read recent syscalls without enabling loop reporting.
static HIST_ENABLED: AtomicBool = AtomicBool::new(false);

/// Consecutive same-syscall count that identifies a busy-loop episode. A tight
/// `epoll_wait`/`poll`/`read` loop reaches this within a fraction of a second.
const LOOP_THRESHOLD: u32 = 30_000;

/// Total syscalls per 1 s window that identifies an alternating busy-loop
/// (e.g. `read`→`epoll_wait`→`read` on an always-ready fd). A healthy boot
/// thread stays far below this; a render thread spinning on a ready pipe
/// reaches it within a second.
const RATE_THRESHOLD: u32 = 100_000;

/// Per-thread loop tracking state.
struct LoopState {
    /// Raw syscall number of the current consecutive run.
    sysno: u32,
    /// Length of the current consecutive run.
    count: u32,
    /// First argument of the most recent call (fd for fd-based syscalls).
    arg0: u64,
    /// Return value of the most recent completed call.
    last_ret: i64,
    /// Whether the current run already produced a report (one per episode).
    reported: bool,
    /// Start of the current 1 s rate window (monotonic ns).
    window_start: u64,
    /// Total syscalls (any number) in the current rate window. Catches an
    /// *alternating* busy-loop (e.g. `read`→`epoll_wait`→`read`) that the
    /// consecutive-same-syscall counter above cannot see.
    window_count: u32,
    /// Whether the current rate window already produced a report.
    rate_reported: bool,
}

impl LoopState {
    fn new(sysno: u32, arg0: u64, now: u64) -> Self {
        Self {
            sysno,
            count: 1,
            arg0,
            last_ret: 0,
            reported: false,
            window_start: now,
            window_count: 1,
            rate_reported: false,
        }
    }
}

static_lock! {
    static LOOPS: Mutex<BTreeMap<u32, LoopState>> = Mutex::new(BTreeMap::new());
}

/// G43 syscall-history ring depth (per thread).
const HIST_LEN: usize = 24;
/// Number of lock-free history slots, indexed by `tid % HIST_SLOTS`. Sized well
/// above the live thread count so a collision (two tids sharing a slot) is rare;
/// the slot's tid tag lets the dumper detect a stale/collided ring.
const HIST_SLOTS: usize = 4096;

/// One lock-free syscall-history entry.
struct HistEntry {
    sysno: core::sync::atomic::AtomicU32,
    arg0: core::sync::atomic::AtomicU64,
    ret: core::sync::atomic::AtomicI64,
}

/// A per-tid lock-free history ring. No mutex on the syscall path: the writer
/// claims the slot by tid tag and advances an atomic cursor. A global mutex here
/// serialized every syscall across CPUs and itself perturbed the timing races
/// under investigation (it triggered the graphics busy-loop freeze), so the ring
/// is deliberately lock-free even at the cost of rare slot collisions. Each ring
/// is cache-line aligned so adjacent tids' cursors do not false-share a line.
#[repr(C, align(64))]
struct HistRing {
    tid: core::sync::atomic::AtomicU32,
    cursor: core::sync::atomic::AtomicUsize,
    /// Total syscall entries seen for this slot; history samples every
    /// `HIST_SAMPLE`-th to keep per-syscall atomic traffic low enough not to
    /// perturb the timing races under investigation.
    calls: core::sync::atomic::AtomicUsize,
    entries: [HistEntry; HIST_LEN],
}

impl HistRing {
    const fn new() -> Self {
        Self {
            tid: core::sync::atomic::AtomicU32::new(0),
            cursor: core::sync::atomic::AtomicUsize::new(0),
            calls: core::sync::atomic::AtomicUsize::new(0),
            entries: [const {
                HistEntry {
                    sysno: core::sync::atomic::AtomicU32::new(0),
                    arg0: core::sync::atomic::AtomicU64::new(0),
                    ret: core::sync::atomic::AtomicI64::new(i64::MIN),
                }
            }; HIST_LEN],
        }
    }
}

static HIST: [HistRing; HIST_SLOTS] = [const { HistRing::new() }; HIST_SLOTS];

/// G43: history sampling stride (record every Nth non-skipped syscall). Kept at
/// 8: the render-hot-path skip filter plus sampling keeps per-syscall atomic
/// traffic low enough not to perturb the graphics race into a freeze (full
/// resolution recording of surfaceflinger's ioctl/futex re-triggers it).
const HIST_SAMPLE: usize = 8;

/// G43: returns whether a syscall is a high-frequency render/IO call whose
/// history recording is skipped. The render threads' `read`/`epoll`/`write`
/// busy-loop is so timing-sensitive that even lock-free per-syscall atomics
/// perturb it into the graphics freeze (Heisenbug). Skipping these leaves the
/// control-flow syscalls that matter for the resume race (futex, rt_sigreturn,
/// ioctl, clone, ...) recorded while leaving the render hot path untouched.
fn hist_skip_syscall(sysno: u32) -> bool {
    // Legacy syscalls that only exist on x86_64 (aarch64 has only the *p* forms).
    #[cfg(target_arch = "x86_64")]
    if matches!(
        Sysno::new(sysno as usize),
        Some(Sysno::epoll_wait | Sysno::poll)
    ) {
        return true;
    }
    matches!(
        Sysno::new(sysno as usize),
        Some(
            Sysno::read
                | Sysno::write
                | Sysno::readv
                | Sysno::writev
                | Sysno::pread64
                | Sysno::pwrite64
                | Sysno::recvmsg
                | Sysno::sendmsg
                | Sysno::recvfrom
                | Sysno::sendto
                | Sysno::epoll_pwait
                | Sysno::epoll_ctl
                | Sysno::ppoll
                | Sysno::nanosleep
                | Sysno::clock_nanosleep
        )
    )
}

/// G43: record a syscall entry into the calling thread's lock-free history ring.
fn hist_record_entry(tid: u32, sysno: u32, arg0: u64) {
    if hist_skip_syscall(sysno) {
        return;
    }
    let ring = &HIST[(tid as usize) % HIST_SLOTS];
    if ring.tid.load(Ordering::Relaxed) != tid {
        // Claim (or re-claim after a collision) the slot for this tid.
        ring.tid.store(tid, Ordering::Relaxed);
        ring.cursor.store(0, Ordering::Relaxed);
        ring.calls.store(0, Ordering::Relaxed);
    }
    let n = ring.calls.fetch_add(1, Ordering::Relaxed);
    if !n.is_multiple_of(HIST_SAMPLE) {
        return;
    }
    let cur = ring.cursor.fetch_add(1, Ordering::Relaxed);
    let e = &ring.entries[cur % HIST_LEN];
    e.sysno.store(sysno, Ordering::Relaxed);
    e.arg0.store(arg0, Ordering::Relaxed);
    e.ret.store(i64::MIN, Ordering::Relaxed);
}

/// G43: control-flow syscalls whose user RIP is recorded non-sampled. These are
/// the low-frequency resume-path calls (futex wake, signal return, syscall
/// restart, clone) that can leave the ART mutator lock unheld if the kernel
/// resumes at the wrong RIP. Render hot-path calls are excluded so recording
/// them does not perturb the graphics timing race (Heisenbug, §63.5/§63.6).
fn hist_is_ctrl(sysno: u32) -> bool {
    matches!(
        Sysno::new(sysno as usize),
        Some(
            Sysno::futex
                | Sysno::rt_sigreturn
                | Sysno::restart_syscall
                | Sysno::clone
                | Sysno::clone3
                | Sysno::rt_sigprocmask
                | Sysno::rt_sigsuspend
                | Sysno::sigaltstack
        )
    )
}

/// G43: control-flow history depth (per thread), non-sampled.
const CTRL_LEN: usize = 32;

/// One control-flow entry: syscall number, post-syscall user RIP, return value.
struct CtrlEntry {
    sysno: core::sync::atomic::AtomicU32,
    rip: core::sync::atomic::AtomicU64,
    ret: core::sync::atomic::AtomicI64,
}

/// Per-tid lock-free control-flow ring (see [`HistRing`] for the lock-free
/// rationale). Records the user RIP after each control-flow syscall so a fault
/// dump can show whether `rt_sigreturn`/`restart_syscall` resumed at the nterp
/// return PC while the ART transition was incomplete.
#[repr(C, align(64))]
struct CtrlRing {
    tid: core::sync::atomic::AtomicU32,
    cursor: core::sync::atomic::AtomicUsize,
    entries: [CtrlEntry; CTRL_LEN],
}

impl CtrlRing {
    const fn new() -> Self {
        Self {
            tid: core::sync::atomic::AtomicU32::new(0),
            cursor: core::sync::atomic::AtomicUsize::new(0),
            entries: [const {
                CtrlEntry {
                    sysno: core::sync::atomic::AtomicU32::new(0),
                    rip: core::sync::atomic::AtomicU64::new(0),
                    ret: core::sync::atomic::AtomicI64::new(i64::MIN),
                }
            }; CTRL_LEN],
        }
    }
}

static CTRL: [CtrlRing; HIST_SLOTS] = [const { CtrlRing::new() }; HIST_SLOTS];

/// G43: record a control-flow syscall's post-syscall user RIP and return value.
fn ctrl_record(tid: u32, sysno: u32, rip: u64, ret: i64) {
    if !hist_is_ctrl(sysno) {
        return;
    }
    let ring = &CTRL[(tid as usize) % HIST_SLOTS];
    if ring.tid.load(Ordering::Relaxed) != tid {
        ring.tid.store(tid, Ordering::Relaxed);
        ring.cursor.store(0, Ordering::Relaxed);
    }
    let cur = ring.cursor.fetch_add(1, Ordering::Relaxed);
    let e = &ring.entries[cur % CTRL_LEN];
    e.sysno.store(sysno, Ordering::Relaxed);
    e.rip.store(rip, Ordering::Relaxed);
    e.ret.store(ret, Ordering::Relaxed);
}

/// G43: record the return value of the calling thread's most recent syscall.
fn hist_record_return(tid: u32, ret: i64) {
    let ring = &HIST[(tid as usize) % HIST_SLOTS];
    if ring.tid.load(Ordering::Relaxed) != tid {
        return;
    }
    let cur = ring.cursor.load(Ordering::Relaxed);
    if cur == 0 {
        return;
    }
    let e = &ring.entries[(cur - 1) % HIST_LEN];
    // Only the recorded syscall's own return fills the slot (ret starts at
    // i64::MIN). Skipped high-frequency syscalls between samples also call this
    // path; without the guard their returns would overwrite the recorded entry.
    if e.ret.load(Ordering::Relaxed) == i64::MIN {
        e.ret.store(ret, Ordering::Relaxed);
    }
}

/// Arms the detector when `xkernel.g50loop=1` is on the kernel cmdline.
#[macros::register_init]
fn register_g50loop() {
    let cmdline = khal::cmdline().unwrap_or("");
    let on = cmdline
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g50loop=1");
    ENABLED.store(on, Ordering::Relaxed);
    // G43: the syscall-history ring also arms under `xkernel.g43fault=1` so a
    // fault dump can show the crashing thread's recent syscalls even when the
    // busy-loop detector itself is off.
    let hist = on
        || cmdline
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g43fault=1");
    HIST_ENABLED.store(hist, Ordering::Relaxed);
    // Publish the history dumper to the process-runtime fault path through the
    // ktask sink (ksyscall depends on ktask, not the reverse).
    ktask::syscall_hist::register_dumper(dump_history);
    #[cfg(target_arch = "x86_64")]
    ktask::libart_base::register_forwarder(kcpu::g43wp::set_libart_base);
    #[cfg(target_arch = "x86_64")]
    ktask::tf_arm::register(kcpu::g43wp::tf_arm_handler);
    ktask::g57ring::register(crate::g57cap::dump_ring);
}

/// Records a syscall entry for the current thread; reports a busy-loop episode.
pub(crate) fn record_entry(sysno: u32, arg0: u64) {
    let enabled = ENABLED.load(Ordering::Relaxed);
    let hist = HIST_ENABLED.load(Ordering::Relaxed);
    if !enabled && !hist {
        return;
    }
    let tid = kprocess::current_user_tid();
    if hist {
        // Lock-free per-tid ring; no global mutex on the syscall path.
        hist_record_entry(tid, sysno, arg0);
    }
    if !enabled {
        return;
    }
    let now = khal::time::monotonic_time_nanos();
    let mut loops = LOOPS.lock();
    let state = loops
        .entry(tid)
        .or_insert_with(|| LoopState::new(sysno, arg0, now));
    if state.sysno == sysno {
        state.count = state.count.saturating_add(1);
        state.arg0 = arg0;
    } else {
        // A different syscall breaks the consecutive run but not the rate window.
        state.sysno = sysno;
        state.count = 1;
        state.arg0 = arg0;
        state.reported = false;
    }
    // Rate window: reset every second; an alternating busy-loop still accrues.
    if now.saturating_sub(state.window_start) >= 1_000_000_000 {
        state.window_start = now;
        state.window_count = 0;
        state.rate_reported = false;
    }
    state.window_count = state.window_count.saturating_add(1);
    let consecutive = state.count >= LOOP_THRESHOLD && !state.reported;
    let rate = state.window_count >= RATE_THRESHOLD && !state.rate_reported;
    if consecutive || rate {
        if consecutive {
            state.reported = true;
        }
        if rate {
            state.rate_reported = true;
        }
        let name = ktask::current().id_name();
        let decoded = Sysno::new(sysno as usize);
        let count = state.count;
        let window = state.window_count;
        let last_ret = state.last_ret;
        let arg = state.arg0;
        let kind = if rate { "rate" } else { "consecutive" };
        drop(loops);
        warn!(
            "G50LOOP[{kind}] {name} sysno={sysno}({decoded:?}) arg0={arg:#x} count={count} \
             window={window} last_ret={last_ret}"
        );
    }
}

/// Records the return value of the current thread's most recent syscall so a
/// busy-loop report can show whether `epoll_wait`/`poll` keeps returning ready.
pub(crate) fn record_return(ret: i64) {
    let enabled = ENABLED.load(Ordering::Relaxed);
    let hist = HIST_ENABLED.load(Ordering::Relaxed);
    if !enabled && !hist {
        return;
    }
    let tid = kprocess::current_user_tid();
    if hist {
        hist_record_return(tid, ret);
    }
    if !enabled {
        return;
    }
    let mut loops = LOOPS.lock();
    if let Some(state) = loops.get_mut(&tid) {
        state.last_ret = ret;
    }
}

/// G43: record a control-flow syscall's post-syscall user RIP for the current
/// thread (futex/rt_sigreturn/restart_syscall/clone). No-op unless history is
/// armed; non-sampled but only low-frequency resume-path calls are recorded.
pub(crate) fn record_ctrl(sysno: u32, rip: u64, ret: i64) {
    if !HIST_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if !hist_is_ctrl(sysno) {
        return;
    }
    let tid = kprocess::current_user_tid();
    ctrl_record(tid, sysno, rip, ret);
}

/// G43: dump the last `HIST_LEN` syscalls of `tid` (oldest→newest) at fault time.
///
/// Called from the fault dump path to reveal what the crashing thread did just
/// before the nterp null-check fault — e.g. a futex wake, `rt_sigreturn`, or
/// `epoll_wait` — localizing the kernel resume path that left the ART mutator
/// lock unheld. Reads the lock-free ring; no-op unless history is armed.
fn dump_history(tid: u32) {
    if !HIST_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let ring = &HIST[(tid as usize) % HIST_SLOTS];
    if ring.tid.load(Ordering::Acquire) != tid {
        warn!("G43 hist tid={tid} <slot-collision-or-empty>");
        return;
    }
    let cur = ring.cursor.load(Ordering::Acquire);
    let len = cur.min(HIST_LEN);
    let start = cur.saturating_sub(len);
    let mut line = alloc::string::String::new();
    for i in 0..len {
        let e = &ring.entries[(start + i) % HIST_LEN];
        let sysno = e.sysno.load(Ordering::Relaxed);
        let arg0 = e.arg0.load(Ordering::Relaxed);
        let ret = e.ret.load(Ordering::Relaxed);
        let decoded = Sysno::new(sysno as usize);
        let ret_s = if ret == i64::MIN {
            alloc::string::String::from("?")
        } else {
            alloc::format!("{ret}")
        };
        line.push_str(&alloc::format!("{decoded:?}({arg0:#x})={ret_s} "));
    }
    warn!("G43 hist tid={tid} last{len}: {line}");
    // G43: control-flow ring (non-sampled) shows the resume-path RIP sequence.
    let cring = &CTRL[(tid as usize) % HIST_SLOTS];
    if cring.tid.load(Ordering::Acquire) != tid {
        return;
    }
    let ccur = cring.cursor.load(Ordering::Acquire);
    let clen = ccur.min(CTRL_LEN);
    let cstart = ccur.saturating_sub(clen);
    let mut cline = alloc::string::String::new();
    for i in 0..clen {
        let e = &cring.entries[(cstart + i) % CTRL_LEN];
        let sysno = e.sysno.load(Ordering::Relaxed);
        let rip = e.rip.load(Ordering::Relaxed);
        let ret = e.ret.load(Ordering::Relaxed);
        let decoded = Sysno::new(sysno as usize);
        cline.push_str(&alloc::format!("{decoded:?} rip={rip:#x} ret={ret} "));
    }
    warn!("G43 ctrl tid={tid} last{clen}: {cline}");
}

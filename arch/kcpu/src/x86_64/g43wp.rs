// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 hardware write-watchpoint diagnostic (zero console hot-path overhead).
//!
//! The ART Nterp implicit-null-check crash invariant is `held_mutexes[72] == 0`
//! while `state == kRunnable`: the thread's `RegisterAsLocked` bookkeeping store
//! (`tlsPtr_.held_mutexes[kMutatorLock] = mutator_lock_`) is absent at the fault.
//! Software per-trap diagnostics perturb the timing race (Heisenbug). This module
//! uses an x86 DR0 hardware write watchpoint on the watched thread's
//! `held_mutexes[72]` slot (`FS_BASE + offset`) and records each write's RIP into
//! a lock-free ring without console I/O or user-memory reads in the trap. The
//! ring is dumped on the crashing user VA0 page fault; host `addr2line` of the
//! recorded RIPs distinguishes `RegisterAsLocked` (store `this`) from
//! `RegisterAsUnlocked` (store `nullptr`) and reveals whether the store never
//! happened or happened then was cleared while the thread stayed `kRunnable`.
//!
//! Gated by `xkernel.g43wp=1` (configured via [`configure`] from the cmdline
//! parser); default off programs no debug register and adds only one relaxed
//! load per user return.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Enables the watchpoint when set by the cmdline parser.
static ENABLE: AtomicBool = AtomicBool::new(false);
/// Byte offset of the watched slot from `FS_BASE` (default `held_mutexes[72]`).
static OFFSET: AtomicU64 = AtomicU64::new(0x9e8);
/// Only arm for this `FS_BASE` (0 = any thread). The system_server main thread
/// has a stable TLS base, so targeting it avoids a trap storm on every thread.
static TARGET_FS: AtomicU64 = AtomicU64::new(0);
/// When set, the watchpoint address is the pointer stored at self+OFFSET
/// (dereferenced), e.g. the ART state_and_flags via the tls32 pointer slot.
static DEREF: AtomicU64 = AtomicU64::new(0);
/// Added to the (possibly dereferenced) watchpoint base, e.g. 0x9e8 to reach
/// held_mutexes[72] inside the ART Thread object pointed to by the TLS slot.
static WP_ADD: AtomicU64 = AtomicU64::new(0);
/// Absolute-VA write watchpoint (0 = disabled). Targets a fixed user VA such as
/// the nterp frame [sp] slot to capture who writes it (method store vs call push).
static ABS_VA: AtomicU64 = AtomicU64::new(0);
/// Combined rare-skip capture: DR0 watches the state CAS word, DR1 watches the
/// held_mutexes[72] slot. A state CAS write (B0) that is not followed by a held
/// write (B1) before the next user return is a RegisterAsLocked skip (the crash).
static COMB: AtomicU64 = AtomicU64::new(0);
/// RIP of the last state CAS write awaiting its held store (0 = none).
static PENDING_CAS: AtomicU64 = AtomicU64::new(0);
/// Registers captured at the pending state CAS write.
static PENDING_RBX: AtomicU64 = AtomicU64::new(0);
static PENDING_RCX: AtomicU64 = AtomicU64::new(0);
static PENDING_RAX: AtomicU64 = AtomicU64::new(0);
/// Count of detected rare skips (state CAS without held store).
static SKIP_COUNT: AtomicU64 = AtomicU64::new(0);

/// One recorded watchpoint hit: the writing instruction and thread identity.
#[derive(Clone, Copy)]
struct Record {
    rip: u64,
    fs_base: u64,
    dr6: u64,
    seq: u64,
    rbx: u64,
    rcx: u64,
    rax: u64,
}

const RING_LEN: usize = 16384;
const RING_MASK: usize = RING_LEN - 1;

/// Lock-free ring of watchpoint hits; the crash dump reads it single-threaded.
static mut RING: [Record; RING_LEN] = [Record {
    rip: 0,
    fs_base: 0,
    dr6: 0,
    seq: 0,
    rbx: 0,
    rcx: 0,
    rax: 0,
}; RING_LEN];
static RING_IDX: AtomicUsize = AtomicUsize::new(0);
static RING_SEQ: AtomicU64 = AtomicU64::new(0);
/// Number of times the DR0 watchpoint was successfully armed (validation).
static ARM_COUNT: AtomicU64 = AtomicU64::new(0);
/// G43 TF single-step forward-trace mode: after the state-slot write watchpoint
/// fires (the ART state CAS), single-step the next `TF_WINDOW` instructions of
/// the target thread (RFLAGS.TF, #DB DR6.BS) to capture the CAS→RegisterAsLocked
/// control flow and localize where it deviates past the held store. KVM guest
/// execute breakpoints (DR7 RW=00) do not fire, so TF is the forward-trace tool.
static TF_ENABLE: AtomicU64 = AtomicU64::new(0);
static TF_WINDOW: AtomicU64 = AtomicU64::new(0);
const TF_STEP_BUDGET: u64 = 400;
/// File offset of a function entry (e.g. NterpGetDexPC 0x778650) that triggers a
/// small TF forward-trace window via a DR0 execute breakpoint. 0 = disabled.
static TF_RIP_TRIGGER: AtomicU64 = AtomicU64::new(0);
/// Small TF window budget for the RIP-triggered trace (covers one function).
const TF_RIP_WINDOW: u64 = 300;

/// Enables TF forward-trace mode (armed by the state-slot write watchpoint hit).
pub fn configure_tf(enable: bool) {
    TF_ENABLE.store(u64::from(enable), Ordering::Relaxed);
}

/// Sets the function-entry file offset that triggers a small TF trace window.
pub fn configure_tf_rip(off: u64) {
    TF_RIP_TRIGGER.store(off, Ordering::Relaxed);
}

/// Arms a small TF window (NterpGetDexPC execution) on the RIP-trigger exec hit.
pub fn tf_arm_rip() {
    TF_WINDOW.store(TF_RIP_WINDOW, Ordering::Relaxed);
    TF_ENABLE.store(2, Ordering::Relaxed);
}

/// Arms a TF forward-trace window at signal-handler entry (FaultManager ->
/// NterpGetDexPC) to capture the actual dex_pc_ptr/saved_dex_pc/Insns/dexpc
/// computation and the kDexNoIndex return condition.
pub fn tf_arm_handler() {
    if TF_ENABLE.load(Ordering::Relaxed) != 0 {
        TF_WINDOW.store(3000, Ordering::Relaxed);
        TF_ENABLE.store(2, Ordering::Relaxed);
    }
}

/// Sets whether the watchpoint dereferences self+OFFSET to get the target VA.
pub fn configure_deref(deref: bool) {
    DEREF.store(u64::from(deref), Ordering::Relaxed);
}

/// Sets the addend applied after the (possibly dereferenced) watchpoint base.
pub fn configure_add(add: u64) {
    WP_ADD.store(add, Ordering::Relaxed);
}

/// Sets an absolute-VA write watchpoint target (0 disables).
pub fn configure_abs(va: u64) {
    ABS_VA.store(va, Ordering::Relaxed);
}

/// Enables combined rare-skip capture (DR0 state CAS + DR1 held store).
pub fn configure_comb(enable: bool) {
    COMB.store(u64::from(enable), Ordering::Relaxed);
}

/// Returns whether the run loop should set RFLAGS.TF for this user entry.
#[inline]
pub fn tf_should_arm(fs_base: u64) -> bool {
    let target = TARGET_FS.load(Ordering::Relaxed);
    (target == 0 || fs_base == target)
        && TF_ENABLE.load(Ordering::Relaxed) == 2
        && TF_WINDOW.load(Ordering::Relaxed) != 0
}

/// Called after a TF single-step #DB is recorded; returns false when the window
/// is exhausted (run loop clears TF).
#[inline]
pub fn tf_step() -> bool {
    let prev = TF_WINDOW.fetch_sub(1, Ordering::Relaxed);
    if prev <= 1 {
        // One-shot: stop after the first forward-trace window so the per-instruction
        // TF trap storm does not freeze the boot.
        TF_ENABLE.store(3, Ordering::Relaxed);
        TF_WINDOW.store(0, Ordering::Relaxed);
    }
    prev > 1
}
/// Cached ART Thread self pointer for the targeted TLS base (0 = uncached).
static CACHED_SELF: AtomicU64 = AtomicU64::new(0);
/// Absolute VAs for DR0-DR3 instruction-execution breakpoints (0 = unused slot).
/// Lets the differential agent watch the state CAS, the RegisterAsLocked SHARED
/// store, and the RegisterAsUnlocked clear simultaneously to localize the skip.
static EXEC_ADDRS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

/// Configures the watchpoint from parsed cmdline values.
pub fn configure(enable: bool, offset: u64, target_fs: u64) {
    OFFSET.store(offset, Ordering::Relaxed);
    TARGET_FS.store(target_fs, Ordering::Relaxed);
    ENABLE.store(enable, Ordering::Relaxed);
}

/// libart file offsets for DR0-DR3 execute breakpoints, resolved against the
/// runtime libart base (ASLR varies per boot/restart). 0 = unused slot.
static EXEC_OFFSETS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
/// Runtime libart load base, captured from the futex-wrapper return RIP
/// (`base = rip - 0x425d18`) so file-offset exec breakpoints track ASLR.
static LIBART_BASE: AtomicU64 = AtomicU64::new(0);

/// Sets up to four libart-file-offset execute breakpoints (resolved at arm time
/// against the captured runtime base). Use when ASLR makes absolute VAs unstable.
pub fn configure_exec_off(offsets: &[u64; 4]) {
    for (slot, off) in EXEC_OFFSETS.iter().zip(offsets.iter()) {
        slot.store(*off, Ordering::Relaxed);
    }
}

/// Captures the runtime libart base (idempotent; first nonzero wins).
pub fn set_libart_base(base: u64) {
    if base != 0 {
        LIBART_BASE.store(base, Ordering::Relaxed);
    }
}

/// Sets up to four absolute-VA instruction-execution breakpoints (DR0-DR3).
pub fn configure_exec(addrs: &[u64; 4]) {
    for (slot, addr) in EXEC_ADDRS.iter().zip(addrs.iter()) {
        slot.store(*addr, Ordering::Relaxed);
    }
}

/// Returns whether the watchpoint is enabled.
#[inline]
pub fn enabled() -> bool {
    ENABLE.load(Ordering::Relaxed)
}

/// Reads DR6 (debug status).
#[inline]
fn read_dr6() -> u64 {
    let v: u64;
    // SAFETY: reading DR6 is a privileged side-effect-free debug register read.
    unsafe {
        core::arch::asm!("mov {out}, dr6", out = lateout(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

/// Writes DR6 (clears pending debug status bits).
#[inline]
fn write_dr6(v: u64) {
    // SAFETY: writing DR6 acknowledges debug exceptions; the caller owns the
    // debug status on this CPU and writes only the architecturally defined bits.
    unsafe {
        core::arch::asm!("mov dr6, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Writes DR7 (debug control); 0 disables all breakpoints.
#[inline]
fn write_dr7(v: u64) {
    // SAFETY: writing DR7 programs local breakpoint enable/condition/length;
    // the caller serializes this with user entry under masked IRQs.
    unsafe {
        core::arch::asm!("mov dr7, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Reads DR7 back (verify programming took effect; KVM may intercept guest DR7).
#[inline]
fn read_dr7() -> u64 {
    let v: u64;
    // SAFETY: reading DR7 is a privileged side-effect-free debug register read.
    unsafe {
        core::arch::asm!("mov {out}, dr7", out = lateout(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

/// Writes DR0 (breakpoint linear address).
#[inline]
fn write_dr0(v: u64) {
    // SAFETY: writing DR0 sets the breakpoint address; paired with DR7 under
    // masked IRQs before user entry so no kernel access matches the user slot.
    unsafe {
        core::arch::asm!("mov dr0, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Writes DR1 (breakpoint linear address).
#[inline]
fn write_dr1(v: u64) {
    // SAFETY: writing DR1 sets the breakpoint address; paired with DR7 under masked IRQs.
    unsafe {
        core::arch::asm!("mov dr1, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Writes DR2 (breakpoint linear address).
#[inline]
fn write_dr2(v: u64) {
    // SAFETY: writing DR2 sets the breakpoint address; paired with DR7 under masked IRQs.
    unsafe {
        core::arch::asm!("mov dr2, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Writes DR3 (breakpoint linear address).
#[inline]
fn write_dr3(v: u64) {
    // SAFETY: writing DR3 sets the breakpoint address; paired with DR7 under masked IRQs.
    unsafe {
        core::arch::asm!("mov dr3, {val}", val = in(reg) v, options(nomem, nostack, preserves_flags));
    }
}

/// Reads a fixup-protected 8-bit-aligned user word (None on fault).
#[inline]
fn read_user_u64(addr: u64) -> Option<u64> {
    let mut lo = 0u32;
    let mut hi = 0u32;
    // SAFETY: addr is a validated user address; aligned fixup-protected loads
    // turn a not-present fault into a nonzero return (IRQs masked by run()).
    let f_lo = unsafe { super::instrs::user_atomic_load_u32(addr as *const u32, &mut lo) };
    // SAFETY: addr+4 is the aligned high half of the same user word.
    let f_hi = unsafe { super::instrs::user_atomic_load_u32((addr + 4) as *const u32, &mut hi) };
    if f_lo | f_hi != 0 {
        return None;
    }
    Some((hi as u64) << 32 | lo as u64)
}

/// Programs DR0 (state CAS word) + DR1 (held store) and detects rare skips.
///
/// ART Thread self = `*(fs_base+0x38)`; held = self+0x9e8; the state CAS word is
/// `*(self+0x38)`. A pending state CAS (B0) not cleared by a held write (B1)
/// before this user return means RegisterAsLocked was skipped — log the skip RIP
/// and registers. This is the rare crash transition the FX probe sees as INV.
fn arm_combined(fs_base: u64) {
    // A state CAS fired in the previous slice but no held store followed: skip.
    let pending = PENDING_CAS.swap(0, Ordering::Relaxed);
    if pending != 0 {
        let n = SKIP_COUNT.fetch_add(1, Ordering::Relaxed);
        log::warn!(
            "G43SKIP #{n} cas_rip={pending:#x} rbx={:#x} rcx={:#x} rax={:#x} fs={fs_base:#x} \
             (state CAS without held store)",
            PENDING_RBX.load(Ordering::Relaxed),
            PENDING_RCX.load(Ordering::Relaxed),
            PENDING_RAX.load(Ordering::Relaxed)
        );
    }
    let Some(thread_self) = read_user_u64(fs_base.wrapping_add(0x38)) else {
        write_dr7(0);
        return;
    };
    let held_addr = thread_self.wrapping_add(0x9e8);
    let Some(state_addr) = read_user_u64(thread_self.wrapping_add(0x38)) else {
        write_dr7(0);
        return;
    };
    write_dr0(state_addr);
    write_dr1(held_addr);
    // L0|L1, RW0=RW1=01 (write), LEN0=LEN1=10 (8 bytes).
    let dr7 = (1u64 << 0) | (1u64 << 2) | (0b01 << 16) | (0b10 << 18) | (0b01 << 20) | (0b10 << 22);
    write_dr7(dr7);
    ARM_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Programs the DR0 execute breakpoint for the RIP-triggered TF window.
/// Returns true when armed (caller skips the write-watchpoint path).
fn arm_tf_rip_trigger() -> bool {
    let trig = TF_RIP_TRIGGER.load(Ordering::Relaxed);
    let tbase = LIBART_BASE.load(Ordering::Relaxed);
    if trig == 0 || tbase == 0 {
        return false;
    }
    write_dr0(tbase.wrapping_add(trig));
    write_dr7(1u64);
    ARM_COUNT.fetch_add(1, Ordering::Relaxed);
    true
}

/// Programs the DR0 write watchpoint for this thread's TLS slot, or disarms.
///
/// Called under masked IRQs immediately before user entry. DR7 local-enable 0,
/// condition 01 (write), length 10 (8 bytes) gives a precise data-write trap on
/// the 8-byte `held_mutexes[72]` slot. Other threads (different `FS_BASE`) get
/// DR7=0 so the watchpoint never fires for them.
#[inline]
#[expect(
    clippy::too_many_lines,
    reason = "G43 debug-watchpoint arm aggregates TF/exec/abs/relative write modes in one gated \
              hot-path entry"
)]
pub fn arm(fs_base: u64) {
    if !enabled() {
        return;
    }
    let target = TARGET_FS.load(Ordering::Relaxed);
    if target != 0 && fs_base != target {
        write_dr7(0);
        return;
    }
    // Combined rare-skip capture: DR0 = state CAS word, DR1 = held_mutexes[72].
    if COMB.load(Ordering::Relaxed) != 0 {
        arm_combined(fs_base);
        return;
    }
    // RIP-triggered small TF window: DR0 execute breakpoint at a function entry
    // (NterpGetDexPC). On the exec hit, on_debug_exception arms a 300-step TF
    // trace capturing the dexpc computation registers (frame/Insns/saved_dex_pc).
    if arm_tf_rip_trigger() {
        return;
    }
    // Instruction-execution breakpoint mode: DR0-DR3 = absolute instruction VAs,
    // RW=00 (execute), LEN=00 (1 byte). #DB faults before the instruction;
    // on_debug_exception records the RIP and disarms (one-shot per user return).
    let base = LIBART_BASE.load(Ordering::Relaxed);
    let resolve = |slot: usize| -> u64 {
        let off = EXEC_OFFSETS[slot].load(Ordering::Relaxed);
        if off != 0 && base != 0 {
            base.wrapping_add(off)
        } else {
            EXEC_ADDRS[slot].load(Ordering::Relaxed)
        }
    };
    let a0 = resolve(0);
    let a1 = resolve(1);
    let a2 = resolve(2);
    let a3 = resolve(3);
    // Exec-offset mode requested but base not yet captured: disarm and skip the
    // heavy per-return write-watchpoint arming so the boot reaches the crash that
    // anchors the libart base (avoids the Heisenbug arming overhead).
    let exec_mode = EXEC_OFFSETS[0].load(Ordering::Relaxed) != 0
        || EXEC_OFFSETS[1].load(Ordering::Relaxed) != 0
        || EXEC_OFFSETS[2].load(Ordering::Relaxed) != 0
        || EXEC_OFFSETS[3].load(Ordering::Relaxed) != 0;
    if exec_mode && a0 | a1 | a2 | a3 == 0 {
        write_dr7(0);
        return;
    }
    if a0 | a1 | a2 | a3 != 0 {
        let mut dr7 = 0u64;
        if a0 != 0 {
            write_dr0(a0);
            dr7 |= 3;
        }
        if a1 != 0 {
            write_dr1(a1);
            dr7 |= 3 << 2;
        }
        if a2 != 0 {
            write_dr2(a2);
            dr7 |= 3 << 4;
        }
        if a3 != 0 {
            write_dr3(a3);
            dr7 |= 3 << 6;
        }
        write_dr7(dr7);
        let n = ARM_COUNT.fetch_add(1, Ordering::Relaxed);
        if n == 0 {
            let rb = read_dr7();
            log::warn!(
                "G43WP exec arm dr0={a0:#x} dr1={a1:#x} dr2={a2:#x} dr3={a3:#x} dr7={dr7:#x} \
                 readback={rb:#x}"
            );
        }
        return;
    }
    // `held_mutexes[72]` lives in the ART `Thread` struct, whose pointer is the
    // TLS slot at `FS_BASE` (self = *(fs_base)). The self pointer is stable for a
    // given TLS base, so cache it after the first fixup-protected user load to
    // keep the per-return cost to just the DR writes (avoid Heisenbug perturbation).
    let mut self_ptr = CACHED_SELF.load(Ordering::Relaxed);
    if self_ptr == 0 {
        let mut lo = 0u32;
        let mut hi = 0u32;
        // SAFETY: fs_base is the validated user TLS base; the aligned 32-bit load
        // reads the low half of the 8-byte Thread self pointer in the active user
        // address space before user entry, with the extable fixup turning a
        // not-present fault into a nonzero return (no sleep, IRQs masked by run()).
        let f_lo = unsafe { super::instrs::user_atomic_load_u32(fs_base as *const u32, &mut lo) };
        // SAFETY: fs_base+4 is the aligned high half of the same user TLS slot.
        let f_hi =
            unsafe { super::instrs::user_atomic_load_u32((fs_base + 4) as *const u32, &mut hi) };
        if f_lo | f_hi != 0 {
            write_dr7(0);
            return;
        }
        self_ptr = (hi as u64) << 32 | lo as u64;
        CACHED_SELF.store(self_ptr, Ordering::Relaxed);
    }
    if TF_ENABLE.load(Ordering::Relaxed) >= 2 {
        write_dr7(0);
        return;
    }
    let abs = ABS_VA.load(Ordering::Relaxed);
    if abs != 0 {
        write_dr0(abs);
        let dr7 = 1u64 | (0b01 << 16) | (0b10 << 18);
        write_dr7(dr7);
        ARM_COUNT.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let slot = self_ptr.wrapping_add(OFFSET.load(Ordering::Relaxed));
    let addr = if DEREF.load(Ordering::Relaxed) != 0 {
        let mut lo = 0u32;
        let mut hi = 0u32;
        // SAFETY: slot is the validated user pointer slot; fixup-protected loads
        // turn a not-present fault into a nonzero return (IRQs masked by run()).
        let f_lo = unsafe { super::instrs::user_atomic_load_u32(slot as *const u32, &mut lo) };
        // SAFETY: slot+4 is the aligned high half of the same user pointer slot.
        let f_hi =
            unsafe { super::instrs::user_atomic_load_u32((slot + 4) as *const u32, &mut hi) };
        if f_lo | f_hi != 0 {
            write_dr7(0);
            return;
        }
        (hi as u64) << 32 | lo as u64
    } else {
        slot
    };
    let addr = addr.wrapping_add(WP_ADD.load(Ordering::Relaxed));
    write_dr0(addr);
    // L0=1, RW0=01 (write), LEN0=10 (8 bytes): bits 0, 16-17=01, 18-19=10.
    let dr7 = 1u64 | (0b01 << 16) | (0b10 << 18);
    write_dr7(dr7);
    ARM_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Records a debug exception if it came from the DR0 watchpoint.
///
/// Returns true when handled (the caller resumes user space). Records only the
/// writing RIP and thread identity into the ring; no user-memory read or console
/// I/O happens here, keeping the trap cheap enough not to hide the timing race.
pub fn dbg_count() -> u64 {
    RING_SEQ.load(Ordering::Relaxed)
}

/// G43: at the RegisterAsLocked SHARED store RIP (Thread::Attach transition,
/// libart file offset 0x67d780 = `mov %rax,0x7a8(%rbx,%rcx,8)`), snapshot the
/// store target registers and compare against the current thread's self pointer
/// (`*(fs_base)`) and the mutator level (72). The held write watchpoint never
/// fires although the store executes, so the store must target a different
/// Thread object (rbx != self) or slot (rcx != 72) — a kernel resume/fork bug.
pub fn capture_store_regs(rip: u64, fs_base: u64, rbx: u64, rcx: u64, rax: u64) {
    let base = LIBART_BASE.load(Ordering::Relaxed);
    if base == 0 || rip != base.wrapping_add(0x67d780) {
        return;
    }
    // ART Thread::Current() = __get_tls()[TLS_SLOT_ART_THREAD_SELF] =
    // *(fs_base + 0x38), NOT *(fs_base) (the bionic TLS block self-pointer).
    let sp = fs_base.wrapping_add(0x38);
    let mut lo = 0u32;
    let mut hi = 0u32;
    // SAFETY: sp is the validated user ART-thread TLS slot; fixup-protected
    // loads turn a not-present fault into a nonzero return (IRQs masked).
    let f_lo = unsafe { super::instrs::user_atomic_load_u32(sp as *const u32, &mut lo) };
    // SAFETY: sp+4 is the aligned high half of the same ART-thread TLS slot.
    let f_hi = unsafe { super::instrs::user_atomic_load_u32((sp + 4) as *const u32, &mut hi) };
    let self_ptr = (hi as u64) << 32 | lo as u64;
    let target = rbx.wrapping_add(0x7a8).wrapping_add(rcx.wrapping_mul(8));
    let expect = self_ptr.wrapping_add(0x9e8);
    log::warn!(
        "G43STORE rip={rip:#x} rbx={rbx:#x} rcx={rcx:#x} rax={rax:#x} self={self_ptr:#x} \
         target={target:#x} expect={expect:#x} rbx_eq_self={} rcx_eq_72={} target_eq_expect={} \
         fload={}",
        rbx == self_ptr,
        rcx == 72,
        target == expect,
        f_lo | f_hi
    );
}

pub fn on_debug_exception(rip: u64, fs_base: u64, rbx: u64, rcx: u64, rax: u64) -> bool {
    if !enabled() {
        return false;
    }
    let dr6 = read_dr6();
    let n = RING_SEQ.load(Ordering::Relaxed);
    if n == 0 {
        log::warn!("G43WP #DB rip={rip:#x} dr6={dr6:#x} fs={fs_base:#x}");
    }
    // TF single-step forward trace (DR6.BS bit 14): record each instruction RIP.
    if dr6 & (1 << 14) != 0 {
        let idx = RING_IDX.fetch_add(1, Ordering::Relaxed) & RING_MASK;
        let seq = RING_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = core::ptr::addr_of!(RING).cast::<Record>().cast_mut();
        // SAFETY: `idx` is masked into the fixed ring, so `add` stays in bounds.
        let slot = unsafe { base.add(idx) };
        // SAFETY: each slot is written by one claimant per wrap; the crash dump
        // reads after the faulting thread stops, so a torn entry loses one sample.
        unsafe {
            core::ptr::write_volatile(
                slot,
                Record {
                    rip,
                    fs_base,
                    dr6,
                    seq,
                    rbx,
                    rcx,
                    rax,
                },
            );
        }
        write_dr6(dr6 & !(1 << 14));
        let _ = tf_step();
        return true;
    }
    // RIP-trigger exec hit (NterpGetDexPC entry): arm a small TF window and let
    // the function execute; the TF BS steps record its dexpc computation.
    if TF_RIP_TRIGGER.load(Ordering::Relaxed) != 0 && dr6 & 1 != 0 {
        tf_arm_rip();
        write_dr6(dr6 & !1);
        write_dr7(0);
        return true;
    }
    // Combined rare-skip capture: B0 = state CAS write, B1 = held store write.
    if COMB.load(Ordering::Relaxed) != 0 && dr6 & 0x3 != 0 {
        if dr6 & 0x2 != 0 {
            // Held store fired: the pending transition CAS completed normally.
            PENDING_CAS.store(0, Ordering::Relaxed);
        }
        if dr6 & 0x1 != 0 {
            // State CAS fired: remember it until the held store (B1) clears it.
            PENDING_CAS.store(rip, Ordering::Relaxed);
            PENDING_RBX.store(rbx, Ordering::Relaxed);
            PENDING_RCX.store(rcx, Ordering::Relaxed);
            PENDING_RAX.store(rax, Ordering::Relaxed);
        }
        write_dr6(dr6 & !0x3);
        return true;
    }
    // DR6 bits 0-3 = B0-B3 (DR0-DR3 breakpoint condition matched).
    if dr6 & 0xf == 0 {
        return false;
    }
    // A state-slot write watchpoint hit (the ART state CAS) arms the TF forward
    // trace window. In TF mode the B0 hit itself is not recorded (it would flood
    // the ring and overwrite the single-step trace); only the TF BS steps record.
    if TF_ENABLE.load(Ordering::Relaxed) == 1 && dr6 & 1 != 0 {
        // Only arm the forward trace when the state write set kRunnable (the
        // ART transition CAS), not any incidental write to the state word.
        let mut s_lo = 0u32;
        let mut s_hi = 0u32;
        // SAFETY: fs_base is the validated user TLS base; fixup-protected loads
        // turn a not-present fault into a nonzero return (IRQs masked by run()).
        let f_lo = unsafe { super::instrs::user_atomic_load_u32(fs_base as *const u32, &mut s_lo) };
        // SAFETY: fs_base+4 is the aligned high half of the same user TLS slot.
        let f_hi =
            unsafe { super::instrs::user_atomic_load_u32((fs_base + 4) as *const u32, &mut s_hi) };
        let self_ptr = (s_hi as u64) << 32 | s_lo as u64;
        let mut p_lo = 0u32;
        let mut p_hi = 0u32;
        let sp = self_ptr.wrapping_add(0x38);
        // SAFETY: sp is the user state-pointer slot; fixup-protected aligned load.
        let g_lo = unsafe { super::instrs::user_atomic_load_u32(sp as *const u32, &mut p_lo) };
        // SAFETY: sp+4 is the aligned high half of the state-pointer slot.
        let g_hi =
            unsafe { super::instrs::user_atomic_load_u32((sp + 4) as *const u32, &mut p_hi) };
        let state_ptr = (p_hi as u64) << 32 | p_lo as u64;
        let mut w = 0u32;
        // SAFETY: state_ptr is the user state_and_flags word; fixup-protected load.
        let w_f = unsafe { super::instrs::user_atomic_load_u32(state_ptr as *const u32, &mut w) };
        let state = (w >> 16) & 0xffff;
        if f_lo | f_hi | g_lo | g_hi | w_f == 0 && state == 0x43 {
            TF_WINDOW.store(TF_STEP_BUDGET, Ordering::Relaxed);
            TF_ENABLE.store(2, Ordering::Relaxed);
        }
        write_dr6(dr6 & !0xf);
        write_dr7(0);
        return true;
    }
    let idx = RING_IDX.fetch_add(1, Ordering::Relaxed) & RING_MASK;
    let seq = RING_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = core::ptr::addr_of!(RING).cast::<Record>().cast_mut();
    // SAFETY: `idx` is masked into the fixed ring, so `add` stays in bounds.
    let slot = unsafe { base.add(idx) };
    // SAFETY: each slot is written by one claimant per wrap; the crash dump reads
    // after the faulting thread stops, so a torn entry at worst loses one sample.
    unsafe {
        core::ptr::write_volatile(
            slot,
            Record {
                rip,
                fs_base,
                dr6,
                seq,
                rbx,
                rcx,
                rax,
            },
        );
    }
    // Acknowledge B0-B3 and disarm DR7 so the rest of this user slice runs
    // unwatched (one sample per user-return). arm() re-arms on the next return.
    write_dr6(dr6 & !0xf);
    write_dr7(0);
    true
}

/// Dumps the recorded watchpoint ring (called on the crashing user VA0 fault).
pub fn dump() {
    if !enabled() {
        return;
    }
    let total = RING_SEQ.load(Ordering::Relaxed);
    let idx = RING_IDX.load(Ordering::Relaxed);
    let count = total.min(RING_LEN as u64) as usize;
    log::warn!(
        "G43WP armed={} ring total={total} showing last {count} held[72] writes (addr2line RIPs):",
        ARM_COUNT.load(Ordering::Relaxed)
    );
    let start = idx.wrapping_sub(count);
    for i in 0..count {
        let slot = start.wrapping_add(i) & RING_MASK;
        let base = core::ptr::addr_of!(RING).cast::<Record>();
        // SAFETY: `slot` is masked into the fixed ring, so `add` stays in bounds.
        let ptr = unsafe { base.add(slot) };
        // SAFETY: reading the fixed ring single-threaded in the crash dump path.
        let rec = unsafe { core::ptr::read_volatile(ptr) };
        log::warn!(
            "G43WP seq={} rip={:#x} fs={:#x} dr6={:#x} rbx={:#x} rcx={:#x} rax={:#x}",
            rec.seq,
            rec.rip,
            rec.fs_base,
            rec.dr6,
            rec.rbx,
            rec.rcx,
            rec.rax
        );
    }
}

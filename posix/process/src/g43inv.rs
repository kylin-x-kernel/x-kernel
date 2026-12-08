// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 lightweight ART invariant detector (x86_64, gated `xkernel.g43fault=1`).
//!
//! Samples user-return traps and reads the ART thread state plus
//! `held_mutexes[kMutatorLock]` through lock-free `kuaccess::atomic_load_u32`
//! (no address-space lock, minimal timing perturbation so the timing-sensitive
//! Nterp race still reproduces). Two detections:
//!
//! * `G43INVARIANT` — a thread is `kRunnable` with a zero held slot (the
//!   invariant violation that precedes the Nterp VA0 crash).
//! * `G43LOST` — a thread's held slot transitioned from non-zero to zero *while
//!   staying `kRunnable`* between two samples. This pinpoints the store-loss /
//!   spurious-unlock moment (RegisterAsLocked store lost, or RegisterAsUnlocked
//!   without a state change) and dumps the trap ring so the preceding kernel
//!   resume sequence (futex wake / sigreturn) is visible.
//!
//! Hardware `FS_BASE` still holds the user TLS base because the kernel uses GS,
//! not FS, for its own per-CPU data.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use kprocess::Tid;

use crate::runtime::g43_trap_dump;

static N: AtomicU32 = AtomicU32::new(0);

/// Per-thread last observed (state, held-nonzero) snapshot, indexed by tid.
/// Packed: low 16 = state, bit 16 = held nonzero, bit 17 = valid.
const SLOTS: usize = 256;
static LAST: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
/// Entry RIP at the last sample where held was nonzero (RegisterAsLocked region).
static LAST_HELD_RIP: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Per-slot once-flag so the transition ctrl-ring dump fires at most once per thread.
static TRANS_DUMPED: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
/// Last observed FS_BASE per thread (persistent across traps, unlike per-trap
/// ptrace regs). Lets the G56 ART thin-lock owner map resolve idle threads'
/// `Thread* = *(fs_base+0x38)` even when they have not trapped recently.
static FS_BASE: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Returns the last observed FS_BASE for `tid`, if any sample recorded it.
pub fn fs_base_for_tid(tid: Tid) -> Option<u64> {
    let v = FS_BASE[(tid as usize) % SLOTS].load(Ordering::Relaxed);
    if v == 0 { None } else { Some(v) }
}

/// Records the thread's validated TLS base from its `UserContext.fs_base` field.
///
/// Unlike a sampled `rdmsr` of hardware FS_BASE (stale for idle threads and able
/// to read a contaminated value mid-trap), this stores the kernel-owned
/// `UserContext.fs_base` — the same value `program_fs_base` writes to hardware on
/// every user entry. It is stable for the life of the thread (set once via
/// `set_tls`), so a single atomic store per user-return gives a reliable
/// persistent map even for threads that have not trapped recently. No `rdmsr`,
/// no address-space read: the store is a few nanoseconds and does not perturb the
/// timing-sensitive boot. Called from the user-return loop under `snaponly`.
#[cfg(target_arch = "x86_64")]
pub fn record_fs_base(tid: Tid, fs_base: u64) {
    if fs_base != 0 {
        FS_BASE[(tid as usize) % SLOTS].store(fs_base, Ordering::Relaxed);
    }
}

/// Samples the ART mutator-held invariant for the trapping thread.
pub(crate) fn check(tid: Tid, entry_rip: u64) {
    if !N.fetch_add(1, Ordering::Relaxed).is_multiple_of(1024) {
        return;
    }
    let fs_base: usize;
    // SAFETY: rdmsr IA32_FS_BASE (0xC0000100) is a side-effect-free privileged
    // read. IRQs are masked in the trap return path, so the value is stable and
    // belongs to the trapping user thread (the kernel never programs FS_BASE for
    // its own use between user entry and this trap).
    unsafe {
        let lo: u32;
        let hi: u32;
        core::arch::asm!(
            "rdmsr",
            in("ecx") 0xC000_0100u32,
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags),
        );
        fs_base = ((hi as u64) << 32 | lo as u64) as usize;
    }
    FS_BASE[(tid as usize) % SLOTS].store(fs_base as u64, Ordering::Relaxed);
    let rd = |addr: usize| -> Option<u32> { kuaccess::atomic_load_u32(addr).ok() };
    let r64 = |addr: usize| -> Option<u64> {
        Some((rd(addr)? as u64) | ((rd(addr.wrapping_add(4))? as u64) << 32))
    };
    let Some(self_ptr) = r64(fs_base) else { return };
    let Some(state_ptr) = r64(self_ptr.wrapping_add(0x38) as usize) else {
        return;
    };
    let Some(state_word) = rd(state_ptr as usize) else {
        return;
    };
    let state = (state_word >> 16) & 0xffff;
    let held = r64(state_ptr.wrapping_add((0x7a8 + 72 * 8) as u64) as usize).unwrap_or(1);
    let slot = (tid as usize) % SLOTS;
    let held_nz = held != 0;
    let cur = (state & 0xffff) | (if held_nz { 1 << 16 } else { 0 }) | (1 << 17);
    let prev = LAST[slot].swap(cur, Ordering::Relaxed);
    if held_nz {
        LAST_HELD_RIP[slot].store(entry_rip, Ordering::Relaxed);
    }
    let prev_valid = prev & (1 << 17) != 0;
    let prev_state = prev & 0xffff;
    let prev_held_nz = prev & (1 << 16) != 0;
    // State became kRunnable since the last sample: this user-return resume RIP is
    // the transition continuation. held must already be set (RegisterAsLocked ran
    // right after the state CAS); held0 here means the resume skipped it.
    if prev_valid && prev_state != 0x43 && state == 0x43 {
        warn!(
            "G43TRANS tid={tid} ->kRunnable entry_rip={entry_rip:#x} held={} \
             prev_state={prev_state:#x} self={self_ptr:#x}",
            if held_nz { 1 } else { 0 }
        );
        if !held_nz && TRANS_DUMPED[slot].swap(1, Ordering::Relaxed) == 0 {
            // Dump the futex/sigreturn/restart resume-RIP ring at the transition
            // to localize which kernel resume skipped RegisterAsLocked.
            ktask::syscall_hist::dump(tid);
            g43_trap_dump(tid);
        }
    }
    // held cleared while staying kRunnable: the store-loss / spurious-unlock moment.
    if prev_valid && prev_state == 0x43 && prev_held_nz && state == 0x43 && !held_nz {
        let last_rip = LAST_HELD_RIP[slot].load(Ordering::Relaxed);
        warn!(
            "G43LOST tid={tid} held1->0 kRunnable entry_rip={entry_rip:#x} \
             last_held_rip={last_rip:#x} self={self_ptr:#x}"
        );
        g43_trap_dump(tid);
    }
    // Sleepable CodeItem pre-read: the crash dump handed off the faulting Nterp
    // method+sp; walk the CodeItem chain with fault resolution here (user-return
    // sleepable context) to capture insns_size/Insns/out_regs and the actual dexpc.
    if let Some((m, crash_sp)) = ktask::g43_method::take() {
        g43_codeitem_sleepable(&kprocess::current_user_thread(), m, crash_sp);
    }
    if state == 0x43 && !held_nz {
        // kRunnable+held0 is normal while spinning in SharedLock contention
        // (futex wait). The crash-relevant violation is held0 while executing
        // Java: entry_rip in the Nterp interpreter (libart+0x387xxx) or compiled
        // OAT code (low address). Filter out the futex-contention false positives.
        let base = ktask::libart_base::get();
        let off = entry_rip.wrapping_sub(base);
        let is_java = (base != 0 && (0x380000..0x400000).contains(&off)) || entry_rip < 0x1000_0000;
        if is_java {
            warn!(
                "G43INVARIANT tid={tid} kRunnable+held0 JAVA entry_rip={entry_rip:#x} \
                 off={off:#x} self={self_ptr:#x}"
            );
            g43_trap_dump(tid);
        }
    }
}

/// Sleepable CodeItem chain walk for the crashing Nterp method (handoff from the
/// crash dump). Resolves demand faults so Class/dex_cache/dex_file/CodeItem pages
/// populate, then computes out_regs/insns_size/Insns/saved_dex_pc/dexpc to localize
/// the NterpGetDexPC kDexNoIndex boundary failure (dexpc >= insns_size or Insns==0).
#[expect(
    clippy::too_many_lines,
    reason = "CG-024-lint-exceptions: gated G43 diagnostic aggregates the full CodeItem chain \
              resolution and dexpc computation in one sleepable probe"
)]
fn g43_codeitem_sleepable(thr: &kprocess::Thread, method: u64, crash_sp: u64) {
    let Ok(live) = thr.process().address_space() else {
        return;
    };
    let r64 = |addr: usize| -> Option<u64> {
        let _ = live.resolve_page_fault(
            memaddr::VirtAddr::from_usize(addr),
            khal::paging::MappingFlags::READ,
        );
        let g = live.lock();
        let mut b = [0u8; 8];
        g.read(memaddr::VirtAddr::from_usize(addr), &mut b)
            .ok()
            .map(|_| u64::from_le_bytes(b))
    };
    let r32 = |addr: usize| -> Option<u32> {
        let _ = live.resolve_page_fault(
            memaddr::VirtAddr::from_usize(addr),
            khal::paging::MappingFlags::READ,
        );
        let g = live.lock();
        let mut b = [0u8; 4];
        g.read(memaddr::VirtAddr::from_usize(addr), &mut b)
            .ok()
            .map(|_| u32::from_le_bytes(b))
    };
    let r16 = |addr: usize| -> Option<u16> {
        let _ = live.resolve_page_fault(
            memaddr::VirtAddr::from_usize(addr),
            khal::paging::MappingFlags::READ,
        );
        let g = live.lock();
        let mut b = [0u8; 2];
        g.read(memaddr::VirtAddr::from_usize(addr), &mut b)
            .ok()
            .map(|_| u16::from_le_bytes(b))
    };
    let m = method as usize;
    let class = match r64(m) {
        Some(v) => (v & 0xffff_ffff) as usize,
        None => {
            warn!("G43SLEEP fail class m={m:#x}");
            return;
        }
    };
    let dex_cache = match r64(class + 0x10) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail dex_cache class={class:#x}");
            return;
        }
    };
    let dex_file = match r64(dex_cache + 0x10) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail dex_file dc={dex_cache:#x}");
            return;
        }
    };
    let dex_base = match r64(dex_file + 0x8) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail dex_base df={dex_file:#x}");
            return;
        }
    };
    let method_ids = match r64(dex_file + 0x68) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail method_ids df={dex_file:#x}");
            return;
        }
    };
    let dex_idx = match r32(m + 0x8) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail dex_idx m={m:#x}");
            return;
        }
    };
    let cio = match r32(method_ids + dex_idx * 12 + 8) {
        Some(v) => v as usize,
        None => {
            warn!("G43SLEEP fail cio mi={method_ids:#x} idx={dex_idx}");
            return;
        }
    };
    let ci = dex_base + cio;
    let outs = match r16(ci + 4) {
        Some(v) => v as usize,
        None => return,
    };
    let isz = match r32(ci + 12) {
        Some(v) => v as usize,
        None => return,
    };
    let insns = (ci + 16) & !1;
    let dpp = (crash_sp as usize) + 8 + ((outs * 4 + 7) & !7);
    let saved = match r64(dpp) {
        Some(v) => v as usize,
        None => return,
    };
    let dexpc = (saved.wrapping_sub(insns)) >> 1;
    warn!(
        "G43SLEEP chain ci={ci:#x} cio={cio:#x} outs={outs} isz={isz} insns={insns:#x} \
         dpp={dpp:#x} saved={saved:#x} dexpc={dexpc} ge_isz={} insns0={}",
        dexpc >= isz,
        insns == 0
    );
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::def_test;
use x86_64::registers::mxcsr::MxCsr;

use super::*;

/// Writes a 64-bit value into XMM0.
#[cfg(feature = "fp-simd")]
fn write_xmm0(value: u64) {
    // SAFETY: `movq` moves a general register into XMM0; the `out("xmm0")`
    // operand tells the compiler the register is clobbered.
    unsafe {
        core::arch::asm!("movq xmm0, {v}", v = in(reg) value, out("xmm0") _);
    }
}

/// Reads the low 64 bits of XMM0.
#[cfg(feature = "fp-simd")]
fn read_xmm0() -> u64 {
    let value: u64;
    // SAFETY: reads the current XMM0; declaring it `out` is conservative
    // but lets the compiler reference the register.
    unsafe {
        core::arch::asm!("movq {v}, xmm0", v = out(reg) value, out("xmm0") _);
    }
    value
}

#[cfg(feature = "fp-simd")]
#[def_test]
fn test_user_restorable_context_round_trips_fp_state() {
    let ctx = UserContext::new(0x1004, VirtAddr::from_usize(0x2000), 7);

    write_xmm0(0x1122_3344_5566_7788);
    let reset = MxCsr::default();
    x86_64::registers::mxcsr::write(reset);

    let saved = ctx.save_user_restorable();

    // Clobber the live FP/SIMD state the way a signal handler would.
    write_xmm0(0);
    x86_64::registers::mxcsr::write(reset & !MxCsr::PRECISION_MASK);

    let mut restored = ctx;
    restored.restore_user_restorable(saved);

    assert_eq!(
        read_xmm0(),
        0x1122_3344_5566_7788,
        "XMM0 must be restored from the signal restorable context"
    );
    assert_eq!(
        x86_64::registers::mxcsr::read(),
        reset,
        "MXCSR must be restored from the signal restorable context"
    );
}

#[cfg(feature = "fp-simd")]
#[def_test]
fn test_restore_masks_unsupported_mxcsr_bits() {
    let mut ctx = UserContext::new(0x1004, VirtAddr::from_usize(0x2000), 7);
    let (mut bytes, len) = ExtendedState::capture().signal_bytes();
    bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut saved = ctx.save_user_restorable();
    saved.fp = ExtendedState::from_signal_bytes(&bytes[..len]).unwrap();

    // Must not raise #GP in kernel mode.
    ctx.restore_user_restorable(saved);

    assert_eq!(
        x86_64::registers::mxcsr::read().bits() & !super::super::xstate::mxcsr_mask(),
        0,
        "unsupported MXCSR bits must be cleared before FXRSTOR"
    );
}

/// G43 regression: `FS_BASE` must be re-programmed on every user return even
/// when the per-CPU cache already claims the base is applied.
///
/// The old cache-skip (`if cache != fs_base { wrmsr }`) let a thread resume
/// with a stale hardware base — another thread's TLS — once the
/// cache==hardware invariant broke across context switch/migration. ART's
/// `RegisterAsLocked` held-store then landed in the wrong thread's
/// `held_mutexes`, declining the Nterp implicit null check (system_server
/// SIGSEGV loop). This reproduces the broken invariant directly: hardware
/// holds `stale` while the cache records `target`, and `program_fs_base` must
/// still force hardware back to `target`.
#[def_test(serial)]
fn test_fs_base_reprogrammed_despite_matching_cache() {
    let mut ctx = UserContext::new(0x1004, VirtAddr::from_usize(0x2000), 7);
    let target: u64 = 0x1234_5000;
    let stale: u64 = 0x9abc_d000;
    ctx.set_tls(target as usize);

    // SAFETY: publishing a test TLS base into FS_BASE; the kernel uses GS, not
    // FS, so this cannot disturb kernel per-CPU access. Restored below.
    unsafe { karch::write_thread_pointer(stale as usize) };
    APPLIED_FS_BASE.store_current(target);

    ctx.program_fs_base();

    assert_eq!(
        karch::read_thread_pointer() as u64,
        target,
        "FS_BASE must be re-programmed even when the cache matches (G43)"
    );

    // SAFETY: resetting FS_BASE to a neutral value so later tests are
    // unaffected; the kernel uses GS, not FS.
    unsafe { karch::write_thread_pointer(0) };
    APPLIED_FS_BASE.store_current(u64::MAX);
}

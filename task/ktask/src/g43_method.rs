// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G43 crashing-method handoff for sleepable CodeItem pre-read.
//!
//! The crash dump (non-sleepable, MM lock held) records the faulting Nterp
//! method pointer here. The user-return detector (sleepable) reads it and walks
//! the CodeItem chain with fault resolution to capture insns_size/Insns/out_regs
//! and the actual dexpc, localizing the NterpGetDexPC kDexNoIndex boundary fail.

use core::sync::atomic::{AtomicU64, Ordering};

static METHOD: AtomicU64 = AtomicU64::new(0);
static SP: AtomicU64 = AtomicU64::new(0);

/// Records the crashing method + sp from the crash dump.
pub fn store(method: u64, sp: u64) {
    METHOD.store(method, Ordering::Relaxed);
    SP.store(sp, Ordering::Relaxed);
}

/// Takes the recorded crashing method + sp (clears to avoid re-processing).
pub fn take() -> Option<(u64, u64)> {
    let m = METHOD.swap(0, Ordering::Relaxed);
    let s = SP.load(Ordering::Relaxed);
    if m == 0 { None } else { Some((m, s)) }
}

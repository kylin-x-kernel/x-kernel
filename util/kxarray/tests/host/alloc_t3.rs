// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T3 allocation-tier falsification pin, host lane only. The kernel-lane
//! mirror set (ut-tests/alloc_t3.rs) covers the positive semantics; this
//! file keeps ONLY the expected-panic pair: the auditor's `marks drift`
//! trap needs the std test harness to contain the panic, and the guest
//! executor has no panic containment, so the pin cannot ride that lane.
//! The fixture never enters a read scope, which is what keeps it
//! host-linkable.

use alloc::sync::Arc;

use kalloc_types::AllocFlags;

use crate::XArray;

/// Paired falsification (T3 safety-mat rule): allocation reads the mark,
/// never the slot behind it. Corrupting the leaf mark field must change
/// the allocation answer — a slot-verifying scan would shrug and pass.
#[test]
#[should_panic(expected = "marks drift")]
fn alloc_prunes_by_mark_not_by_slot() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: private task fixture chain.
    unsafe { array.store_value(7, 7, AllocFlags::NOWAIT) }.unwrap();
    // One occupied bit in an otherwise all-free leaf.
    // SAFETY: exclusive fixture corrupts only the aggregate field.
    let root = unsafe { &*array.root.load(core::sync::atomic::Ordering::Acquire) };
    assert_eq!(root.mask(crate::node::FREE_MARK), !(1u64 << 7));
    // The lie is the test; the setter is the same one the refresh uses.
    root.set_mask(crate::node::FREE_MARK, 0);
    // With the false "nothing free" mark, the window below the root's
    // coverage must come back full — although every slot 0..63 is real-free.
    // SAFETY: exclusive fixture chain.
    let lied = unsafe { array.alloc_range(0, 10, AllocFlags::NOWAIT) };
    assert!(
        lied.is_err(),
        "a mark-blind implementation would hand out 0"
    );
    // SAFETY: exclusive fixture chain.
    assert_eq!(
        unsafe { array.alloc_range(0, 100, AllocFlags::NOWAIT) }.unwrap(),
        64
    );
}

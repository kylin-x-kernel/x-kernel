// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T3 user-mark falsification pin, host lane only: the auditor's expected
//! panic needs the std test harness to contain it (the guest executor has
//! no panic containment), and the fixture stays out of any read scope, so
//! it remains host-linkable. Positive user-mark semantics mirror on the
//! kernel lane (ut-tests/usermark_t3.rs).

use alloc::sync::Arc;

use kalloc_types::AllocFlags;

use crate::XArray;

/// The auditor must also falsify user-mark aggregation drift.
#[test]
#[should_panic(expected = "user marks drift")]
fn auditor_catches_user_mark_corruption() {
    let array = XArray::<Arc<usize>>::new();
    for index in 0..128 {
        // SAFETY: host task-equivalent context, nonblocking allocation/free.
        unsafe { array.insert_with_flags(index, Arc::new(index), AllocFlags::NOWAIT) }.unwrap();
    }
    // SAFETY: exclusive fixture; corrupt only the root's aggregate field.
    unsafe {
        array.set_mark(70);
        let root = &*array.root.load(core::sync::atomic::Ordering::Acquire);
        root.set_mask(crate::node::USER_MARK, 0);
        array.check_marks_tree();
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Mark-visibility litmus (the "Mark visibility" row of the production
//! mapping): a mark is TWO stores — the leaf bit and the parent aggregate
//! — written only under the writer lock and read by lock-free readers
//! through Release/Acquire on the bitmap words themselves. A reader that
//! observes the aggregate must observe the leaf bit too; negative controls
//! prove the model discriminates the wrong orderings.

use loom::{
    sync::{
        Arc,
        atomic::{
            AtomicUsize,
            Ordering::{self, *},
        },
    },
    thread,
};

#[derive(Default)]
struct MarkPair {
    leaf_bits: AtomicUsize,
    parent_bits: AtomicUsize,
}

fn mark_visibility(publish: Ordering, observe: Ordering) {
    loom::model(move || {
        let pair = Arc::new(MarkPair::default());
        let writer_pair = pair.clone();
        let writer = thread::spawn(move || {
            // Leaf bit first, then the aggregate (the `kradix::Cursor::apply_bit` order).
            writer_pair.leaf_bits.store(1 << 5, publish);
            writer_pair.parent_bits.store(1 << 0, publish);
        });
        if pair.parent_bits.load(observe) & 1 != 0 {
            assert!(
                pair.leaf_bits.load(Acquire) & (1 << 5) != 0,
                "aggregated mark implies the leaf bit"
            );
        }
        writer.join().unwrap();
    });
}

#[test]
fn release_acquire_mark_is_consistent() {
    mark_visibility(Release, Acquire);
}

#[test]
#[should_panic(expected = "aggregated mark")]
fn relaxed_mark_publish_is_detected() {
    mark_visibility(Relaxed, Acquire);
}

#[test]
#[should_panic(expected = "aggregated mark")]
fn relaxed_mark_observation_is_detected() {
    mark_visibility(Release, Relaxed);
}

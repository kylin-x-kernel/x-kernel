// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! T2 value tier, host mirror (manual channel): codec shape, channel
//! mutual invisibility, free-bit participation, and the 63-bit boundary.
//! Owner-`remove` interplay needs the host RCU service and lives only in
//! the kernel-tier suite; everything below is pure tree logic.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use crate::{AllocFlags, XArray};

#[test]
fn value_codec_shape_and_boundary() {
    // Linux form: bit 0 tags, usize::BITS - 1 data bits.
    assert_eq!(crate::node::VALUE_BITS, 63);
    assert!(crate::node::is_value(crate::node::mk_value(7)));
    // SAFETY: mk_value produced this exact tagged pointer.
    assert_eq!(
        unsafe { crate::node::to_value(crate::node::mk_value(7)) },
        7
    );
    let array = XArray::<Arc<usize>>::new();
    // The window is the FULL 63-bit span (the reservation sentinel lives
    // in the internal encoding, not the value top); one bit past it is
    // rejected outright.
    // SAFETY: private task fixture, no allocation needed in an empty tree.
    unsafe { array.store_value(0, (1usize << 63) - 2, AllocFlags::NOWAIT) }.unwrap();
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 0)),
        Some((1usize << 63) - 2)
    );
    // SAFETY: same fixture contract.
    unsafe { array.store_value(3, (1usize << 63) - 1, AllocFlags::NOWAIT) }.unwrap();
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 3)),
        Some((1usize << 63) - 1),
        "top value round-trips"
    );
    // SAFETY: same fixture contract.
    let overflow = unsafe { array.store_value(1, 1usize << 63, AllocFlags::NOWAIT) };
    assert!(matches!(overflow, Err((_, v)) if v == 1usize << 63));
}

#[test]
fn channels_are_mutually_invisible() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host task-equivalent context with nonblocking allocation/free.
    unsafe { array.insert_with_flags(0, Arc::new(11), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture after the completed insert.
    assert!(matches!(
        unsafe { array.store_value(0, 9, AllocFlags::NOWAIT) },
        Err((_, 9))
    ));
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 0)),
        None,
        "owners are invisible to value reads"
    );
    // SAFETY: exclusive fixture.
    assert_eq!(
        unsafe { array.remove_value(0) },
        None,
        "owner slots stay put"
    );
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { array.replace_value(0, 9) }, None);
    assert!(
        array.get_owned_locked(0).is_some(),
        "the owner survived every value-channel call"
    );

    // SAFETY: exclusive fixture.
    unsafe { array.store_value(1, 5, AllocFlags::NOWAIT) }.unwrap();
    assert!(array.get_owned_locked(1).is_none(), "values are not owners");
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { array.take_quiescent_fixture(1) }, None);
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 1)),
        Some(5),
        "the value survived"
    );
}

#[test]
fn value_slots_participate_in_free_bit_accounting() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture; empty tree needs no allocation.
    unsafe { array.store_value(3, 42, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture after the publish.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_eq!(root.height(), 1);
    assert_eq!(
        root.mask(crate::node::FREE_MARK) & (1 << 3),
        0,
        "a value slot occupies its index"
    );
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { array.remove_value(3) }, Some(42));
    // SAFETY: exclusive fixture; removal keeps the path skeleton.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert_ne!(root.mask(crate::node::FREE_MARK) & (1 << 3), 0, "the freed bit returns");
}

#[test]
fn replace_value_swaps_in_place() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture, empty tree.
    unsafe { array.store_value(5, 100, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { array.replace_value(5, 200) }, Some(100));
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 5)),
        Some(200)
    );
    // SAFETY: exclusive fixture.
    assert_eq!(unsafe { array.replace_value(6, 1) }, None);
    assert_eq!(krcu::with_read(|scope| array.load_value(scope, 6)), None);
}

#[test]
fn mixed_tree_owner_search_skips_values() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture chain; each call completes before the next.
    unsafe {
        array
            .insert_with_flags(0, Arc::new(0), AllocFlags::NOWAIT)
            .unwrap();
        array.store_value(1, 111, AllocFlags::NOWAIT).unwrap();
        array
            .insert_with_flags(2, Arc::new(2), AllocFlags::NOWAIT)
            .unwrap();
    }
    let (key, owner) = array.get_next_owned_locked(1).expect("owner at 2");
    assert_eq!(key, 2);
    assert_eq!(*owner, 2);
    assert!(array.get_next_owned_locked(3).is_none());
}

#[test]
fn value_channel_grows_paths_like_insert() {
    let array = XArray::<Arc<usize>>::new();
    // SAFETY: host fixture; growth allocates NOWAIT.
    unsafe { array.store_value(67, 67, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture after the publish.
    let root = unsafe { &*array.root.load(Ordering::Acquire) };
    assert!(root.height() > 1, "key 67 forced growth");
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 67)),
        Some(67)
    );
    // SAFETY: exclusive fixture chain.
    unsafe { array.insert_with_flags(64, Arc::new(64), AllocFlags::NOWAIT) }.unwrap();
    assert_eq!(krcu::with_read(|scope| array.load_value(scope, 64)), None);
    assert!(array.get_owned_locked(64).is_some());
    assert_eq!(
        krcu::with_read(|scope| array.load_value(scope, 67)),
        Some(67),
        "sibling value untouched"
    );
}

#[test]
fn destroying_a_tree_with_values_skips_tagged_slots() {
    use core::sync::atomic::AtomicUsize;
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    #[derive(Debug)]
    struct DropProbe;
    impl Drop for DropProbe {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }
    let array = XArray::<Arc<DropProbe>>::new();
    // SAFETY: private task fixture; primitive callback-safe payload.
    unsafe { array.insert_with_flags(0, Arc::new(DropProbe), AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture.
    unsafe { array.store_value(1, 12345, AllocFlags::NOWAIT) }.unwrap();
    // SAFETY: exclusive fixture chain; key 700 forces a taller spine with a
    // tagged sibling inside the same tree.
    unsafe { array.insert_with_flags(700, Arc::new(DropProbe), AllocFlags::NOWAIT) }.unwrap();
    drop(array);
    assert_eq!(
        DROPS.load(Ordering::Relaxed),
        2,
        "owners drop exactly once; the tagged word is skipped, never freed"
    );
}

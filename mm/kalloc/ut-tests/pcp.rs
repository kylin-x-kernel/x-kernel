// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::def_test;

use super::*;

#[def_test]
fn test_per_cpu_pages_new_empty() {
    let cache = PerCpuPages::<1, 12>::new();
    assert_eq!(cache.len(), 0);
}

#[def_test]
fn test_per_cpu_pages_push_pop() {
    let mut cache = PerCpuPages::<2, 6>::new();
    assert!(cache.try_push(0x2000).is_ok());
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.try_pop(), Some(0x2000));
    assert_eq!(cache.len(), 0);
}

#[def_test]
fn test_per_cpu_pages_pop_empty_returns_none() {
    let mut cache = PerCpuPages::<1, 12>::new();
    assert_eq!(cache.try_pop(), None);
}

#[def_test]
fn test_per_cpu_pages_push_full_returns_err() {
    let mut cache = PerCpuPages::<4, 6>::new();
    for i in 0..6 {
        assert!(cache.try_push(0x1000 * (i + 1)).is_ok());
    }
    assert_eq!(cache.len(), 6);
    assert_eq!(cache.try_push(0xFFFF_0000), Err(0xFFFF_0000));
}

#[def_test]
fn test_per_cpu_pages_lifo_order() {
    let mut cache = PerCpuPages::<1, 12>::new();
    cache.try_push(0x1000).unwrap();
    cache.try_push(0x2000).unwrap();
    cache.try_push(0x3000).unwrap();
    assert_eq!(cache.try_pop(), Some(0x3000));
    assert_eq!(cache.try_pop(), Some(0x2000));
    assert_eq!(cache.try_pop(), Some(0x1000));
}

#[def_test]
fn test_constants_reasonable() {
    assert!(C1 >= 4);
    assert!(C2 >= 2);
    assert!(C3 >= 2);
    assert!(C4 >= 2);
}

fn release_cache<const NR_PAGES: usize, const COUNT: usize>(
    cache: &mut PerCpuPages<NR_PAGES, COUNT>,
    palloc: &mut BuddyPageAllocator<PAGE_SIZE_4K>,
    first: usize,
) {
    let mut next = Some(first);
    while let Some(address) = next {
        for (base, order) in split_to_chunks::<PAGE_SIZE_4K>(address, NR_PAGES * PAGE_SIZE_4K) {
            palloc.deallocate_pages(base, 1 << order);
        }
        next = cache.try_pop();
    }
}

#[def_test]
fn test_refill_fills_cache() {
    let mut palloc = crate::global_allocator().palloc.lock();
    let before = palloc.available_pages();
    let mut cache = PerCpuPages::<1, 12>::new();
    let address = cache.refill(&mut palloc).unwrap();
    assert!(address.is_multiple_of(PAGE_SIZE_4K));
    assert_eq!(cache.len(), 7);
    assert_eq!(before - palloc.available_pages(), 8);
    release_cache(&mut cache, &mut palloc, address);
    assert_eq!(palloc.available_pages(), before);
}

#[def_test]
fn test_refill_returns_rounding_slack() {
    let mut palloc = crate::global_allocator().palloc.lock();
    let before = palloc.available_pages();
    let mut cache = PerCpuPages::<3, 6>::new();
    let address = cache.refill(&mut palloc).unwrap();
    // Four three-page blocks retain twelve pages, including the returned one;
    // the rounded buddy request's surplus must already be back in inventory.
    assert_eq!(before - palloc.available_pages(), 12);
    assert_eq!(cache.len(), 3);
    release_cache(&mut cache, &mut palloc, address);
    assert_eq!(palloc.available_pages(), before);
}

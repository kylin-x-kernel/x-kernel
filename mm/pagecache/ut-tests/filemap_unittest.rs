// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use khal::paging::{MappingFlags, PageTable};
use memaddr::{PAGE_SIZE_4K, VirtAddr};
use unittest::def_test;

use super::*;

#[def_test]
fn collected_folios_reject_removed_and_uninitialized_pages() {
    let cache = MappingPages::new();
    let count = FolioBatch::CAPACITY + 2;
    for index in 0..count {
        let mut folio = Folio::new_zeroed(index as u64).unwrap();
        folio.data()[..3].copy_from_slice(b"old");
        assert!(cache.filemap_add_folio(folio).is_ok());
    }
    let (batch, run_len) = cache.get_folios_contig_with_run_len(0, count);
    assert_eq!(batch.len(), FolioBatch::CAPACITY);
    assert_eq!(run_len, count);
    cache
        .resize_cached_folios((count * PAGE_SIZE_4K) as u64, 0)
        .unwrap();
    let mut replacement = Folio::new_zeroed(0).unwrap();
    replacement.data()[..3].copy_from_slice(b"new");
    assert!(cache.filemap_add_folio(replacement).is_ok());
    assert_eq!(batch.with_read_folio(0, |_| ()).unwrap(), None);
    assert_eq!(
        cache
            .get_folios_contig(0, 1)
            .with_read_folio(0, |folio| folio.data()[..3].to_vec())
            .unwrap(),
        Some(b"new".to_vec())
    );
    assert_eq!(
        cache.with_folio_or_create(1, |_| Err(kerrno::KError::Io), |_| Ok(())),
        Err(kerrno::KError::Io)
    );
    assert_eq!(
        cache
            .get_folios_contig(1, 1)
            .with_read_folio(0, |_| ())
            .unwrap(),
        None
    );
    cache
        .with_folio_or_create(
            1,
            |mut folio| {
                folio.data().fill(0x55);
                folio.complete(Ok(()))
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(
        cache
            .get_folios_contig(1, 1)
            .with_read_folio(0, |folio| folio.data()[0])
            .unwrap(),
        Some(0x55)
    );
}

#[def_test]
fn pinned_folio_keeps_evicted_page_alive_for_readonly_mappings() {
    let cache = MappingPages::new();
    cache
        .with_folio_or_create(
            0,
            |folio| folio.complete(Ok(())),
            |folio| {
                folio.data().fill(0x5a);
                Ok(())
            },
        )
        .unwrap();
    let pin = cache
        .pin_folio_or_create(0, |_| Err(kerrno::KError::NoMemory))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();
    let vaddr = VirtAddr::from(0x5000usize);
    // SAFETY: This page table is isolated and never installed on a CPU. The
    // pin remains alive until the page table is dropped.
    let mapping = unsafe {
        pin.clone().map_readonly(
            &mut page_table,
            vaddr,
            MappingFlags::USER | MappingFlags::READ,
        )
    }
    .unwrap()
    .unwrap();
    let (paddr, ..) = page_table.query(vaddr).unwrap();
    assert!(pin.matches_paddr(paddr));

    cache.resize_cached_folios(PAGE_SIZE_4K as u64, 0).unwrap();
    assert_eq!(cache.nrpages(), 0);

    assert!(pin.matches_paddr(paddr));
    let restored = VirtAddr::from(0x7000usize);
    // SAFETY: this isolated table is never activated. The original pin and
    // both tokens retain the page for every operation on the table.
    let restored_mapping = unsafe {
        mapping.map_readonly(
            &mut page_table,
            restored,
            MappingFlags::USER | MappingFlags::READ,
        )
    }
    .unwrap()
    .unwrap();
    assert_eq!(page_table.query(restored).unwrap().0, paddr);
    assert!(restored_mapping.matches_paddr(paddr));

    let mut uninit = alloc::vec![core::mem::MaybeUninit::uninit(); PAGE_SIZE_4K];
    pin.copy_to_uninit(uninit.as_mut_slice().try_into().unwrap())
        .unwrap();
    // SAFETY: copy_to_uninit initializes the entire destination before return.
    let copied = unsafe { core::slice::from_raw_parts(uninit.as_ptr().cast::<u8>(), uninit.len()) };
    assert!(copied.iter().all(|byte| *byte == 0x5a));
}

#[def_test]
fn pinned_page_retains_its_object_without_retaining_the_replacement() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |mut folio| {
            folio.data().fill(0x5a);
            folio.complete(Ok(()))
        })
        .unwrap();
    let original = cache.state.lock().entries[&0].clone();
    cache.truncate_final().unwrap();
    cache
        .with_folio_or_create(
            0,
            |mut folio| {
                folio.data().fill(0xa5);
                folio.complete(Ok(()))
            },
            |_| Ok(()),
        )
        .unwrap();
    let replacement = Arc::downgrade(&cache.state.lock().entries[&0]);
    assert!(!Arc::ptr_eq(&original, &cache.state.lock().entries[&0]));
    let clone = pin.clone();
    drop(clone);
    let mut destination = alloc::vec![core::mem::MaybeUninit::uninit(); PAGE_SIZE_4K];
    pin.copy_to_uninit(destination.as_mut_slice().try_into().unwrap())
        .unwrap();
    // SAFETY: a successful full-page copy initializes the whole destination.
    let copied =
        unsafe { core::slice::from_raw_parts(destination.as_ptr().cast::<u8>(), PAGE_SIZE_4K) };
    assert!(copied.iter().all(|byte| *byte == 0x5a));
    cache.truncate_final().unwrap();
    assert!(replacement.upgrade().is_none());
    drop(pin);
}

#[def_test]
fn pinned_folio_rejects_writable_page_table_publication() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |folio| folio.complete(Ok(())))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();

    // SAFETY: The writable flag is rejected before a PTE is published.
    let result = unsafe {
        pin.clone().map_readonly(
            &mut page_table,
            VirtAddr::from(0x1000usize),
            MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE,
        )
    };
    assert!(matches!(result, Err(kerrno::KError::PermissionDenied)));
    assert!(page_table.query(VirtAddr::from(0x1000usize)).is_err());

    // SAFETY: This page table is isolated and never installed on a CPU. The
    // pin remains alive until the page table is dropped.
    let _mapping = unsafe {
        pin.clone().map_readonly(
            &mut page_table,
            VirtAddr::from(0x1000usize),
            MappingFlags::USER | MappingFlags::READ,
        )
    }
    .unwrap()
    .unwrap();
    let (_, flags, _) = page_table.query(VirtAddr::from(0x1000usize)).unwrap();
    assert!(!flags.contains(MappingFlags::WRITE));
}

#[def_test]
fn pinned_folio_rejects_unsupported_page_attributes() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |folio| folio.complete(Ok(())))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();
    let vaddr = VirtAddr::from(0x3000usize);

    for attribute in [
        MappingFlags::DEVICE,
        MappingFlags::UNCACHED,
        MappingFlags::SHARED,
    ] {
        // SAFETY: Unsupported mapping attributes are rejected before publishing a PTE.
        let result = unsafe {
            pin.clone().map_readonly(
                &mut page_table,
                vaddr,
                MappingFlags::USER | MappingFlags::READ | attribute,
            )
        };
        assert!(matches!(result, Err(kerrno::KError::PermissionDenied)));
        assert!(page_table.query(vaddr).is_err());
    }
}

#[def_test]
fn pinned_folio_readonly_mapping_preserves_page_attributes() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |folio| folio.complete(Ok(())))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();
    let vaddr = VirtAddr::from(0x2000usize);
    let requested_flags = MappingFlags::USER | MappingFlags::READ | MappingFlags::EXECUTE;

    // SAFETY: This page table is isolated and never installed on a CPU. The
    // pin remains alive until the page table is dropped.
    let _mapping = unsafe {
        pin.clone()
            .map_readonly(&mut page_table, vaddr, requested_flags)
    }
    .unwrap()
    .unwrap();
    let (_, mapped_flags, _) = page_table.query(vaddr).unwrap();
    assert!(mapped_flags.contains(MappingFlags::USER));
    assert!(mapped_flags.contains(MappingFlags::READ));
    assert!(mapped_flags.contains(MappingFlags::EXECUTE));
    assert!(!mapped_flags.contains(MappingFlags::WRITE));
}

#[def_test]
fn pinned_folio_readonly_mapping_rejects_unaligned_address() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |folio| folio.complete(Ok(())))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();
    let vaddr = VirtAddr::from(0x3001usize);

    // SAFETY: The unaligned address is rejected before a PTE is published.
    let result = unsafe {
        pin.clone().map_readonly(
            &mut page_table,
            vaddr,
            MappingFlags::USER | MappingFlags::READ,
        )
    };
    assert!(matches!(result, Err(kerrno::KError::InvalidInput)));
    assert!(page_table.query(vaddr).is_err());
}

#[def_test]
fn pinned_folio_readonly_mapping_reports_existing_mapping() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |folio| folio.complete(Ok(())))
        .unwrap();
    let mut page_table = PageTable::try_new().unwrap();
    let mut page_table = page_table.modify();
    let vaddr = VirtAddr::from(0x4000usize);
    let flags = MappingFlags::USER | MappingFlags::READ;

    // SAFETY: This page table is isolated and never installed on a CPU. The
    // pin remains alive until the page table is dropped.
    let mapping = unsafe { pin.clone().map_readonly(&mut page_table, vaddr, flags) }
        .unwrap()
        .unwrap();
    assert!(matches!(
        // SAFETY: An existing PTE is rejected without changing the mapping;
        // the pin remains alive for the page table's entire lifetime.
        unsafe { mapping.map_readonly(&mut page_table, vaddr, flags) },
        Err(kerrno::KError::AlreadyExists)
    ));
}

#[def_test]
fn readonly_no_access_publishes_neither_leaf_nor_content_token() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |read| read.complete(Ok(())))
        .unwrap();
    let mut table = PageTable::try_new().unwrap();
    let mut table = table.modify();
    let address = VirtAddr::from(0x31_000usize);
    for flags in [MappingFlags::empty(), MappingFlags::USER] {
        // SAFETY: the isolated initialized page has no external invalidators;
        // this permission set requests no content access and publishes no leaf.
        let token = unsafe { pin.clone().map_readonly(&mut table, address, flags) }.unwrap();
        assert!(token.is_none());
        assert!(table.query(address).is_err());
    }
    // SAFETY: this isolated page is initialized and its test extent is valid.
    let token =
        unsafe { pin.map_readonly(&mut table, address, MappingFlags::USER | MappingFlags::READ) }
            .unwrap();
    assert!(token.is_some());
    assert!(table.query(address).is_ok());
}

#[def_test]
fn readonly_mapping_lifetime_does_not_require_the_content_lock() {
    let cache = MappingPages::new();
    let pin = cache
        .pin_folio_or_create(0, |read| read.complete(Ok(())))
        .unwrap();
    let folio = cache.state.lock().entries.get(&0).unwrap().clone();
    let mut table = PageTable::try_new().unwrap();
    let mut edit = table.modify();
    let address = VirtAddr::from(0x9000usize);
    let content = folio.lock().unwrap();
    // SAFETY: the fixture owns its file extent and isolated inactive page table.
    // Publication only clones lifetime protection and never accesses page bytes.
    let token =
        unsafe { pin.map_readonly(&mut edit, address, MappingFlags::USER | MappingFlags::READ) }
            .unwrap()
            .unwrap();
    assert!(token.matches_paddr(edit.query(address).unwrap().0));
    edit.unmap(address).unwrap();
    edit.try_finish().unwrap();
    drop(content);
}

#[def_test]
fn nonblocking_folio_signals_wouldblock_for_locked_or_pending_read_in() {
    use alloc::sync::Arc;

    use ksync::Mutex;

    let cache = MappingPages::new();
    // Retain the read-in completion token so the folio stays locked after the
    // nonblocking submission, mirroring an in-flight asynchronous bio.
    let pending: Arc<Mutex<Option<FolioRead>>> = Arc::new(Mutex::new(None));
    let sink = pending.clone();
    // First nonblocking access: the folio is absent, created non-uptodate, the
    // read-in is submitted (token retained) and WouldBlock is returned so the
    // demand fault retries outside the address-space (MmSpace) mutex.
    let submitted = cache.with_folio_or_create_nonblocking(
        0,
        move |read| {
            *sink.lock() = Some(read);
            Ok(())
        },
        |_| Ok(()),
    );
    assert!(matches!(submitted, Err(KError::WouldBlock)));
    // The folio is locked by the retained token: a second nonblocking access
    // must signal WouldBlock rather than block under the caller's mutex. This
    // is the folio-lock <-> address-space-mutex ABBA break.
    let busy = cache.with_folio_or_create_nonblocking(0, |read| read.complete(Ok(())), |_| Ok(()));
    assert!(matches!(busy, Err(KError::WouldBlock)));
    // Complete the read-in (unlock + uptodate), as the async bio completion does.
    pending.lock().take().unwrap().complete(Ok(())).unwrap();
    // The nonblocking access now succeeds without blocking.
    let ready = cache.with_folio_or_create_nonblocking(0, |read| read.complete(Ok(())), |_| Ok(()));
    assert!(ready.is_ok());
    cache.truncate_final().unwrap();
}

#[def_test]
fn nonblocking_pin_signals_wouldblock_for_pending_read_in() {
    use alloc::sync::Arc;

    use ksync::Mutex;

    let cache = MappingPages::new();
    // Retain the read-in token so the folio stays locked after the nonblocking
    // pin submission, mirroring an in-flight asynchronous bio on the private
    // read-only file pin path (mmap APK/libcrypto code pages).
    let pending: Arc<Mutex<Option<FolioRead>>> = Arc::new(Mutex::new(None));
    let sink = pending.clone();
    // First nonblocking pin: folio absent, created non-uptodate, read-in
    // submitted (token retained), WouldBlock returned so the private demand
    // fault retries outside the address-space (MmSpace) mutex.
    let submitted = cache.pin_folio_or_create_nonblocking(0, move |read| {
        *sink.lock() = Some(read);
        Ok(())
    });
    assert!(matches!(submitted, Err(KError::WouldBlock)));
    // Folio locked by the retained token: a second nonblocking pin must signal
    // WouldBlock rather than block under the caller's mutex (ABBA break).
    let busy = cache.pin_folio_or_create_nonblocking(0, |read| read.complete(Ok(())));
    assert!(matches!(busy, Err(KError::WouldBlock)));
    // Complete the read-in (unlock + uptodate) as the async bio completion does.
    pending.lock().take().unwrap().complete(Ok(())).unwrap();
    // The nonblocking pin now succeeds without blocking.
    let ready = cache.pin_folio_or_create_nonblocking(0, |read| read.complete(Ok(())));
    assert!(ready.is_ok());
    cache.truncate_final().unwrap();
}

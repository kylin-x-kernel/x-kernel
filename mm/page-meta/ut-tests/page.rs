// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use core::sync::atomic::Ordering;

use unittest::def_test;

use super::{MAX_REFERENCES, ReferenceState};
use crate::{PageMeta, PageMetaError, UsageKind};

#[def_test]
fn reference_retirement_separates_last_release_from_inventory_reuse() {
    let meta = PageMeta::new();
    // SAFETY: this private fixture models an exclusive, unpublished page;
    // no allocator or hardware can access or reclaim its modeled storage.
    unsafe { meta.claim_reference(UsageKind::Global) }.unwrap();
    // SAFETY: the fixture retains its initial live hold during cloning.
    unsafe { meta.clone_reference() }.unwrap();
    assert_eq!(
        meta.reference_state(),
        ReferenceState::Referenced { references: 2 }
    );
    // SAFETY: consumes the extra hold once; the fixture has no hardware use.
    assert!(!unsafe { meta.release_reference() });
    // SAFETY: consumes the remaining initial hold once after all modeled use.
    assert!(unsafe { meta.release_reference() });
    assert_eq!(meta.reference_state(), ReferenceState::Retiring);
    // SAFETY: this fixture is the unique last holder selected immediately above.
    assert_eq!(unsafe { meta.finish_retirement() }, UsageKind::Global);
    assert_eq!(meta.reference_state(), ReferenceState::Unreferenced);
    // SAFETY: models reallocation only after retirement has fully completed.
    unsafe { meta.claim_reference(UsageKind::PageTable) }.unwrap();
    // SAFETY: consumes this new allocation's only hold, with no hardware use.
    assert!(unsafe { meta.release_reference() });
    // SAFETY: this fixture again owns the sole retirement obligation.
    assert_eq!(unsafe { meta.finish_retirement() }, UsageKind::PageTable);
}

#[def_test]
fn reference_limit_does_not_wrap_or_destroy_the_existing_hold() {
    let meta = PageMeta::new();
    // The isolated fixture models the limit without constructing billions of
    // holders. Restore its sole real hold before completing retirement.
    meta.references.store(MAX_REFERENCES, Ordering::Relaxed);
    // SAFETY: the modeled limit includes an existing hold retained by this test.
    let result = unsafe { meta.clone_reference() };
    assert_eq!(result, Err(PageMetaError::ReferenceOverflow));
    assert_eq!(
        meta.reference_state(),
        ReferenceState::Referenced {
            references: MAX_REFERENCES
        }
    );
    meta.references.store(1, Ordering::Relaxed);
    // SAFETY: consumes the fixture's sole real hold after all modeled use ends.
    assert!(unsafe { meta.release_reference() });
    // SAFETY: the true result selected this fixture as the unique last holder.
    unsafe { meta.finish_retirement() };
}

#[def_test]
fn permanent_metadata_cannot_be_claimed_as_an_allocation() {
    let mut meta = PageMeta::new();
    meta.mark_permanent();
    // SAFETY: this negative fixture has exclusive modeled storage and no raw
    // users; claim_reference must reject the reservation without changing it.
    let result = unsafe { meta.claim_reference(UsageKind::Global) };
    assert_eq!(result, Err(PageMetaError::InvalidState));
    assert!(meta.is_permanent());
    assert_eq!(meta.references.load(Ordering::Relaxed), 0);
    assert_eq!(meta.reference_state(), ReferenceState::Permanent);
}

#[def_test]
fn memory_cgroup_ownership_is_stamped_and_taken_once() {
    let meta = PageMeta::new();
    assert_eq!(meta.memcg(), 0);

    meta.set_memcg(7);
    assert_eq!(meta.memcg(), 7);
    assert_eq!(meta.take_memcg(), 7);
    assert_eq!(meta.memcg(), 0);
    assert_eq!(meta.take_memcg(), 0);
}

#[def_test]
fn buddy_head_flag_preserves_order_and_descriptor_layout() {
    let mut meta = PageMeta::new();
    #[cfg(target_pointer_width = "64")]
    assert_eq!(core::mem::size_of::<PageMeta>(), 24);
    assert!(!meta.is_buddy_free_head());

    meta.set_allocation_order(63);
    // SAFETY: this isolated fixture models serialized free-head publication;
    // there is no backing storage, free-list reader or reference owner.
    unsafe { meta.set_buddy_free_head(true) };
    assert!(meta.is_buddy_free_head());
    assert_eq!(meta.allocation_order(), 63);
    assert!(!meta.is_permanent());
    assert_eq!(meta.reference_state(), ReferenceState::Unreferenced);

    meta.set_allocation_order(20);
    assert!(meta.is_buddy_free_head());
    // SAFETY: the isolated fixture exclusively owns the modeled head and clears
    // membership before modeling permanent reservation of the same descriptor.
    unsafe { meta.set_buddy_free_head(false) };
    assert!(!meta.is_buddy_free_head());
    assert_eq!(meta.allocation_order(), 20);
    meta.mark_permanent();
    meta.set_allocation_order(63);
    assert!(meta.is_permanent());
    assert!(!meta.is_buddy_free_head());
    assert_eq!(meta.allocation_order(), 63);
}

#[def_test]
fn order_zero_buddy_head_requires_inventory_handoff_before_reference_admission() {
    let meta = PageMeta::new();
    // SAFETY: this isolated fixture models a central buddy head with exclusive
    // access, no physical backing, no external readers and no reference owners.
    unsafe { meta.set_buddy_free_head(true) };
    assert_eq!(meta.allocation_order(), 0);
    // SAFETY: the negative fixture has no actual storage users; admission must
    // reject modeled buddy membership without starting a reference lifetime.
    let result = unsafe { meta.claim_reference(UsageKind::Global) };
    assert_eq!(result, Err(PageMetaError::InvalidState));
    assert!(meta.is_buddy_free_head());
    assert_eq!(meta.reference_state(), ReferenceState::Unreferenced);

    // SAFETY: models the owning buddy removing the head before allocation;
    // no free-list reader or competing metadata writer exists in this fixture.
    unsafe { meta.set_buddy_free_head(false) };
    // SAFETY: the fixture now models exclusive unpublished allocated backing.
    unsafe { meta.claim_reference(UsageKind::Global) }.unwrap();
    assert!(!meta.is_buddy_free_head());
    assert_eq!(
        meta.reference_state(),
        ReferenceState::Referenced { references: 1 }
    );
    // SAFETY: consumes the fixture's only hold after all modeled use ends.
    assert!(unsafe { meta.release_reference() });
    // SAFETY: the true result above selected the unique retiring owner.
    unsafe { meta.finish_retirement() };
    assert!(!meta.is_buddy_free_head());
    assert_eq!(meta.reference_state(), ReferenceState::Unreferenced);
}

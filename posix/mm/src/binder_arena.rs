// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Binder one-copy receive arena mapping helpers.
//!
//! The Android Binder driver (`aosp/kbinder`) maps a per-process receive arena
//! into userspace: the kernel fills transaction buffers directly into these
//! pages (one-copy), while userspace only reads them. This module creates and
//! tears down that arena using the public `memspace` API; it does not edit
//! `mm/memspace`.
//!
//! # Invariants
//!
//! - The arena is a **shared anonymous** VMA, **user read-only** (`max_flags`
//!   is also read-only, so `mprotect` cannot grant write). The kernel writes
//!   through `MmSpace::write`, which reaches the physical pages regardless of
//!   the user PTE protection.
//! - `VmInheritance::DontCopy`: `fork` does not inherit the arena; the child
//!   must map its own.
//! - Size is page-aligned, non-zero and at most 4 MiB (Linux binder's
//!   `BINDER_VM_SIZE` cap).
//! - Pages are populated at map time so the VMA is present and accounted.
//! - Release is exactly-once and ordered after the `kprocess` exit hook; the
//!   binder driver owns that ordering and calls [`binder_arena_unmap`] once.
//!
//! # Errors
//!
//! `ESRCH` when the target process has no live address space, `EINVAL` for a
//! bad size, `ENOMEM` when no free area or backing is available. No path
//! panics on a reachable failure.

use alloc::sync::Arc;

use kerrno::{KError, KResult};
use khal::paging::{MappingFlags, PageSize};
use memaddr::{PAGE_SIZE_4K, VirtAddr};
use memspace::{AddrPolicy, VmArea, VmInheritance, VmRuntimeRef};

/// Linux binder's per-process receive-arena cap (`BINDER_VM_SIZE`, 4 MiB).
const BINDER_ARENA_MAX: usize = 4 << 20;

/// Validates an arena size: non-zero, page-aligned, at most 4 MiB.
///
/// The syscall mmap path enforces the same rule inside the `MmapMapper`
/// implementation; this public entry lets the binder device reject a bad
/// length before it records the arena.
pub fn binder_arena_validate(size: usize) -> KResult<()> {
    validate_arena_size(size)
}

/// Maps a Binder receive arena into `proc` at a resolved address and returns
/// its user VA.
///
/// This is the direct-install variant for callers that own the mapping lock
/// themselves (kernel-internal mappings and tests). The syscall mmap path must
/// NOT call it: `sys_mmap` already holds the address-space mapping lock and
/// installs the VMA itself via `MmapMapper::map_binder_arena`.
///
/// # Errors
///
/// `EINVAL` for a zero/misaligned/oversized `size`; `ESRCH` if `proc` has no
/// live address space; `ENOMEM` if no free area or backing allocation fails.
pub fn binder_arena_mmap(proc: &Arc<kprocess::Process>, size: usize) -> KResult<VirtAddr> {
    validate_arena_size(size)?;
    let aspace_ref = proc.address_space()?;
    aspace_ref.with_mapping_owner(|mut mapping| {
        let aspace = mapping.aspace_mut();
        let start =
            aspace.mmap_resolve_addr(VirtAddr::from(0), size, PAGE_SIZE_4K, AddrPolicy::Any)?;
        install_arena(aspace, start, size)?;
        Ok(start)
    })
}

/// Direct-install variant at a caller-resolved address; see
/// [`binder_arena_mmap`] for the locking contract.
pub fn binder_arena_mmap_at(
    proc: &Arc<kprocess::Process>,
    start: VirtAddr,
    size: usize,
) -> KResult<()> {
    validate_arena_size(size)?;
    let aspace_ref = proc.address_space()?;
    aspace_ref.with_mapping_owner(|mut mapping| install_arena(mapping.aspace_mut(), start, size))
}

/// Installs the arena VMA: user read-only, kernel-writable, `DontCopy`,
/// populated. Caller holds the address-space mapping lock.
fn install_arena(aspace: &mut memspace::MmSpace, start: VirtAddr, size: usize) -> KResult<()> {
    let runtime = VmRuntimeRef::new_anon_shared(start, size, PageSize::Size4K)?;
    // User read-only, and cannot be raised to writable via mprotect.
    let flags = MappingFlags::USER | MappingFlags::READ;
    let vma = VmArea::new(start, size, flags, flags, runtime.backing_info(), 0, None)
        .with_inheritance(VmInheritance::DontCopy);
    // Populate so the arena is present and accounted; the kernel writes
    // through the physical pages, not the read-only user PTE.
    aspace.map_runtime_vma(vma, true, runtime)
}

/// Releases a Binder receive arena. Best-effort: a dead process or an
/// already-released range is ignored. The binder driver calls this exactly
/// once, after the `kprocess` exit hook.
pub fn binder_arena_unmap(proc: &Arc<kprocess::Process>, start: VirtAddr, size: usize) {
    if let Ok(aspace_ref) = proc.address_space() {
        let _ =
            aspace_ref.with_mapping_owner(|mut mapping| mapping.aspace_mut().unmap(start, size));
    }
}

/// Validates the arena size: non-zero, page-aligned, at most 4 MiB.
fn validate_arena_size(size: usize) -> KResult<()> {
    if size == 0 || !size.is_multiple_of(PAGE_SIZE_4K) || size > BINDER_ARENA_MAX {
        return Err(KError::InvalidInput);
    }
    Ok(())
}

unittest::path_mod_test!(tests, "../ut-tests/binder_arena.rs");

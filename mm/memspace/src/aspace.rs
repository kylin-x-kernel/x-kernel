// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Address space implementation backed by VMA metadata and page tables.
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
#[cfg(all(feature = "smp", not(target_arch = "aarch64")))]
use core::ptr::NonNull;
use core::{
    fmt,
    ops::DerefMut,
    sync::atomic::{AtomicU64, Ordering},
};

/// Address resolution policy for mmap operations.
pub enum AddrPolicy {
    /// Find any suitable free area.
    Any,
    /// Use exact address, unmap existing ranges.
    Fixed,
    /// Use exact address, fail if overlaps existing mapping.
    FixedNoReplace,
}

use kerrno::{KError, KErrorKind, KResult, k_bail};
use khal::{
    mem::p2v,
    paging::{MappingFlags, PageSize, PageTable, PagingError},
    trap::PageFaultFlags,
};
use kspin::SpinNoIrq;
use ksync::Mutex;
use memaddr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use vmobj::{MappingViewKind, ObjectInvalidateRequest, VmObjectId};

#[cfg(target_arch = "aarch64")]
use crate::Aarch64UserAsidContext;
use crate::{
    FaultContext, FaultInput, ForkCloneTarget, MsyncPolicy, PageFaultOutcome, VmArea, VmAreaSet,
    VmBackingKind,
    backend::{FaultCompletionResult, map_paging_err, pages_in},
    commit::{self, CommitCharge},
    cpu_residency::{MmCpuResidency, MmCpuResidencyRef},
    lifetime::{MmUserHandle, MmUserLifetime},
    vma::VmRuntimeRef,
};

/// # Safety
///
/// `ctx` must be the aligned pointer to the initialized `MmCpuResidency`
/// registered with this page table. Its owning `Arc` must outlive this call;
/// all concurrent residency changes must use the object's synchronization.
#[cfg(all(feature = "smp", not(target_arch = "aarch64")))]
unsafe fn page_table_user_cpu_mask(ctx: NonNull<()>) -> kcpu_id_map::KCpuMask {
    // SAFETY: `ctx` is installed from `Arc::as_ref(&cpu_residency)` in
    // `new_empty_inner()`. The `MmSpace` owns both the page table and the
    // `Arc<MmCpuResidency>`, and the page table is dropped before the
    // residency field, so the pointee remains valid for the provider's
    // lifetime.
    let residency = unsafe { ctx.cast::<MmCpuResidency>().as_ref() };
    residency.snapshot()
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct PendingInvalidateId(u64);

#[derive(Default)]
struct PendingInvalidations {
    next_id: u64,
    order: VecDeque<PendingInvalidateId>,
    entries: BTreeMap<PendingInvalidateId, ObjectInvalidateRequest>,
}

static NEXT_MM_ID: AtomicU64 = AtomicU64::new(1);

/// Live address-space count, for diagnosing kernel heap growth (an MmSpace
/// retains page tables and VMA metadata). Incremented on construction and
/// decremented on drop; read by the heap monitor.
static LIVE_MMSPACE: AtomicU64 = AtomicU64::new(0);

/// Returns the number of live [`MmSpace`] address spaces.
pub fn live_mmspace_count() -> usize {
    LIVE_MMSPACE.load(Ordering::Relaxed) as usize
}

/// Stable backing identity for one userspace futex word.
///
/// Private words are scoped by address-space identity and virtual address.
/// Shared words are scoped by backing object, page index, and byte offset
/// within that page.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FutexBacking {
    /// A word whose identity is local to one address space.
    Private {
        /// Stable identity of the owning address space.
        mm_id: u64,
        /// Aligned userspace virtual address.
        address: usize,
    },
    /// A word in a shared VM object.
    Shared {
        /// Stable identity of the shared backing object.
        object: VmObjectId,
        /// Page index within the backing object.
        page_index: u64,
        /// Byte offset within the backing page.
        offset_in_page: u16,
    },
}

impl PendingInvalidations {
    fn enqueue(&mut self, request: ObjectInvalidateRequest) -> PendingInvalidateId {
        let id = PendingInvalidateId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        self.order.push_back(id);
        self.entries.insert(id, request);
        id
    }

    fn pop_front(&mut self) -> Option<(PendingInvalidateId, ObjectInvalidateRequest)> {
        loop {
            let id = self.order.pop_front()?;
            if let Some(request) = self.entries.remove(&id) {
                return Some((id, request));
            }
        }
    }

    fn remove(&mut self, id: PendingInvalidateId) -> bool {
        self.entries.remove(&id).is_some()
    }

    fn requeue_back(&mut self, id: PendingInvalidateId, request: ObjectInvalidateRequest) {
        self.order.push_back(id);
        self.entries.insert(id, request);
    }
}

#[derive(Default)]
pub(crate) struct InvalidateSink {
    queue: SpinNoIrq<PendingInvalidations>,
}

impl InvalidateSink {
    fn enqueue(&self, request: ObjectInvalidateRequest) -> PendingInvalidateId {
        self.queue.lock().enqueue(request)
    }

    fn pop_front(&self) -> Option<(PendingInvalidateId, ObjectInvalidateRequest)> {
        self.queue.lock().pop_front()
    }

    fn requeue_back(&self, id: PendingInvalidateId, request: ObjectInvalidateRequest) {
        self.queue.lock().requeue_back(id, request);
    }

    fn remove(&self, id: PendingInvalidateId) -> bool {
        self.queue.lock().remove(id)
    }
}

#[derive(Clone)]
pub struct InvalidateHandle {
    sink: Weak<InvalidateSink>,
    /// `None` for a deferred handle that only enqueues; `Some` for a handle
    /// that may apply synchronously while its address space is alive.
    aspace: Option<Weak<Mutex<MmSpace>>>,
}

impl InvalidateHandle {
    pub fn enqueue(&self, request: ObjectInvalidateRequest) -> bool {
        let Some(sink) = self.sink.upgrade() else {
            return false;
        };
        sink.enqueue(request);
        true
    }

    /// Removes matching PTEs and completes TLB invalidation if the MM is idle.
    /// A destroyed MM has no remaining mappings and is already complete; a
    /// deferred handle only enqueues and never reports synchronous completion.
    pub fn try_apply(&self, request: &ObjectInvalidateRequest) -> KResult<bool> {
        let Some(aspace) = self.aspace.as_ref() else {
            return Ok(false);
        };
        let Some(aspace) = aspace.upgrade() else {
            return Ok(true);
        };
        let Some(mut aspace) = aspace.try_lock() else {
            return Ok(false);
        };
        aspace.apply_invalidate_request(request)?;
        Ok(true)
    }

    pub fn submit(&self, request: ObjectInvalidateRequest) -> KResult<bool> {
        let Some(sink) = self.sink.upgrade() else {
            return Ok(false);
        };
        let id = sink.enqueue(request.clone());
        match self.try_apply(&request) {
            Ok(true) => {
                let _ = sink.remove(id);
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Validated source mapping for `mremap()`.
///
/// Syscall code can read only the source
/// VMA metadata needed to relocate a mapping, while the runtime execution
/// handle remains encapsulated inside `memspace`.
pub struct MremapSource {
    vma: VmArea,
    range: VirtAddrRange,
}

impl MremapSource {
    /// Returns the source mapping's page size.
    pub fn page_size(&self) -> PageSize {
        self.vma.backing().page_size()
    }

    /// Returns the source mapping's protection flags.
    pub fn flags(&self) -> MappingFlags {
        self.vma.flags()
    }

    /// Returns the source mapping's maximum protection flags.
    pub fn max_flags(&self) -> MappingFlags {
        self.vma.max_flags()
    }

    /// Prepares a fresh DONTUNMAP source with the inherited commitment policy.
    ///
    /// Call before transferring the original mapping so rejected admission
    /// leaves the source intact. Installation acquires the actual VMA charge.
    ///
    /// # Errors
    ///
    /// Returns `KError::NoMemory` when retaining the source would add a
    /// commitment larger than managed RAM.
    pub fn fresh_mapping(&self, size: usize, runtime: &VmRuntimeRef) -> KResult<VmArea> {
        let vma = VmArea::new(
            self.range.start,
            size,
            self.flags(),
            self.max_flags(),
            runtime.backing_info(),
            0,
            None,
        )
        .with_noreserve(self.vma.is_noreserve())
        .with_accounted(self.vma.is_accounted());
        if vma.is_accounted() || vma.needs_commitment(vma.flags()) {
            commit::check_memory_commitment(size)?;
        }
        Ok(vma)
    }

    /// Returns the end address of the source VMA.
    pub fn end(&self) -> VirtAddr {
        self.vma.end()
    }
}
/// The virtual memory address space.
pub struct MmSpace {
    mm_id: u64,
    user_lifetime: Arc<MmUserLifetime>,
    range: VirtAddrRange,
    vmas: VmAreaSet,
    pgtbl: PageTable,
    cpu_residency: MmCpuResidencyRef,
    #[cfg(target_arch = "aarch64")]
    user_asid_context: Option<Arc<Aarch64UserAsidContext>>,
    invalidate_sink: Arc<InvalidateSink>,
}

/// Compatibility alias retained while external crates migrate off the legacy name.
pub type AddrSpace = MmSpace;

impl MmSpace {
    pub fn invalidate_handle(&self, aspace: &Arc<Mutex<MmSpace>>) -> InvalidateHandle {
        InvalidateHandle {
            sink: Arc::downgrade(&self.invalidate_sink),
            aspace: Some(Arc::downgrade(aspace)),
        }
    }

    pub(crate) fn deferred_invalidate_handle(&self) -> InvalidateHandle {
        InvalidateHandle {
            sink: Arc::downgrade(&self.invalidate_sink),
            aspace: None,
        }
    }

    pub fn enqueue_invalidate(&self, request: ObjectInvalidateRequest) {
        self.invalidate_sink.enqueue(request);
    }

    fn invalidate_kind_matches(
        vma_kind: VmBackingKind,
        request_kind: MappingViewKind,
        object: VmObjectId,
    ) -> bool {
        match (vma_kind, request_kind) {
            (VmBackingKind::FileShared { object: left }, MappingViewKind::Shared) => left == object,
            (VmBackingKind::AnonymousShared { object: left }, MappingViewKind::Shared) => {
                left == object
            }
            (
                VmBackingKind::FilePrivate {
                    file_object,
                    anon_object,
                    ..
                },
                MappingViewKind::Private,
            ) => match object {
                VmObjectId::File(_) => file_object == object,
                VmObjectId::Anon(_) => anon_object == object,
            },
            (VmBackingKind::AnonymousPrivate { object: left }, MappingViewKind::Private) => {
                left == object
            }
            _ => false,
        }
    }

    fn request_offset_for(vma: &VmArea, object: VmObjectId, addr: VirtAddr) -> Option<u64> {
        match (vma.backing().kind(), object) {
            (VmBackingKind::FileShared { object: left }, object)
            | (VmBackingKind::AnonymousShared { object: left }, object)
            | (VmBackingKind::AnonymousPrivate { object: left }, object)
                if left == object =>
            {
                vma.backing_offset_for(addr)
            }
            (VmBackingKind::FilePrivate { file_object, .. }, object @ VmObjectId::File(_))
                if file_object == object =>
            {
                vma.file_offset_for(addr)
            }
            (VmBackingKind::FilePrivate { anon_object, .. }, object @ VmObjectId::Anon(_))
                if anon_object == object =>
            {
                vma.private_anon_offset_for(addr)
            }
            _ => None,
        }
    }

    fn overlap_matches_invalidate(
        vma: &VmArea,
        overlap: VirtAddrRange,
        request: &ObjectInvalidateRequest,
    ) -> bool {
        let hit = request.hit();
        if !Self::invalidate_kind_matches(vma.backing().kind(), hit.view().kind(), request.object())
        {
            return false;
        }
        let virt_delta = overlap
            .start
            .as_usize()
            .saturating_sub(hit.vma_start() as usize) as u64;
        let expected_offset = hit.object_start() + virt_delta;
        Self::request_offset_for(vma, request.object(), overlap.start) == Some(expected_offset)
    }

    fn zap_present_range(
        pgtbl: &mut PageTable,
        range: VirtAddrRange,
        page_size: PageSize,
        runtime: Option<&VmRuntimeRef>,
    ) -> KResult<()> {
        let mut cleared_pages = 0;
        let mut first_error = None;
        {
            let mut modify = pgtbl.modify();
            for vaddr in pages_in(range, page_size)? {
                match modify.unmap(vaddr) {
                    Ok(_) | Err(PagingError::NotMapped) => cleared_pages += 1,
                    Err(err) => {
                        first_error = Some(map_paging_err(err));
                        break;
                    }
                }
            }
            modify.finish();
        }

        if let Some(runtime) = runtime {
            for vaddr in pages_in(range, page_size)?.take(cleared_pages) {
                runtime.on_invalidate_complete(VirtAddrRange::from_start_size(
                    vaddr,
                    page_size as usize,
                ));
            }
        }

        first_error.map_or(Ok(()), Err)
    }

    fn apply_invalidate_request(&mut self, request: &ObjectInvalidateRequest) -> KResult<()> {
        let hit = request.hit();
        if hit.vma_len() == 0 {
            return Ok(());
        }
        let range = VirtAddrRange::from_start_size(
            VirtAddr::from_usize(hit.vma_start() as usize),
            hit.vma_len(),
        );

        // The set stays stable while zapping, so borrow the overlapping VMAs
        // and act on each in place (the `remove_mapping_range` model) instead
        // of snapshotting them into a vector sized by the mapping count.
        for vma in self.vmas.overlapping(range) {
            let overlap = VirtAddrRange::new(
                VirtAddr::from_usize(hit.vma_start() as usize).max(vma.start()),
                range.end.min(vma.end()),
            );
            if overlap.is_empty() || !Self::overlap_matches_invalidate(vma, overlap, request) {
                continue;
            }
            Self::zap_present_range(
                &mut self.pgtbl,
                overlap,
                vma.backing().page_size(),
                vma.runtime(),
            )?;
        }
        Ok(())
    }

    fn drain_pending_invalidations(&mut self) {
        while let Some((id, request)) = self.invalidate_sink.pop_front() {
            if let Err(err) = self.apply_invalidate_request(&request) {
                warn!(
                    "Failed to apply invalidate request view={} at 0x{:x} (len={}): {err}",
                    request.hit().view().id().raw(),
                    request.hit().vma_start(),
                    request.hit().vma_len()
                );
                self.invalidate_sink.requeue_back(id, request);
                break;
            }
        }
    }

    pub fn submit_invalidate_locked(&mut self, request: ObjectInvalidateRequest) -> KResult<()> {
        let id = self.invalidate_sink.enqueue(request.clone());
        match self.apply_invalidate_request(&request) {
            Ok(()) => {
                let _ = self.invalidate_sink.remove(id);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn kernel_linear_max_flags(flags: MappingFlags) -> MappingFlags {
        flags
            | MappingFlags::READ
            | MappingFlags::WRITE
            | MappingFlags::EXECUTE
            | MappingFlags::DEVICE
            | MappingFlags::UNCACHED
            | MappingFlags::SHARED
    }

    fn page_fault_outcome_to_error(outcome: PageFaultOutcome) -> KResult<()> {
        match outcome {
            PageFaultOutcome::Resolved => Ok(()),
            PageFaultOutcome::Retry
            | PageFaultOutcome::CowConflictRetry
            | PageFaultOutcome::Interrupted => Err(KError::ResourceBusy),
            PageFaultOutcome::Unmapped | PageFaultOutcome::BusError => Err(KError::BadAddress),
            PageFaultOutcome::AccessDenied => Err(KError::PermissionDenied),
            PageFaultOutcome::OutOfMemory | PageFaultOutcome::NoProgress => Err(KError::NoMemory),
            PageFaultOutcome::Failed => Err(KError::BadAddress),
        }
    }

    /// Classifies a fault outcome as handled/callable from the fault-adapter
    /// test suite; no production caller remains.
    #[cfg(unittest)]
    fn page_fault_outcome_is_handled(outcome: PageFaultOutcome) -> bool {
        outcome.is_resolved() || outcome.is_retryable()
    }

    fn charge_vma(vma: &mut VmArea) -> KResult<CommitCharge> {
        if vma.is_accounted() || vma.needs_commitment(vma.flags()) {
            let charge = CommitCharge::new(vma.size())?;
            vma.set_accounted(true);
            Ok(charge)
        } else {
            Ok(CommitCharge::default())
        }
    }

    fn install_runtime_mapping(
        &mut self,
        mut vma: VmArea,
        runtime: VmRuntimeRef,
        is_new: bool,
        charge: CommitCharge,
    ) -> KResult {
        // Refuse an overlapping range before the page table is touched and
        // before object views are registered, so a rejected mapping leaves no
        // partial state behind. Callers reach this from syscall paths (`brk`,
        // `mmap`, `mremap`), where an overlap depends on the address-space
        // state a user process drove it into, so it is a recoverable error and
        // not a kernel invariant worth panicking over.
        if self.vmas.overlaps(vma.range()) {
            return Err(KError::AlreadyExists);
        }
        if is_new {
            runtime.map(vma.range(), vma.flags(), &mut self.pgtbl.modify())?;
        } else {
            runtime.open(vma.range(), vma.flags())?;
        }
        vma.set_runtime(runtime.register_object_views(
            self.mm_id,
            self.deferred_invalidate_handle(),
            &vma,
        ));
        self.vmas.insert(vma);
        charge.commit();
        Ok(())
    }

    fn remove_mapping_range(&mut self, start: VirtAddr, size: usize) -> KResult {
        let range = VirtAddrRange::from_start_size(start, size);
        // The VMA set stays in place until `vmas.unmap` below, so every pass
        // can borrow the overlapping VMAs instead of snapshotting them into a
        // vector sized by the number of mappings. A VMA without a runtime
        // object would leave the range half torn down, so runtimes are
        // resolved before the page table is touched.
        for vma in self.vmas.overlapping(range) {
            vma.runtime().ok_or(KError::BadAddress)?;
        }
        {
            let mut modify = self.pgtbl.modify();
            for vma in self.vmas.overlapping(range) {
                let overlap = VirtAddrRange::new(start.max(vma.start()), range.end.min(vma.end()));
                vma.runtime()
                    .ok_or(KError::BadAddress)?
                    .unmap(overlap, &mut modify)?;
            }
            modify.finish();
        }
        for vma in self.vmas.overlapping(range) {
            let overlap = VirtAddrRange::new(start.max(vma.start()), range.end.min(vma.end()));
            vma.runtime()
                .ok_or(KError::BadAddress)?
                .on_invalidate_complete(overlap);
            if vma.is_accounted() {
                commit::uncharge(overlap.size());
            }
        }
        self.vmas.unmap(start, size);
        Ok(())
    }

    fn extend_mapping_range(&mut self, start: VirtAddr, additional: usize) -> KResult {
        let vma = self.vmas.find(start).ok_or(KError::NoMemory)?;
        let runtime = vma.runtime().cloned().ok_or(KError::BadAddress)?;
        let current_end = vma.end();
        let new_end = current_end
            .checked_add(additional)
            .ok_or(KError::InvalidInput)?;
        if self.vmas.overlaps(VirtAddrRange::new(current_end, new_end)) {
            return Err(KError::AlreadyExists);
        }
        let charge = if vma.is_accounted() {
            CommitCharge::new(additional)?
        } else {
            CommitCharge::default()
        };
        let extension = VirtAddrRange::from_start_size(current_end, additional);
        match &runtime {
            VmRuntimeRef::FileShared(_) | VmRuntimeRef::FilePrivate(_) => {
                runtime.open(extension, vma.flags())?;
            }
            _ => runtime.map(extension, vma.flags(), &mut self.pgtbl.modify())?,
        }
        self.vmas.extend(start, additional);
        charge.commit();
        Ok(())
    }

    fn protect_mapping_range(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> KResult {
        let range = VirtAddrRange::from_start_size(start, size);
        // `protect`/`account_range` reshape the set, so re-look up each VMA by
        // cursor (Linux `mprotect_fixup` walks the maple tree in place) rather
        // than snapshotting the overlapping VMAs.
        let mut cursor = start;
        while cursor < range.end {
            let vma = self
                .vmas
                .find_at_or_after(cursor)
                .ok_or(KError::BadAddress)?;
            let protect_range =
                VirtAddrRange::new(cursor.max(vma.start()), range.end.min(vma.end()));
            let runtime = vma.runtime().cloned().ok_or(KError::BadAddress)?;
            let page_size = vma.backing().page_size();
            let needs_charge = !vma.is_accounted() && vma.needs_commitment(flags);
            let charge = if needs_charge {
                CommitCharge::new(protect_range.size())?
            } else {
                CommitCharge::default()
            };
            let pte_flags = {
                let mut modify = self.pgtbl.modify();
                let result = runtime.on_protect(protect_range, flags, &mut modify);
                modify.finish();
                result?
            };
            if pte_flags.is_empty() {
                Self::zap_present_range(&mut self.pgtbl, protect_range, page_size, Some(&runtime))?;
            } else {
                let mut modify = self.pgtbl.modify();
                let result =
                    modify.protect_region(protect_range.start, protect_range.size(), pte_flags);
                modify.finish();
                result.map_err(crate::backend::map_paging_err)?;
            }
            self.vmas
                .protect(protect_range.start, protect_range.size(), flags);
            if needs_charge {
                self.vmas.account_range(protect_range);
            }
            charge.commit();
            cursor = protect_range.end;
        }
        Ok(())
    }

    fn clear_all_mappings(&mut self) {
        // The VMA set remains stable until after TLB completion, so teardown
        // can walk it directly without allocating under memory pressure.
        {
            let mut modify = self.pgtbl.modify();
            for vma in self.vmas.iter() {
                vma.runtime()
                    .expect("runtime entry must exist for every VMA")
                    .unmap(vma.range(), &mut modify)
                    .expect("backend clear must succeed");
            }
            modify.finish();
        }
        for vma in self.vmas.iter() {
            vma.runtime()
                .expect("runtime entry must exist for every VMA")
                .on_invalidate_complete(vma.range());
            if vma.is_accounted() {
                commit::uncharge(vma.size());
            }
        }
        self.vmas.clear();
    }

    /// Returns the address space base.
    pub const fn base(&self) -> VirtAddr {
        self.range.start
    }

    /// Returns the address space end.
    pub const fn end(&self) -> VirtAddr {
        self.range.end
    }

    /// Returns the address space size.
    pub fn size(&self) -> usize {
        self.range.size()
    }

    /// Returns the reference to the inner page table.
    pub const fn page_table(&self) -> &PageTable {
        &self.pgtbl
    }

    /// Returns a mutable reference to the inner page table.
    pub const fn page_table_mut(&mut self) -> &mut PageTable {
        &mut self.pgtbl
    }

    /// Returns the root physical address of the inner page table.
    pub const fn page_table_root(&self) -> PhysAddr {
        self.pgtbl.root_paddr()
    }

    /// Returns the hardware page-table root value for user context switches.
    pub fn page_table_hw_root(&self) -> karch::HwPageTableRoot {
        #[cfg(target_arch = "aarch64")]
        {
            self.user_asid_context
                .as_ref()
                .map_or_else(|| self.page_table_root().into(), |ctx| ctx.hardware_root())
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.page_table_root().into()
        }
    }

    /// Returns the stable address-space identity used by object-side rmap
    /// registrations.
    pub const fn mm_id(&self) -> u64 {
        self.mm_id
    }

    /// Resolves the Linux-style identity of a naturally aligned futex word.
    ///
    /// This is the shared-key path. The caller should bypass VMA lookup and
    /// construct [`FutexBacking::Private`] directly when
    /// `FUTEX_PRIVATE_FLAG` is present.
    pub fn resolve_futex_backing(&self, address: usize) -> KResult<FutexBacking> {
        if !address.is_multiple_of(core::mem::size_of::<u32>()) {
            return Err(KError::InvalidInput);
        }

        let vaddr = VirtAddr::from_usize(address);
        let vma = self.find_vma(vaddr).ok_or(KError::BadAddress)?;
        if !vma.flags().contains(MappingFlags::READ) {
            return Err(KError::BadAddress);
        }

        let object = match vma.backing().kind() {
            VmBackingKind::AnonymousShared { object } | VmBackingKind::FileShared { object } => {
                object
            }
            _ => {
                return Ok(FutexBacking::Private {
                    mm_id: self.mm_id,
                    address,
                });
            }
        };
        let object_offset = vma.backing_offset_for(vaddr).ok_or(KError::BadAddress)?;
        let page_size = PAGE_SIZE_4K as u64;
        let offset_in_page =
            u16::try_from(object_offset % page_size).map_err(|_| KError::InvalidInput)?;

        Ok(FutexBacking::Shared {
            object,
            page_index: object_offset / page_size,
            offset_in_page,
        })
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        self.range.contains(start) && (self.range.end - start) >= size
    }

    /// Creates a new empty user address space.
    ///
    /// The returned address space uses a user page table; TLB shootdowns for
    /// page table modifications are scoped to this address space's CPU
    /// residency mask.
    pub fn new_empty_user(base: VirtAddr, size: usize) -> KResult<Self> {
        Self::new_empty_inner(base, size, false)
    }

    /// Creates a new empty kernel address space.
    ///
    /// The returned address space uses a kernel page table; TLB shootdowns for
    /// page table modifications are broadcast to **all** online CPUs.
    pub fn new_empty_kernel(base: VirtAddr, size: usize) -> KResult<Self> {
        Self::new_empty_inner(base, size, true)
    }

    /// Internal helper: creates a new empty address space.
    ///
    /// Set `is_kernel` to `true` for the global kernel address space so that
    /// page table modifications flush TLB entries on **all** online CPUs.
    fn new_empty_inner(base: VirtAddr, size: usize, is_kernel: bool) -> KResult<Self> {
        let cpu_residency = Arc::new(MmCpuResidency::new());
        #[cfg(target_arch = "aarch64")]
        let pgtbl = {
            if is_kernel {
                PageTable::try_new_kernel().map_err(|_| KError::NoMemory)?
            } else {
                PageTable::try_new().map_err(|_| KError::NoMemory)?
            }
        };
        #[cfg(not(target_arch = "aarch64"))]
        let pgtbl = if is_kernel {
            PageTable::try_new_kernel().map_err(|_| KError::NoMemory)?
        } else {
            PageTable::try_new().map_err(|_| KError::NoMemory)?
        };
        #[cfg(target_arch = "aarch64")]
        let (pgtbl, user_asid_context) = if is_kernel {
            (pgtbl, None)
        } else {
            let mut pgtbl = pgtbl;
            let ctx = Arc::new(Aarch64UserAsidContext::new(pgtbl.root_paddr()));
            ctx.install_page_table_asid_provider(&mut pgtbl);
            (pgtbl, Some(ctx))
        };
        #[cfg(all(feature = "smp", not(target_arch = "aarch64")))]
        let pgtbl = if is_kernel {
            pgtbl
        } else {
            let mut pgtbl = pgtbl;
            let ctx = NonNull::from(Arc::as_ref(&cpu_residency)).cast();
            // SAFETY: the provider snapshots the `MmCpuResidency` owned by
            // this `MmSpace`. That residency allocation stays alive for the
            // full lifetime of the page table because both are fields of the
            // same `MmSpace`, and `MmSpace` drops the page table before the
            // residency handle.
            unsafe { pgtbl.set_user_cpu_mask_provider(ctx, page_table_user_cpu_mask) };
            pgtbl
        };
        LIVE_MMSPACE.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            mm_id: NEXT_MM_ID.fetch_add(1, Ordering::Relaxed),
            user_lifetime: Arc::new(MmUserLifetime::new()),
            range: VirtAddrRange::from_start_size(base, size),
            vmas: VmAreaSet::new(),
            pgtbl,
            cpu_residency,
            #[cfg(target_arch = "aarch64")]
            user_asid_context,
            invalidate_sink: Arc::new(InvalidateSink::default()),
        })
    }

    #[cfg(target_arch = "aarch64")]
    pub fn user_asid_context(&self) -> Option<&Arc<Aarch64UserAsidContext>> {
        self.user_asid_context.as_ref()
    }

    /// Returns the mm-owned CPU residency state used by non-AArch64 user TLB
    /// shootdown targeting.
    pub fn cpu_residency(&self) -> &MmCpuResidencyRef {
        &self.cpu_residency
    }

    pub(crate) fn user_lifetime(&self) -> &Arc<MmUserLifetime> {
        &self.user_lifetime
    }

    /// Acquires an active user for this address space.
    ///
    /// This is the X-Kernel counterpart of Linux `mmget_not_zero()`. The
    /// returned handle keeps user mappings alive until it is released. After
    /// the last user has released and the address space has been torn down,
    /// this method returns `None`.
    ///
    /// The handle may synchronously clear mappings when it is released. Callers
    /// must acquire and release it only from sleepable task context, without
    /// holding spinlocks or running with IRQs/preemption disabled.
    #[doc(hidden)]
    pub fn acquire_user(address_space: Arc<Mutex<Self>>) -> Option<MmUserHandle> {
        MmUserHandle::acquire(address_space)
    }

    /// Creates a new empty user address space with the standard user-space range.
    pub fn new_user_empty() -> KResult<Self> {
        let mut aspace = Self::new_empty_user(
            VirtAddr::from_usize(kaddr_layout::USER_SPACE_BASE),
            kaddr_layout::USER_SPACE_SIZE,
        )?;
        aspace.copy_kernel_mappings()?;
        Ok(aspace)
    }

    /// Copies page table mappings from another address space.
    ///
    /// It copies the page table entries only rather than the memory regions,
    /// usually used to copy a portion of the kernel space mapping to the
    /// user space.
    ///
    /// Returns an error if the two address spaces overlap.
    pub fn copy_mappings_from(&mut self, other: &MmSpace) -> KResult {
        self.pgtbl
            .modify()
            .copy_from(&other.pgtbl, other.base(), other.size());
        Ok(())
    }

    /// If the target architecture requires it, copies the kernel portion
    /// of the address space to this address space.
    ///
    /// On aarch64 and loongarch64, user space uses separate page tables
    /// (TTBR0_EL1 / PGDL), so no copy is needed. On other architectures
    /// the kernel mappings are shared by copying page table entries.
    fn copy_kernel_mappings(&mut self) -> KResult {
        #[cfg(not(any(target_arch = "aarch64", target_arch = "loongarch64")))]
        {
            self.copy_mappings_from(&crate::kernel_layout().lock())?;
        }
        Ok(())
    }

    fn validate_region(&self, start: VirtAddr, size: usize) -> KResult {
        if !self.contains_range(start, size) {
            k_bail!(NoMemory, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            k_bail!(InvalidInput, "address is not aligned");
        }
        Ok(())
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts from the given hint address, and the area should be
    /// within the given limit range.
    ///
    /// Returns the start address of the free area. Returns None if no such area
    /// is found.
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        self.vmas.find_free_area(hint, size, limit, align)
    }

    /// Top-down variant of [`Self::find_free_area`]: prefer the highest free
    /// range at or below `top` (Linux mmap-base style).
    pub fn find_free_area_topdown(
        &self,
        top: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        self.vmas.find_free_area_topdown(top, size, limit, align)
    }

    /// Finds the VMA containing `vaddr` and returns a Linux-aligned view.
    pub fn find_vma(&self, vaddr: VirtAddr) -> Option<&VmArea> {
        self.vmas.find(vaddr)
    }

    pub(crate) fn fault_retry_runtime(&self, address: VirtAddr) -> Option<(VmRuntimeRef, u64)> {
        let vma = self.find_vma(address)?;
        let page_index = vma.page_index_for(address);
        let runtime = self.runtime_for_vma(vma)?;
        Some((runtime, page_index))
    }

    fn runtime_for_vma(&self, vma: &VmArea) -> Option<VmRuntimeRef> {
        let runtime = vma.runtime()?.clone();
        if runtime.backing_info() != vma.backing() {
            warn!(
                "runtime ref/VMA drift at {:?}: backend={:?} vma={:?}",
                vma.start(),
                runtime.backing_info(),
                vma.backing()
            );
            return None;
        }
        Some(runtime)
    }

    fn clone_vma_for_runtime(&self, vma: &VmArea) -> Option<VmArea> {
        self.runtime_for_vma(vma)?;
        Some(vma.clone())
    }

    /// Validates that `range` lies in this address space and is fully covered,
    /// without cloning the covered VMAs: callers borrow [`VmAreaSet::overlapping`]
    /// and walk in place, as Linux walks the maple tree.
    fn require_covered(&self, range: VirtAddrRange) -> KResult {
        if range.is_empty() {
            return Ok(());
        }
        if !self.range.contains(range.start) || self.range.end < range.end {
            return Err(KError::NoMemory);
        }
        // The hole verdict has a single implementation
        // (`VmAreaSet::is_fully_covered`).
        if !self.vmas.is_fully_covered(range) {
            return Err(KError::NoMemory);
        }
        Ok(())
    }

    fn relocated_mapping_from_snapshot(
        &self,
        vma: &VmArea,
        source_range: VirtAddrRange,
        new_start: VirtAddr,
        new_size: usize,
        new_flags: MappingFlags,
        aspace: &Arc<Mutex<MmSpace>>,
    ) -> KResult<(VmArea, VmRuntimeRef)> {
        let runtime = self.runtime_for_vma(vma).ok_or(KError::BadAddress)?;
        let invalidate = Some(self.invalidate_handle(aspace));
        Ok((
            vma.relocated(new_start, new_size, new_flags),
            runtime.relocate_for_mremap(
                source_range,
                new_start,
                new_size,
                self.mm_id(),
                aspace,
                invalidate,
            )?,
        ))
    }

    /// Resolves and validates the source mapping for an `mremap()` request.
    ///
    /// The returned snapshot is anchored at the source VMA start and guarantees
    /// that `old_size` fits within the VMA and respects the backing page size.
    pub fn resolve_mremap_source(
        &mut self,
        addr: VirtAddr,
        old_size: usize,
    ) -> KResult<MremapSource> {
        // Linux `mremap` moves a range that may span several contiguous
        // anonymous VMAs. bionic's `__cxa_atexit` array is split by `mprotect`
        // into RW/RO pieces, then grown with `mremap` over the whole page-end
        // range; the single-VMA source model below would reject that with
        // EFAULT. Rejoin contiguous anonymous-private VMAs covering the source
        // range (rightward only, preserving `addr` as the start) so the range
        // resolves. The merged VMA inherits the first piece's protection; the
        // caller re-applies per-piece protection afterwards (atexit does).
        let target_end = addr.as_usize().saturating_add(old_size);
        while let Some(vma) = self.find_vma(addr) {
            let before = vma.end().as_usize();
            let is_anon = matches!(vma.backing().kind(), VmBackingKind::AnonymousPrivate { .. });
            if before >= target_end || !is_anon {
                break;
            }
            self.vmas.merge_adjacent_where(addr, |a, b| {
                a.start() == addr
                    && a.is_noreserve() == b.is_noreserve()
                    && matches!(a.backing().kind(), VmBackingKind::AnonymousPrivate { .. })
                    && matches!(b.backing().kind(), VmBackingKind::AnonymousPrivate { .. })
                    && a.backing().page_size() == b.backing().page_size()
            });
            let after = self
                .find_vma(addr)
                .map(|v| v.end().as_usize())
                .unwrap_or(before);
            if after <= before {
                break;
            }
        }
        let vma = self.find_vma(addr).ok_or(KError::BadAddress)?;
        let vma = self.clone_vma_for_runtime(vma).ok_or(KError::BadAddress)?;
        if addr != vma.start() {
            return Err(KError::InvalidInput);
        }
        if addr.as_usize() + old_size > vma.end().as_usize() {
            return Err(KError::BadAddress);
        }
        if !vma.backing().page_size().is_aligned(addr.as_usize()) {
            return Err(KError::InvalidInput);
        }
        Ok(MremapSource {
            vma,
            range: VirtAddrRange::from_start_size(addr, old_size),
        })
    }

    /// Finds a destination range suitable for relocating a mapping.
    ///
    /// The search first honors the provided hint, then falls back to the
    /// address-space base, matching current `mremap()` relocation policy.
    pub fn find_relocation_target(
        &self,
        hint: VirtAddr,
        size: usize,
        page_size: PageSize,
    ) -> KResult<VirtAddr> {
        let limit = VirtAddrRange::new(self.base(), self.end());
        self.find_free_area(hint, size, limit, page_size as usize)
            .or(self.find_free_area(self.base(), size, limit, page_size as usize))
            .ok_or(KError::NoMemory)
    }

    /// Resolve the mapping address for an mmap operation.
    ///
    /// For `Fixed`, validates the address and unmaps existing ranges.
    /// For `FixedNoReplace`, returns `EEXIST` if the range overlaps an existing
    /// mapping. For `Any`, finds a suitable free area.
    pub fn mmap_resolve_addr(
        &mut self,
        hint: VirtAddr,
        length: usize,
        page_size: usize,
        policy: AddrPolicy,
    ) -> KResult<VirtAddr> {
        match policy {
            AddrPolicy::Any => {
                let limit = VirtAddrRange::new(self.base(), self.end());
                // Linux places anonymous mappings in a top-down mmap region
                // below the stack, not in the low address space. An unhinted
                // mmap starts at the mmap base (stack top - stack size - gap)
                // and searches downward.
                let mmap_base = VirtAddr::from(
                    kaddr_layout::USER_STACK_TOP
                        .saturating_sub(kaddr_layout::USER_STACK_SIZE)
                        .saturating_sub(0x1000_0000),
                );
                // A nonzero hint below the mmap region is honored first (Linux
                // arch_get_unmapped_area): if [hint, hint+length) is free, map
                // exactly there. ART reserves its boot-image space at a fixed
                // expected low address (e.g. 0x70000000) without MAP_FIXED;
                // searching top-down from the hint would relocate it lower and
                // break image loading ("Failed to mmap at expected address",
                // dex2oat G38). Hints inside the top-down mmap region keep the
                // downward search so the library/stack layout is preserved.
                if hint.as_usize() != 0
                    && hint < mmap_base
                    && let Some(addr) = self.find_free_area(hint, length, limit, page_size)
                    && addr == hint
                {
                    return Ok(addr);
                }
                // Unhinted, or a hint in the mmap region: top-down search from
                // the hint (or mmap base when unhinted), with a bottom-up
                // fallback for fragmented maps.
                let top = if hint.as_usize() == 0 {
                    mmap_base
                } else {
                    hint
                };
                self.find_free_area_topdown(top, length, limit, page_size)
                    .or(self.find_free_area(hint, length, limit, page_size))
                    .or(self.find_free_area(self.base(), length, limit, page_size))
                    .ok_or(KError::NoMemory)
            }
            AddrPolicy::Fixed => {
                self.unmap(hint, length)?;
                Ok(hint)
            }
            AddrPolicy::FixedNoReplace => {
                let range = VirtAddrRange::from_start_size(hint, length);
                if self.vmas.overlaps(range) {
                    k_bail!(AlreadyExists, "mapping overlaps existing area");
                }
                Ok(hint)
            }
        }
    }

    /// Resolves an unhinted `MAP_32BIT` mapping in the low 2 GiB of the user
    /// address space, searched bottom-up (Linux `arch_get_unmapped_area` with
    /// `MAP_32BIT`). ART requests this for the non-moving space so compressed
    /// references stay within a 32-bit offset.
    pub fn mmap_resolve_addr_low32(
        &mut self,
        length: usize,
        page_size: usize,
    ) -> KResult<VirtAddr> {
        let ceiling = VirtAddr::from_usize(0x8000_0000.min(self.end().as_usize()));
        let limit = VirtAddrRange::new(self.base(), ceiling);
        self.find_free_area(self.base(), length, limit, page_size)
            .ok_or(KError::NoMemory)
    }

    /// Add a new linear mapping.
    ///
    /// The mapping is backed by a linear [`VmRuntimeRef`].
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn map_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start_vaddr, size)?;

        if !start_paddr.is_aligned_4k() {
            k_bail!(InvalidInput, "address is not aligned");
        }

        let offset = start_vaddr.as_usize() as isize - start_paddr.as_usize() as isize;
        let runtime = VmRuntimeRef::new_linear(offset);
        let vma = VmArea::new(
            start_vaddr,
            size,
            flags,
            Self::kernel_linear_max_flags(flags),
            runtime.backing_info(),
            0,
            None,
        );
        self.map_runtime_vma(vma, false, runtime)
    }

    /// Installs raw kernel PTEs before returning their synchronous completion.
    pub(crate) fn map_kernel_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> KResult {
        self.validate_region(start_vaddr, size)?;
        if size == 0
            || !start_paddr.is_aligned_4k()
            || start_paddr.checked_add(size).is_none()
            || flags.is_empty()
        {
            return Err(KError::InvalidInput);
        }
        let range = VirtAddrRange::from_start_size(start_vaddr, size);
        if self.vmas.overlaps(range) {
            return Err(KError::AlreadyExists);
        }
        let offset = start_vaddr.as_usize().wrapping_sub(start_paddr.as_usize()) as isize;
        let runtime = VmRuntimeRef::new_linear(offset);
        let mut vma = VmArea::new(
            start_vaddr,
            size,
            flags,
            Self::kernel_linear_max_flags(flags),
            runtime.backing_info(),
            0,
            None,
        );
        vma.set_runtime(runtime);
        // Reserve VA even on partial PTE installation failure. A later device
        // probe must not mistake an installed prefix for a reusable hole.
        self.vmas.insert(vma);
        let mut edit = self.pgtbl.modify();
        let result = edit
            .map_region_raw(
                start_vaddr,
                |address| PhysAddr::from(address.as_usize().wrapping_sub(offset as usize)),
                size,
                flags,
                false,
            )
            .map_err(map_paging_err);
        edit.try_finish().map_err(|_| KError::Io)?;
        result
    }

    pub(crate) fn unmap_kernel_linear(&mut self, start: VirtAddr, size_bytes: usize) -> KResult {
        self.validate_region(start, size_bytes)?;
        let range = VirtAddrRange::from_start_size(start, size_bytes);
        self.require_covered(range)?;
        if size_bytes == 0
            || self
                .vmas
                .overlapping(range)
                .any(|vma| vma.backing().kind() != VmBackingKind::Linear)
        {
            return Err(KError::InvalidInput);
        }
        let mut edit = self.pgtbl.modify();
        let result = edit
            .unmap_sparse_region(start, size_bytes, PageSize::Size4K)
            .map_err(map_paging_err);
        edit.try_finish().map_err(|_| KError::Io)?;
        result?;
        self.vmas.unmap(start, size_bytes);
        Ok(())
    }

    /// Map a region using the provided runtime execution reference and flags.
    pub fn map(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        populate: bool,
        runtime: VmRuntimeRef,
    ) -> KResult {
        self.map_with_max_flags(start, size, flags, flags, populate, runtime)
    }

    /// Map a region using the provided runtime reference and explicit maximum
    /// permissions.
    pub fn map_with_max_flags(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        max_flags: MappingFlags,
        populate: bool,
        runtime: VmRuntimeRef,
    ) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;

        if matches!(
            runtime.backing_info().kind(),
            VmBackingKind::FileShared { .. } | VmBackingKind::FilePrivate { .. }
        ) {
            warn!(
                "file-backed mappings must use MmSpace::map_runtime_vma with explicit VmArea \
                 metadata"
            );
            return Err(KError::InvalidInput);
        }

        let vma = VmArea::new(
            start,
            size,
            flags,
            max_flags,
            runtime.backing_info(),
            0,
            None,
        );
        self.map_runtime_vma(vma, populate, runtime)
    }

    /// Maps explicit VMA metadata and acquires its private commitment.
    ///
    /// Private writable mappings use default overcommit admission unless the
    /// VMA carries `MAP_NORESERVE`. Backing remains lazy unless `populate` is
    /// requested. Failed population removes the new mapping and its charge.
    ///
    /// # Errors
    ///
    /// Returns [`KError::AlreadyExists`] if the range overlaps an installed VMA,
    /// before editing page tables or registering object views for the incoming
    /// mapping. Returns [`KError::NoMemory`] if the new commitment exceeds
    /// managed RAM. Also propagates invalid-range and runtime mapping errors.
    pub fn map_runtime_vma(
        &mut self,
        vma: VmArea,
        populate: bool,
        runtime: VmRuntimeRef,
    ) -> KResult {
        self.drain_pending_invalidations();
        let start = vma.start();
        let size = vma.size();
        let flags = vma.flags();
        self.validate_region(start, size)?;
        let mut vma = vma;
        let charge = Self::charge_vma(&mut vma)?;
        self.install_runtime_mapping(vma, runtime, true, charge)?;
        if populate && let Err(err) = self.populate_area(start, size, flags) {
            let vma = self
                .vmas
                .find(start)
                .expect("new mapping remains installed");
            let runtime = vma.runtime().cloned().expect("new mapping has a runtime");
            let is_accounted = vma.is_accounted();
            {
                let mut modify = self.pgtbl.modify();
                runtime.unmap(vma.range(), &mut modify)?;
                modify.finish();
            }
            runtime.on_invalidate_complete(VirtAddrRange::from_start_size(start, size));
            self.vmas.unmap(start, size);
            if is_accounted {
                commit::uncharge(size);
            }
            return Err(err);
        }
        Ok(())
    }

    /// Relocates the retained part of an existing mapping snapshot.
    ///
    /// Fixed replacement removes the destination and discarded source tail
    /// before preparing the move. Those removals persist if later preparation
    /// fails. Source permissions are inherited; file registration uses open()
    /// without repeating new-map admission.
    ///
    /// All destination PTEs are prepared before retained source PTEs are removed.
    /// Failure clears newly prepared destination PTEs and retires destination
    /// registrations; retained source PTEs and backing remain intact. Successful
    /// retirement transfers the retained source commitment with its metadata.
    /// Only growth acquires a new commitment and can fail admission with
    /// [`KError::NoMemory`]; failure releases that newly reserved growth.
    pub fn relocate_mapping(
        &mut self,
        snapshot: &MremapSource,
        new_start: VirtAddr,
        new_size: usize,
        replace_target: bool,
        owner: &Arc<Mutex<MmSpace>>,
    ) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(new_start, new_size)?;
        let move_size = snapshot.range.size().min(new_size);
        let source_range = VirtAddrRange::from_start_size(snapshot.range.start, move_size);
        self.validate_region(source_range.start, source_range.size())?;
        let target_range = VirtAddrRange::from_start_size(new_start, new_size);
        if snapshot.range.overlaps(target_range) {
            return Err(KError::InvalidInput);
        }
        let charge = if snapshot.vma.is_accounted() {
            CommitCharge::new(new_size.saturating_sub(snapshot.range.size()))?
        } else {
            CommitCharge::default()
        };
        // Fixed replacement discards the target first, then shrinks the source.
        // Re-resolve the source after those edits because unmapping may split it.
        let replacement_source;
        let snapshot = if replace_target {
            self.unmap(new_start, new_size)?;
            if new_size < snapshot.range.size() {
                self.unmap(
                    snapshot.range.start + new_size,
                    snapshot.range.size() - new_size,
                )?;
            }
            replacement_source = self.resolve_mremap_source(snapshot.range.start, move_size)?;
            &replacement_source
        } else {
            snapshot
        };
        // Resolve every fallible source-metadata operation before publishing
        // the destination. Retirement cannot fail after PTE transfer commits.
        self.require_covered(source_range)?;
        let retirement = self
            .vmas
            .overlapping(source_range)
            .map(|vma| {
                let overlap = VirtAddrRange::new(
                    source_range.start.max(vma.start()),
                    source_range.end.min(vma.end()),
                );
                let runtime = vma.runtime().cloned().ok_or(KError::BadAddress)?;
                Ok((overlap, runtime))
            })
            .collect::<KResult<Vec<_>>>()?;
        let (mut vma, runtime) = self.relocated_mapping_from_snapshot(
            &snapshot.vma,
            snapshot.range,
            new_start,
            new_size,
            snapshot.flags(),
            owner,
        )?;
        if !replace_target && self.vmas.overlaps(vma.range()) {
            return Err(KError::AlreadyExists);
        }
        match &runtime {
            VmRuntimeRef::FileShared(_) | VmRuntimeRef::FilePrivate(_) => {
                runtime.open(vma.range(), vma.flags())?;
            }
            VmRuntimeRef::AnonShared(_) => {}
            _ => runtime.map(vma.range(), vma.flags(), &mut self.pgtbl.modify())?,
        }
        let target_runtime =
            runtime.register_object_views(self.mm_id, self.deferred_invalidate_handle(), &vma);
        vma.set_runtime(target_runtime.clone());
        self.vmas.insert(vma);
        if let Err(err) = self.move_pages(
            source_range.start,
            new_start,
            move_size,
            snapshot.page_size(),
        ) {
            // move_pages has removed only its newly installed destination PTEs
            // and finalized TLBs. Ordinary unmap would also detach anonymous
            // slots still owned by the source runtime, so drop only metadata.
            target_runtime.on_mapping_retired(target_range);
            self.vmas.unmap(new_start, new_size);
            return Err(err);
        }
        for (range, runtime) in retirement {
            runtime.on_invalidate_complete(range);
            runtime.on_mapping_retired(range);
        }
        self.vmas.unmap(source_range.start, source_range.size());
        charge.commit();
        Ok(())
    }

    /// Populates the area with physical frames, returning false if the area
    /// contains unmapped area.
    pub fn populate_area(
        &mut self,
        start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;
        let end = start + size;
        let range = VirtAddrRange::new(start, end);
        self.require_covered(range)?;
        // handle_fault needs the whole address space mutably, so re-look up
        // each VMA by cursor and clone just that one (the fault path already
        // clones per fault) instead of snapshotting every covered VMA.
        let mut cursor = start;
        while cursor < end {
            let vma = self
                .vmas
                .find_at_or_after(cursor)
                .cloned()
                .ok_or(KError::NoMemory)?;
            let vma_range = VirtAddrRange::new(cursor.max(vma.start()), vma.end().min(end));
            for vaddr in pages_in(vma_range, vma.backing().page_size())? {
                let outcome = vma.handle_fault(self, FaultContext::new(vaddr, access_flags));
                Self::page_fault_outcome_to_error(outcome)?;
            }
            cursor = vma.end();
            assert!(cursor.is_aligned_4k());
        }
        Ok(())
    }

    /// Removes mappings within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn unmap(&mut self, start: VirtAddr, size: usize) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;
        self.remove_mapping_range(start, size)
    }

    /// Drops present PTEs in the specified range while keeping VMA metadata.
    ///
    /// The backing object zaps affected PTEs but the VMA remains so subsequent
    /// faults can re-evaluate current object state after truncate or invalidate.
    pub fn invalidate_present(&mut self, start: VirtAddr, size: usize) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;
        let range = VirtAddrRange::from_start_size(start, size);
        self.require_covered(range)?;
        for vma in self.vmas.overlapping(range) {
            let overlap = VirtAddrRange::new(start.max(vma.start()), range.end.min(vma.end()));
            let runtime = vma.runtime().ok_or(KError::BadAddress)?;
            Self::zap_present_range(
                &mut self.pgtbl,
                overlap,
                vma.backing().page_size(),
                Some(runtime),
            )?;
        }
        Ok(())
    }

    /// To process data in this area with the given function.
    ///
    /// Now it supports reading and writing data in the given interval.
    fn process_area_data<F>(&self, start: VirtAddr, size: usize, mut f: F) -> KResult
    where
        F: FnMut(VirtAddr, usize, usize),
    {
        if !self.contains_range(start, size) {
            k_bail!(InvalidInput, "address out of range");
        }
        let mut cnt = 0;
        // If start is aligned to 4K, start_align_down will be equal to start_align_up.
        let end_align_up = (start + size).align_up_4k();
        for vaddr in PageIter4K::new(start.align_down_4k(), end_align_up)
            .expect("Failed to create page iterator")
        {
            let (mut paddr, ..) = self.pgtbl.query(vaddr).map_err(|_| KError::BadAddress)?;

            let mut copy_size = (size - cnt).min(PAGE_SIZE_4K);

            if copy_size == 0 {
                break;
            }
            if vaddr == start.align_down_4k() && start.align_offset_4k() != 0 {
                let align_offset = start.align_offset_4k();
                copy_size = copy_size.min(PAGE_SIZE_4K - align_offset);
                paddr += align_offset;
            }
            f(p2v(paddr), cnt, copy_size);
            cnt += copy_size;
        }
        Ok(())
    }

    /// To read data from the address space.
    ///
    /// # Arguments
    ///
    /// * `start` - The start virtual address to read.
    /// * `buf` - The buffer to store the data.
    pub fn read(&self, start: VirtAddr, buf: &mut [u8]) -> KResult {
        self.process_area_data(start, buf.len(), |src, offset, read_size| {
            // SAFETY: `process_area_data` bounds-checks the source region, and
            // `offset..offset + read_size` lies within the destination slice.
            let destination = unsafe { buf.as_mut_ptr().add(offset) };
            // SAFETY: process_area_data supplies a readable mapped source for
            // read_size bytes, disjoint from the exclusively borrowed output slice.
            unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), destination, read_size) };
        })
    }

    /// Returns the backing physical address of a mapped user virtual address,
    /// or `None` if not present. Used by diagnostics to detect VA->PA remapping.
    pub fn query_pa(&self, vaddr: VirtAddr) -> Option<memaddr::PhysAddr> {
        self.pgtbl.query(vaddr).ok().map(|(pa, ..)| pa)
    }

    /// To write data to the address space.
    ///
    /// # Arguments
    ///
    /// * `start_vaddr` - The start virtual address to write.
    /// * `buf` - The buffer to write to the address space.
    pub fn write(&self, start: VirtAddr, buf: &[u8]) -> KResult {
        self.process_area_data(start, buf.len(), |dst, offset, write_size| {
            // SAFETY: `process_area_data` bounds-checks the destination region,
            // and `offset..offset + write_size` lies within the source slice.
            let source = unsafe { buf.as_ptr().add(offset) };
            // SAFETY: process_area_data supplies a writable mapped destination
            // for write_size bytes, disjoint from this initialized source slice.
            unsafe { core::ptr::copy_nonoverlapping(source, dst.as_mut_ptr(), write_size) };
        })
    }

    /// Updates mapping permissions within the specified virtual address range.
    ///
    /// Granting WRITE to an unaccounted private mapping acquires a commitment
    /// unless it carries `MAP_NORESERVE`. Removing WRITE retains that promise
    /// until unmap. Earlier VMA changes remain effective if a later VMA fails.
    ///
    /// # Errors
    ///
    /// Returns an error for unmapped, out-of-bounds or unaligned ranges,
    /// disallowed permissions, runtime errors, or a new commitment exceeding
    /// managed RAM (`KError::NoMemory`).
    /// An error may follow partial PTE changes: the caller must retain raw
    /// backing and must not claim the new protection is complete. Required TLB
    /// invalidation completes synchronously before this method returns.
    pub fn protect(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;
        let range = VirtAddrRange::from_start_size(start, size);
        self.require_covered(range)?;
        if self
            .vmas
            .overlapping(range)
            .any(|vma| !vma.allows_protection(flags))
        {
            return Err(KError::PermissionDenied);
        }
        self.protect_mapping_range(start, size, flags)
    }

    /// Changes raw kernel mappings while their PageRef or MMIO owner retains
    /// backing through synchronous invalidation under the caller's task mutex.
    pub(crate) fn protect_kernel_linear(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
    ) -> KResult {
        self.validate_region(start, size)?;
        if size == 0 || flags.is_empty() {
            return Err(KError::InvalidInput);
        }
        let range = VirtAddrRange::from_start_size(start, size);
        self.require_covered(range)?;
        if self.vmas.overlapping(range).any(|vma| {
            vma.backing().kind() != VmBackingKind::Linear || !vma.allows_protection(flags)
        }) {
            return Err(KError::PermissionDenied);
        }
        let mut edit = self.pgtbl.modify();
        let result = edit
            .protect_region(start, size, flags)
            .map_err(map_paging_err);
        edit.try_finish().map_err(|_| KError::Io)?;
        result?;
        self.vmas.protect(start, size, flags);
        Ok(())
    }

    /// Requires every byte of `[start, start + size)` to be backed by a
    /// mapping.
    ///
    /// Linux `madvise_walk_vmas()` ignores holes while walking but fails the
    /// whole request with `ENOMEM` when the range covers unmapped addresses —
    /// including for the purely advisory behaviors. Callers that only inspect
    /// coverage (no per-VMA action) use this check instead of the discard path.
    ///
    /// # Errors
    ///
    /// Returns `KError::NoMemory` when the range leaves this address space or
    /// any part of it is unmapped, and `KError::InvalidInput` when it is not
    /// 4 KiB aligned.
    pub fn require_fully_mapped(&self, start: VirtAddr, size: usize) -> KResult {
        self.validate_region(start, size)?;
        // Coverage-only check: no per-VMA action follows, so walk the tree
        // without cloning the covered VMAs (the madvise hint path runs on
        // bulk memory advice).
        if !self
            .vmas
            .is_fully_covered(VirtAddrRange::from_start_size(start, size))
        {
            return Err(KError::NoMemory);
        }
        Ok(())
    }

    /// Applies a `MADV_DONTNEED`-style discard hint through object-side
    /// producers for private-anon and file-private-anon mappings.
    pub fn madvise_dontneed(&mut self, start: VirtAddr, size: usize) -> KResult {
        self.drain_pending_invalidations();
        self.validate_region(start, size)?;
        let range = VirtAddrRange::from_start_size(start, size);
        self.require_covered(range)?;
        let mut handled = false;
        // Borrow the overlapping VMAs while holding the page-table modify guard
        // (disjoint fields): Linux `madvise` walks the maple tree in place with
        // no VMA snapshot, so a fragmented heap cannot OOM-panic the guest here.
        let mut pgtbl = self.pgtbl.modify();
        for vma in self.vmas.overlapping(range) {
            let overlap = VirtAddrRange::new(start.max(vma.start()), range.end.min(vma.end()));
            if overlap.is_empty() {
                continue;
            }
            let Some(runtime) = vma.runtime() else {
                continue;
            };
            handled |= runtime.madvise_dontneed(vma, overlap, &mut pgtbl)?;
        }
        pgtbl.finish();
        drop(pgtbl);
        if handled {
            self.drain_pending_invalidations();
        }
        Ok(())
    }

    /// Walks shared file mappings while releasing MM serialization for persistence.
    ///
    /// The caller retains an active MM user throughout this sleepable operation.
    /// Only the current file runtime and its byte range survive an unlock; every
    /// subsequent VMA is looked up anew, as in Linux `mm/msync.c`. Holes yield
    /// ENOMEM after processing later mappings, unless a persistence error wins.
    pub(crate) fn msync_range(
        address_space: &Mutex<Self>,
        start: VirtAddr,
        size: usize,
        policy: MsyncPolicy,
    ) -> KResult {
        let mut aspace = address_space.lock();
        aspace.drain_pending_invalidations();
        aspace.validate_region(start, size)?;
        let end = start + size;
        let mut cursor = start;
        let mut saw_hole = false;

        while cursor < end {
            let Some(vma) = aspace.vmas.find_at_or_after(cursor) else {
                return Err(KError::NoMemory);
            };
            if vma.start() > cursor {
                // Linux returns immediately for plain MS_ASYNC at a hole.
                if policy.is_async() && !policy.has_invalidate() {
                    return Err(KError::NoMemory);
                }
                saw_hole = true;
                cursor = vma.start();
                if cursor >= end {
                    break;
                }
            }
            let overlap_end = end.min(vma.end());
            // TODO: when mlock is implemented, check VM_LOCKED and
            // return EBUSY for MS_INVALIDATE as Linux does.
            if policy.is_sync()
                && let VmRuntimeRef::FileShared(runtime) =
                    aspace.runtime_for_vma(vma).ok_or(KError::BadAddress)?
            {
                let file_start = vma.file_offset_for(cursor).ok_or(KError::InvalidInput)?;
                let file_end = file_start
                    .checked_add((overlap_end - cursor) as u64)
                    .ok_or(KError::InvalidInput)?;
                cursor = overlap_end;
                drop(aspace);
                let result = runtime.msync(file_start..file_end);
                // Final file release can wait for writeback, just like fsync.
                drop(runtime);
                result?;
                if cursor == end {
                    break;
                }
                aspace = address_space.lock();
                aspace.drain_pending_invalidations();
            } else {
                cursor = overlap_end;
            }
        }

        if saw_hole {
            Err(KError::NoMemory)
        } else {
            Ok(())
        }
    }

    /// Extend an existing memory area in place.
    ///
    /// Returns an error if the extension would exceed address space bounds
    /// or overlap with another mapping. An accounted mapping admits only the
    /// additional commitment; growth larger than managed RAM returns
    /// [`KError::NoMemory`] without extending the original VMA.
    pub fn extend_area(&mut self, start: VirtAddr, additional: usize) -> KResult {
        self.drain_pending_invalidations();
        // Validate the extension range [area.end, area.end + additional),
        // not [start, start + additional).
        let current_end = self
            .find_vma(start)
            .map(|vma| vma.end())
            .ok_or(KError::NoMemory)?;
        if additional > 0 {
            self.validate_region(current_end, additional)?;
        }
        self.extend_mapping_range(start, additional)
    }

    /// Move page table entries from src to dst within the same address space.
    ///
    /// Prepares every destination PTE while keeping all source PTEs intact.
    /// A preparation failure removes only this call's destination PTEs and
    /// completes TLB invalidation. Once preparation succeeds, source removal
    /// cannot allocate or fail: the exclusive page-table guard still holds the
    /// entries just queried. Unmapped (lazy) pages are skipped.
    pub fn move_pages(
        &mut self,
        src: VirtAddr,
        dst: VirtAddr,
        size: usize,
        page_size: PageSize,
    ) -> KResult {
        self.validate_region(src, size)?;
        self.validate_region(dst, size)?;
        let range = VirtAddrRange::from_start_size(src, size);
        if src < dst + size && dst < range.end {
            return Err(KError::InvalidInput);
        }
        let pages = crate::backend::pages_in(range, page_size)?;
        let mut prepared = Vec::new();
        let mut modify = self.pgtbl.modify();
        let result = (|| {
            for vaddr in pages {
                let (_, _, source_page_size) = match modify.query(vaddr) {
                    Ok(entry) => entry,
                    Err(PagingError::NotMapped) => continue,
                    Err(err) => return Err(map_paging_err(err)),
                };
                if source_page_size != page_size {
                    return Err(KError::InvalidInput);
                }
                // Lazy holes need no rollback slot. Reserve before publishing
                // this destination so even ledger allocation failure can undo
                // every earlier destination without touching the source.
                prepared.try_reserve(1).map_err(|_| KError::NoMemory)?;
                modify
                    .map_existing(vaddr, dst + (vaddr - src))
                    .map_err(map_paging_err)?;
                prepared.push(vaddr);
            }
            Ok(())
        })();
        if let Err(err) = result {
            for vaddr in prepared {
                modify
                    .unmap(dst + (vaddr - src))
                    .expect("prepared destination PTE remains under exclusive page-table access");
            }
            modify.finish();
            return Err(err);
        }
        for vaddr in prepared {
            modify
                .unmap(vaddr)
                .expect("source PTE remains under exclusive page-table access");
        }
        modify.finish();
        Ok(())
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) {
        self.drain_pending_invalidations();
        self.clear_all_mappings();
    }

    /// Checks whether an access to the specified memory region is valid.
    ///
    /// Returns `true` if the memory region given by `range` is all mapped and
    /// has proper permission flags (i.e. containing `access_flags`).
    pub fn can_access_range(
        &self,
        start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> bool {
        let Some(range) = VirtAddrRange::try_from_start_size(start, size) else {
            return false;
        };
        if self.require_covered(range).is_err() {
            return false;
        }
        self.vmas
            .overlapping(range)
            .all(|vma| vma.flags().contains(access_flags))
    }

    fn finish_backend_fault(
        &mut self,
        vaddr: VirtAddr,
        flags: MappingFlags,
        result: FaultCompletionResult,
    ) -> PageFaultOutcome {
        match result {
            Ok(mut completion) => {
                if let Some(cb) = completion.take_post_action() {
                    cb.call(self);
                }
                if completion.is_cow_conflict_retry() {
                    return PageFaultOutcome::CowConflictRetry;
                }
                if completion.populated() == 0 {
                    warn!("No pages populated for {vaddr:?} ({flags:?})");
                    PageFaultOutcome::NoProgress
                } else {
                    PageFaultOutcome::Resolved
                }
            }
            Err(err) => {
                if matches!(
                    KErrorKind::try_from(err.canonicalize()),
                    Ok(KErrorKind::NoMemory)
                ) {
                    PageFaultOutcome::OutOfMemory
                } else {
                    let backing = self
                        .find_vma(vaddr)
                        .map(|vma| (vma.start(), vma.end(), vma.flags(), vma.backing().kind()));
                    warn!(
                        "Failed to populate pages for {vaddr:?} ({flags:?}): {err} \
                         vma={backing:x?}"
                    );
                    PageFaultOutcome::Failed
                }
            }
        }
    }

    fn finish_file_backend_fault(
        &mut self,
        vaddr: VirtAddr,
        flags: MappingFlags,
        result: FaultCompletionResult,
    ) -> PageFaultOutcome {
        match result {
            Ok(completion) => self.finish_backend_fault(vaddr, flags, Ok(completion)),
            Err(err) => match KErrorKind::try_from(err.canonicalize()) {
                Ok(KErrorKind::NoMemory) => PageFaultOutcome::OutOfMemory,
                Ok(KErrorKind::WouldBlock) => PageFaultOutcome::Retry,
                // A killable file-backed wait (folio lock / read-in) interrupted
                // by a pending fatal signal is Linux `VM_FAULT_RETRY`, not a
                // backing-store rejection. Reporting it as `BusError` would raise
                // a spurious SIGBUS ahead of the pending SIGKILL (e.g. a zygote
                // torn down by init mid-load faults on a code page whose folio
                // wait is interrupted). Retry so the user-return tail delivers the
                // fatal signal and the process exits cleanly.
                Ok(KErrorKind::Interrupted | KErrorKind::IoWaitInterrupted) => {
                    PageFaultOutcome::Interrupted
                }
                _ => PageFaultOutcome::BusError,
            },
        }
    }

    fn fault_vma_runtime(&self, vma: &VmArea, _vaddr: VirtAddr) -> Option<(VmArea, VmRuntimeRef)> {
        let runtime = self.runtime_for_vma(vma)?;
        Some((vma.clone(), runtime))
    }

    fn materialize_fault_for_vma(
        &mut self,
        vma: VmArea,
        runtime: VmRuntimeRef,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        let vaddr = ctx.address();
        let result = runtime.handle_fault(ctx, vma.flags(), &mut self.pgtbl.modify());
        self.finish_backend_fault(vaddr, vma.flags(), result)
    }

    fn materialize_anonymous_fault_for_vma(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        let vaddr = ctx.address();
        let Some((vma, runtime)) = self.fault_vma_runtime(&vma, vaddr) else {
            warn!("Backend fault path could not find area for {:?}", vaddr);
            return PageFaultOutcome::Unmapped;
        };
        self.materialize_fault_for_vma(vma, runtime, ctx)
    }

    fn materialize_file_fault_for_vma(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        let vaddr = ctx.address();
        let Some((vma, runtime)) = self.fault_vma_runtime(&vma, vaddr) else {
            warn!("Backend fault path could not find area for {:?}", vaddr);
            return PageFaultOutcome::Unmapped;
        };
        let result = runtime.handle_fault(ctx, vma.flags(), &mut self.pgtbl.modify());
        self.finish_file_backend_fault(vaddr, vma.flags(), result)
    }

    pub(crate) fn handle_linear_fault(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        self.materialize_anonymous_fault_for_vma(vma, ctx)
    }

    pub(crate) fn handle_anonymous_shared_fault(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        self.materialize_anonymous_fault_for_vma(vma, ctx)
    }

    pub(crate) fn handle_anonymous_private_fault(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        self.materialize_anonymous_fault_for_vma(vma, ctx)
    }

    pub(crate) fn handle_file_shared_fault(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        self.materialize_file_fault_for_vma(vma, ctx)
    }

    pub(crate) fn handle_file_private_fault(
        &mut self,
        vma: VmArea,
        ctx: FaultContext,
    ) -> PageFaultOutcome {
        self.materialize_file_fault_for_vma(vma, ctx)
    }

    /// Handles a typed page-fault request.
    ///
    /// The dispatch consults explicit VMA metadata first and lets the VMA
    /// choose the fault policy before a runtime materializes pages. IRQs must
    /// be enabled: pending invalidations and permission changes can require
    /// synchronous shootdown even when the fault itself needs no I/O wait.
    pub fn handle_fault_input(&mut self, input: FaultInput) -> PageFaultOutcome {
        self.drain_pending_invalidations();
        let vaddr = input.address();
        if !self.range.contains(vaddr) {
            return PageFaultOutcome::Unmapped;
        }
        let Some(vma) = self.find_vma(vaddr).cloned() else {
            return PageFaultOutcome::Unmapped;
        };
        let access_flags = input.access_flags();
        if !vma.allows_fault(access_flags) {
            return PageFaultOutcome::AccessDenied;
        }
        vma.handle_fault(self, input.into_context())
    }

    /// Compatibility wrapper for callers that still pass raw fault fields.
    pub fn handle_page_fault(
        &mut self,
        vaddr: VirtAddr,
        access_flags: PageFaultFlags,
    ) -> PageFaultOutcome {
        self.handle_fault_input(FaultInput::new(vaddr, access_flags))
    }

    /// Attempts to clone the current address space into a new one.
    ///
    /// This method creates a new empty address space with the same base and
    /// size, then iterates over all memory areas in the original address
    /// space to copy or share their mappings into the new one. Each inherited
    /// accounted VMA acquires its own commitment before preparing its runtime.
    /// Failed cloning releases the partially constructed child's charges.
    ///
    /// # Errors
    ///
    /// Returns [`KError::NoMemory`] if an inherited commitment exceeds managed
    /// RAM or allocation fails, and propagates runtime/page-table errors.
    pub fn try_clone(&mut self) -> KResult<Arc<Mutex<Self>>> {
        self.drain_pending_invalidations();
        let new_aspace = Arc::new(Mutex::new(Self::new_empty_user(self.base(), self.size())?));
        let new_aspace_clone = new_aspace.clone();

        let mut guard = new_aspace.lock();
        guard.copy_kernel_mappings()?;

        // Resolve every parent VMA before either page table is touched, so a
        // VMA whose runtime handle drifted from its backing description fails
        // the fork instead of leaving a half prepared parent.
        for vma in self.vmas.iter() {
            self.runtime_for_vma(vma).ok_or(KError::BadAddress)?;
        }
        let mut self_modify = self.pgtbl.modify();
        // Inherit by walking the parent VMA set in place; it is not modified
        // here, so no vector sized by the number of mappings is needed. The
        // runtime comes from the borrowed VMA because `self_modify` already
        // borrows the parent page table.
        for vma_meta in self.vmas.iter() {
            let runtime = vma_meta.runtime().ok_or(KError::BadAddress)?;
            let mut child_vma = vma_meta.clone();
            let charge = Self::charge_vma(&mut child_vma)?;
            let invalidate = Some(guard.invalidate_handle(&new_aspace_clone));
            let new_mm_id = guard.mm_id();
            let new_runtime = {
                let mut new_modify = guard.pgtbl.modify();
                runtime.clone_for_fork(
                    vma_meta.range(),
                    vma_meta.flags(),
                    &mut self_modify,
                    &mut new_modify,
                    ForkCloneTarget {
                        new_mm_id,
                        new_aspace: &new_aspace_clone,
                        invalidate,
                    },
                )?
            };
            let vma = child_vma
                .relocated(vma_meta.start(), vma_meta.size(), vma_meta.flags())
                .with_backing(new_runtime.backing_info());

            let aspace = guard.deref_mut();
            aspace.install_runtime_mapping(vma, new_runtime, false, charge)?;
        }
        drop(guard);

        Ok(new_aspace)
    }

    /// Returns VMA views with explicit backing descriptions.
    pub fn vmas(&self) -> impl Iterator<Item = &VmArea> {
        self.vmas.iter()
    }

    /// Returns the total virtual size of all VMAs in bytes.
    ///
    /// This is the user-visible mapping footprint (the `/proc/[pid]/stat`
    /// `vsize` metric), not [`Self::size`], which is the fixed span of the
    /// address-space window.
    pub fn mapped_size(&self) -> u64 {
        self.vmas().map(|vma| vma.size() as u64).sum()
    }
}

impl fmt::Debug for MmSpace {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("MmSpace")
            .field("va_range", &self.range)
            .field("page_table_root", &self.pgtbl.root_paddr())
            .field("vmas", &self.vmas.iter().count())
            .finish()
    }
}

impl Drop for MmSpace {
    fn drop(&mut self) {
        LIVE_MMSPACE.fetch_sub(1, Ordering::Relaxed);
        self.clear();
    }
}

unittest::path_mod_test!(tests, "../ut-tests/aspace.rs");

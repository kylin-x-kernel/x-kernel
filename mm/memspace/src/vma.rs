// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Linux-aligned VMA/backing descriptors.

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::{
    fmt,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use anon::{AnonLineageId, AnonSharedObject};
use kerrno::KResult;
use khal::{
    paging::{MappingFlags, PageSize, PageTableMut},
    trap::PageFaultFlags,
};
use ksync::Mutex;
use memaddr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange, is_aligned_4k};
use vmobj::VmObjectId;

use crate::{
    FaultContext, InvalidateHandle, MmSpace, PageFaultOutcome,
    backend::{
        FaultCompletionResult,
        linear::LinearBackend,
        private::PrivateBackend,
        shared::{SharedBackend, SharedPages},
    },
};

/// VMA-side execution operations.
///
/// This is the Linux-aligned analogue of the `vm_operations_struct` role:
/// the VMA holds an execution reference that knows how to materialize faults,
/// adjust protections, clone for fork, and relocate for `mremap`, while the
/// backing content object itself still lives in the inode address space or
/// anonymous/private objects rather than inside the VMA.
pub trait VmRuntimeOps: Send + Sync {
    fn backing_info(&self) -> VmBackingInfo;
    /// Resolves a private file mapping's anonymous byte coordinate.
    ///
    /// Split VMAs share the runtime origin; relocation supplies a new runtime
    /// with its retained anonymous origin instead of duplicating it in the VMA.
    fn private_anon_offset_for(&self, _addr: VirtAddr) -> Option<u64> {
        None
    }
    /// Admits a newly created mapping and initializes its backing state.
    fn map(&self, range: VirtAddrRange, flags: MappingFlags, pgtbl: &mut PageTableMut) -> KResult;
    /// Registers an inherited mapping or an extension of an existing VMA.
    ///
    /// Permissions have already been admitted. This updates mapping ownership
    /// without repeating new-mapping policy checks or installing PTEs.
    ///
    /// # Errors
    /// Returns registration or accounting errors.
    fn open(&self, _range: VirtAddrRange, _flags: MappingFlags) -> KResult {
        Ok(())
    }
    fn unmap(&self, range: VirtAddrRange, pgtbl: &mut PageTableMut) -> KResult;
    fn on_protect(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pgtbl: &mut PageTableMut,
    ) -> KResult<MappingFlags>;
    /// Releases runtime references after the range's PTEs and TLB entries are gone.
    ///
    /// Called with MM serialization held. Implementations must release only
    /// references belonging to this range and must not re-enter this MM or
    /// invalidate more PTEs.
    fn on_invalidate_complete(&self, _range: VirtAddrRange) {}
    /// Rolls back or retires mapping-level registrations without touching PTEs
    /// or anonymous backing slots. This is distinct from unmap and is used by
    /// transactional mremap when a runtime registered external policy state.
    fn on_mapping_retired(&self, _range: VirtAddrRange) {}
    fn madvise_dontneed(
        &self,
        _vma: &VmArea,
        _range: VirtAddrRange,
        _pgtbl: &mut PageTableMut,
    ) -> KResult<bool> {
        Ok(false)
    }
    /// Synchronizes a shared file mapping's byte range with datasync semantics.
    ///
    /// MM has validated the mapping and translated its range under serialization.
    /// Called in sleepable task context with the MM mutex released. This reference
    /// retains the file, not the VMA; implementations must not rely on that mapping
    /// still existing or re-enter MM to recover its file coordinates.
    fn msync(&self, _file_range: Range<u64>) -> KResult {
        Ok(())
    }
    fn handle_fault(
        &self,
        ctx: FaultContext,
        flags: MappingFlags,
        pgtbl: &mut PageTableMut,
    ) -> FaultCompletionResult;
    /// Waits for resources that caused a fault to return `FaultOutcome::Retry`.
    ///
    /// Called in sleepable task context with the MM mutex released, retaining
    /// this runtime only for its resource lifetime. It must not publish PTEs or
    /// treat the original VMA as valid. The caller repeats VMA lookup and policy
    /// checks afterwards. A provider returning Retry must implement this hook.
    /// `page_index` is the backing-object page index of the faulting address
    /// (`vm_pgoff + ((addr - vm_start) >> PAGE_SHIFT)`), so a file-backed runtime
    /// can wait for the specific folio read-in outside the MM mutex.
    fn wait_for_fault(&self, page_index: u64) -> KResult<()> {
        let _ = page_index;
        Err(kerrno::KError::OperationNotSupported)
    }
    fn relocate_for_mremap(
        &self,
        source_range: VirtAddrRange,
        new_start: VirtAddr,
        new_len: usize,
        new_mm_id: u64,
        aspace: &Arc<Mutex<MmSpace>>,
        invalidate: Option<InvalidateHandle>,
    ) -> KResult<Arc<dyn VmRuntimeOps>>;
    fn clone_for_fork(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pgtbl: &mut PageTableMut,
        new_pgtbl: &mut PageTableMut,
        target: ForkCloneTarget<'_>,
    ) -> KResult<Arc<dyn VmRuntimeOps>>;
}

pub struct ForkCloneTarget<'a> {
    pub new_mm_id: u64,
    pub new_aspace: &'a Arc<Mutex<MmSpace>>,
    pub invalidate: Option<InvalidateHandle>,
}

/// Writeback mode requested by an `msync()` call.
///
/// `MS_SYNC` and `MS_ASYNC` are mutually exclusive, so a single mode replaces
/// two independent flags and cannot express the invalid combination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MsyncWriteback {
    /// Neither `MS_SYNC` nor `MS_ASYNC` was requested.
    Unspecified,
    /// `MS_ASYNC`: writeback may be scheduled without waiting.
    Async,
    /// `MS_SYNC`: file writeback must complete before returning.
    Sync,
}

/// Validated `msync()` policy visible to MM internals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MsyncPolicy {
    writeback: MsyncWriteback,
    invalidate: bool,
}

impl MsyncPolicy {
    /// Creates a policy with the given writeback mode, without
    /// `MS_INVALIDATE`.
    pub const fn new(writeback: MsyncWriteback) -> Self {
        Self {
            writeback,
            invalidate: false,
        }
    }

    /// Returns this policy with `MS_INVALIDATE` set as requested.
    #[must_use]
    pub const fn with_invalidate(mut self, invalidate: bool) -> Self {
        self.invalidate = invalidate;
        self
    }

    /// Returns whether this request requires synchronous file writeback.
    pub const fn is_sync(self) -> bool {
        matches!(self.writeback, MsyncWriteback::Sync)
    }

    /// Returns whether this request is `MS_ASYNC`.
    pub const fn is_async(self) -> bool {
        matches!(self.writeback, MsyncWriteback::Async)
    }

    /// Returns whether this request carries `MS_INVALIDATE`.
    pub const fn has_invalidate(self) -> bool {
        self.invalidate
    }
}

/// Lightweight runtime execution reference attached to a VMA instance.
///
/// This is not an object-identity handle like `VmObjectId`; it only carries
/// the VMA-side execution helper used by `MmSpace` for map, protect, unmap,
/// fault, fork clone, and mremap relocation.
#[derive(Clone)]
pub enum VmRuntimeRef {
    Linear(LinearBackend),
    AnonShared(SharedBackend),
    AnonPrivate(PrivateBackend),
    FileShared(Arc<dyn VmRuntimeOps>),
    FilePrivate(Arc<dyn VmRuntimeOps>),
}

/// Semantic class of a VMA-side runtime reference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VmRuntimeKind {
    Linear,
    AnonShared,
    AnonPrivate,
    FileShared,
    FilePrivate,
}

impl VmRuntimeRef {
    pub fn new_linear(offset: isize) -> Self {
        Self::Linear(LinearBackend::new(offset))
    }

    /// Creates a linear mapping that owns backing storage until it is torn
    /// down.
    ///
    /// Used when the backing pages are released with a file object: the VMA
    /// keeps them alive after the descriptor closes, matching Linux's
    /// `vm_insert_pages` reference for an io_uring ring.
    pub fn new_linear_owned(offset: isize, owner: Arc<dyn core::any::Any + Send + Sync>) -> Self {
        Self::Linear(LinearBackend::new_owned(offset, owner))
    }

    pub fn new_anon_shared(start: VirtAddr, size: usize, pgsize: PageSize) -> KResult<Self> {
        Ok(Self::AnonShared(SharedBackend::new_anonymous(
            start, size, pgsize,
        )?))
    }

    pub fn new_shared_pages(
        start: VirtAddr,
        pages: Arc<SharedPages>,
        object: Arc<AnonSharedObject>,
    ) -> Self {
        Self::AnonShared(SharedBackend::new(start, pages, object))
    }

    pub fn new_anon_private(start: VirtAddr, pgsize: PageSize) -> Self {
        Self::AnonPrivate(PrivateBackend::new(start, pgsize))
    }

    pub fn new_file_shared(ops: Arc<dyn VmRuntimeOps>) -> Self {
        Self::FileShared(ops)
    }

    pub fn new_file_private(ops: Arc<dyn VmRuntimeOps>) -> Self {
        Self::FilePrivate(ops)
    }

    fn backing_kind(&self) -> VmBackingKind {
        self.backing_info().kind()
    }

    fn kind(&self) -> VmRuntimeKind {
        match self {
            Self::Linear(_) => VmRuntimeKind::Linear,
            Self::AnonShared(_) => VmRuntimeKind::AnonShared,
            Self::AnonPrivate(_) => VmRuntimeKind::AnonPrivate,
            Self::FileShared(_) => VmRuntimeKind::FileShared,
            Self::FilePrivate(_) => VmRuntimeKind::FilePrivate,
        }
    }

    fn runtime_label(&self) -> &'static str {
        match self {
            Self::Linear(_) => "LinearRuntime",
            Self::AnonShared(_) => "AnonSharedRuntime",
            Self::AnonPrivate(_) => "AnonPrivateRuntime",
            Self::FileShared(_) => "FileSharedRuntime",
            Self::FilePrivate(_) => "FilePrivateRuntime",
        }
    }

    pub fn backing_info(&self) -> VmBackingInfo {
        match self {
            Self::Linear(inner) => VmRuntimeOps::backing_info(inner),
            Self::AnonShared(inner) => VmRuntimeOps::backing_info(inner),
            Self::AnonPrivate(inner) => VmRuntimeOps::backing_info(inner),
            Self::FileShared(inner) => inner.backing_info(),
            Self::FilePrivate(inner) => inner.backing_info(),
        }
    }

    pub(crate) fn on_invalidate_complete(&self, range: VirtAddrRange) {
        match self {
            Self::Linear(inner) => VmRuntimeOps::on_invalidate_complete(inner, range),
            Self::AnonShared(inner) => VmRuntimeOps::on_invalidate_complete(inner, range),
            Self::AnonPrivate(inner) => VmRuntimeOps::on_invalidate_complete(inner, range),
            Self::FileShared(inner) | Self::FilePrivate(inner) => {
                inner.on_invalidate_complete(range)
            }
        }
    }

    pub(crate) fn register_object_views(
        &self,
        mm_id: u64,
        invalidate: InvalidateHandle,
        vma: &VmArea,
    ) -> Self {
        match self {
            Self::AnonShared(inner) => {
                Self::AnonShared(inner.register_object_view(mm_id, invalidate, vma))
            }
            Self::AnonPrivate(inner) => {
                Self::AnonPrivate(inner.register_object_view(mm_id, invalidate, vma))
            }
            _ => self.clone(),
        }
    }

    pub(crate) fn map(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pgtbl: &mut PageTableMut,
    ) -> KResult {
        match self {
            Self::Linear(inner) => VmRuntimeOps::map(inner, range, flags, pgtbl),
            Self::AnonShared(inner) => VmRuntimeOps::map(inner, range, flags, pgtbl),
            Self::AnonPrivate(inner) => VmRuntimeOps::map(inner, range, flags, pgtbl),
            Self::FileShared(inner) => inner.map(range, flags, pgtbl),
            Self::FilePrivate(inner) => inner.map(range, flags, pgtbl),
        }
    }

    pub(crate) fn open(&self, range: VirtAddrRange, flags: MappingFlags) -> KResult {
        match self {
            Self::FileShared(inner) | Self::FilePrivate(inner) => inner.open(range, flags),
            _ => Ok(()),
        }
    }

    pub(crate) fn unmap(&self, range: VirtAddrRange, pgtbl: &mut PageTableMut) -> KResult {
        match self {
            Self::Linear(inner) => VmRuntimeOps::unmap(inner, range, pgtbl),
            Self::AnonShared(inner) => VmRuntimeOps::unmap(inner, range, pgtbl),
            Self::AnonPrivate(inner) => VmRuntimeOps::unmap(inner, range, pgtbl),
            Self::FileShared(inner) => inner.unmap(range, pgtbl),
            Self::FilePrivate(inner) => inner.unmap(range, pgtbl),
        }
    }

    pub(crate) fn on_mapping_retired(&self, range: VirtAddrRange) {
        match self {
            Self::Linear(inner) => VmRuntimeOps::on_mapping_retired(inner, range),
            Self::AnonShared(inner) => VmRuntimeOps::on_mapping_retired(inner, range),
            Self::AnonPrivate(inner) => VmRuntimeOps::on_mapping_retired(inner, range),
            Self::FileShared(inner) | Self::FilePrivate(inner) => inner.on_mapping_retired(range),
        }
    }

    pub(crate) fn on_protect(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        pgtbl: &mut PageTableMut,
    ) -> KResult<MappingFlags> {
        match self {
            Self::Linear(inner) => VmRuntimeOps::on_protect(inner, range, flags, pgtbl),
            Self::AnonShared(inner) => VmRuntimeOps::on_protect(inner, range, flags, pgtbl),
            Self::AnonPrivate(inner) => VmRuntimeOps::on_protect(inner, range, flags, pgtbl),
            Self::FileShared(inner) => inner.on_protect(range, flags, pgtbl),
            Self::FilePrivate(inner) => inner.on_protect(range, flags, pgtbl),
        }
    }

    pub(crate) fn madvise_dontneed(
        &self,
        vma: &VmArea,
        range: VirtAddrRange,
        pgtbl: &mut PageTableMut,
    ) -> KResult<bool> {
        match self {
            Self::Linear(inner) => VmRuntimeOps::madvise_dontneed(inner, vma, range, pgtbl),
            Self::AnonShared(inner) => VmRuntimeOps::madvise_dontneed(inner, vma, range, pgtbl),
            Self::AnonPrivate(inner) => VmRuntimeOps::madvise_dontneed(inner, vma, range, pgtbl),
            Self::FileShared(inner) => inner.madvise_dontneed(vma, range, pgtbl),
            Self::FilePrivate(inner) => inner.madvise_dontneed(vma, range, pgtbl),
        }
    }

    pub(crate) fn handle_fault(
        &self,
        ctx: FaultContext,
        flags: MappingFlags,
        pgtbl: &mut PageTableMut,
    ) -> FaultCompletionResult {
        match self {
            Self::Linear(inner) => VmRuntimeOps::handle_fault(inner, ctx, flags, pgtbl),
            Self::AnonShared(inner) => VmRuntimeOps::handle_fault(inner, ctx, flags, pgtbl),
            Self::AnonPrivate(inner) => VmRuntimeOps::handle_fault(inner, ctx, flags, pgtbl),
            Self::FileShared(inner) => inner.handle_fault(ctx, flags, pgtbl),
            Self::FilePrivate(inner) => inner.handle_fault(ctx, flags, pgtbl),
        }
    }

    pub(crate) fn wait_for_fault(&self, page_index: u64) -> KResult<()> {
        match self {
            Self::FileShared(inner) | Self::FilePrivate(inner) => inner.wait_for_fault(page_index),
            _ => Err(kerrno::KError::OperationNotSupported),
        }
    }

    pub(crate) fn relocate_for_mremap(
        &self,
        source_range: VirtAddrRange,
        new_start: VirtAddr,
        new_len: usize,
        new_mm_id: u64,
        aspace: &Arc<Mutex<MmSpace>>,
        invalidate: Option<InvalidateHandle>,
    ) -> KResult<Self> {
        match self {
            Self::Linear(_) => Err(kerrno::KError::OperationNotSupported),
            Self::AnonShared(inner) => {
                if new_len > source_range.size() {
                    return Err(kerrno::KError::InvalidInput);
                }
                Ok(Self::AnonShared(inner.relocated(source_range, new_start)))
            }
            Self::AnonPrivate(inner) => {
                Ok(Self::AnonPrivate(inner.relocated(source_range, new_start)))
            }
            Self::FileShared(inner) => inner
                .relocate_for_mremap(
                    source_range,
                    new_start,
                    new_len,
                    new_mm_id,
                    aspace,
                    invalidate,
                )
                .map(Self::new_file_shared),
            Self::FilePrivate(inner) => inner
                .relocate_for_mremap(
                    source_range,
                    new_start,
                    new_len,
                    new_mm_id,
                    aspace,
                    invalidate,
                )
                .map(Self::new_file_private),
        }
    }

    pub(crate) fn clone_for_fork(
        &self,
        range: VirtAddrRange,
        flags: MappingFlags,
        old_pgtbl: &mut PageTableMut,
        new_pgtbl: &mut PageTableMut,
        target: ForkCloneTarget<'_>,
    ) -> KResult<Self> {
        match self {
            Self::Linear(inner) => inner
                .clone_for_fork_runtime(
                    range,
                    flags,
                    old_pgtbl,
                    new_pgtbl,
                    target.new_aspace,
                    target.invalidate,
                )
                .map(Self::Linear),
            Self::AnonShared(inner) => inner
                .clone_for_fork_runtime(
                    range,
                    flags,
                    old_pgtbl,
                    new_pgtbl,
                    target.new_aspace,
                    target.invalidate,
                )
                .map(Self::AnonShared),
            Self::AnonPrivate(inner) => inner
                .clone_for_fork_runtime(
                    range,
                    flags,
                    old_pgtbl,
                    new_pgtbl,
                    target.new_aspace,
                    target.invalidate,
                )
                .map(Self::AnonPrivate),
            Self::FileShared(inner) => inner
                .clone_for_fork(range, flags, old_pgtbl, new_pgtbl, target)
                .map(Self::new_file_shared),
            Self::FilePrivate(inner) => inner
                .clone_for_fork(range, flags, old_pgtbl, new_pgtbl, target)
                .map(Self::new_file_private),
        }
    }
}

impl fmt::Debug for VmRuntimeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("VmRuntimeRef")
            .field(&self.runtime_label())
            .field(&self.backing_kind())
            .finish()
    }
}

/// High-level backing classification for a VMA instance.
///
/// This mirrors the Linux model more closely than the old backend type names:
/// the VMA references either an anonymous object, a file-backed shared object,
/// or a private file-backed mapping with COW semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmBackingKind {
    /// Direct linear/physical mapping with no higher-level memory object.
    Linear,
    /// Shared anonymous backing object.
    AnonymousShared { object: VmObjectId },
    /// Private anonymous/COW backing object.
    AnonymousPrivate { object: VmObjectId },
    /// Shared file-backed mapping referencing an inode-owned object.
    FileShared { object: VmObjectId },
    /// Private file-backed mapping with explicit file-source and anonymous
    /// result-object identities.
    FilePrivate {
        file_object: VmObjectId,
        anon_object: VmObjectId,
        anon_lineage: AnonLineageId,
    },
}

/// Description of the object referenced by a VMA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VmBackingInfo {
    kind: VmBackingKind,
    page_size: PageSize,
}

impl VmBackingInfo {
    /// Creates a new VMA backing description.
    pub const fn new(kind: VmBackingKind, page_size: PageSize) -> Self {
        Self { kind, page_size }
    }

    /// Returns the backing classification.
    pub const fn kind(self) -> VmBackingKind {
        self.kind
    }

    /// Returns the page size used by the backing.
    pub const fn page_size(self) -> PageSize {
        self.page_size
    }
}

/// Current page permissions carried by a VMA.
///
/// This is VMA metadata, not page-table state. Existing execution paths still
/// translate it to `MappingFlags` when touching PTEs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VmPerm {
    flags: MappingFlags,
}

impl VmPerm {
    /// Creates a permission descriptor from legacy mapping flags.
    pub const fn from_mapping_flags(flags: MappingFlags) -> Self {
        Self { flags }
    }

    /// Returns the legacy mapping flags used by current page-table code.
    pub const fn mapping_flags(self) -> MappingFlags {
        self.flags
    }

    /// Returns whether this permission set contains `flags`.
    pub fn contains(self, flags: MappingFlags) -> bool {
        self.flags.contains(flags)
    }
}

impl From<MappingFlags> for VmPerm {
    fn from(flags: MappingFlags) -> Self {
        Self::from_mapping_flags(flags)
    }
}

impl From<VmPerm> for MappingFlags {
    fn from(perm: VmPerm) -> Self {
        perm.mapping_flags()
    }
}

/// Maximum permissions a VMA may be raised to by `mprotect()`.
///
/// This corresponds to Linux `VM_MAY*`-style metadata. It must survive VMA
/// split, merge, relocation, and fork independently from current permissions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VmMayPerm {
    flags: MappingFlags,
}

impl VmMayPerm {
    /// Creates a maximum-permission descriptor from legacy mapping flags.
    pub const fn from_mapping_flags(flags: MappingFlags) -> Self {
        Self { flags }
    }

    /// Returns the legacy mapping flags used by current compatibility paths.
    pub const fn mapping_flags(self) -> MappingFlags {
        self.flags
    }

    /// Returns whether `perm` stays inside the allowed permission envelope.
    pub fn allows(self, perm: VmPerm) -> bool {
        self.flags.contains(perm.mapping_flags())
    }
}

impl From<MappingFlags> for VmMayPerm {
    fn from(flags: MappingFlags) -> Self {
        Self::from_mapping_flags(flags)
    }
}

impl From<VmMayPerm> for MappingFlags {
    fn from(perm: VmMayPerm) -> Self {
        perm.mapping_flags()
    }
}

/// Fork/exec inheritance policy carried by a VMA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmInheritance {
    /// Mapping is copied across `fork()` using normal shared/private rules.
    Copy,
    /// Mapping is excluded from child address spaces.
    DontCopy,
    /// Mapping exists in the child but is wiped to fresh contents.
    WipeOnFork,
}

impl VmInheritance {
    /// Returns the default Linux-like inheritance policy.
    pub const fn default_for_mapping() -> Self {
        Self::Copy
    }
}

/// File-backed metadata attached to a VMA for introspection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileMappingInfo {
    /// File-relative byte offset corresponding to the VMA start.
    pub offset: u64,
    /// Inode number of the mapped file object.
    pub inode: u64,
    /// Resolved absolute path, if available.
    pub path: Option<String>,
}

/// Live VMA-metadata count, for diagnosing kernel heap growth (each VmArea is
/// a heap record retained by its address space). Incremented on construction
/// and clone, decremented on drop; read by the heap monitor.
static LIVE_VMA: AtomicU64 = AtomicU64::new(0);

/// Returns the number of live [`VmArea`] metadata records across all address
/// spaces.
pub fn live_vma_count() -> usize {
    LIVE_VMA.load(Ordering::Relaxed) as usize
}

/// Process-facing VMA metadata with explicit backing semantics.
#[derive(Debug)]
pub struct VmArea {
    range: VirtAddrRange,
    perm: VmPerm,
    may_perm: VmMayPerm,
    inheritance: VmInheritance,
    is_accounted: bool,
    is_noreserve: bool,
    backing: VmBackingInfo,
    page_offset: u64,
    file: Option<FileMappingInfo>,
    runtime: Option<VmRuntimeRef>,
}

impl Clone for VmArea {
    fn clone(&self) -> Self {
        LIVE_VMA.fetch_add(1, Ordering::Relaxed);
        Self {
            range: self.range,
            perm: self.perm,
            may_perm: self.may_perm,
            inheritance: self.inheritance,
            is_accounted: self.is_accounted,
            is_noreserve: self.is_noreserve,
            backing: self.backing,
            page_offset: self.page_offset,
            file: self.file.clone(),
            runtime: self.runtime.clone(),
        }
    }
}

impl Drop for VmArea {
    fn drop(&mut self) {
        LIVE_VMA.fetch_sub(1, Ordering::Relaxed);
    }
}

impl VmArea {
    fn shifted_file_mapping(&self, delta_pages: u64) -> Option<FileMappingInfo> {
        self.file.as_ref().map(|file| FileMappingInfo {
            offset: file.offset + delta_pages * PAGE_SIZE_4K as u64,
            inode: file.inode,
            path: file.path.clone(),
        })
    }

    /// Creates a new VMA metadata record.
    pub fn new(
        start: VirtAddr,
        size: usize,
        flags: khal::paging::MappingFlags,
        max_flags: khal::paging::MappingFlags,
        backing: VmBackingInfo,
        page_offset: u64,
        file: Option<FileMappingInfo>,
    ) -> Self {
        LIVE_VMA.fetch_add(1, Ordering::Relaxed);
        Self {
            range: VirtAddrRange::from_start_size(start, size),
            perm: VmPerm::from_mapping_flags(flags),
            may_perm: VmMayPerm::from_mapping_flags(max_flags),
            inheritance: VmInheritance::default_for_mapping(),
            is_accounted: false,
            is_noreserve: false,
            backing,
            page_offset,
            file,
            runtime: None,
        }
    }

    /// Preserves Linux `MAP_NORESERVE` across VMA changes and fork.
    ///
    /// Under the default overcommit policy this bypasses private commitment
    /// admission; backing allocation can still fail at page-fault time.
    pub fn with_noreserve(mut self, is_noreserve: bool) -> Self {
        self.is_noreserve = is_noreserve;
        self
    }

    pub fn is_noreserve(&self) -> bool {
        self.is_noreserve
    }

    pub(crate) fn is_accounted(&self) -> bool {
        self.is_accounted
    }

    pub(crate) fn set_accounted(&mut self, is_accounted: bool) {
        self.is_accounted = is_accounted;
    }

    pub(crate) fn needs_commitment(&self, flags: MappingFlags) -> bool {
        !self.is_noreserve
            && flags.contains(MappingFlags::WRITE)
            && matches!(
                self.backing.kind(),
                VmBackingKind::AnonymousPrivate { .. } | VmBackingKind::FilePrivate { .. }
            )
    }

    /// Returns the VMA start address.
    pub fn start(&self) -> VirtAddr {
        self.range.start
    }

    /// Returns the VMA end address.
    pub fn end(&self) -> VirtAddr {
        self.range.end
    }

    /// Returns the VMA size in bytes.
    pub fn size(&self) -> usize {
        self.range.size()
    }

    /// Returns the VMA virtual-address range.
    pub fn range(&self) -> VirtAddrRange {
        self.range
    }

    /// Returns the raw mapping flags.
    pub fn flags(&self) -> khal::paging::MappingFlags {
        self.perm.mapping_flags()
    }

    /// Returns the maximum protection bits this VMA may be raised to.
    pub fn max_flags(&self) -> khal::paging::MappingFlags {
        self.may_perm.mapping_flags()
    }

    /// Returns the current VMA permission metadata.
    pub fn perm(&self) -> VmPerm {
        self.perm
    }

    /// Returns the maximum VMA permission metadata.
    pub fn may_perm(&self) -> VmMayPerm {
        self.may_perm
    }

    /// Returns the fork/exec inheritance policy for this VMA.
    pub fn inheritance(&self) -> VmInheritance {
        self.inheritance
    }

    /// Returns the Linux-aligned backing description for this VMA.
    pub fn backing(&self) -> VmBackingInfo {
        self.backing
    }

    /// Returns the backing-object page offset (`vm_pgoff`-style metadata).
    pub fn page_offset(&self) -> u64 {
        self.page_offset
    }

    pub(crate) fn private_anon_offset_for(&self, addr: VirtAddr) -> Option<u64> {
        match self.backing.kind() {
            VmBackingKind::FilePrivate { .. } => match self.runtime.as_ref()? {
                VmRuntimeRef::FilePrivate(runtime) => runtime.private_anon_offset_for(addr),
                _ => None,
            },
            VmBackingKind::AnonymousPrivate { .. } => {
                let relative = addr.as_usize().checked_sub(self.start().as_usize())? as u64;
                self.page_offset
                    .checked_mul(PAGE_SIZE_4K as u64)?
                    .checked_add(relative)
            }
            _ => None,
        }
    }

    /// Returns file-backed metadata for proc-style introspection, if present.
    pub fn file_mapping(&self) -> Option<&FileMappingInfo> {
        self.file.as_ref()
    }

    /// Returns the runtime execution reference for this VMA, if installed into
    /// an address space.
    pub(crate) fn runtime(&self) -> Option<&VmRuntimeRef> {
        self.runtime.as_ref()
    }

    fn runtime_kind(&self) -> Option<VmRuntimeKind> {
        self.runtime.as_ref().map(VmRuntimeRef::kind)
    }

    fn has_same_known_runtime_kind(&self, next: &Self) -> bool {
        matches!(
            (self.runtime_kind(), next.runtime_kind()),
            (Some(left), Some(right)) if left == right
        )
    }

    /// Returns the backing-object page index for the given address.
    ///
    /// This mirrors Linux's use of `vm_pgoff + ((addr - vm_start) >> PAGE_SHIFT)`.
    pub fn page_index_for(&self, addr: VirtAddr) -> u64 {
        self.page_offset + ((addr - self.start()) / PAGE_SIZE_4K) as u64
    }

    /// Returns the precise file byte offset for the given address, if this is
    /// a file-backed VMA with known file metadata and the offset fits in `u64`.
    pub fn file_offset_for(&self, addr: VirtAddr) -> Option<u64> {
        let rel = addr.as_usize().checked_sub(self.start().as_usize())? as u64;
        self.file
            .as_ref()
            .and_then(|file| file.offset.checked_add(rel))
    }

    /// Returns the backing-object byte offset for the given address.
    pub fn backing_offset_for(&self, addr: VirtAddr) -> Option<u64> {
        if self.file.is_some() {
            return self.file_offset_for(addr);
        }
        let rel = addr.as_usize().checked_sub(self.start().as_usize())? as u64;
        self.page_offset()
            .checked_mul(PAGE_SIZE_4K as u64)?
            .checked_add(rel)
    }

    fn next_page_offset(&self) -> Option<u64> {
        if !is_aligned_4k(self.size()) {
            return None;
        }
        self.page_offset
            .checked_add((self.size() / PAGE_SIZE_4K) as u64)
    }

    fn file_mapping_contiguous_with(&self, next: &Self) -> bool {
        match (self.file_mapping(), next.file_mapping()) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                left.inode == right.inode
                    && left.path == right.path
                    && left
                        .offset
                        .checked_add(self.size() as u64)
                        .is_some_and(|offset| offset == right.offset)
            }
            _ => false,
        }
    }

    /// Returns whether two adjacent VMAs may be merged without changing
    /// mapping semantics.
    pub(crate) fn can_merge_with(&self, next: &Self) -> bool {
        self.end() == next.start()
            && self.perm == next.perm
            && self.may_perm == next.may_perm
            && self.inheritance == next.inheritance
            && self.is_accounted == next.is_accounted
            && self.is_noreserve == next.is_noreserve
            && self.backing == next.backing
            && self.next_page_offset() == Some(next.page_offset)
            && (!matches!(self.backing.kind(), VmBackingKind::FilePrivate { .. })
                || self
                    .private_anon_offset_for(self.start())
                    .and_then(|offset| offset.checked_add(self.size() as u64))
                    .is_some_and(|offset| {
                        next.private_anon_offset_for(next.start()) == Some(offset)
                    }))
            && self.file_mapping_contiguous_with(next)
            && self.has_same_known_runtime_kind(next)
    }

    /// Returns a relocated copy of this VMA metadata.
    pub fn relocated(
        &self,
        start: VirtAddr,
        size: usize,
        flags: khal::paging::MappingFlags,
    ) -> Self {
        Self::new(
            start,
            size,
            flags,
            self.max_flags(),
            self.backing,
            self.page_offset,
            self.file.clone(),
        )
        .with_inheritance(self.inheritance)
        .with_noreserve(self.is_noreserve)
        .with_accounted(self.is_accounted)
        .with_runtime(self.runtime.clone())
    }

    /// Returns a copy of this VMA metadata with a replacement backing
    /// description.
    pub fn with_backing(mut self, backing: VmBackingInfo) -> Self {
        self.backing = backing;
        self
    }

    /// Returns a copy of this VMA metadata with a replacement inheritance
    /// policy.
    pub fn with_inheritance(mut self, inheritance: VmInheritance) -> Self {
        self.inheritance = inheritance;
        self
    }

    /// Returns whether this VMA permits the requested page-fault access mode.
    pub fn allows_fault(&self, access_flags: PageFaultFlags) -> bool {
        self.perm.contains(access_flags)
    }

    /// Returns whether `mprotect()` may raise this VMA to `new_flags`.
    pub fn allows_protection(&self, new_flags: khal::paging::MappingFlags) -> bool {
        self.may_perm.allows(VmPerm::from_mapping_flags(new_flags))
    }

    /// Dispatches a page fault using this VMA's explicit backing semantics.
    ///
    /// This mirrors Linux's `vm_area_struct` role: the VMA selects the high-
    /// level fault policy before the backing-specific implementation
    /// materializes pages.
    pub fn handle_fault(&self, aspace: &mut MmSpace, ctx: FaultContext) -> PageFaultOutcome {
        let page_base = ctx.address().align_down(self.backing.page_size());
        let ctx = ctx.with_backing(
            Some(self.page_index_for(ctx.address())),
            self.file_offset_for(ctx.address()),
            Some(self.start().as_usize().saturating_sub(page_base.as_usize())),
        );
        match self.backing.kind() {
            VmBackingKind::Linear => aspace.handle_linear_fault(self.clone(), ctx),
            VmBackingKind::AnonymousShared { .. } => {
                aspace.handle_anonymous_shared_fault(self.clone(), ctx)
            }
            VmBackingKind::AnonymousPrivate { .. } => {
                aspace.handle_anonymous_private_fault(self.clone(), ctx)
            }
            VmBackingKind::FileShared { .. } => aspace.handle_file_shared_fault(self.clone(), ctx),
            VmBackingKind::FilePrivate { .. } => {
                aspace.handle_file_private_fault(self.clone(), ctx)
            }
        }
    }

    pub(crate) fn set_end(&mut self, new_end: VirtAddr) {
        self.range.end = new_end;
    }

    pub(crate) fn set_flags(&mut self, flags: khal::paging::MappingFlags) {
        self.perm = VmPerm::from_mapping_flags(flags);
    }

    pub(crate) fn with_accounted(mut self, is_accounted: bool) -> Self {
        self.is_accounted = is_accounted;
        self
    }

    pub(crate) fn with_runtime(mut self, runtime: Option<VmRuntimeRef>) -> Self {
        self.runtime = runtime;
        self
    }

    pub(crate) fn set_runtime(&mut self, runtime: VmRuntimeRef) {
        self.runtime = Some(runtime);
    }

    pub(crate) fn split(&mut self, pos: VirtAddr) -> Option<Self> {
        if self.start() < pos && pos < self.end() {
            let delta_pages = ((pos - self.start()) / PAGE_SIZE_4K) as u64;
            let new_area = Self {
                range: VirtAddrRange::new(pos, self.end()),
                perm: self.perm,
                may_perm: self.may_perm,
                inheritance: self.inheritance,
                is_accounted: self.is_accounted,
                is_noreserve: self.is_noreserve,
                backing: self.backing,
                page_offset: self.page_offset + delta_pages,
                file: self.shifted_file_mapping(delta_pages),
                runtime: self.runtime.clone(),
            };
            self.range.end = pos;
            Some(new_area)
        } else {
            None
        }
    }
}

/// Owned VMA metadata container maintained alongside the legacy `MemorySet`.
pub struct VmAreaSet {
    areas: BTreeMap<VirtAddr, VmArea>,
}

impl VmAreaSet {
    /// Creates an empty VMA set.
    pub const fn new() -> Self {
        Self {
            areas: BTreeMap::new(),
        }
    }

    /// Iterates all VMAs in ascending address order.
    pub fn iter(&self) -> impl Iterator<Item = &VmArea> {
        self.areas.values()
    }

    /// Finds the VMA containing `addr`.
    pub fn find(&self, addr: VirtAddr) -> Option<&VmArea> {
        let candidate = self
            .areas
            .range(..=addr)
            .next_back()
            .map(|(_, area)| area)?;
        candidate.range().contains(addr).then_some(candidate)
    }

    /// Finds the VMA containing `addr`, or the first VMA after it.
    pub(crate) fn find_at_or_after(&self, addr: VirtAddr) -> Option<&VmArea> {
        self.find(addr)
            .or_else(|| self.areas.range(addr..).next().map(|(_, area)| area))
    }

    /// Iterates over the VMAs overlapping `range` in ascending address order.
    ///
    /// The VMAs are borrowed from the set, so a caller that keeps the set
    /// stable while it works needs no storage proportional to the number of
    /// overlapping VMAs. A walk that changes the set re-looks up each VMA by
    /// cursor (as Linux `mprotect`/`msync` do) instead of snapshotting.
    pub(crate) fn overlapping(&self, range: VirtAddrRange) -> impl Iterator<Item = &VmArea> {
        // Only the VMA containing `range.start` can begin before it; every
        // other overlap starts inside the range. Clamping the window start to
        // `range.end` covers "no candidate", "candidate beyond the range" and
        // "empty range" with one degenerate window instead of a second
        // iterator, and a request that lies inside a hole longer than itself
        // finds its next candidate past `range.end`: that window has to be
        // clamped, because `BTreeMap::range` rejects a reversed one.
        let first = match self.find_at_or_after(range.start) {
            Some(area) if !range.is_empty() => area.start().min(range.end),
            _ => range.end,
        };
        self.areas.range(first..range.end).map(|(_, area)| area)
    }

    /// Returns whether `range` overlaps any existing VMA.
    pub fn overlaps(&self, range: VirtAddrRange) -> bool {
        if let Some(area) = self
            .areas
            .range(..range.end)
            .next_back()
            .map(|(_, area)| area)
            && area.end() > range.start
        {
            return true;
        }
        self.areas
            .range(range.start..)
            .next()
            .is_some_and(|(_, area)| area.start() < range.end)
    }

    /// Reports whether every byte of `range` is backed by a mapping, without
    /// cloning the covered VMAs.
    pub fn is_fully_covered(&self, range: VirtAddrRange) -> bool {
        if range.is_empty() {
            return true;
        }
        // The VMA containing `range.start` may begin before it; start the
        // cursor from its end. When it begins exactly at `range.start`, the
        // forward iteration meets it again and the max() below leaves the
        // cursor unchanged, so no de-duplication is needed.
        let mut cursor = range.start;
        if let Some((_, area)) = self.areas.range(..=range.start).next_back()
            && area.end() > range.start
        {
            cursor = area.end();
        }
        for (start, area) in self.areas.range(range.start..) {
            if *start >= range.end {
                break;
            }
            if *start > cursor {
                return false;
            }
            cursor = cursor.max(area.end());
            if cursor >= range.end {
                return true;
            }
        }
        cursor >= range.end
    }

    /// Finds a free range that can accommodate `size` bytes within `limit`.
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        if !size.is_multiple_of(align) {
            return None;
        }
        let mut last_end = hint.max(limit.start).align_up(align);
        if let Some((_, area)) = self.areas.range(..last_end).last() {
            last_end = last_end.max(area.end()).align_up(align);
        }
        for (&addr, area) in self.areas.range(last_end..) {
            if last_end.checked_add(size).is_some_and(|end| end <= addr) {
                return Some(last_end);
            }
            last_end = area.end().align_up(align);
        }
        if last_end
            .checked_add(size)
            .is_some_and(|end| end <= limit.end)
        {
            Some(last_end)
        } else {
            None
        }
    }

    /// Finds a free range top-down, preferring the highest address at or below
    /// `top` (Linux `arch_get_unmapped_area_topdown` style). `top` is the search
    /// ceiling (the mmap base for an unhinted mapping); the returned range ends
    /// at or below it. Falls back through lower gaps until `limit.start`.
    pub fn find_free_area_topdown(
        &self,
        top: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
        align: usize,
    ) -> Option<VirtAddr> {
        if size == 0 || !size.is_multiple_of(align) {
            return None;
        }
        let mut cursor = top.min(limit.end).align_down(align);
        loop {
            if cursor < limit.start {
                return None;
            }
            // Highest area starting below the current cursor.
            let Some((&addr, area)) = self.areas.range(..cursor).next_back() else {
                break;
            };
            let area_end = area.end().align_up(align);
            if area_end <= cursor {
                let gap = cursor.as_usize().checked_sub(area_end.as_usize())?;
                if gap >= size {
                    return Some(VirtAddr::from(cursor.as_usize() - size));
                }
            }
            cursor = addr.align_down(align);
        }
        if cursor >= limit.start && cursor.as_usize().checked_sub(limit.start.as_usize())? >= size {
            Some(VirtAddr::from(cursor.as_usize() - size))
        } else {
            None
        }
    }

    /// Inserts a new VMA and panics if it overlaps existing areas.
    pub fn insert(&mut self, area: VmArea) {
        assert!(self.try_insert(area).is_ok());
    }

    /// Attempts to insert a new VMA while preserving the non-overlap invariant.
    pub fn try_insert(&mut self, area: VmArea) -> KResult {
        if self.overlaps(area.range()) {
            return Err(kerrno::KError::AlreadyExists);
        }
        let previous = self.areas.insert(area.start(), area);
        debug_assert!(previous.is_none());
        Ok(())
    }

    /// Merges the VMA at `start` with adjacent VMAs accepted by `can_merge`.
    ///
    /// Task 1.2 only provides the container operation. The semantic predicate
    /// that decides whether two adjacent VMAs are equivalent is frozen in
    /// Task 1.3.
    pub(crate) fn merge_adjacent_where(
        &mut self,
        start: VirtAddr,
        can_merge: impl Fn(&VmArea, &VmArea) -> bool,
    ) -> Option<VirtAddr> {
        let mut current_start = start;
        let current = self.areas.get(&current_start)?;

        if let Some((&left_start, left)) = self.areas.range(..current_start).next_back()
            && left.end() == current.start()
            && can_merge(left, current)
        {
            let current = self.areas.remove(&current_start)?;
            self.areas
                .get_mut(&left_start)
                .expect("left VMA must still exist")
                .set_end(current.end());
            current_start = left_start;
        }

        let current_end = self.areas.get(&current_start)?.end();
        if let Some((&right_start, right)) = self.areas.range(current_end..).next()
            && right.start() == current_end
            && can_merge(self.areas.get(&current_start)?, right)
        {
            let right = self.areas.remove(&right_start)?;
            self.areas
                .get_mut(&current_start)
                .expect("current VMA must still exist")
                .set_end(right.end());
        }

        Some(current_start)
    }

    /// Merges the VMA at `start` with semantically identical adjacent VMAs.
    ///
    /// This is intentionally conservative: a missed merge is acceptable, but
    /// merging distinct mapping semantics is not.
    #[cfg_attr(
        not(unittest),
        expect(
            dead_code,
            reason = "CG-024-lint-exceptions: dead_code: production merge call sites need \
                      runtime/view lifecycle updates"
        )
    )]
    pub(crate) fn merge_adjacent(&mut self, start: VirtAddr) -> Option<VirtAddr> {
        self.merge_adjacent_where(start, VmArea::can_merge_with)
    }

    /// Removes mappings within `[start, start + size)`.
    pub fn unmap(&mut self, start: VirtAddr, size: usize) {
        if size == 0 {
            return;
        }
        let range = VirtAddrRange::from_start_size(start, size);
        let end = range.end;

        // Contained VMAs form a contiguous key run from `start`; peel them off the
        // front so a single-VMA unmap is O(log n), not a full-tree `retain` scan
        // (Linux's maple-tree range erase). Boundary VMAs are split below.
        while let Some((&key, _)) = self
            .areas
            .range(start..end)
            .next()
            .filter(|(_, area)| area.end() <= end)
        {
            self.areas.remove(&key);
        }

        let before_key = self.areas.range(..start).next_back().map(|(&key, _)| key);
        if let Some(before_start) = before_key {
            let mut split_right = None;
            let mut remove_before = false;
            {
                #[expect(
                    clippy::unwrap_used,
                    reason = "CG-021-no-panic-on-reachable-failure: before_start came from this \
                              map and no entry was removed before acquiring its mutable reference"
                )]
                let before = self.areas.get_mut(&before_start).unwrap();
                let before_end = before.end();
                if before_end > start {
                    if before_end <= end {
                        before.set_end(start);
                    } else {
                        split_right = before.split(end);
                        before.set_end(start);
                    }
                    remove_before = before.size() == 0;
                }
            }
            if remove_before {
                self.areas.remove(&before_start);
            }
            if let Some(right) = split_right {
                self.areas.insert(right.start(), right);
            }
        }

        let after_key = self.areas.range(start..).next().map(|(&key, _)| key);
        if let Some(after_start) = after_key {
            #[expect(
                clippy::unwrap_used,
                reason = "CG-021-no-panic-on-reachable-failure: after_start was just obtained \
                          from this map with no intervening mutation"
            )]
            let after_end = self.areas.get(&after_start).unwrap().end();
            if after_start < end {
                #[expect(
                    clippy::unwrap_used,
                    reason = "CG-021-no-panic-on-reachable-failure: after_start was just found in \
                              this map and the shared lookup cannot remove it"
                )]
                let mut new_area = self.areas.remove(&after_start).unwrap();
                let delta_pages = ((end - after_start) / PAGE_SIZE_4K) as u64;
                new_area.page_offset += delta_pages;
                new_area.file = new_area.shifted_file_mapping(delta_pages);
                new_area.range.start = end;
                if new_area.start() < after_end {
                    self.areas.insert(new_area.start(), new_area);
                }
            }
        }
    }

    /// Updates mapping flags for VMAs overlapping `[start, start + size)`.
    ///
    /// Locates the first overlap by tree key and visits only intersecting VMAs.
    pub fn protect(&mut self, start: VirtAddr, size: usize, new_flags: khal::paging::MappingFlags) {
        if size == 0 {
            return;
        }
        let end = start + size;
        // A request may begin inside its predecessor. Include that VMA only
        // when it overlaps, so per-VMA commits never rescan unrelated prefixes.
        let first_start = self
            .areas
            .range(..=start)
            .next_back()
            .filter(|(_, area)| area.end() > start)
            .map_or(start, |(&area_start, _)| area_start);
        let mut to_insert = Vec::new();
        for (&area_start, area) in self.areas.range_mut(first_start..end) {
            let area_end = area.end();

            if area_start >= start && area_end <= end {
                area.set_flags(new_flags);
            } else if area_start < start && area_end > end {
                #[expect(
                    clippy::unwrap_used,
                    reason = "CG-021-no-panic-on-reachable-failure: the overlap branches prove \
                              end lies strictly inside this VMA"
                )]
                let right = area.split(end).unwrap();
                area.set_end(start);

                let middle = VmArea::new(
                    start,
                    size,
                    new_flags,
                    area.max_flags(),
                    area.backing(),
                    area.page_offset + ((start - area_start) / PAGE_SIZE_4K) as u64,
                    area.shifted_file_mapping(((start - area_start) / PAGE_SIZE_4K) as u64),
                )
                .with_inheritance(area.inheritance())
                .with_noreserve(area.is_noreserve)
                .with_accounted(area.is_accounted)
                .with_runtime(area.runtime().cloned());
                to_insert.push((right.start(), right));
                to_insert.push((middle.start(), middle));
            } else if area_end > end {
                #[expect(
                    clippy::unwrap_used,
                    reason = "CG-021-no-panic-on-reachable-failure: the overlap branches prove \
                              end lies strictly inside this VMA"
                )]
                let right = area.split(end).unwrap();
                area.set_flags(new_flags);
                to_insert.push((right.start(), right));
            } else {
                #[expect(
                    clippy::unwrap_used,
                    reason = "CG-021-no-panic-on-reachable-failure: the preceding overlap \
                              branches leave only a VMA with start strictly inside its range"
                )]
                let mut right = area.split(start).unwrap();
                right.set_flags(new_flags);
                to_insert.push((right.start(), right));
            }
        }
        self.areas.extend(to_insert);
    }

    /// Extends the VMA starting at `start`.
    pub fn extend(&mut self, start: VirtAddr, additional: usize) {
        if additional == 0 {
            return;
        }
        let area = self
            .areas
            .get_mut(&start)
            .expect("vma metadata must exist for extend");
        let new_end = area.end().wrapping_add(additional);
        assert!(is_aligned_4k(additional));
        area.set_end(new_end);
    }

    pub(crate) fn account_range(&mut self, range: VirtAddrRange) {
        for (_, vma) in self.areas.range_mut(range.start..range.end) {
            vma.set_accounted(true);
        }
    }

    /// Clears all metadata.
    pub fn clear(&mut self) {
        self.areas.clear();
    }
}

impl Default for VmAreaSet {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(tests, "../ut-tests/vma.rs");

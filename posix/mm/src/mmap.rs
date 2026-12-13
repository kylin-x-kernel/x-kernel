// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use filemap::{FileMmapRequest, mmap_private_file, mmap_shared_file};
use kerrno::{KError, KResult};
use khal::paging::{MappingFlags, PageSize};
use kprocess::current_user_process;
use kvfs::{FMode, VfsFile};
use linux_raw_sys::general::*;
use memaddr::{MemoryAddr, VirtAddr, VirtAddrRange, align_up_4k};
use memspace::{AddrPolicy, MmSpace, MsyncPolicy, MsyncWriteback, VmRuntimeRef};

use crate::limits::check_address_space_limit;

bitflags::bitflags! {
    /// `PROT_*` flags for use with [`sys_mmap`].
    ///
    /// For `PROT_NONE`, use `ProtFlags::empty()`.
    #[derive(Debug, Clone, Copy)]
    struct MmapProt: u32 {
        /// Page can be read.
        const READ = PROT_READ;
        /// Page can be written.
        const WRITE = PROT_WRITE;
        /// Page can be executed.
        const EXEC = PROT_EXEC;
        /// Extend change to start of growsdown vma (mprotect only).
        const GROWDOWN = PROT_GROWSDOWN;
        /// Extend change to start of growsup vma (mprotect only).
        const GROWSUP = PROT_GROWSUP;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MappingPermissions {
    pub(crate) current: MappingFlags,
    pub(crate) maximum: MappingFlags,
}

impl MappingPermissions {
    fn from_prot(prot: MmapProt) -> KResult<Self> {
        if prot.intersects(MmapProt::GROWDOWN | MmapProt::GROWSUP) {
            return Err(KError::InvalidInput);
        }
        // `PROT_NONE` must translate to an empty current-permission set rather
        // than retaining `USER`, otherwise the page-table layer may keep the
        // mapping user-accessible in the current encoding.
        let mut flags = MappingFlags::empty();
        if !prot.is_empty() {
            flags |= MappingFlags::USER;
        }
        if prot.contains(MmapProt::READ) {
            flags |= MappingFlags::READ;
        }
        if prot.contains(MmapProt::WRITE) {
            flags |= MappingFlags::WRITE;
        }
        if prot.contains(MmapProt::EXEC) {
            flags |= MappingFlags::EXECUTE;
        }
        let maximum =
            MappingFlags::USER | MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE;
        Ok(Self {
            current: flags,
            maximum,
        })
    }
}

impl MmapProt {
    fn from_raw(bits: u32) -> KResult<Self> {
        Self::from_bits(bits).ok_or(KError::InvalidInput)
    }

    fn has_conflicting_grow_directions(self) -> bool {
        self.contains(Self::GROWDOWN | Self::GROWSUP)
    }
}

bitflags::bitflags! {
    /// flags for sys_mmap
    ///
    /// See <https://github.com/bminor/glibc/blob/master/bits/mman.h>
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    struct MmapFlags: u32 {
        /// Share changes
        const SHARED = MAP_SHARED;
        /// Share changes, but fail if mapping flags contain unknown
        const SHARED_VALIDATE = MAP_SHARED_VALIDATE;
        /// Changes private; copy pages on write.
        const PRIVATE = MAP_PRIVATE;
        /// Map address must be exactly as requested, no matter whether it is available.
        const FIXED = MAP_FIXED;
        /// Same as `FIXED`, but if the requested address overlaps an existing
        /// mapping, the call fails instead of replacing the existing mapping.
        const FIXED_NOREPLACE = MAP_FIXED_NOREPLACE;
        /// Don't use a file.
        const ANONYMOUS = MAP_ANONYMOUS;
        /// Restrict the mapping to the low 2 GiB of the address space (x86-64).
        /// ART uses this for the non-moving space so compressed references fit
        /// in a 32-bit offset.
        const MAP_32BIT = 0x40;
        /// Stack segment should grow down.
        const GROWSDOWN = MAP_GROWSDOWN;
        /// Legacy ignored flag.
        const EXECUTABLE = MAP_EXECUTABLE;
        /// Lock mapped pages.
        const LOCKED = MAP_LOCKED;
        /// Populate the mapping.
        const POPULATE = MAP_POPULATE;
        /// Non-blocking populate hint.
        const NONBLOCK = MAP_NONBLOCK;
        /// Don't check for reservations.
        const NORESERVE = MAP_NORESERVE;
        /// Allocation is for a stack.
        const STACK = MAP_STACK;
        /// Synchronous file-backed mapping.
        const SYNC = MAP_SYNC;
        /// Huge page
        const HUGE = MAP_HUGETLB;
        /// Huge page 2m size
        const HUGE_2MB = MAP_HUGETLB | MAP_HUGE_2MB;
        /// Huge page 1g size
        const HUGE_1GB = MAP_HUGETLB | MAP_HUGE_1GB;
        /// Deprecated flag
        const DENYWRITE = MAP_DENYWRITE;

        /// Mask for type of mapping
        const TYPE = MAP_TYPE;
    }
}

impl MremapFlags {
    fn from_raw(bits: u32) -> KResult<Self> {
        Self::from_bits(bits).ok_or(KError::InvalidInput)
    }

    fn may_move(self) -> bool {
        self.contains(Self::MAYMOVE)
    }

    fn is_fixed(self) -> bool {
        self.contains(Self::FIXED)
    }

    fn keeps_source_mapping(self) -> bool {
        self.contains(Self::DONTUNMAP)
    }

    fn requires_may_move(self) -> bool {
        self.is_fixed() || self.keeps_source_mapping()
    }

    fn validate_args(self, old_size: usize, new_size: usize) -> KResult<()> {
        if self.requires_may_move() && !self.may_move() {
            return Err(KError::InvalidInput);
        }
        if self.keeps_source_mapping() && old_size != new_size {
            return Err(KError::InvalidInput);
        }
        Ok(())
    }

    fn validate_fixed_target(
        self,
        addr: usize,
        old_size: usize,
        new_addr: usize,
        new_size: usize,
    ) -> KResult<()> {
        if self.is_fixed() {
            if !new_addr.is_multiple_of(PageSize::Size4K as usize) {
                return Err(KError::InvalidInput);
            }
            let new_end = new_addr.checked_add(new_size).ok_or(KError::InvalidInput)?;
            let old_end = addr.checked_add(old_size).ok_or(KError::InvalidInput)?;
            if new_addr < old_end && addr < new_end {
                return Err(KError::InvalidInput);
            }
        }
        Ok(())
    }

    fn check_growth_limit(
        aspace: &MmSpace,
        old_size: usize,
        new_size: usize,
        limit_bytes: u64,
    ) -> KResult<()> {
        if new_size > old_size {
            check_address_space_limit(aspace, new_size - old_size, None, limit_bytes)?;
        }
        Ok(())
    }
}

impl MmapFlags {
    fn from_raw(bits: u32) -> KResult<Self> {
        let Some(flags) = Self::from_bits(bits) else {
            return Err(KError::InvalidInput);
        };
        Ok(flags)
    }

    fn map_type_bits(self) -> Self {
        self & Self::TYPE
    }

    fn is_anonymous(self) -> bool {
        self.contains(Self::ANONYMOUS)
    }

    fn is_32bit(self) -> bool {
        self.contains(Self::MAP_32BIT)
    }

    fn is_hugetlb(self) -> bool {
        self.contains(Self::HUGE)
    }

    fn is_populate(self) -> bool {
        self.contains(Self::POPULATE)
    }

    fn unsupported_shared_validate_flags(self) -> Self {
        self & (Self::GROWSDOWN | Self::EXECUTABLE | Self::LOCKED | Self::NONBLOCK | Self::SYNC)
    }

    fn page_size(self) -> PageSize {
        if self.contains(Self::HUGE_1GB) {
            PageSize::Size1G
        } else if self.contains(Self::HUGE) {
            PageSize::Size2M
        } else {
            PageSize::Size4K
        }
    }

    fn addr_policy(self) -> AddrPolicy {
        if self.contains(Self::FIXED_NOREPLACE) {
            AddrPolicy::FixedNoReplace
        } else if self.contains(Self::FIXED) {
            AddrPolicy::Fixed
        } else {
            AddrPolicy::Any
        }
    }
}

/// Whether the mapping is shared or private.
#[derive(Clone, Copy, Eq, PartialEq)]
enum MapType {
    Shared,
    Private,
}

impl MapType {
    fn from_flags(map_flags: MmapFlags) -> KResult<Self> {
        match map_flags.map_type_bits() {
            MmapFlags::PRIVATE => Ok(Self::Private),
            MmapFlags::SHARED => Ok(Self::Shared),
            MmapFlags::SHARED_VALIDATE => {
                if !map_flags.unsupported_shared_validate_flags().is_empty() {
                    return Err(KError::OperationNotSupported);
                }
                Ok(Self::Shared)
            }
            _ => Err(KError::InvalidInput),
        }
    }

    fn is_shared(self) -> bool {
        matches!(self, Self::Shared)
    }
}

fn validate_file_mapping_access(
    file: &VfsFile,
    map_type: MapType,
    current: MappingFlags,
) -> KResult {
    file.verify_mode(FMode::READ)?;
    if map_type.is_shared() && current.contains(MappingFlags::WRITE) {
        file.verify_mode(FMode::WRITE)?;
    }
    Ok(())
}

fn shared_file_max_permissions(file: &VfsFile) -> MappingFlags {
    let mut flags = MappingFlags::USER | MappingFlags::EXECUTE;
    let file_flags = file.mode();
    if file_flags.contains(FMode::READ) {
        flags |= MappingFlags::READ;
    }
    if file_flags.contains(FMode::WRITE) {
        flags |= MappingFlags::WRITE;
    }
    flags
}

pub(crate) struct MmapRequest {
    addr: usize,
    length: usize,
    fd: i32,
    offset: usize,
    flags: MmapFlags,
    map_type: MapType,
    page_size: PageSize,
    pub(crate) permissions: MappingPermissions,
}

impl MmapRequest {
    pub(crate) fn from_raw(
        addr: usize,
        length: usize,
        prot: u32,
        flags: u32,
        fd: i32,
        offset: __kernel_off_t,
    ) -> KResult<Self> {
        if length == 0 {
            return Err(KError::InvalidInput);
        }
        let offset = usize::try_from(offset).map_err(|_| KError::InvalidInput)?;
        if !PageSize::Size4K.is_aligned(offset) {
            return Err(KError::InvalidInput);
        }

        let map_flags = MmapFlags::from_raw(flags)?;
        let map_type = MapType::from_flags(map_flags)?;
        let permissions = MappingPermissions::from_prot(MmapProt::from_raw(prot)?)?;
        let page_size = map_flags.page_size();

        if map_flags.intersects(MmapFlags::FIXED | MmapFlags::FIXED_NOREPLACE)
            && !page_size.is_aligned(addr)
        {
            return Err(KError::InvalidInput);
        }
        if !map_flags.is_anonymous() && map_flags.is_hugetlb() {
            return Err(KError::InvalidInput);
        }
        if map_flags.is_anonymous() && offset != 0 {
            return Err(KError::InvalidInput);
        }

        Ok(Self {
            addr,
            length,
            fd,
            offset,
            flags: map_flags,
            map_type,
            page_size,
            permissions,
        })
    }

    pub(crate) fn resolved_page_size(&self) -> PageSize {
        if self.flags.is_anonymous() {
            self.page_size
        } else {
            PageSize::Size4K
        }
    }

    fn resolve_address_with_limit(
        &self,
        aspace: &mut MmSpace,
        hint: VirtAddr,
        length_bytes: usize,
        page_size: PageSize,
        limit_bytes: u64,
    ) -> KResult<VirtAddr> {
        let is_fixed = matches!(self.flags.addr_policy(), AddrPolicy::Fixed);
        let start = if is_fixed {
            hint
        } else if self.flags.is_32bit() {
            aspace.mmap_resolve_addr_low32(length_bytes, page_size as usize)?
        } else {
            aspace.mmap_resolve_addr(
                hint,
                length_bytes,
                page_size as usize,
                self.flags.addr_policy(),
            )?
        };
        let replacement = if is_fixed {
            let end = hint
                .as_usize()
                .checked_add(length_bytes)
                .ok_or(KError::NoMemory)?;
            Some(VirtAddrRange::new(hint, VirtAddr::from_usize(end)))
        } else {
            None
        };
        check_address_space_limit(aspace, length_bytes, replacement, limit_bytes)?;
        if matches!(self.map_type, MapType::Private)
            && self.permissions.current.contains(MappingFlags::WRITE)
            && !self.flags.contains(MmapFlags::NORESERVE)
        {
            memspace::check_memory_commitment(length_bytes)?;
        }
        // MAP_FIXED must not discard the old mappings before budget admission.
        if is_fixed {
            aspace.mmap_resolve_addr(hint, length_bytes, page_size as usize, AddrPolicy::Fixed)?;
        }
        Ok(start)
    }

    fn resolved_range(&self) -> KResult<(VirtAddr, usize, PageSize)> {
        let page_size = self.resolved_page_size();
        let start = self.addr.align_down(page_size);
        let end = self
            .addr
            .checked_add(self.length)
            .ok_or(KError::NoMemory)?
            .align_up(page_size);
        if end < start {
            return Err(KError::NoMemory);
        }
        Ok((VirtAddr::from(start), end - start, page_size))
    }
}

pub(crate) struct MunmapRequest {
    start: VirtAddr,
    length: usize,
}

impl MunmapRequest {
    pub(crate) fn from_raw(addr: usize, length: usize) -> KResult<Self> {
        if length == 0 {
            return Err(KError::InvalidInput);
        }
        Ok(Self {
            start: VirtAddr::from(addr),
            length: align_up_4k(length),
        })
    }
}

pub(crate) struct MprotectRequest {
    start: VirtAddr,
    length: usize,
    permissions: MappingPermissions,
}

impl MprotectRequest {
    pub(crate) fn from_raw(addr: usize, length: usize, prot: u32) -> KResult<Self> {
        let prot = MmapProt::from_raw(prot)?;
        if prot.has_conflicting_grow_directions() {
            return Err(KError::InvalidInput);
        }
        if prot.intersects(MmapProt::GROWDOWN | MmapProt::GROWSUP) {
            return Err(KError::OperationNotSupported);
        }
        if !addr.is_aligned_4k() {
            return Err(KError::InvalidInput);
        }
        Ok(Self {
            start: VirtAddr::from(addr),
            length: align_up_4k(length),
            permissions: MappingPermissions::from_prot(prot)?,
        })
    }
}

pub(crate) struct MadviseRequest {
    start: VirtAddr,
    length: usize,
    /// `true` for `MADV_DONTNEED` (the request discards); `false` for the
    /// pure performance hints, which only require a covered range.
    is_discard: bool,
}

impl MadviseRequest {
    /// Parses one `madvise(2)` request: `None` when the advice needs no
    /// per-VMA action (an empty range), otherwise the validated range and
    /// whether it discards.
    pub(crate) fn from_raw(addr: usize, length: usize, advice: i32) -> KResult<Option<Self>> {
        // Linux `do_madvise()` validates the range before acting on the advice,
        // so an unaligned address or an overflowing range is rejected even for
        // the pure performance hints below.
        if addr & (memaddr::PAGE_SIZE_4K - 1) != 0 {
            return Err(KError::InvalidInput);
        }
        let end = addr.checked_add(length).ok_or(KError::InvalidInput)?;

        // Pure performance hints with no correctness semantics. x-kernel has
        // no readahead, transparent hugepages, KSM, reclaim or core dump, so
        // these VMA-flag hints are honoured as no-ops, matching a Linux with
        // those features enabled (which returns 0); rejecting them would only
        // turn an optimisation request into a spurious EINVAL. glibc malloc
        // issues MADV_HUGEPAGE on the heap, so rejecting it leaks a residual
        // EINVAL into later calls (open-posix mlock_5-1). bbolt (containerd's
        // metadata store) requires MADV_RANDOM to load.
        let is_discard = match advice as u32 {
            MADV_NORMAL | MADV_RANDOM | MADV_SEQUENTIAL | MADV_WILLNEED | MADV_HUGEPAGE
            | MADV_NOHUGEPAGE | MADV_MERGEABLE | MADV_UNMERGEABLE | MADV_DONTDUMP | MADV_DODUMP
            | MADV_COLD | MADV_PAGEOUT => false,
            MADV_DONTNEED => true,
            _ => return Err(KError::InvalidInput),
        };
        if length == 0 {
            return Ok(None);
        }

        // Rounding the end up to a page boundary must not wrap: Linux rejects
        // a range whose `start + len` overflows with `EINVAL`.
        if end > usize::MAX - (memaddr::PAGE_SIZE_4K - 1) {
            return Err(KError::InvalidInput);
        }
        let start = VirtAddr::from(addr);
        let end = VirtAddr::from(align_up_4k(end));
        Ok(Some(Self {
            start,
            length: end.as_usize().saturating_sub(start.as_usize()),
            is_discard,
        }))
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MsyncFlags: u32 {
        const ASYNC = MS_ASYNC;
        const INVALIDATE = MS_INVALIDATE;
        const SYNC = MS_SYNC;
    }
}

pub(crate) struct MsyncRequest {
    start: VirtAddr,
    length: usize,
    flags: MsyncFlags,
}

impl MsyncRequest {
    pub(crate) fn from_raw(addr: usize, length: usize, flags: u32) -> KResult<Self> {
        let flags = MsyncFlags::from_bits(flags).ok_or(KError::InvalidInput)?;
        if flags.contains(MsyncFlags::ASYNC | MsyncFlags::SYNC) {
            return Err(KError::InvalidInput);
        }
        if !addr.is_aligned_4k() {
            return Err(KError::InvalidInput);
        }
        let end = addr.checked_add(length).ok_or(KError::NoMemory)?;
        let end = checked_align_up_4k(end)?;
        Ok(Self {
            start: VirtAddr::from(addr),
            length: end.checked_sub(addr).ok_or(KError::NoMemory)?,
            flags,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub(crate) fn policy(&self) -> KResult<MsyncPolicy> {
        let writeback = match (
            self.flags.contains(MsyncFlags::SYNC),
            self.flags.contains(MsyncFlags::ASYNC),
        ) {
            (true, true) => return Err(KError::InvalidInput),
            (true, false) => MsyncWriteback::Sync,
            (false, true) => MsyncWriteback::Async,
            (false, false) => MsyncWriteback::Unspecified,
        };
        Ok(
            MsyncPolicy::new(writeback)
                .with_invalidate(self.flags.contains(MsyncFlags::INVALIDATE)),
        )
    }
}

fn checked_align_up_4k(value: usize) -> KResult<usize> {
    let mask = memaddr::PAGE_SIZE_4K - 1;
    value
        .checked_add(mask)
        .map(|it| it & !mask)
        .ok_or(KError::NoMemory)
}

/// Installs a Linux mapping, treating `MAP_POPULATE` as best-effort prefaulting.
///
/// Mapping admission errors propagate. Once installed, the mapping remains valid
/// if prefaulting fails; later accesses use ordinary fault and SIGBUS semantics.
fn sys_mmap_impl(
    addr: usize,
    length: usize,
    prot: u32,
    flags: u32,
    fd: i32,
    offset: __kernel_off_t,
) -> KResult<isize> {
    let request = MmapRequest::from_raw(addr, length, prot, flags, fd, offset)?;

    let process = current_user_process();
    let file = if !request.flags.is_anonymous() {
        Some(kprocess::current_files().get_file(request.fd)?)
    } else {
        None
    };

    // --- Resolve the mapping address ---
    let (hint, mut length, page_size) = request.resolved_range()?;
    if let Some(file) = file.as_ref() {
        validate_file_mapping_access(file, request.map_type, request.permissions.current)?;
    }

    let address_space_limit = process.resources()?.rlimit(RLIMIT_AS)?.current;
    let aspace_ref = process.address_space()?;
    aspace_ref.with_mapping_owner(|mut mapping| {
        let start = request.resolve_address_with_limit(
            mapping.aspace_mut(),
            hint,
            length,
            page_size,
            address_space_limit,
        )?;

        debug!(
            "sys_mmap <= addr: {addr:#x?}, length: {length:#x?}, permissions: {:?}, flags: {:?}, \
             fd: {:?}, offset: {:?}",
            request.permissions, request.flags, request.fd, request.offset
        );

        let file_vma = match file.as_ref() {
            None => {
                // Anonymous mapping
                None
            }
            Some(file) => {
                let max_flags = if request.map_type.is_shared() {
                    shared_file_max_permissions(file)
                } else {
                    request.permissions.maximum
                };
                let invalidate = mapping.invalidate_handle();
                let req = FileMmapRequest {
                    start,
                    length,
                    offset: request.offset,
                    page_size,
                    flags: request.permissions.current,
                    max_flags,
                    file: file.clone(),
                    mm_id: mapping.aspace().mm_id(),
                    observer: mapping.observer(),
                    invalidate,
                };
                let outcome = if request.map_type.is_shared() {
                    mmap_shared_file(req)?
                } else {
                    mmap_private_file(FileMmapRequest {
                        invalidate: req.invalidate.clone(),
                        ..req
                    })?
                };
                length = outcome.vma.size();
                Some((outcome.vma, outcome.runtime, outcome.populate))
            }
        };

        if let Some((vma, runtime, populate)) = file_vma {
            mapping.aspace_mut().map_runtime_vma(
                vma.with_noreserve(request.flags.contains(MmapFlags::NORESERVE)),
                populate,
                runtime,
            )?;
        } else {
            let runtime = match request.map_type {
                MapType::Shared => VmRuntimeRef::new_anon_shared(start, length, page_size)?,
                MapType::Private => VmRuntimeRef::new_anon_private(start, page_size),
            };
            let vma = memspace::VmArea::new(
                start,
                length,
                request.permissions.current,
                request.permissions.maximum,
                runtime.backing_info(),
                0,
                None,
            )
            .with_noreserve(request.flags.contains(MmapFlags::NORESERVE));
            mapping.aspace_mut().map_runtime_vma(vma, false, runtime)?;
        }

        if request.flags.is_populate() {
            // Linux mm_populate() ignores prefault errors after VMA admission.
            // Retry or EOF leaves a valid mapping for ordinary faults to finish.
            let _ = mapping
                .aspace_mut()
                .populate_area(start, length, request.permissions.current);
        }

        Ok(start.as_usize() as _)
    })
}

fn sys_munmap_impl(addr: usize, length: usize) -> KResult<isize> {
    debug!("sys_munmap <= addr: {addr:#x}, length: {length:x}");
    let request = MunmapRequest::from_raw(addr, length)?;
    let process = current_user_process();
    let aspace_ref = process.address_space()?;
    let mut aspace = aspace_ref.lock();
    aspace.unmap(request.start, request.length)?;
    Ok(0)
}

fn sys_mprotect_impl(addr: usize, length: usize, prot: u32) -> KResult<isize> {
    // TODO: implement PROT_GROWSUP & PROT_GROWSDOWN
    let request = MprotectRequest::from_raw(addr, length, prot)?;
    debug!(
        "sys_mprotect <= addr: {addr:#x}, length: {length:x}, permissions: {:?}",
        request.permissions
    );

    let process = current_user_process();
    let aspace_ref = process.address_space()?;
    let mut aspace = aspace_ref.lock();
    aspace.protect(request.start, request.length, request.permissions.current)?;

    Ok(0)
}

bitflags::bitflags! {
    /// `MREMAP_*` flags for use with [`sys_mremap`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MremapFlags: u32 {
        const MAYMOVE = MREMAP_MAYMOVE;
        const FIXED = MREMAP_FIXED;
        const DONTUNMAP = MREMAP_DONTUNMAP;
    }
}

fn sys_mremap_impl(
    addr: usize,
    old_size: usize,
    new_size: usize,
    flags: u32,
    new_addr: usize,
) -> KResult<isize> {
    debug!(
        "sys_mremap <= addr: {addr:#x}, old_size: {old_size:x}, new_size: {new_size:x}, flags: \
         {flags:#x}, new_addr: {new_addr:#x}"
    );

    // --- 1. Parameter validation ---

    if new_size == 0 {
        return Err(KError::InvalidInput);
    }

    let mremap_flags = MremapFlags::from_raw(flags)?;
    mremap_flags.validate_args(old_size, new_size)?;

    if !addr.is_multiple_of(PageSize::Size4K as usize) {
        return Err(KError::InvalidInput);
    }
    let old_size = align_up_4k(old_size);
    let new_size = align_up_4k(new_size);

    mremap_flags.validate_fixed_target(addr, old_size, new_addr, new_size)?;

    let addr = VirtAddr::from(addr);

    // --- 2. Find the VMA ---

    let process = current_user_process();
    let address_space_limit = process.resources()?.rlimit(RLIMIT_AS)?.current;
    let aspace_ref = process.address_space()?;
    aspace_ref.with_mapping_owner(|mut mapping| {
        let mut source = mapping.aspace_mut().resolve_mremap_source(addr, old_size)?;
        let vma_end = source.end();
        let page_size = source.page_size();

        // Linux checks growth before MREMAP_FIXED removes the destination.
        MremapFlags::check_growth_limit(mapping.aspace(), old_size, new_size, address_space_limit)?;

        // --- 3. Dispatch ---

        // FIXED path: move to new_addr (handles both shrink and grow)
        if mremap_flags.is_fixed() {
            let move_size = old_size.min(new_size);
            let target_addr = VirtAddr::from(new_addr);
            if mremap_flags.keeps_source_mapping() {
                // Linux unmaps the fixed destination before charging the
                // retained source for MREMAP_DONTUNMAP, even on admission failure.
                mapping.aspace_mut().unmap(target_addr, new_size)?;
                source = mapping.aspace_mut().resolve_mremap_source(addr, old_size)?;
                check_address_space_limit(mapping.aspace(), new_size, None, address_space_limit)?;
            }
            let retained = if mremap_flags.keeps_source_mapping() {
                let runtime = VmRuntimeRef::new_anon_private(addr, page_size);
                Some((source.fresh_mapping(move_size, &runtime)?, runtime))
            } else {
                None
            };
            mapping.relocate_mapping(
                &source,
                target_addr,
                new_size,
                !mremap_flags.keeps_source_mapping(),
            )?;
            if let Some((vma, runtime)) = retained {
                mapping.aspace_mut().map_runtime_vma(vma, false, runtime)?;
            }
            return Ok(target_addr.as_usize() as _);
        }

        // DONTUNMAP path: move, leave old as fresh anonymous
        if mremap_flags.keeps_source_mapping() {
            check_address_space_limit(mapping.aspace(), new_size, None, address_space_limit)?;
            let target_addr = mapping
                .aspace_mut()
                .find_relocation_target(addr, new_size, page_size)?;

            let fresh_runtime = VmRuntimeRef::new_anon_private(addr, page_size);
            let fresh_vma = source.fresh_mapping(old_size, &fresh_runtime)?;
            mapping.relocate_mapping(&source, target_addr, new_size, false)?;
            // The old mapping's role was retired after the PTE transfer; install
            // fresh anonymous backing at the original address.
            mapping
                .aspace_mut()
                .map_runtime_vma(fresh_vma, false, fresh_runtime)?;
            return Ok(target_addr.as_usize() as _);
        }

        // No-op: same size, no FIXED, no DONTUNMAP
        if new_size == old_size {
            return Ok(addr.as_usize() as _);
        }

        // Shrink (no FIXED, no DONTUNMAP)
        if new_size < old_size {
            mapping
                .aspace_mut()
                .unmap(addr + new_size, old_size - new_size)?;
            return Ok(addr.as_usize() as _);
        }

        // --- 4. Grow (new_size > old_size, no FIXED, no DONTUNMAP) ---

        // Can only grow in place if old_size covers the entire VMA
        let can_grow_in_place = addr.as_usize() + old_size == vma_end.as_usize();

        if can_grow_in_place {
            match mapping.aspace_mut().extend_area(addr, new_size - old_size) {
                Ok(()) => return Ok(addr.as_usize() as _),
                Err(e) => debug!("in-place grow failed ({e:?}), falling back to move"),
            }
        }

        // In-place grow failed or not possible — fall back to move if MAYMOVE
        if !mremap_flags.may_move() {
            return Err(KError::NoMemory);
        }

        let target_addr = mapping
            .aspace_mut()
            .find_relocation_target(addr, new_size, page_size)?;

        mapping.relocate_mapping(&source, target_addr, new_size, false)?;

        Ok(target_addr.as_usize() as _)
    })
}

fn sys_madvise_impl(addr: usize, length: usize, advice: i32) -> KResult<isize> {
    debug!("sys_madvise <= addr: {addr:#x}, length: {length:x}, advice: {advice:#x}");

    let Some(request) = MadviseRequest::from_raw(addr, length, advice)? else {
        return Ok(0);
    };

    let process = current_user_process();
    let aspace_ref = process.address_space()?;
    let mut aspace = aspace_ref.lock();
    if !request.is_discard {
        // The performance hints have no per-VMA action, but Linux's VMA walk
        // still fails the whole request with `ENOMEM` when the range covers
        // unmapped addresses. That check is why a hint now takes the address
        // space lock and walks the VMA tree, where it used to return without
        // touching either: the cost is Linux's (`madvise_walk_vmas()` runs for
        // these advices too), and the outcome for a holey range is the same.
        aspace.require_fully_mapped(request.start, request.length)?;
        return Ok(0);
    }
    aspace.madvise_dontneed(request.start, request.length)?;
    Ok(0)
}

pub fn sys_msync(addr: usize, length: usize, flags: u32) -> KResult<isize> {
    debug!("sys_msync <= addr: {addr:#x}, length: {length:x}, flags: {flags:#x}");

    let request = MsyncRequest::from_raw(addr, length, flags)?;
    if request.is_empty() {
        return Ok(0);
    }
    let process = current_user_process();
    let aspace_ref = process.address_space()?;
    aspace_ref.msync_range(request.start, request.length, request.policy()?)?;
    Ok(0)
}

pub fn sys_mlock(addr: usize, length: usize) -> KResult<isize> {
    sys_mlock2(addr, length, 0)
}

pub fn sys_mlock2(_addr: usize, _length: usize, _flags: u32) -> KResult<isize> {
    Ok(0)
}

/// Locks all of the caller's memory. X-Kernel has no swap, so every page is
/// already resident; accept the request as a no-op (greetd and other daemons
/// call `mlockall` for hardening and abort if it fails).
///
/// The flag word is still validated: Linux's `mlockall` rejects an empty word,
/// an unknown bit, and `MCL_ONFAULT` on its own with `EINVAL`. Accepting those
/// would report success for a request Linux refuses.
pub fn sys_mlockall(flags: u32) -> KResult<isize> {
    const MCL_CURRENT: u32 = 0x1;
    const MCL_FUTURE: u32 = 0x2;
    const MCL_ONFAULT: u32 = 0x4;
    if flags == 0 || flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 || flags == MCL_ONFAULT
    {
        return Err(KError::InvalidInput);
    }
    Ok(0)
}

pub fn sys_munlockall() -> KResult<isize> {
    Ok(0)
}

unittest::path_mod_test!(tests, "../ut-tests/mmap.rs");

/// Bring-up diagnostic: `xkernel.vmatrace=<lo>-<hi>` (hex) logs every mapping
/// syscall whose range or result touches `[lo, hi)`, to find which operation
/// drops an inherited VMA in a forked child.
fn vmatrace_range() -> Option<(usize, usize)> {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static LO: AtomicUsize = AtomicUsize::new(usize::MAX);
    static HI: AtomicUsize = AtomicUsize::new(0);
    if LO.load(Ordering::Relaxed) == usize::MAX {
        let (mut lo, mut hi) = (0usize, 0usize);
        for arg in khal::firmware::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
        {
            if let Some(v) = arg.strip_prefix("xkernel.vmatrace=")
                && let Some((a, b)) = v.split_once('-')
            {
                lo = usize::from_str_radix(a.trim_start_matches("0x"), 16).unwrap_or(0);
                hi = usize::from_str_radix(b.trim_start_matches("0x"), 16).unwrap_or(0);
            }
        }
        HI.store(hi, Ordering::Relaxed);
        LO.store(lo, Ordering::Relaxed);
    }
    let (lo, hi) = (LO.load(Ordering::Relaxed), HI.load(Ordering::Relaxed));
    (hi > lo).then_some((lo, hi))
}

fn vmatrace(op: &str, addr: usize, len: usize, arg: usize, result: &KResult<isize>) {
    let Some((lo, hi)) = vmatrace_range() else {
        return;
    };
    let touches = |a: usize, l: usize| a < hi && a.saturating_add(l) > lo;
    let res_addr = match result {
        Ok(v) if *v > 0 => *v as usize,
        _ => 0,
    };
    if touches(addr, len.max(1)) || (res_addr != 0 && touches(res_addr, len.max(1))) {
        let process = current_user_process();
        warn!(
            "VMATRACE pid={} {op} addr={addr:#x} len={len:#x} arg={arg:#x} -> {result:x?}",
            process.pid()
        );
    }
}

pub fn sys_mmap(
    addr: usize,
    length: usize,
    prot: u32,
    flags: u32,
    fd: i32,
    offset: __kernel_off_t,
) -> KResult<isize> {
    let r = sys_mmap_impl(addr, length, prot, flags, fd, offset);
    vmatrace(
        "mmap",
        addr,
        length,
        ((flags as usize) << 8) | prot as usize,
        &r,
    );
    r
}

pub fn sys_munmap(addr: usize, length: usize) -> KResult<isize> {
    let r = sys_munmap_impl(addr, length);
    vmatrace("munmap", addr, length, 0, &r);
    r
}

pub fn sys_mprotect(addr: usize, length: usize, prot: u32) -> KResult<isize> {
    let r = sys_mprotect_impl(addr, length, prot);
    vmatrace("mprotect", addr, length, prot as usize, &r);
    r
}

pub fn sys_mremap(
    addr: usize,
    old_size: usize,
    new_size: usize,
    flags: u32,
    new_addr: usize,
) -> KResult<isize> {
    let r = sys_mremap_impl(addr, old_size, new_size, flags, new_addr);
    vmatrace("mremap", addr, old_size.max(new_size), new_addr, &r);
    r
}

pub fn sys_madvise(addr: usize, length: usize, advice: i32) -> KResult<isize> {
    let r = sys_madvise_impl(addr, length, advice);
    vmatrace("madvise", addr, length, advice as usize, &r);
    r
}

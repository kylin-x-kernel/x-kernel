// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! File mapping callback implementation.
use alloc::sync::Arc;

use kerrno::KResult;
use khal::paging::{MappingFlags, PageSize};
use kvfs::{MmapMapper, VfsFile};
use memaddr::{MemoryAddr, PhysAddrRange, VirtAddr};
use memfs::shmem;
use memspace::{InvalidateHandle, MmObserver, VmArea, VmInheritance, VmRuntimeRef};

use crate::{
    FileMappingMode,
    runtime::{FileRuntimeContext, FileVmaSpec, build_file_runtime, build_file_vma},
};

pub(crate) struct FileMapper {
    req: FileMmapRequest,
    mode: FileMappingMode,
    runtime: Option<VmRuntimeRef>,
    overrides: VmaOverrides,
    backing_file: Option<Arc<VfsFile>>,
}

/// VMA adjustments a device requests through the mapper, applied by
/// [`mmap_file`] when it builds the VMA. The syscall layer installs the VMA;
/// the device only records intent here.
#[derive(Default)]
struct VmaOverrides {
    flags: Option<MappingFlags>,
    max_flags: Option<MappingFlags>,
    dont_copy: bool,
    populate: bool,
}

impl FileMapper {
    fn into_runtime(self) -> KResult<VmRuntimeRef> {
        self.runtime.ok_or(kerrno::KError::NoSuchDevice)
    }

    #[cfg(unittest)]
    pub(crate) fn new_for_test(req: FileMmapRequest, mode: FileMappingMode) -> Self {
        Self {
            req,
            mode,
            runtime: None,
            overrides: VmaOverrides::default(),
            backing_file: None,
        }
    }

    #[cfg(unittest)]
    pub(crate) fn into_runtime_for_test(self) -> KResult<VmRuntimeRef> {
        self.into_runtime()
    }

    #[cfg(unittest)]
    pub(crate) fn overrides_for_test(
        &self,
    ) -> (Option<MappingFlags>, Option<MappingFlags>, bool, bool) {
        (
            self.overrides.flags,
            self.overrides.max_flags,
            self.overrides.dont_copy,
            self.overrides.populate,
        )
    }
}

pub struct FileMmapRequest {
    pub start: VirtAddr,
    pub length: usize,
    pub offset: usize,
    pub page_size: PageSize,
    pub flags: MappingFlags,
    pub max_flags: MappingFlags,
    pub file: Arc<VfsFile>,
    pub mm_id: u64,
    pub observer: MmObserver,
    pub invalidate: InvalidateHandle,
}

impl MmapMapper for FileMapper {
    fn offset(&self) -> usize {
        self.req.offset
    }

    fn map_physical(&mut self, range: PhysAddrRange) -> kvfs::VfsResult<()> {
        if range.is_empty() || range.size().align_down(self.req.page_size) < self.req.length {
            return Err(kvfs::VfsError::InvalidInput);
        }
        self.runtime = Some(VmRuntimeRef::new_linear(
            self.req.start.as_usize() as isize - range.start.as_usize() as isize,
        ));
        Ok(())
    }

    fn map_physical_owned(
        &mut self,
        range: PhysAddrRange,
        owner: Arc<dyn core::any::Any + Send + Sync>,
    ) -> kvfs::VfsResult<()> {
        if range.is_empty() || range.size().align_down(self.req.page_size) < self.req.length {
            return Err(kvfs::VfsError::InvalidInput);
        }
        self.runtime = Some(VmRuntimeRef::new_linear_owned(
            self.req.start.as_usize() as isize - range.start.as_usize() as isize,
            owner,
        ));
        Ok(())
    }

    fn map_file_backed(&mut self) -> kvfs::VfsResult<()> {
        self.runtime = Some(build_file_runtime(
            self.req.start,
            self.req.length,
            &self.req.file,
            self.req.offset,
            self.req.page_size,
            self.mode,
            FileRuntimeContext {
                mm_id: self.req.mm_id,
                observer: &self.req.observer,
                invalidate: self.req.invalidate.clone(),
            },
        )?);
        Ok(())
    }

    fn map_anonymous_shared(&mut self) -> kvfs::VfsResult<()> {
        self.runtime = Some(VmRuntimeRef::new_anon_shared(
            self.req.start,
            self.req.length,
            self.req.page_size,
        )?);
        Ok(())
    }

    fn start(&self) -> memaddr::VirtAddr {
        self.req.start
    }

    fn length(&self) -> usize {
        self.req.length
    }

    fn map_binder_arena(&mut self) -> kvfs::VfsResult<()> {
        // Linux binder's per-process receive-arena cap (BINDER_VM_SIZE).
        const BINDER_ARENA_MAX: usize = 4 << 20;
        let size = self.req.length;
        if size == 0 || !size.is_multiple_of(self.req.page_size as usize) || size > BINDER_ARENA_MAX
        {
            return Err(kvfs::VfsError::InvalidInput);
        }
        self.runtime = Some(VmRuntimeRef::new_anon_shared(
            self.req.start,
            size,
            self.req.page_size,
        )?);
        // User read-only, and mprotect cannot raise it; fork excludes the arena;
        // populate so the kernel's one-copy writes find present pages.
        let ro = MappingFlags::USER | MappingFlags::READ;
        self.overrides.flags = Some(ro);
        self.overrides.max_flags = Some(ro);
        self.overrides.dont_copy = true;
        self.overrides.populate = true;
        Ok(())
    }

    fn map_backing_file(&mut self, file: Arc<VfsFile>, max_prot_bits: u32) -> kvfs::VfsResult<()> {
        self.runtime = Some(build_file_runtime(
            self.req.start,
            self.req.length,
            &file,
            self.req.offset,
            self.req.page_size,
            self.mode,
            FileRuntimeContext {
                mm_id: self.req.mm_id,
                observer: &self.req.observer,
                invalidate: self.req.invalidate.clone(),
            },
        )?);
        // The VMA metadata must reference the backing file, not the device fd.
        self.backing_file = Some(file);
        // ashmem's prot_mask narrows both current and maximum protection.
        let cap = prot_to_mapping_flags(max_prot_bits);
        self.overrides.flags = Some(self.req.flags & cap);
        self.overrides.max_flags = Some(self.req.max_flags & cap);
        Ok(())
    }
}

/// Converts a Linux `PROT_*` mask to mapping flags. `USER` is always present;
/// the mask only governs read/write/execute.
fn prot_to_mapping_flags(prot: u32) -> MappingFlags {
    let mut flags = MappingFlags::USER;
    if prot & 0x1 != 0 {
        flags |= MappingFlags::READ;
    }
    if prot & 0x2 != 0 {
        flags |= MappingFlags::WRITE;
    }
    if prot & 0x4 != 0 {
        flags |= MappingFlags::EXECUTE;
    }
    flags
}

/// Result of resolving a file-backed mmap request.
///
/// `populate` tells the syscall layer to fault the pages in at install time
/// (Binder's one-copy arena needs present pages before the kernel writes).
pub struct FileMmapOutcome {
    /// VMA metadata the syscall layer installs.
    pub vma: VmArea,
    /// Runtime backing ops for the VMA.
    pub runtime: VmRuntimeRef,
    /// Whether to populate the mapping at install time.
    pub populate: bool,
}

/// Resolves a file-backed `mmap` request into VMA metadata and runtime ops.
///
/// This keeps the VFS callback-driven `MmapMapper` object inside
/// `filemap` so syscall code only expresses Linux-facing policy:
/// shared/private mode, offset, and target address range.
fn mmap_file(req: FileMmapRequest, mode: FileMappingMode) -> KResult<FileMmapOutcome> {
    let mut mapper = FileMapper {
        req,
        mode,
        runtime: None,
        overrides: VmaOverrides::default(),
        backing_file: None,
    };
    mapper.req.file.clone().mmap(&mut mapper)?;
    let length = mapper.req.length;
    let start = mapper.req.start;
    let page_size = mapper.req.page_size;
    let flags = mapper.overrides.flags.unwrap_or(mapper.req.flags);
    let max_flags = mapper.overrides.max_flags.unwrap_or(mapper.req.max_flags);
    let offset = mapper.req.offset as u64;
    // ashmem swaps the backing file; the VMA metadata follows it.
    let meta_file = mapper.backing_file.as_ref().unwrap_or(&mapper.req.file);
    let inode = meta_file.inode().inode();
    let path = meta_file
        .path()
        .absolute_path()
        .ok()
        .map(|it| it.as_str().into());
    let dont_copy = mapper.overrides.dont_copy;
    let populate = mapper.overrides.populate;
    let runtime = mapper.into_runtime()?;
    let mut vma = build_file_vma(
        FileVmaSpec {
            start,
            len: length,
            page_size,
            flags,
            max_flags,
            offset,
            inode,
            path,
        },
        runtime.backing_info(),
    );
    if dont_copy {
        vma = vma.with_inheritance(VmInheritance::DontCopy);
    }
    Ok(FileMmapOutcome {
        vma,
        runtime,
        populate,
    })
}

/// Resolves a Linux `MAP_SHARED`-style file-backed mapping request.
pub fn mmap_shared_file(req: FileMmapRequest) -> KResult<FileMmapOutcome> {
    if req.flags.contains(MappingFlags::WRITE) {
        req.file.check_shared_writable_mapping()?;
        shmem::check_shared_writable_mapping_allowed(req.file.path())?;
    }
    mmap_file(req, FileMappingMode::Shared)
}

/// Resolves a Linux `MAP_PRIVATE`-style file-backed mapping request.
pub fn mmap_private_file(req: FileMmapRequest) -> KResult<FileMmapOutcome> {
    mmap_file(req, FileMappingMode::Private)
}

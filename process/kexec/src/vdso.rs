// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! vDSO provision for exec.
//!
//! Linux maps a small shared object (the vDSO) into every process and publishes
//! its ELF header address as `AT_SYSINFO_EHDR`. bionic/glibc resolve
//! `clock_gettime`, `gettimeofday`, `time` (and `getcpu`) from it. When no vDSO
//! is present the entry is omitted and libc falls back to syscalls, which is
//! always correct.
//!
//! # Built-in image
//!
//! [`crate::vdso_image`] builds a minimal per-architecture `ET_DYN` image whose
//! symbols issue the corresponding syscall. For architectures with a built-in
//! image ([`has_builtin`]), exec maps it at the fixed address [`builtin_vaddr`]
//! via [`map_builtin`] and publishes `AT_SYSINFO_EHDR = builtin_vaddr()`. The
//! address is fixed so the auxiliary vector (finalized before installation) and
//! the mapping agree. Mapping is required, like the signal trampoline: a failure
//! aborts exec rather than publishing an `AT_SYSINFO_EHDR` that points nowhere.
//!
//! # Extension hook
//!
//! [`VdsoProvider`] / [`install_vdso_provider`] / [`map_vdso`] remain as a
//! best-effort hook for an external provider (for example a future shared-clock
//! vDSO). They are not on the built-in exec path.

use alloc::sync::Arc;

use kerrno::KResult;
use khal::paging::{MappingFlags, PageSize};
use ksync::{Mutex, static_lock};
use memaddr::{PAGE_SIZE_4K, VirtAddr};
use memspace::{MmSpace, VmArea, VmRuntimeRef};

use crate::vdso_image;

/// Whether this build architecture has a built-in vDSO image.
pub(crate) const fn has_builtin() -> bool {
    vdso_image::has_builtin()
}

/// The fixed user VA of the built-in vDSO ELF header (`AT_SYSINFO_EHDR`).
pub(crate) const fn builtin_vaddr() -> usize {
    vdso_image::VDSO_VADDR
}

/// Maps the built-in vDSO image read/execute at [`builtin_vaddr`] and fills it.
///
/// The VMA is a shared anonymous mapping inherited across `fork` (the child keeps
/// the same `AT_SYSINFO_EHDR`), user read/execute only — `max_flags` denies write
/// so `mprotect` cannot make the code writable. Pages are populated and the image
/// bytes written through the physical pages, exactly like the Binder arena.
///
/// # Errors
///
/// Propagates address-space mapping/population/write failures; exec treats this
/// as fatal (it has already published `AT_SYSINFO_EHDR` for this address).
pub(crate) fn map_builtin(uspace: &mut MmSpace) -> KResult<()> {
    let image = vdso_image::image();
    let start = VirtAddr::from(vdso_image::VDSO_VADDR);
    let size = image.len().next_multiple_of(PAGE_SIZE_4K);
    let runtime = VmRuntimeRef::new_anon_shared(start, size, PageSize::Size4K)?;
    let flags = MappingFlags::USER | MappingFlags::READ | MappingFlags::EXECUTE;
    // Default inheritance (Copy): fork keeps the shared vDSO, matching its auxv.
    let vma = VmArea::new(start, size, flags, flags, runtime.backing_info(), 0, None);
    uspace.map_runtime_vma(vma, true, runtime)?;
    uspace.write(start, &image)
}

/// Supplies and maps an architecture-specific vDSO image (extension hook).
pub trait VdsoProvider: Send + Sync {
    /// Maps the vDSO into `uspace` and returns the mapped ELF-header address.
    ///
    /// # Errors
    ///
    /// Propagates address-space mapping failures; the caller then omits
    /// `AT_SYSINFO_EHDR` rather than failing the whole exec.
    fn map(&self, uspace: &mut MmSpace) -> KResult<usize>;
}

static_lock! {
    /// An optional external vDSO provider; `None` uses the built-in image path.
    static VDSO_PROVIDER: Mutex<Option<Arc<dyn VdsoProvider>>> = Mutex::new(None);
}

/// Installs an external vDSO provider (best-effort hook, see module docs).
pub fn install_vdso_provider(provider: Arc<dyn VdsoProvider>) {
    *VDSO_PROVIDER.lock() = Some(provider);
}

/// Best-effort vDSO mapping for callers that tolerate absence: uses the installed
/// external provider, else the built-in image. Returns `Ok(None)` when there is
/// no image for the architecture or mapping fails; the caller then omits
/// `AT_SYSINFO_EHDR`. The built-in exec path uses [`map_builtin`] instead so the
/// published address and the mapping cannot disagree.
pub fn map_vdso(uspace: &mut MmSpace) -> KResult<Option<usize>> {
    let provider = VDSO_PROVIDER.lock().clone();
    if let Some(provider) = provider {
        return match provider.map(uspace) {
            Ok(ehdr) => Ok(Some(ehdr)),
            Err(error) => {
                warn!("vDSO provider mapping failed; omitting AT_SYSINFO_EHDR: {error:?}");
                Ok(None)
            }
        };
    }
    if !has_builtin() {
        return Ok(None);
    }
    match map_builtin(uspace) {
        Ok(()) => Ok(Some(builtin_vaddr())),
        Err(error) => {
            warn!("vDSO mapping failed; omitting AT_SYSINFO_EHDR: {error:?}");
            Ok(None)
        }
    }
}

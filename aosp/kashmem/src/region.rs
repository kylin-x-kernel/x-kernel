// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Per-open ashmem region state.
//!
//! Each open of `/dev/ashmem` creates one [`AshmemRegion`], stored as the open
//! file's private data. The descriptor travels over Binder, so every process
//! that receives it shares the same open file description and therefore the
//! same region and the same memfd backing pages.
//!
//! The name/size/protection transitions are pure and unit-tested; creating the
//! memfd backing needs sleepable task context and VFS access.

use alloc::{
    string::{String, ToString},
    sync::Arc,
};
use core::sync::atomic::{AtomicU64, Ordering};

use ksync::Mutex;
use kvfs::{VfsError, VfsFile, VfsResult};

use crate::uapi::{NAME_LEN, PROT_ALL};

/// Stable per-region identifiers, handed out in creation order. Zero is
/// reserved so an id is never mistaken for "unset".
static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// The mutable state of one ashmem region.
struct State {
    name: String,
    size: u64,
    prot_mask: u32,
    /// The memfd backing, created on first map. Once present, name and size
    /// are fixed, as Linux fixes them once the region is mapped.
    backing: Option<Arc<VfsFile>>,
}

/// One ashmem shared-memory region, owned by an open file description.
pub struct AshmemRegion {
    st: Mutex<State>,
    file_id: u64,
}

impl AshmemRegion {
    /// Creates an unnamed, zero-sized region with the full protection mask.
    pub fn new() -> Self {
        Self {
            st: Mutex::new(State {
                name: String::new(),
                size: 0,
                prot_mask: PROT_ALL,
                backing: None,
            }),
            file_id: NEXT_FILE_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// The stable identifier reported by `ASHMEM_GET_FILE_ID`.
    pub fn file_id(&self) -> u64 {
        self.file_id
    }

    /// Whether the memfd backing has been created (name/size are then fixed).
    pub fn is_mapped(&self) -> bool {
        self.st.lock().backing.is_some()
    }

    /// Sets the region name. Refused once the backing exists.
    pub fn set_name(&self, name: &str) -> VfsResult<()> {
        let mut st = self.st.lock();
        if st.backing.is_some() {
            return Err(VfsError::InvalidInput);
        }
        // Linux truncates the name to NAME_LEN - 1 bytes plus a NUL.
        let end = name.len().min(NAME_LEN - 1);
        st.name = name[..end].to_string();
        Ok(())
    }

    /// The region name, or `dev/ashmem` when unnamed, as Linux reports it.
    pub fn name(&self) -> String {
        let st = self.st.lock();
        if st.name.is_empty() {
            "dev/ashmem".to_string()
        } else {
            st.name.clone()
        }
    }

    /// Sets the region size in bytes. Refused once the backing exists.
    pub fn set_size(&self, size: u64) -> VfsResult<()> {
        let mut st = self.st.lock();
        if st.backing.is_some() {
            return Err(VfsError::InvalidInput);
        }
        st.size = size;
        Ok(())
    }

    /// The region size in bytes.
    pub fn size(&self) -> u64 {
        self.st.lock().size
    }

    /// Narrows the protection mask. Bits may only be removed, never added.
    pub fn set_prot_mask(&self, want: u32) -> VfsResult<()> {
        let mut st = self.st.lock();
        if want & !st.prot_mask != 0 {
            return Err(VfsError::InvalidInput);
        }
        st.prot_mask = want;
        Ok(())
    }

    /// The current protection mask.
    pub fn prot_mask(&self) -> u32 {
        self.st.lock().prot_mask
    }

    /// Creates the memfd backing if absent, fixing the region's size.
    ///
    /// Requires sleepable task context with IRQs/preemption enabled and no
    /// spinlocks held (VFS create + truncate). The backing is a kernel-held
    /// memfd file; it is not installed in any process descriptor table.
    pub fn ensure_backing(&self, cred: Arc<kcred::Cred>) -> VfsResult<()> {
        let mut st = self.st.lock();
        if st.backing.is_some() {
            return Ok(());
        }
        if st.size == 0 {
            return Err(VfsError::InvalidInput);
        }
        let label = if st.name.is_empty() {
            "ashmem".to_string()
        } else {
            st.name.clone()
        };
        let obj = memfs::shmem::create_memfd_file(&label, false, cred.clone())?;
        let file = obj.into_file(cred)?;
        file.truncate(st.size)?;
        st.backing = Some(file);
        Ok(())
    }

    /// The memfd backing, if created.
    pub fn backing(&self) -> Option<Arc<VfsFile>> {
        self.st.lock().backing.clone()
    }
}

impl Default for AshmemRegion {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(tests, "../ut-tests/region.rs");

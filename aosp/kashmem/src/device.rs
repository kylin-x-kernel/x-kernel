// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/ashmem` character-device adapter.
//!
//! devfs owns the node; this adapter owns the per-open [`AshmemRegion`] and the
//! ioctl surface. The region is stored as the open file's private data, so a
//! descriptor passed over Binder carries the same region (and the same memfd
//! backing) to the receiver.
//!
//! # Execution context
//!
//! `open`/`ioctl`/`mmap` are entered from the syscall path (sleepable task
//! context). `ioctl` reads/writes user pointers; `mmap` may create the memfd
//! backing. IRQ/softirq context must not reach them.
//!
//! # Mapping
//!
//! Mapping the region through the ashmem descriptor uses
//! `MmapMapper::map_backing_file`: the VFS builds the runtime against the
//! region's memfd backing (not the device inode) and narrows protection to the
//! region's `prot_mask`, matching Linux's `vma->vm_file` swap.

use alloc::{string::String, sync::Arc};

use kvfs::{DeviceFileOps, MmapMapper, VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult};
use log::debug;
use posix_types::UserPtr;

use crate::{
    region::AshmemRegion,
    uapi::{
        ASHMEM_GET_FILE_ID, ASHMEM_GET_NAME, ASHMEM_GET_PIN_STATUS, ASHMEM_GET_PROT_MASK,
        ASHMEM_GET_SIZE, ASHMEM_IS_PINNED, ASHMEM_PIN, ASHMEM_PURGE_ALL_CACHES, ASHMEM_SET_NAME,
        ASHMEM_SET_PROT_MASK, ASHMEM_SET_SIZE, ASHMEM_UNPIN, NAME_LEN,
    },
};

/// The `/dev/ashmem` device. One instance serves every open; each open gets its
/// own region.
pub struct AshmemDevice;

impl AshmemDevice {
    /// Creates the device adapter.
    pub fn new() -> Self {
        Self
    }
}

impl Default for AshmemDevice {
    fn default() -> Self {
        Self::new()
    }
}

fn region(file: &VfsFile) -> VfsResult<Arc<AshmemRegion>> {
    file.private_data_get::<AshmemRegion>()
        .ok_or(VfsError::NoSuchDevice)
}

impl DeviceFileOps for AshmemDevice {
    fn open(&self, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        file.set_private_data(Arc::new(AshmemRegion::new()));
        Ok(())
    }

    fn ioctl(&self, file: &VfsFile, _cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        let region = region(file)?;
        match cmd {
            ASHMEM_SET_NAME => {
                let raw = UserPtr::<[u8; NAME_LEN]>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                let end = raw.iter().position(|&b| b == 0).unwrap_or(NAME_LEN - 1);
                let name = String::from_utf8_lossy(&raw[..end]);
                region.set_name(&name)?;
                Ok(0)
            }
            ASHMEM_GET_NAME => {
                let name = region.name();
                let mut raw = [0u8; NAME_LEN];
                let bytes = name.as_bytes();
                let n = bytes.len().min(NAME_LEN - 1);
                raw[..n].copy_from_slice(&bytes[..n]);
                UserPtr::<[u8; NAME_LEN]>::from(arg)
                    .write_vm(raw)
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            // The size argument is the value itself, not a user pointer.
            ASHMEM_SET_SIZE => {
                region.set_size(arg as u64)?;
                Ok(0)
            }
            ASHMEM_GET_SIZE => Ok(region.size() as usize),
            ASHMEM_SET_PROT_MASK => {
                region.set_prot_mask(arg as u32)?;
                Ok(0)
            }
            ASHMEM_GET_PROT_MASK => Ok(region.prot_mask() as usize),
            // Nothing is ever purged: unpinned ranges keep their contents, as
            // in zeroemu. PIN/UNPIN are accepted no-ops.
            ASHMEM_PIN | ASHMEM_UNPIN => Ok(0),
            ASHMEM_GET_PIN_STATUS => Ok(ASHMEM_IS_PINNED),
            ASHMEM_PURGE_ALL_CACHES => Ok(0),
            ASHMEM_GET_FILE_ID => {
                UserPtr::<u64>::from(arg)
                    .write_vm(region.file_id())
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            _ => {
                debug!("ashmem: unsupported ioctl {cmd:#010x}");
                Err(VfsError::NotATty)
            }
        }
    }

    fn mmap(&self, file: &VfsFile, mapper: &mut dyn MmapMapper) -> VfsResult<()> {
        let region = region(file)?;
        // Creating the backing fixes the region's name/size, matching Linux's
        // "fixed once mapped" rule.
        region.ensure_backing(kprocess::current_cred())?;
        let backing = region.backing().ok_or(VfsError::NoSuchDevice)?;
        // Map the memfd backing through this device fd, narrowing protection
        // to the region's prot_mask (Linux ashmem swaps vma->vm_file).
        mapper.map_backing_file(backing, region.prot_mask())
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/ion` legacy shim onto the dma-heap allocator.
//!
//! Android's legacy ION allocator names each buffer with a per-open handle.
//! This shim maps these operations onto the dma-buf heap:
//!
//! * `ALLOC` allocates from the `system` dma-heap and stores the buffer under a
//!   fresh handle;
//! * `MAP`/`SHARE` export a handle as a dma-buf descriptor;
//! * `IMPORT` imports a dma-buf descriptor as a handle;
//! * `FREE` releases a handle.
//!
//! The handle table is per open file description (private data), so a handle is
//! only valid on the descriptor that allocated it, matching ION. The heap mask
//! and flags are accepted but ignored: this kernel has one system heap.
//!
//! # Execution context
//!
//! `open`/`ioctl` are entered from the syscall path (sleepable task context);
//! `ALLOC` may sleep in the DMA allocator and `MAP`/`IMPORT` touch the calling
//! process's descriptor table. IRQ/softirq context must not reach them.

use alloc::sync::Arc;

use dmabuf::{SharedDmaBuf, heap, new_file_with_mode};
use kvfs::{DeviceFileOps, OpenFlags, VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult};
use log::debug;
use posix_types::UserPtr;

use crate::{
    handle::HandleTable,
    uapi::{
        ION_IOC_ALLOC, ION_IOC_FREE, ION_IOC_IMPORT, ION_IOC_MAP, ION_IOC_SHARE, IonAllocationData,
        IonFdData, IonHandleData,
    },
};

/// Per-open ION state: the handle table naming this descriptor's buffers.
struct IonOpen {
    table: ksync::Mutex<HandleTable<SharedDmaBuf>>,
}

/// The `/dev/ion` shim device. One instance serves every open; each open gets
/// its own handle table.
pub struct IonDevice;

impl IonDevice {
    /// Creates the shim device.
    pub fn new() -> Self {
        Self
    }
}

impl Default for IonDevice {
    fn default() -> Self {
        Self::new()
    }
}

fn open_state(file: &VfsFile) -> VfsResult<Arc<IonOpen>> {
    file.private_data_get::<IonOpen>()
        .ok_or(VfsError::NoSuchDevice)
}

/// Exports `buf` as a dma-buf descriptor installed in the calling process.
fn export_fd(buf: SharedDmaBuf) -> VfsResult<u32> {
    let flags = OpenFlags::READ_WRITE | OpenFlags::CLOSE_ON_EXEC;
    let file = new_file_with_mode(buf, kprocess::current_cred(), flags)?;
    let fd = kprocess::current_files().add_file(file, true)?;
    Ok(fd as u32)
}

impl DeviceFileOps for IonDevice {
    fn open(&self, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        file.set_private_data(Arc::new(IonOpen {
            table: ksync::Mutex::new(HandleTable::new()),
        }));
        Ok(())
    }

    fn ioctl(&self, file: &VfsFile, _cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        let state = open_state(file)?;
        match cmd {
            ION_IOC_ALLOC => {
                let ptr = UserPtr::<IonAllocationData>::from(arg);
                let mut req = ptr.read_vm().map_err(|_| VfsError::BadAddress)?;
                if req.unused != 0 {
                    return Err(VfsError::InvalidInput);
                }
                let len = usize::try_from(req.len).map_err(|_| VfsError::InvalidInput)?;
                // One system heap: the heap mask and flags do not select a
                // different allocator here.
                let buf: SharedDmaBuf = heap::alloc("system", len)?;
                let handle = state.table.lock().insert(buf);
                req.handle = handle;
                ptr.write_vm(req).map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            ION_IOC_FREE => {
                let req = UserPtr::<IonHandleData>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                state
                    .table
                    .lock()
                    .remove(req.handle)
                    .ok_or(VfsError::InvalidInput)?;
                Ok(0)
            }
            ION_IOC_MAP | ION_IOC_SHARE => {
                let ptr = UserPtr::<IonFdData>::from(arg);
                let mut req = ptr.read_vm().map_err(|_| VfsError::BadAddress)?;
                let buf = state
                    .table
                    .lock()
                    .get(req.handle)
                    .ok_or(VfsError::InvalidInput)?;
                req.fd = export_fd(buf)?;
                ptr.write_vm(req).map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            ION_IOC_IMPORT => {
                let ptr = UserPtr::<IonFdData>::from(arg);
                let mut req = ptr.read_vm().map_err(|_| VfsError::BadAddress)?;
                let file = kprocess::current_files()
                    .get_file(req.fd as i32)
                    .map_err(|_| VfsError::InvalidInput)?;
                let buf = dmabuf::lookup(&file).ok_or(VfsError::InvalidInput)?;
                req.handle = state.table.lock().insert(buf);
                ptr.write_vm(req).map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            _ => {
                debug!("ion: unsupported ioctl {cmd:#010x}");
                Err(VfsError::NotATty)
            }
        }
    }
}

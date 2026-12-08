// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Goldfish / ranchu and legacy ION userspace ABI.
//!
//! The command numbers and structure layouts mirror Linux's
//! `include/uapi/linux/ion.h` and the Android goldfish headers. `_IOC` folds the
//! argument size into the request code, so a drifted field is a *different
//! command* rather than a misaligned argument; the compile-time size assertions
//! below keep that property.
//!
//! These are bring-up stubs: the pipe and sync nodes exist so `ueventd` creates
//! them and HALs can open them, but there is no host pipe/sync backend yet, so
//! their transport ioctls answer `ENODEV`. ION is a real shim onto the dma-heap
//! allocator.

use bytemuck::AnyBitPattern;
use posix_types::{UserRead, UserWrite};

// ---------------------------------------------------------------------------
// Request encoding (as `asm-generic/ioctl.h` `_IOC` computes it)
// ---------------------------------------------------------------------------

const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u8, size: u16) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

const fn iowr<T>(ty: u8, nr: u8) -> u32 {
    ioc(
        IOC_READ | IOC_WRITE,
        ty,
        nr,
        core::mem::size_of::<T>() as u16,
    )
}

// ---------------------------------------------------------------------------
// Device numbers (misc major 10)
// ---------------------------------------------------------------------------

/// Misc major shared by the goldfish/ION character nodes.
pub const MISC_MAJOR: u32 = 10;
/// `/dev/goldfish_pipe` minor (Linux `GOLDFISH_PIPE_MINOR`).
pub const GOLDFISH_PIPE_MINOR: u32 = 58;
/// `/dev/goldfish_sync` minor (Linux `GOLDFISH_SYNC_MINOR`).
pub const GOLDFISH_SYNC_MINOR: u32 = 59;
/// `/dev/ion` minor (Linux `ION_MINOR`).
pub const ION_MINOR: u32 = 60;
/// `/dev/qemu_trace` minor (dynamic in Linux; fixed here for the stub).
pub const QEMU_TRACE_MINOR: u32 = 62;

// ---------------------------------------------------------------------------
// goldfish_pipe
// ---------------------------------------------------------------------------

/// `GOLDFISH_PIPE_IOCTL_CONNECT`: open a pipe to a host service. The stub has no
/// host backend, so this (and every other pipe ioctl) answers `ENODEV`.
pub const GOLDFISH_PIPE_IOCTL_CONNECT: u32 = ioc(IOC_READ | IOC_WRITE, b'G', 0x01, 8);

// ---------------------------------------------------------------------------
// goldfish_sync / swsync (command type 'S')
// ---------------------------------------------------------------------------

/// `SYNC_IOC_MERGE`: merge two sync files into a new fence.
pub const SYNC_IOC_MERGE: u32 = ioc(IOC_READ | IOC_WRITE, b'S', 0x02, 12);
/// `SYNC_IOC_FILE_INFO`: describe the fences behind a sync file.
pub const SYNC_IOC_FILE_INFO: u32 = ioc(IOC_READ | IOC_WRITE, b'S', 0x03, 8);
/// `SYNC_IOC_CREATE_FENCE`: create a software fence (swsync).
pub const SYNC_IOC_CREATE_FENCE: u32 = ioc(IOC_READ | IOC_WRITE, b'S', 0x04, 8);

// ---------------------------------------------------------------------------
// ION (command type 'I', modern ABI with a 64-bit length)
// ---------------------------------------------------------------------------

/// `struct ion_allocation_data` — the argument of [`ION_IOC_ALLOC`].
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, AnyBitPattern, UserRead, UserWrite)]
pub struct IonAllocationData {
    /// Requested size in bytes.
    pub len: u64,
    /// Heap id mask selecting the allocator (ignored: one system heap here).
    pub heap_id_mask: u32,
    /// Allocation flags (ignored by the shim).
    pub flags: u32,
    /// Output: the handle naming the allocated buffer.
    pub handle: u32,
    /// Reserved, must be zero.
    pub unused: u32,
}

/// `struct ion_fd_data` — the argument of MAP/SHARE/IMPORT.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, AnyBitPattern, UserRead, UserWrite)]
pub struct IonFdData {
    /// The handle naming the buffer.
    pub handle: u32,
    /// The dma-buf descriptor (output for MAP/SHARE, input for IMPORT).
    pub fd: u32,
}

/// `struct ion_handle_data` — the argument of FREE.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, AnyBitPattern, UserRead, UserWrite)]
pub struct IonHandleData {
    /// The handle to release.
    pub handle: u32,
}

/// `ION_IOC_ALLOC`: allocate a buffer, returning a handle.
pub const ION_IOC_ALLOC: u32 = iowr::<IonAllocationData>(b'I', 0);
/// `ION_IOC_FREE`: release a handle.
pub const ION_IOC_FREE: u32 = iowr::<IonHandleData>(b'I', 1);
/// `ION_IOC_MAP`: export a handle as a dma-buf descriptor.
pub const ION_IOC_MAP: u32 = iowr::<IonFdData>(b'I', 2);
/// `ION_IOC_SHARE`: export a handle as a dma-buf descriptor (alias of MAP).
pub const ION_IOC_SHARE: u32 = iowr::<IonFdData>(b'I', 4);
/// `ION_IOC_IMPORT`: import a dma-buf descriptor as a handle.
pub const ION_IOC_IMPORT: u32 = iowr::<IonFdData>(b'I', 5);

// Compile-time ABI pins: a field reorder or width change must update these
// deliberately rather than silently break userspace.
const _: () = assert!(core::mem::size_of::<IonAllocationData>() == 24);
const _: () = assert!(core::mem::size_of::<IonFdData>() == 8);
const _: () = assert!(core::mem::size_of::<IonHandleData>() == 4);

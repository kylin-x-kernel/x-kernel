// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! ashmem UAPI: ioctl numbers and limits (`include/uapi/linux/android/ashmem.h`).
//!
//! Values mirror the Linux UAPI and zeroemu's Apache-2.0 `src/kernel/ashmem.rs`.
//! The ioctl numbers are 32-bit (`DeviceFileOps::ioctl` takes `cmd: u32`).

/// Misc major for `/dev/ashmem`.
pub const ASHMEM_MAJOR: u32 = 10;
/// Misc minor for `/dev/ashmem` (Linux `ASHMEM_MINOR`).
pub const ASHMEM_MINOR: u32 = 61;

/// Maximum region name length in bytes, including the NUL terminator.
pub const NAME_LEN: usize = 256;
/// `PROT_READ | PROT_WRITE | PROT_EXEC`: the initial protection mask.
pub const PROT_ALL: u32 = 7;

/// `ASHMEM_SET_NAME`: set the region name (argument is a user pointer).
pub const ASHMEM_SET_NAME: u32 = 0x4100_7701;
/// `ASHMEM_GET_NAME`: read the region name (argument is a user pointer).
pub const ASHMEM_GET_NAME: u32 = 0x8100_7702;
/// `ASHMEM_SET_SIZE`: set the region size (argument is the size itself).
pub const ASHMEM_SET_SIZE: u32 = 0x4008_7703;
/// `ASHMEM_GET_SIZE`: return the region size.
pub const ASHMEM_GET_SIZE: u32 = 0x7704;
/// `ASHMEM_SET_PROT_MASK`: narrow the protection mask (argument is the mask).
pub const ASHMEM_SET_PROT_MASK: u32 = 0x4008_7705;
/// `ASHMEM_GET_PROT_MASK`: return the protection mask.
pub const ASHMEM_GET_PROT_MASK: u32 = 0x7706;
/// `ASHMEM_PIN`: pin a range (argument is a user `struct ashmem_pin`).
pub const ASHMEM_PIN: u32 = 0x4008_7707;
/// `ASHMEM_UNPIN`: unpin a range (argument is a user `struct ashmem_pin`).
pub const ASHMEM_UNPIN: u32 = 0x4008_7708;
/// `ASHMEM_GET_PIN_STATUS`: report whether the region is pinned.
pub const ASHMEM_GET_PIN_STATUS: u32 = 0x7709;
/// `ASHMEM_PURGE_ALL_CACHES`: purge all unpinned caches.
pub const ASHMEM_PURGE_ALL_CACHES: u32 = 0x770a;
/// `ASHMEM_GET_FILE_ID`: read a stable identifier for the region.
pub const ASHMEM_GET_FILE_ID: u32 = 0x8008_770b;

/// `ASHMEM_IS_PINNED`: the value `GET_PIN_STATUS` reports for a pinned region.
pub const ASHMEM_IS_PINNED: usize = 1;
/// `ASHMEM_IS_UNPINNED`.
pub const ASHMEM_IS_UNPINNED: usize = 0;

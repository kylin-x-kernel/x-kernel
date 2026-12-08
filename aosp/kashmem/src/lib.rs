// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android ashmem shared-memory shim (`/dev/ashmem`).
//!
//! # Status
//!
//! The ioctl surface is implemented: each open creates a named, sized region
//! backed by a memfd, with a protection mask that can only be narrowed. The
//! descriptor travels over Binder, so receivers share the same region and
//! backing pages. Mapping the region through the ashmem descriptor itself
//! needs a VFS device-backing mmap hook that is not yet available; `mmap`
//! creates the backing and returns `Unsupported` (see `WIRING.md`).
//!
//! # Ownership boundary
//!
//! `kashmem` owns the per-open region state and the ioctl surface. It consumes
//! `memfs::shmem` for the memfd backing, `kvfs` for the device node and private
//! data, and `kprocess`/`kcred` for the calling credential. It does not own
//! process, fd or address-space state.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/ashmem.rs`
//! (Apache-2.0, commit `752b8ca9e812dd38c002967b672125c1bdfa77f3`). The upstream
//! Linux ashmem driver is GPL-2.0-only and is used only as a behavioral
//! reference, not copied.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_AOSP_ASHMEM` → `kfeat/aosp_ashmem`, which also
//! enables the devfs `aosp-ashmem` node. Default off.

#![no_std]

extern crate alloc;

pub mod device;
pub mod region;
pub mod uapi;

pub use device::AshmemDevice;
pub use region::AshmemRegion;

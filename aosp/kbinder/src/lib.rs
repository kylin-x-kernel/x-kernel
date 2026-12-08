// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android Binder IPC driver for X-Kernel.
//!
//! # Status
//!
//! This crate owns the Linux Binder UAPI (ioctl numbers, BC_/BR_ command codes,
//! object types and wire structures), the provider-agnostic core state machine,
//! the character-device adapter (`open`/`release`/`ioctl`/`mmap`/`poll`), and the
//! binderfs projection (`binderfs`, filesystem type `binder`) that Android init
//! mounts at `/dev/binderfs`. See `docs/design.md` for the architecture and
//! `vendor/aosp-rs/BINDER-SPIKE.md` / `WIRING.md` for the task breakdown and
//! provider integration status.
//!
//! # Ownership boundary
//!
//! `kbinder` will own Binder nodes, refs, transactions, per-process buffer
//! arenas and the looper protocol. It must not become a catch-all for process,
//! fd or address-space ownership: it consumes the validated boundaries of
//! `kprocess`, `kfd`, `memspace`, `kuaccess`, `ktask` and `kvfs`.
//!
//! # Reference
//!
//! Primary reference: [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/binder.rs` (Apache-2.0). The upstream Linux Rust Binder
//! (`drivers/android`) is GPL-2.0-only and must not be copied into a
//! distributed Apache-2.0 image; use it only as a behavioral reference.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_AOSP_BINDER`, which maps to the `kfeat/aosp_binder`
//! Cargo feature. Default off.

#![no_std]

extern crate alloc;

pub mod binderfs;
pub mod core;
pub mod device;
pub mod uapi;

pub use device::BinderDevice;

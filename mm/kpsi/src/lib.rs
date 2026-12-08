// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Pressure Stall Information (PSI) for X-Kernel.
//!
//! PSI reports how much time tasks spend stalled on a resource, so userspace
//! (Android's `lmkd`, `system_server`) can react to memory/CPU/I/O pressure
//! before the kernel is forced to OOM-kill. This crate owns:
//!
//! - [`account`]: per-resource `some`/`full` stall-time totals, Linux-style
//!   10s/60s/300s fixed-point averaging, and the `/proc/pressure/*` text.
//! - [`trigger`]: pollable stall triggers registered by writing
//!   `some <threshold_us> <window_us>` to a pressure file.
//! - [`memcg`]: per-cgroup memory pressure (the cgroup-v2 `memory.pressure`
//!   data plane), attributed from the fault-path direct-reclaim throttle.
//! - [`reclaim`]: watermark math and a kswapd-like reclaim check built on a
//!   provider trait.
//! - [`heap_reclaim`]: byte-heap pressure pass that drives the VFS dentry/inode
//!   cache shrinker when `kalloc` runs low, independent of page watermarks.
//! - [`provider`]: that trait implemented over `kalloc` and `pagecache`.
//! - [`hooks`]: registration of the scheduler stall sink and the periodic
//!   sampling/reclaim worker.
//!
//! # Ownership boundary
//!
//! `kpsi` consumes accounting and reclaim capabilities; it does not own page
//! ownership, cgroup membership, or the scheduler. Stall samples are pushed in
//! by `ktask`'s sampler through a sink this crate registers in [`hooks::install`]
//! (`ktask` cannot depend on `kpsi`: `kpsi -> ksync -> ktask` would be a cycle).
//! The procfs adapter lives in `fs/filesystems/procfs`.
//!
//! # Reference
//!
//! Linux `kernel/sched/psi.c` (behavioral reference) and
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/pressure.rs`
//! (Apache-2.0, commit `752b8ca9e812dd38c002967b672125c1bdfa77f3`) for the
//! watermark/reclaim shape. No GPL code is copied.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_PSI` → `kfeat/psi` → `procfs/psi`. Default off.

#![no_std]

extern crate alloc;

pub mod account;
pub mod direct_reclaim;
pub mod heap_diag;
pub mod heap_reclaim;
pub mod hooks;
pub mod memcg;
pub mod provider;
pub mod reclaim;
pub mod trigger;

pub use account::{Resource, StallKind};

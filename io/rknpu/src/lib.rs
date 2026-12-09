// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The userspace-facing Rockchip NPU device.
//!
//! `librknnrt.so` — the closed vendor runtime every RKNN application links
//! against — does not discover an NPU through sysfs or a class attribute. It
//! opens `/dev/dri/cardN` and identifies the driver through
//! `DRM_IOCTL_VERSION`, so an NPU has to present itself as a DRM render node.
//! No `/proc/dri` tree is needed. That presentation and the buffers behind it
//! live here.
//!
//! The split against the RK3588 driver is the one `dmabuf` and `drmdevice`
//! already use:
//!
//! * this crate is the host presentation layer: the request table in [`abi`],
//!   the card that serves it, and the dmabuf-backed buffer objects. It
//!   implements `DeviceFileOps`, so it lives in `io/` rather than under
//!   `drivers/`, whose crates stay OS-neutral;
//! * `kdevmanager`'s `rknpu` driver owns the RK3588 itself and attaches an engine
//!   here once its probe has the hardware answering.
//!
//! Nothing here is aarch64-specific, and that is deliberate: with no engine
//! attached the card still serves the whole buffer half of the ABI, which is
//! what makes it exercisable under QEMU, where the NPU does not exist.

#![no_std]

extern crate alloc;

pub mod abi;
pub mod card;
pub mod engine;
mod gem;

pub use card::RknpuCard;

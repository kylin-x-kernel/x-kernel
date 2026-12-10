// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device object model.
//!
//! The home of `DeviceObject` and its data vocabulary. Membership is
//! granted one item at a time, each by its own reviewed ruling — the
//! crate admits nothing wholesale. Objects enter handle-shaped: identity
//! is the handle itself, and the crate forges no numeric ids of its own.
//!
//! Linux counterpart (PRINCIPLES P11): `struct device`
//! (include/linux/device.h:703).

#![no_std]
#![deny(missing_docs)]

pub mod state;

pub use state::DeviceState;

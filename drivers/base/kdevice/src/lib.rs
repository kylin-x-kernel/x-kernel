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
//! (include/linux/device.h) embeds `struct kobject` (include/linux/kobject.h).
//!
//! Admitted members (one ruling each): 1. `name` — the model name
//! (settlement product); constructor-required, read via `name()`.
//! Divergence from Linux: constructor-required vs post-construction
//! setter (`dev_set_name`); tighter birth form, no unnamed window.

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

mod object;
pub mod state;

pub use object::DeviceObject;
pub use state::DeviceState;

unittest::path_mod_test!(tests_object, "../ut-tests/kdevice_object.rs");

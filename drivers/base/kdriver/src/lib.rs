// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Driver object model.
//!
//! Home of the DriverObject family: the driver identity + generation
//! semantics
//! (register/unregister carries a generation so a stale bind attempt on a
//! recycled driver id fails closed), the matcher table surface, and the
//! erased call seam. The integration assembly carries its own name,
//! `kdevmanager`; this crate is the model, not the manager.
//!
//! Linux counterpart (PRINCIPLES P11): `struct device_driver` +
//! `driver_register` (include/linux/device.h, drivers/base/driver.c:150).
//! The generation tag is this repo's addition (ID-based registries need
//! ABA protection that pointer-keyed Linux gets for free) — P2-family
//! difference.

#![no_std]
#![deny(missing_docs)]

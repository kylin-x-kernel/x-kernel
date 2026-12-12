// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The stable device object and its admitted data members.
//!
//! Membership grows one ruling at a time. Field 1: `name` (the model
//! name, product of settlement). The object HOLDS the name; it does not
//! enforce non-emptiness (the settlement gate's `InvalidName` arm) or
//! uniqueness (the bus admission gate's `DuplicateName` arm) — those
//! are upstream invariants, already enforced before construction.
//!
//! Linux counterpart: `struct device` embeds `struct kobject` whose
//! `name` field (include/linux/kobject.h) is written by `dev_set_name()`
//! (drivers/base/core.c) inside `device_add()` and read by `dev_name()`
//! (include/linux/device.h).
//!
//! Divergence (deliberate, tighter): Linux writes the name via a setter
//! AFTER construction (`dev_set_name` inside `device_add`), leaving a
//! window where the object exists unnamed. Here the constructor REQUIRES
//! the name — an unnamed `DeviceObject` cannot be constructed, closing
//! that window by construction (microkernel adaptation: no unnamed
//! publication is reachable).

use alloc::string::String;

/// The stable device object: identity is the handle (`Arc` pointer
/// equality), data members are admitted one ruling at a time.
///
/// Field 1 — `name`: the model name (settlement product, per-bus unique
/// instance name). Display name stays type-side (`BusDevice::name()`);
/// the two-word naming law is not broken.
pub struct DeviceObject {
    name: String,
}

impl DeviceObject {
    /// Construct with a settled model name. The name is moved in (owned,
    /// not copied); non-emptiness and uniqueness are upstream invariants
    /// enforced by the settlement and admission gates respectively.
    pub fn new(name: String) -> Self {
        Self { name }
    }

    /// The model name (Linux `dev_name()` counterpart: a borrow of the
    /// stored string, no allocation, no copy).
    pub fn name(&self) -> &str {
        &self.name
    }
}

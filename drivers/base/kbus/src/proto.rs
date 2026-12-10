// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The two bus-side protocols, kept deliberately minimal.
//!
//! Every method below lists its concrete consumer; convenience methods
//! without one (notably a device-kind classifier) do not enter this trait
//! set — pulling driver-model upstream vocabulary into a protocol would
//! break this crate's leaf boundary (see the module header), and the
//! question of whether bus protocols may reference contract types is
//! reserved for the front-door design.

/// Something that can sit on a bus inventory.
pub trait BusDevice: Send + Sync {
    /// Display name. Consumers: bus log lines and inventory dumps.
    fn name(&self) -> &'static str;

    /// Notification that this device just left the bus inventory.
    ///
    /// Contract (fixed by design review):
    /// 1. the callback runs AFTER the entry was removed — never assume the
    ///    device is still listed;
    /// 2. re-registering from inside this callback is forbidden; that is
    ///    next-round work;
    /// 3. the callback runs holding no inventory lock.
    fn on_bus_detach(&self) {}
}

/// Something that can bind to bus devices. The method set mirrors
/// [`BusDevice`] because today's only consumers (log lines, detach
/// notification, identity) are symmetric.
pub trait BusDriver: Send + Sync {
    /// Display name. Consumers: bus log lines and inventory dumps.
    fn name(&self) -> &'static str;

    /// Notification that this driver just left the bus inventory, with the
    /// same three-point callback contract as [`BusDevice::on_bus_detach`].
    fn on_bus_detach(&self) {}
}

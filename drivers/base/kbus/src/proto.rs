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

/// The bus-side fallback naming rule — the counterpart of Linux's
/// `bus_type->dev_name` prefix plus `dev->id` ordinal, applied by the
/// fallback arm of `device_add()` (drivers/base/core.c). The override
/// arm (a registrant that brings its model name, like PCI's BDF string
/// composed by `pci_setup_device()`) never consults this trait.
///
/// Called OUTSIDE the roster lock: composing a name allocates, and
/// allocation is barred from the critical section by this crate's own
/// lock discipline.
pub trait BusNaming: Send + Sync {
    /// Compose the model name for one registrant. `ordinal` is this
    /// bus's private fallback counter (counterpart of Linux `dev->id`,
    /// which also lives on the bus/subsystem side, not globally).
    fn name_for(&self, device: &dyn BusDevice, ordinal: u64) -> alloc::string::String;
}

/// Why a model-name settlement was refused (see
/// [`BusInstance::settle_model_name`](crate::BusInstance::settle_model_name)).
/// Covers the NAMING failures only — roster admission itself is
/// idempotent on the handle and deliberately has no error variant
/// (two semantics, never one type).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterError {
    /// The registrant carried no model name and the bus has no naming
    /// rule — the arm where Linux's `device_add()` returns `-EINVAL`:
    /// an unnamed device is never admitted.
    NoName,
    /// A name was given or composed but is empty: a caller/rule bug
    /// (parameter error), distinct from the absence case above.
    InvalidName,
    /// The bus's ordinal pool (kida) refused to grow. Today this means
    /// the u32 domain is spent; once the release side lands with the
    /// device-object move, freed ordinals return to the pool and the
    /// arm recedes to theoretical.
    Exhausted,
    /// A different handle with the same display name is already listed
    /// (link-order priority). The late arrival self-removes without a
    /// detach notification — admission never completed. Linux anchor:
    /// `kobject_add_internal()` in lib/kobject.c, the `create_dir()` →
    /// `-EEXIST` → `kobj_kset_leave()` cleanup path.
    DuplicateName,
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

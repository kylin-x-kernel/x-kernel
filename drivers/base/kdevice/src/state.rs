// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device lifecycle state vocabulary.
//!
//! The enum and its atomic encoding live here; every state TRANSITION
//! (the store sites and their ordering rules) stays in the mechanism
//! crate that owns the binding runtime.

/// Lifecycle state of one binding instance, projected by the stable object.
///
/// A registered object without a current binding projects as `Discovered`; an
/// unregistered object projects as `Removed`. The two forms of `Removed` are
/// distinguishable through `DeviceObject::is_registered`, but both
/// mean the binding instance is terminal and must never become current again.
///
/// The `#[repr(u8)]` annotation lets `BindingRuntime` store the lifecycle as
/// an `AtomicU8` so hot read paths (`state()`, `is_removing()`) can avoid
/// taking a spinlock.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceState {
    /// Discovered on a bus but not yet bound to a driver.
    Discovered = 0,
    /// A driver matched and its binding metadata was prepared, but the
    /// device has not been announced as bound/active yet.
    ///
    /// Set by the binding-lock holder while the object is still unpublished,
    /// so an observer never sees a device that lacks a driver identity.
    Matched    = 1,
    /// Bound to a driver.
    Bound      = 2,
    /// Activated and available for subsystem consumption.
    Active     = 3,
    /// Removal is in progress (driver.remove and bus-type cleanup running).
    ///
    /// This is not terminal: a removal attempt blocked by outstanding
    /// `DeviceUse` admission returns to the previous state.
    Removing   = 4,
    /// Current binding ended, or the whole registration was unregistered.
    ///
    /// For a binding instance this is terminal and irreversible.
    Removed    = 5,
}

impl DeviceState {
    /// Stable short name for the lifecycle state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Matched => "matched",
            Self::Bound => "bound",
            Self::Active => "active",
            Self::Removing => "removing",
            Self::Removed => "removed",
        }
    }

    /// Encoding used by the atomic lifecycle field.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decode the atomic lifecycle representation.
    ///
    /// Returns `None` if `raw` is not a valid discriminant. The kernel writes
    /// the atomic only via [`Self::as_u8`], so an invalid value would indicate
    /// memory corruption; callers on lock-free read paths choose a safe
    /// fallback rather than panicking.
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Discovered),
            1 => Some(Self::Matched),
            2 => Some(Self::Bound),
            3 => Some(Self::Active),
            4 => Some(Self::Removing),
            5 => Some(Self::Removed),
            _ => None,
        }
    }
}

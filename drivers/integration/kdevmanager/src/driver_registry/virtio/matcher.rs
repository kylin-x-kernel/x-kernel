// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Role matchers for the virtio-mmio transport/function split (design §2.1).
//!
//! The matcher role is decided by descriptor parentage, never by alias:
//! the transport owner claims parentless `virtio,mmio` descriptors, function
//! drivers claim only children, and PCI descriptors keep the config-space
//! type matcher.

use kdevice::{DeviceDesc, DeviceMatcher, FirmwareMatchSpec, MatchResult, VirtioTypeMatcher};

/// Matcher chosen by the transport the driver is registered for.
///
/// PCI descriptors carry the VirtIO type discovered from config space, so the
/// PCI driver keeps [`VirtioTypeMatcher`]. Platform descriptors only carry the
/// `virtio,mmio` firmware identity; the concrete type is decided during probe.
pub(super) enum VirtioMatcher {
    Pci(VirtioTypeMatcher),
    /// Platform transport owner: parentless virtio-mmio descriptor.
    MmioTransport(FirmwareMatchSpec),
    /// Platform function: child of a virtio-mmio transport descriptor. The
    /// parent guard is the whole point: a function driver must never claim the
    /// parentless transport descriptor, even when the transport probe fails.
    MmioFunction(FirmwareMatchSpec),
}

impl DeviceMatcher for VirtioMatcher {
    fn matches(&self, desc: &DeviceDesc) -> MatchResult {
        match self {
            Self::Pci(matcher) => matcher.matches(desc),
            Self::MmioTransport(matcher) => {
                if desc.parent().is_some() {
                    return MatchResult::NoMatch;
                }
                matcher.matches(desc)
            }
            Self::MmioFunction(matcher) => {
                if desc.parent().is_none() {
                    return MatchResult::NoMatch;
                }
                matcher.matches(desc)
            }
        }
    }

    fn firmware_spec(&self) -> Option<&FirmwareMatchSpec> {
        match self {
            Self::Pci(_) => None,
            Self::MmioTransport(spec) | Self::MmioFunction(spec) => Some(spec),
        }
    }
}

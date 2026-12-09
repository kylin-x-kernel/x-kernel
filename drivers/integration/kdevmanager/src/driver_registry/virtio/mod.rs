// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VirtIO driver implementations for the descriptor-first driver core.
//!
//! Each VirtIO device type (net, blk, gpu, input, vsock, 9p) gets a
//! [`DeviceDriver`] impls that match the optional VirtIO type carried by the
//! PCI or platform identity produced during discovery.

use super::virtio_ids as ids;

mod glue;

mod activate_mmio;

mod activate_pci;

mod capability;

// Every seam consumer of dma_backend_from_view/depths must appear here
// (rng/blk/net activate arms and glue's 9p arm): a partial feature set
// missing one entry is a build failure, caught by the partial-config
// matrix cells (rng-only / net-only / 9p-only).
#[cfg(any(
    feature = "virtio-rng",
    feature = "virtio-blk",
    feature = "virtio-net",
    feature = "virtio-9p"
))]
mod device_ops;

mod drivers;
#[cfg(feature = "virtio-pvclock")]
mod pvclock;

mod matcher;

mod mmio_access;

#[cfg(feature = "virtio-gpu")]
mod gpu;

#[cfg(feature = "virtio-blk")]
mod block;

#[cfg(feature = "virtio-input")]
mod input;

#[cfg(feature = "virtio-socket")]
mod vsock;

#[cfg(unittest)]
use self::capability::reset_capabilities_for_tests;
use self::{
    activate_mmio::dispatch_virtio_try_new,
    drivers::{VirtioBindingData, *},
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Shared activate logic
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Concrete drivers for each VirtIO device type
// ---------------------------------------------------------------------------

const DRIVER_FACTORIES: &[crate::driver_registry::DriverFactory] = &[
    virtio_mmio_transport_descriptor,
    #[cfg(feature = "virtio-pvclock")]
    virtio_pvclock_pci_descriptor,
    #[cfg(feature = "virtio-net")]
    virtio_net_pci_descriptor,
    #[cfg(feature = "virtio-net")]
    virtio_net_mmio_descriptor,
    #[cfg(feature = "virtio-blk")]
    virtio_blk_pci_descriptor,
    #[cfg(feature = "virtio-blk")]
    virtio_blk_mmio_descriptor,
    #[cfg(feature = "virtio-gpu")]
    virtio_gpu_pci_descriptor,
    #[cfg(feature = "virtio-gpu")]
    virtio_gpu_mmio_descriptor,
    #[cfg(feature = "virtio-input")]
    virtio_input_pci_descriptor,
    #[cfg(feature = "virtio-input")]
    virtio_input_mmio_descriptor,
    #[cfg(feature = "virtio-socket")]
    virtio_vsock_pci_descriptor,
    #[cfg(feature = "virtio-socket")]
    virtio_vsock_mmio_descriptor,
    #[cfg(feature = "virtio-9p")]
    virtio_9p_pci_descriptor,
    #[cfg(feature = "virtio-9p")]
    virtio_9p_mmio_descriptor,
    #[cfg(feature = "virtio-rng")]
    virtio_rng_pci_descriptor,
    #[cfg(feature = "virtio-rng")]
    virtio_rng_mmio_descriptor,
];

/// Register all enabled VirtIO drivers with the given registrar.
pub(crate) fn register_all(registrar: &mut crate::driver_registry::DriverRegistrar) {
    crate::driver_registry::register_factories(registrar, DRIVER_FACTORIES);
}

#[cfg(unittest)]
unittest::path_mod_test!(
    virtio_mmio_support,
    "../../../ut-tests/virtio_mmio_support.rs"
);

#[cfg(all(feature = "virtio-socket", unittest))]
unittest::path_mod_test!(
    virtio_mmio_claim_unittest,
    "../../../ut-tests/virtio_mmio_claim.rs"
);

unittest::path_mod_test!(
    virtio_mmio_match_unittest,
    "../../../ut-tests/virtio_mmio_match.rs"
);

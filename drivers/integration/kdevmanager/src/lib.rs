// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! [x-kernel] device drivers.
//!
//! The primary entry point is [`init_drivers`], which runs discovery and
//! probes drivers against long-lived device objects. Drivers publish runtime
//! devices into typed `kclass` registries.
//!
//! Device categories live in the typed `kclass` layer.
//!
//! Initialization has three deliberately separate paths:
//!
//! - Platform `early_driver_init` brings up timer, IRQ, and boot console pieces
//!   that must work before the generic driver model can enumerate descriptors.
//! - The descriptor-first path enumerates buses, matches registered drivers,
//!   probes unpublished `DeviceObject`s, then publishes active runtime devices.
//! - The adoption path is reserved for early devices that are already running
//!   but still need a runtime device-model object, such as the boot console.
//!
//! Supports static and dynamic device models via the `dyn` feature.

#![no_std]

extern crate alloc;

#[macro_use]
extern crate log;

#[cfg(feature = "block")]
mod block_completion;
#[cfg(feature = "block")]
mod block_completion_dispatch;
mod deferred;
#[cfg(feature = "virtio-blk")]
unittest::path_mod_test!(
    block_requests_unittest,
    "../ut-tests/block_requests_unittest.rs"
);
// These regressions spawn real kernel tasks. They must not ride on a concrete
// driver feature such as `block` (which happens to enable `ktask`/`ksync`) or
// on `char` alone: the dedicated `unittest-threads` feature is the explicit
// contract that the task-layer dependencies are present.
unittest::path_mod_test!(
    #[cfg(all(feature = "char", feature = "unittest-threads"))]
    mod binding_reference_class,
    "../ut-tests/binding_reference_class.rs"
);
unittest::path_mod_test!(
    #[cfg(feature = "unittest-threads")]
    mod deferred_probe,
    "../ut-tests/deferred_probe.rs"
);
unittest::path_mod_test!(
    #[cfg(feature = "unittest-threads")]
    mod topology_unittest,
    "../ut-tests/topology_unittest.rs"
);
mod bus;
pub mod driver_registry;
mod enumeration;
mod firmware_dma;
mod manager;
pub mod power;
mod resource;
#[cfg(feature = "hwrng")]
pub mod rng_completion;

/// Re-export the PCI configuration space accessor from the `pci` crate.
pub use pci::set_pci_config_space;

/// Public API surface for the device driver orchestration crate.
///
/// These re-exports constitute the stable interface for:
/// - bus management ([`BusManager`], [`default_bus_manager`])
/// - device lifecycle ([`DeviceManager`], [`device_manager`], [`discover_unified`])
/// - resource management ([`DeviceResourceExt`])
/// - ownership introspection ([`OwnershipSummary`], [`BusOwnershipSummary`],
///   [`DriverOwnershipSummary`])
pub use self::{
    bus::manager::{BusManager, default_bus_manager},
    driver_registry::{BusOwnershipSummary, DriverOwnershipSummary, OwnershipSummary},
    manager::{DeviceManager, device_manager, discover_unified},
    resource::DeviceResourceExt,
};

#[cfg(feature = "virtio")]
fn iomap_mmio(
    paddr: usize,
    size: usize,
    name: &'static str,
) -> driver_base::DriverResult<core::ptr::NonNull<u8>> {
    let vaddr = memspace::iomap_device(paddr.into(), size, name).map_err(|err| {
        warn!(
            "failed to iomap {name} at [PA:{:#x}, PA:{:#x}): {:?}",
            paddr,
            paddr.saturating_add(size),
            err
        );
        match err {
            memspace::IoMapError::NoMemory => driver_base::DriverError::NoMemory,
            memspace::IoMapError::InvalidRange => driver_base::DriverError::InvalidInput,
            memspace::IoMapError::MappingFailed => driver_base::DriverError::Io,
        }
    })?;
    core::ptr::NonNull::new(vaddr.as_mut_ptr()).ok_or(driver_base::DriverError::BadState)
}

#[cfg(any(
    feature = "ahci",
    feature = "sdmmc",
    feature = "ixgbe",
    feature = "fxmac"
))]
fn first_mmio_resource(
    device: &kdevice::DeviceObject,
) -> driver_base::DriverResult<kdevice::MmioRegion> {
    device
        .first_mmio()
        .ok_or(driver_base::DriverError::InvalidInput)
}

#[cfg(any(feature = "ahci", feature = "sdmmc", feature = "ixgbe"))]
fn iomap_first_mmio(
    ctx: &kdevice::ProbeContext<'_>,
    name: &'static str,
) -> driver_base::DriverResult<(core::ptr::NonNull<u8>, usize)> {
    use resource::DeviceResourceExt as _;

    let mmio = first_mmio_resource(ctx.device().as_ref())?;
    let ptr = ctx.devm_iomap(mmio, name)?;
    Ok((ptr, mmio.size))
}

/// Initialize device drivers and populate typed `kclass` device classes.
///
/// This is the primary entry point for the driver subsystem. It:
///
/// 1. Initializes the global device registry ([`kdevice::init_device_registry`]).
/// 2. Runs unified bus discovery and driver matching/probing via
///    [`discover_unified`].
/// 3. Logs device class, device-core state, and ownership summaries at
///    `info` / `debug` level.
///
/// Must be called after platform `early_driver_init` has brought up timer,
/// IRQ, and boot-console infrastructure.
pub fn init_drivers() {
    #[cfg(feature = "block")]
    block::init_io_clock(resource::resource_provider());
    #[cfg(feature = "block")]
    block::completion::init_wait_provider(&block_completion::HostBlockWaitProvider);
    info!("Initialize device drivers...");

    #[cfg(feature = "block")]
    block_completion_dispatch::init();

    // Initialize global object/metadata stores before any device is activated.
    kdevice::init_device_registry();

    // The executor must exist before discovery so the first binding success can
    // drain any request deferred during early boot. This context is sleepable
    // because late-init has already brought up kworkng.
    deferred::init();

    let _registry = discover_unified();

    log_class_summary();
    log_device_core_summary();
    log_device_ownership_summary();
}

/// Snapshot the current long-lived device topology from the driver core.
///
/// Returns a [`kdevice::DeviceTopology`] that can be iterated to inspect
/// buses, drivers, and devices currently registered in the device model.
/// The snapshot is a point-in-time view and does not track subsequent
/// hot-plug or remove events.
pub fn current_device_ownership() -> kdevice::DeviceTopology {
    kdevice::device_topology()
}

/// Summarize the current long-lived ownership graph through the `kdevmanager` facade.
///
/// Returns an [`OwnershipSummary`] with counts of buses, drivers, and devices
/// currently registered. Use this for diagnostics and monitoring rather than
/// iterating the full topology.
pub fn current_device_ownership_summary() -> OwnershipSummary {
    let ownership = current_device_ownership();
    OwnershipSummary {
        bus_count: ownership.bus_cores().count(),
        driver_count: ownership.driver_cores().count(),
        device_count: ownership.device_cores().count(),
    }
}

/// Summarize current device ownership per bus through the `kdevmanager` facade.
///
/// Returns a `Vec<`[`BusOwnershipSummary`]`>` with one entry per registered bus,
/// each carrying the bus id, name, and count of devices attached to it.
pub fn current_bus_ownership_summaries() -> alloc::vec::Vec<BusOwnershipSummary> {
    let ownership = current_device_ownership();
    ownership
        .buses()
        .map(|bus| BusOwnershipSummary {
            id: bus.info.id,
            name: bus.info.name,
            device_count: ownership.devices_on_bus(bus.info.id).count(),
        })
        .collect()
}

/// Summarize current device ownership per driver through the `kdevmanager` facade.
///
/// Returns a `Vec<`[`DriverOwnershipSummary`]`>` with one entry per registered
/// driver, each carrying the driver id, name, device kind, and count of bound
/// devices.
pub fn current_driver_ownership_summaries() -> alloc::vec::Vec<DriverOwnershipSummary> {
    let ownership = current_device_ownership();
    ownership
        .drivers()
        .map(|driver| DriverOwnershipSummary {
            id: driver.info.id,
            name: driver.info.name,
            device_kind: driver.info.device_kind,
            device_count: ownership.devices_for_driver(driver.info.id).count(),
        })
        .collect()
}

/// Enumerate current device cores attached to one bus through the `kdevmanager` facade.
///
/// Returns all [`kdevice::DeviceCore`] handles for devices on the given bus.
/// Each handle is a lightweight identifier usable with other `kdevice` APIs.
pub fn current_devices_on_bus(bus: kdevice::BusId) -> alloc::vec::Vec<kdevice::DeviceCore> {
    let ownership = current_device_ownership();
    ownership
        .devices_on_bus(bus)
        .map(|device| kdevice::DeviceCore::new(device.record.id))
        .collect()
}

/// Enumerate current device cores associated with one driver through the
/// `kdevmanager` facade.
///
/// Returns all [`kdevice::DeviceCore`] handles for devices bound to the given
/// driver. Useful for diagnostics, device enumeration, and debugging which
/// hardware instances a driver is managing.
pub fn current_devices_for_driver(
    driver: kdevice::DriverId,
) -> alloc::vec::Vec<kdevice::DeviceCore> {
    let ownership = current_device_ownership();
    ownership
        .devices_for_driver(driver)
        .map(|device| kdevice::DeviceCore::new(device.record.id))
        .collect()
}

fn log_class_summary() {
    let records = kdevice::device_records_snapshot();
    let active = records
        .iter()
        .filter(|r| r.state == kdevice::DeviceState::Active)
        .count();
    debug!("total devices: {} ({} active)", records.len(), active);

    #[cfg(feature = "char")]
    {
        for device in kclass::char_devices() {
            info!(
                "char device ready: {} (driver={})",
                device.name(),
                device.driver_name()
            );
        }
    }
}

fn log_device_core_summary() {
    let records = kdevice::device_records_snapshot();
    let mut discovered = 0usize;
    let mut matched = 0usize;
    let mut bound = 0usize;
    let mut active = 0usize;
    let mut removing = 0usize;
    let mut removed = 0usize;

    for record in &records {
        match record.state {
            kdevice::DeviceState::Discovered => discovered += 1,
            kdevice::DeviceState::Matched => matched += 1,
            kdevice::DeviceState::Bound => bound += 1,
            kdevice::DeviceState::Active => active += 1,
            kdevice::DeviceState::Removing => removing += 1,
            kdevice::DeviceState::Removed => removed += 1,
        }
    }

    info!(
        "device core: total={}, discovered={}, matched={}, bound={}, active={}, removing={}, \
         removed={}",
        records.len(),
        discovered,
        matched,
        bound,
        active,
        removing,
        removed
    );

    for record in &records {
        debug!(
            "  device id={:?} state={} kind={} driver={} location={:?} identity={:?}",
            record.id,
            record.state.as_str(),
            record.device_kind.map_or("<unknown>", |kind| kind.as_str()),
            record.driver_name.unwrap_or("<unbound>"),
            record.location,
            record.identity,
        );
    }
}

fn log_device_ownership_summary() {
    let summary = current_device_ownership_summary();
    info!(
        "device ownership: buses={}, drivers={}, devices={}",
        summary.bus_count, summary.driver_count, summary.device_count,
    );
}

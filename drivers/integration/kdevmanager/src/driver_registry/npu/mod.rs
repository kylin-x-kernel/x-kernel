// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! RK3588 NPU driver on the device model.
//!
//! The device is a three-core NPU: three MMIO windows, three interrupt lines,
//! one shared register layout. It is not a cache-coherent DMA master, which is
//! why its buffers are allocated cacheable and maintained explicitly (see the
//! `dma-buf` crate and `driver_os_api::DmaCoherency::Manual`).
//!
//! The userspace ABI is not here: it is the `rknpu-drm` substrate, so that
//! `devfs` can serve the card without depending on an aarch64-only driver.
//! This module owns the RK3588 itself — probe, power domains, the engine and
//! its interrupt lines — and attaches the engine to that substrate once the
//! silicon answers.

mod engine;
mod regs;
mod rkpm;

use alloc::{boxed::Box, sync::Arc, vec::Vec};

use driver_base::{DeviceKind, DriverError, DriverResult};
use driver_os_api::{IrqEvent, IrqHandler, IrqOp as _};
use kdevice::{
    BusTypeId, CompatibleAliasMatcher, DeviceDriver, DeviceMatcher, DeviceNodeClass,
    DrmDeviceNodeMetadata, FirmwareMatchSpec, ProbeContext, PublicationId, RemoveContext,
};
use log::{error, info, warn};

use self::{
    engine::{Engine, NpuCore},
    regs::{CoreRegs, Regs},
    rkpm::PowerDomains,
};
use crate::{
    DeviceResourceExt as _,
    driver_registry::{BoxedDriver, DriverRegistrar},
    resource,
};

/// `struct of_device_id rknpu_of_match[]`.
const IDS: FirmwareMatchSpec = FirmwareMatchSpec {
    alias: "rknpu",
    dt_compatibles: &["rockchip,rk3588-rknpu"],
    acpi_ids: &[],
};

/// PMU1 — the power-management unit the NPU domains live behind.
///
/// Not read from the device tree. The NPU node references its domains as
/// `power-domains = <&power_controller 9>, ...`, and resolving that phandle
/// needs a power-domain provider framework, which does not exist here yet;
/// the address comes from the controller's own node
/// (`power-management@fd8d8000`). It is a constant until a second device
/// needs a power domain — at which point the provider gets built and this
/// becomes a lookup.
const PMU1_BASE: usize = 0xFD8D_8000;
const PMU1_SIZE: usize = 0x1000;

/// Matcher for the static card-substrate device.
///
/// The card node is publication-scoped, so it needs a bound device to own it.
/// This static device is that binding: it exists on every boot, with or
/// without an NPU, which is what keeps the ABI surface available for a
/// runtime that opens the node before (or without) probing hardware.
const CARD_MATCH: CompatibleAliasMatcher = CompatibleAliasMatcher("rknpu-card");

/// Driver-private data for one bound NPU.
///
/// The engine outlives the interrupt registrations because each handler holds
/// its own `Arc`; the field keeps the same ownership visible in the binding.
pub(crate) struct NpuData {
    engine: Arc<Engine>,
}

struct RknpuDriver;

impl DeviceDriver for RknpuDriver {
    type Data = NpuData;

    fn name(&self) -> &'static str {
        "rknpu"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Display
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PLATFORM]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &IDS
    }

    fn probe_device(&self, ctx: &ProbeContext<'_>) -> DriverResult<NpuData> {
        let node = ctx
            .device()
            .firmware_node()
            .ok_or(DriverError::InvalidInput)?;

        // The node's `reg` lists the three cores in order and carries no
        // `reg-names`, so the index *is* the core number.
        let mut windows: Vec<CoreRegs> = Vec::with_capacity(regs::MAX_CORES);
        for index in 0..regs::MAX_CORES {
            let Some(mmio) = node
                .mmio_resource(index)
                .map_err(|_| DriverError::InvalidInput)?
            else {
                break;
            };
            let base = usize::try_from(mmio.base).map_err(|_| DriverError::InvalidInput)?;
            let size = usize::try_from(mmio.size).map_err(|_| DriverError::InvalidInput)?;
            let ptr = ctx.devm_iomap(driver_os_api::MmioRegion::new(base, size), "rknpu")?;
            windows.push(Regs::new(ptr, size));
        }
        if windows.is_empty() {
            error!("rknpu: device tree node has no MMIO regions");
            return Err(DriverError::InvalidInput);
        }

        // Registers read as zero until the domains are up, and a zero version
        // is indistinguishable from dead silicon — so this comes first.
        let pmu_ptr = ctx.devm_iomap(
            driver_os_api::MmioRegion::new(PMU1_BASE, PMU1_SIZE),
            "rknpu-pmu1",
        )?;
        let pmu = PowerDomains::new(Regs::new(pmu_ptr, PMU1_SIZE));
        let timed_out = pmu.power_on_npu();
        if !timed_out.is_empty() {
            warn!("rknpu: power domain(s) {timed_out:?} did not report ready");
        }

        // Resolve the interrupt lines before building the cores, so each core
        // carries the number its log line will name.
        let mut irq_resources = Vec::with_capacity(windows.len());
        for index in 0..windows.len() {
            let Some(spec) = node
                .irq_spec(index)
                .map_err(|_| DriverError::InvalidInput)?
            else {
                error!("rknpu: core{index} has no interrupt declaration");
                return Err(DriverError::InvalidInput);
            };
            let irq = resource::resource_provider()
                .map_fw_irq(spec)
                .map_err(resource::map_res_err)?;
            irq_resources.push(irq);
        }

        let mut cores = Vec::with_capacity(windows.len());
        let mut answered = true;
        for (index, (regs, irq)) in windows.into_iter().zip(irq_resources.iter()).enumerate() {
            let core = NpuCore::new(index, regs, irq.virq().raw());
            // Before the line is enabled: a stale bit makes the first
            // interrupt arrive before any job does, and the handler then
            // clears a status belonging to whatever ran next.
            core.clear_interrupts();
            match core.version() {
                Some((version, num)) => {
                    info!(
                        "rknpu: core{index} reports version {version:#010x} \"FIRE\" (sub \
                         {num:#x})"
                    );
                }
                None => {
                    error!(
                        "rknpu: core{index} reports version {:#010x}, expected {:#010x} \"FIRE\"",
                        core.regs.version(),
                        regs::VERSION_MAGIC
                    );
                    answered = false;
                }
            }
            cores.push(core);
        }

        // A core that does not answer is a core every later stage would try to
        // submit to. Reporting a live NPU here and failing on the first job
        // instead would put the error three layers away from its cause.
        if !answered {
            return Err(DriverError::InvalidInput);
        }

        let core_count = cores.len();
        let engine = Engine::new(cores);

        // One handler per line, each closing over the engine and its own core
        // index. The lines are independent, so the number of them that answer
        // is exactly the number of cores that finished their share.
        for (index, irq) in irq_resources.into_iter().enumerate() {
            let handler_engine = engine.clone();
            let handler: Arc<dyn IrqHandler> = Arc::new(move |_irq: usize| {
                handler_engine.handle_irq(index);
                IrqEvent::HANDLED
            });
            ctx.devm_request_irq(irq, handler)?;
        }

        // Only once the lines are wired: the card must not accept a job it
        // cannot see finish.
        rknpu_drm::engine::attach(engine.clone());

        info!("rknpu: {core_count} core(s) up, {core_count} interrupt line(s) wired");
        Ok(NpuData { engine })
    }

    fn remove(&self, _ctx: &RemoveContext<'_>, data: Option<&mut Self::Data>) -> DriverResult<()> {
        let Some(data) = data else {
            return Ok(());
        };
        // Stop the hardware before the framework tears anything down, so no
        // interrupt is raised into a handler that is about to be unregistered.
        for core in data.engine.cores() {
            core.mask_all();
            core.clear_interrupts();
        }
        // The card keeps working — its buffer half does not need an engine —
        // but submissions go back to being refused rather than being queued
        // against hardware that is going away.
        rknpu_drm::engine::detach();
        Ok(())
    }
}

/// Data of one card publication.
struct CardNode {
    publication: PublicationId,
}

/// The card substrate's driver.
///
/// It owns no hardware. Its only job is to publish the DRM-shaped node on a
/// binding that exists whether or not an NPU was found, so a vendor runtime
/// that opens the node always reaches something that can answer. Hardware
/// that never probed leaves the engine detached, and the requests that need
/// registers say so.
struct RknpuCardDriver;

impl DeviceDriver for RknpuCardDriver {
    type Data = CardNode;

    fn name(&self) -> &'static str {
        "rknpu-card"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Display
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PLATFORM]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &CARD_MATCH
    }

    fn probe_device(&self, ctx: &ProbeContext<'_>) -> DriverResult<CardNode> {
        let publication = PublicationId::allocate()?;
        let metadata = DrmDeviceNodeMetadata::new(
            "rknpu".into(),
            "unknown".into(),
            "On".into(),
            "".into(),
            Vec::new(),
        );
        kdevice::register_device_node_for_publication(
            ctx.device().id(),
            publication,
            ctx.binding(),
            DeviceNodeClass::Drm(metadata),
            "rknpu".into(),
            // The devfs projection and sysfs both report this name; it is the
            // identity the vendor runtime and its diagnostics look for.
            "rknpu".into(),
            ctx.device().location(),
            None,
        )?;
        Ok(CardNode { publication })
    }

    fn remove(&self, ctx: &RemoveContext<'_>, data: Option<&mut Self::Data>) -> DriverResult<()> {
        let Some(data) = data else {
            return Ok(());
        };
        match kdevice::unregister_device_node_for_publication(
            ctx.device().id(),
            data.publication,
            ctx.binding(),
            Box::new(|| {}),
        ) {
            kdevice::NodeRemoval::Removed | kdevice::NodeRemoval::NotFound => Ok(()),
            other => {
                warn!("rknpu: card node removal did not complete: {other:?}");
                Ok(())
            }
        }
    }
}

/// Registers the hardware driver and the card-substrate driver.
pub(super) fn register_all(registrar: &mut DriverRegistrar) {
    registrar.register(BoxedDriver::new(RknpuDriver));
    registrar.register(BoxedDriver::new(RknpuCardDriver));
}

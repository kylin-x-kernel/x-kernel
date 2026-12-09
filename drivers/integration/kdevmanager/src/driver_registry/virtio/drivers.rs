// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Driver objects and descriptor factories for the virtio family: the
//! function driver, the MMIO transport owner, their `DeviceDriver` impls,
//! and the per-device-type descriptor constructors. The registry table
//! itself (DRIVER_FACTORIES/register_all) stays in `mod.rs`.

use alloc::sync::Arc;

use driver_base::{DeviceKind, DriverError, DriverResult};
use kdevice::{BusTypeId, DeviceDriver, DeviceMatcher, FirmwareMatchSpec, VirtioTypeMatcher};

use super::{
    activate_pci::activate_virtio_device,
    capability::{MmioCapability, insert_capability, remove_capability},
    ids::{VIRTIO_MMIO_COMPATIBLE, virtio_type},
    matcher::VirtioMatcher,
    mmio_access::{MappedMmio, MmioAccess, MmioMapping, MmioTransportCore},
};
use crate::driver_registry::BoxedDriver;

pub(super) struct VirtioDriver {
    name: &'static str,
    kind: DeviceKind,
    device_type: u32,
    bus_type: BusTypeId,
    matcher: VirtioMatcher,
}

pub(super) enum VirtioBindingData {
    #[cfg(any(
        feature = "virtio-pvclock",
        feature = "virtio-net",
        feature = "virtio-socket",
        feature = "virtio-9p",
        feature = "virtio-rng",
        feature = "virtio-gpu",
        feature = "virtio-input",
    ))]
    NoPrivateState,
    #[cfg(feature = "virtio-blk")]
    Block(super::block::BlockActivation),
}

impl DeviceDriver for VirtioDriver {
    type Data = VirtioBindingData;

    fn name(&self) -> &'static str {
        self.name
    }

    fn device_kind(&self) -> DeviceKind {
        self.kind
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        if self.bus_type == BusTypeId::PCI {
            &[BusTypeId::PCI]
        } else {
            &[BusTypeId::PLATFORM]
        }
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &self.matcher
    }

    fn probe_device(&self, ctx: &kdevice::ProbeContext<'_>) -> DriverResult<Self::Data> {
        activate_virtio_device(ctx, self.bus_type, self.kind, self.device_type)
    }

    fn supports_suspend(&self) -> bool {
        cfg!(feature = "virtio-blk") && self.kind == DeviceKind::Block
    }

    fn suspend(
        &self,
        _ctx: &kdevice::PmContext<'_>,
        data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        #[cfg(feature = "virtio-blk")]
        if let Some(VirtioBindingData::Block(activation)) = data {
            return activation.device.suspend();
        }
        let _ = data;
        Err(driver_base::DriverError::Unsupported)
    }

    fn resume(
        &self,
        _ctx: &kdevice::PmContext<'_>,
        data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        #[cfg(feature = "virtio-blk")]
        if let Some(VirtioBindingData::Block(activation)) = data {
            return activation.device.resume();
        }
        let _ = data;
        Err(driver_base::DriverError::Unsupported)
    }

    fn remove(
        &self,
        _ctx: &kdevice::RemoveContext<'_>,
        data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        #[cfg(feature = "virtio-blk")]
        if let Some(VirtioBindingData::Block(activation)) = data {
            activation.close();
        }
        #[cfg(not(feature = "virtio-blk"))]
        let _ = data;
        Ok(())
    }
}

pub(super) struct VirtioMmioTransportDriver {
    matcher: VirtioMatcher,
}

impl DeviceDriver for VirtioMmioTransportDriver {
    type Data = ();

    fn name(&self) -> &'static str {
        "virtio-mmio-transport"
    }

    fn device_kind(&self) -> DeviceKind {
        DeviceKind::Bus
    }

    fn bus_types(&self) -> &'static [BusTypeId] {
        &[BusTypeId::PLATFORM]
    }

    fn matcher(&self) -> &dyn DeviceMatcher {
        &self.matcher
    }

    fn probe_device(&self, ctx: &kdevice::ProbeContext<'_>) -> DriverResult<()> {
        let device = ctx.device();
        let Some(mmio) = device.first_mmio() else {
            return Err(DriverError::Unsupported);
        };
        let claim = crate::resource::claim_mmio_region(mmio, "virtio-mmio-transport")?;
        #[cfg(unittest)]
        if let Some(access) = super::virtio_mmio_support::fixture_for(mmio.base) {
            let mut access = access.with_claim(claim);
            let identification = access.identify(mmio.size)?;
            if identification.device_id == 0 {
                return Err(DriverError::Unsupported);
            }
            let transport = access.open(mmio.size)?;
            let capability = MmioCapability::new(
                MmioTransportCore::Fixture(transport),
                identification.device_id,
                device.first_irq(),
                device.dma(),
            );
            return insert_capability(device.id(), ctx.binding().clone(), Arc::new(capability));
        }
        let regs = crate::iomap_mmio(mmio.base, mmio.size, "virtio-mmio-transport")?;
        let mut access = MappedMmio {
            regs,
            mapping: MmioMapping::new(memaddr::VirtAddr::from_mut_ptr(regs.as_ptr()), claim),
        };
        let identification = access.identify(mmio.size)?;
        if identification.device_id == 0 {
            return Err(DriverError::Unsupported);
        }
        let transport = access.open(mmio.size)?;
        let capability = MmioCapability::new(
            MmioTransportCore::Real(transport),
            identification.device_id,
            device.first_irq(),
            device.dma(),
        );
        insert_capability(device.id(), ctx.binding().clone(), Arc::new(capability))
    }

    fn remove(
        &self,
        ctx: &kdevice::RemoveContext<'_>,
        _data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        remove_capability(ctx.device().id(), ctx.binding());
        Ok(())
    }

    // The transport owner holds only the mapping and range claim; it drives no
    // device state of its own. Its function consumers suspend first (PM depth)
    // and quiesce the device through their own bindings, so a bound transport
    // must not veto system sleep. Keeping the mapping across S3 is the
    // firmware/function-domain contract; the full MMIO register-retention audit
    // across the VirtIO driver family is tracked for M5, not claimed here.
    fn supports_suspend(&self) -> bool {
        true
    }

    fn suspend(
        &self,
        _ctx: &kdevice::PmContext<'_>,
        _data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        Ok(())
    }

    fn resume(
        &self,
        _ctx: &kdevice::PmContext<'_>,
        _data: Option<&mut Self::Data>,
    ) -> DriverResult<()> {
        Ok(())
    }
}

pub(crate) fn virtio_mmio_transport_descriptor() -> BoxedDriver {
    BoxedDriver::new(VirtioMmioTransportDriver {
        matcher: VirtioMatcher::MmioTransport(FirmwareMatchSpec {
            alias: "virtio-mmio-transport",
            dt_compatibles: &[VIRTIO_MMIO_COMPATIBLE],
            acpi_ids: &[],
        }),
    })
}

pub(crate) fn make_virtio_driver(
    name: &'static str,
    kind: DeviceKind,
    device_type: u32,
    bus_type: BusTypeId,
) -> BoxedDriver {
    let matcher = if bus_type == BusTypeId::PCI {
        VirtioMatcher::Pci(VirtioTypeMatcher { device_type })
    } else {
        VirtioMatcher::MmioFunction(FirmwareMatchSpec {
            // The alias is only consulted for platform-static devices; using
            // the driver name keeps this matcher from matching one by accident.
            alias: name,
            dt_compatibles: &[VIRTIO_MMIO_COMPATIBLE],
            acpi_ids: &[],
        })
    };
    BoxedDriver::new(VirtioDriver {
        name,
        kind,
        device_type,
        bus_type,
        matcher,
    })
}

macro_rules! virtio_driver_pair {
    (
        $pci_ctor:ident, $mmio_ctor:ident, $kind:expr, $vtype:expr, $pci_name:expr, $mmio_name:expr
    ) => {
        pub(crate) fn $pci_ctor() -> BoxedDriver {
            make_virtio_driver($pci_name, $kind, $vtype, BusTypeId::PCI)
        }

        pub(crate) fn $mmio_ctor() -> BoxedDriver {
            make_virtio_driver($mmio_name, $kind, $vtype, BusTypeId::PLATFORM)
        }
    };
}

#[cfg(feature = "virtio-net")]
virtio_driver_pair!(
    virtio_net_pci_descriptor,
    virtio_net_mmio_descriptor,
    DeviceKind::Net,
    virtio_type::NET,
    "virtio-net-pci",
    "virtio-net-mmio"
);

#[cfg(feature = "virtio-blk")]
virtio_driver_pair!(
    virtio_blk_pci_descriptor,
    virtio_blk_mmio_descriptor,
    DeviceKind::Block,
    virtio_type::BLOCK,
    "virtio-blk-pci",
    "virtio-blk-mmio"
);

#[cfg(feature = "virtio-gpu")]
virtio_driver_pair!(
    virtio_gpu_pci_descriptor,
    virtio_gpu_mmio_descriptor,
    DeviceKind::Display,
    virtio_type::GPU,
    "virtio-gpu-pci",
    "virtio-gpu-mmio"
);

#[cfg(feature = "virtio-input")]
virtio_driver_pair!(
    virtio_input_pci_descriptor,
    virtio_input_mmio_descriptor,
    DeviceKind::Input,
    virtio_type::INPUT,
    "virtio-input-pci",
    "virtio-input-mmio"
);

#[cfg(feature = "virtio-socket")]
virtio_driver_pair!(
    virtio_vsock_pci_descriptor,
    virtio_vsock_mmio_descriptor,
    DeviceKind::Vsock,
    virtio_type::VSOCK,
    "virtio-vsock-pci",
    "virtio-vsock-mmio"
);

#[cfg(feature = "virtio-9p")]
virtio_driver_pair!(
    virtio_9p_pci_descriptor,
    virtio_9p_mmio_descriptor,
    DeviceKind::Fs9p,
    virtio_type::NINEP,
    "virtio-9p-pci",
    "virtio-9p-mmio"
);

#[cfg(feature = "virtio-rng")]
virtio_driver_pair!(
    virtio_rng_pci_descriptor,
    virtio_rng_mmio_descriptor,
    DeviceKind::Hwrng,
    virtio_type::RNG,
    "virtio-rng-pci",
    "virtio-rng-mmio"
);

#[cfg(feature = "virtio-pvclock")]
pub(crate) fn virtio_pvclock_pci_descriptor() -> BoxedDriver {
    make_virtio_driver(
        "virtio-pvclock-pci",
        DeviceKind::Clock,
        virtio_type::PVCLOCK,
        BusTypeId::PCI,
    )
}

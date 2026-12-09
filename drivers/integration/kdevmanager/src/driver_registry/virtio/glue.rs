// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! VirtIO device probing and HAL integration.
#[cfg(any(
    feature = "virtio-net",
    feature = "virtio-socket",
    feature = "virtio-9p"
))]
use alloc::boxed::Box;
// The shared HAL implementation (all feature configs) maps DMA and MMIO.
use core::ptr::NonNull;

use cfg_if::cfg_if;
#[cfg(any(
    feature = "virtio-net",
    feature = "virtio-socket",
    feature = "virtio-9p"
))]
use driver_base::{DriverError, DriverResult};
use driver_os_api::{DmaAllocation, DmaDirection, DmaMapping, DmaOp, DmaSpec, MmioOp, MmioRegion};
use virtio::{BufferDirection, PhysAddr, VirtIoHal};

cfg_if! {
    if #[cfg(feature = "virtio-net")] {
        pub(super) struct VirtIoNet;

        impl VirtIoNet {
            pub(super) fn try_new<T: virtio::Transport + Send + 'static>(
                transport: T,
                irq: Option<driver_os_api::IrqResource>,
                dma_view: Option<driver_os_api::DmaInfo>,
            ) -> DriverResult<kclass::prelude::NetDeviceImpl> {
                Self::try_new_with_config_irq(
                    transport,
                    irq,
                    None,
                    dma_view,
                    virtio::ops_shell::InterruptDelivery::SharedIsrFanout,
                )
            }

            /// Creates a network device with an optional dedicated
            /// configuration IRQ (PCI MSI-X vector; the QUEUE interrupt is
            /// registered by the shell inside find_vqs since c4).
            ///
            /// Call in sleepable task context without device locks. The
            /// installed configuration callback runs in hard-IRQ context
            /// and acquires the device state's SpinNoIrq lock.
            pub(super) fn try_new_with_config_irq<T: virtio::Transport + Send + 'static>(
                transport: T,
                irq: Option<driver_os_api::IrqResource>,
                config_irq: Option<driver_os_api::IrqResource>,
                dma_view: Option<driver_os_api::DmaInfo>,
                delivery: virtio::ops_shell::InterruptDelivery,
            ) -> DriverResult<kclass::prelude::NetDeviceImpl> {
                let provider = crate::resource::resource_provider();
                // register_config_irq is a concrete-method step: run it
                // inside each arm before erasing into the trait object.
                macro_rules! finish {
                    ($device:expr) => {{
                        let mut device = $device;
                        if let Some(irq) = config_irq {
                            device.register_config_irq(irq, provider)?;
                        }
                        Box::new(device) as kclass::prelude::NetDeviceImpl
                    }};
                }
                let device = match super::device_ops::dma_backend_or_degrade(dma_view)? {
                    Some(backend) => {
                        let ops = virtio::ops_shell::OpsShell::<
                            T,
                            VirtIoHalImpl,
                            virtio::DeviceDmaBackend,
                            { super::device_ops::NET_QUEUE_DEPTH },
                        >::new(transport, irq, backend, provider)
                            .with_interrupt_delivery(delivery);
                        finish!(virtio::VirtIoNetDev::<
                            _,
                            { super::device_ops::NET_QUEUE_DEPTH },
                        >::try_new(ops)?)
                    }
                    None => {
                        // Named load refusal (MS-H-1a): missing view, or an
                        // identity view the device backend rejects
                        // (non-coherent). The legacy silent-degrade arm is
                        // retired; the descriptor pairs this line with the
                        // lifecycle probe-failure log naming device and
                        // slot. Recovery is a firmware declaration (DT
                        // dma-coherent) or a board-proven platform default,
                        // never a backend that skips cache maintenance.
                        log::error!(
                            "virtio-net: refusing load — no drivable DMA view (missing or \
                             non-coherent)"
                        );
                        return Err(DriverError::Unsupported);
                    }
                };
                Ok(device)
            }
        }
    }
}

cfg_if! {
    if #[cfg(feature = "virtio-9p")] {
        pub(super) struct VirtIo9p;

        impl VirtIo9p {
            pub(super) fn try_new<T: virtio::Transport + Send + 'static>(
                transport: T,
                _irq: Option<driver_os_api::IrqResource>,
                dma_view: Option<driver_os_api::DmaInfo>,
            ) -> DriverResult<kclass::prelude::Virtio9pDeviceImpl> {
                // Polled device: the shell is built with NO interrupt
                // resource (find_vqs Polled registers nothing regardless,
                // the None resource keeps that intent visible here).
                let provider = crate::resource::resource_provider();
                if let Some(backend) = super::device_ops::dma_backend_or_degrade(dma_view)? {
                    let ops = virtio::ops_shell::OpsShell::<
                        T,
                        VirtIoHalImpl,
                        virtio::DeviceDmaBackend,
                        { virtio::P9_QUEUE_DEPTH },
                    >::new(transport, None, backend, provider);
                    Ok(Box::new(virtio::VirtIo9pDev::<_>::try_new(ops)?))
                } else {
                    // Named load refusal (see the net arm).
                    log::error!(
                        "virtio-9p: refusing load — no drivable DMA view (missing or \
                         non-coherent)"
                    );
                    Err(DriverError::Unsupported)
                }
            }
        }
    }
}

use memaddr::PAGE_SIZE_4K;
pub(super) struct VirtIoHalImpl;

// SAFETY: `VirtIoHal` requires that DMA buffers handed to the device are
// valid for the device's view of memory and stay alive until `dma_dealloc`
// is called, that MMIO physical-to-virtual translations produce valid kernel
// mappings of the MMIO window, and that `share` / `unshare` keep CPU and
// device views of a buffer coherent.
//
// This implementation upholds those invariants by routing every operation
// through the `driver_os_api` provider rather than x-kernel APIs directly:
// * `dma_alloc` / `dma_dealloc` use `alloc_coherent` / `free_coherent`, which
//   return a paired (`cpu_addr`, `bus_addr`) for the same region and free it
//   in one call;
// * `mmio_phys_to_virt` uses `map_mmio`, which installs (or reuses) a kernel
//   mapping covering the requested MMIO range before returning a virtual
//   pointer;
// * `share` / `unshare` use `map_streaming` / `unmap_streaming`, which perform
//   the cache maintenance and IOMMU bookkeeping required to keep CPU and
//   device views in sync for the requested `BufferDirection`.
const fn hal_direction(direction: BufferDirection) -> DmaDirection {
    match direction {
        BufferDirection::DriverToDevice => DmaDirection::DriverToDevice,
        BufferDirection::DeviceToDriver => DmaDirection::DeviceToDriver,
        BufferDirection::Both => DmaDirection::Bidirectional,
    }
}

// SAFETY: every method routes hardware access through the `driver_os_api`
// provider, so the HAL holds no x-kernel state; DMA / MMIO ownership
// invariants are delegated to the installed provider.
unsafe impl VirtIoHal for VirtIoHalImpl {
    fn dma_alloc(
        pages: usize,
        _direction: BufferDirection,
        _access_platform: bool,
    ) -> (PhysAddr, NonNull<u8>) {
        let size = pages * PAGE_SIZE_4K;
        let spec = DmaSpec::new(size, PAGE_SIZE_4K);
        match crate::resource::resource_provider().alloc_coherent(spec) {
            Ok(alloc) => {
                let cpu_ptr = alloc.cpu_addr as *mut u8;
                // SAFETY: `alloc.cpu_addr` was just returned by the provider and
                // points to `size` bytes of valid, exclusively-owned DMA memory.
                // Zeroing prevents the device from reading stale kernel data.
                unsafe { core::ptr::write_bytes(cpu_ptr, 0, size) };
                // Ownership of the allocation is handed to the virtio transport
                // and returned via `dma_dealloc`. We deliberately do NOT wrap it
                // in `CoherentMem` (whose Drop would free it on return).
                let paddr = alloc.bus_addr as PhysAddr;
                #[expect(
                    clippy::expect_used,
                    reason = "CG-021-no-panic-on-reachable-failure: The resource-provider \
                              contract guarantees a non-null CPU address on successful DMA \
                              allocation or MMIO mapping"
                )]
                let ptr = NonNull::new(cpu_ptr).expect("dma allocation stored a null CPU address");
                (paddr, ptr)
            }
            Err(err) => {
                log::error!("dma_alloc failed: pages={}, error={:?}", pages, err);
                (0, NonNull::dangling())
            }
        }
    }

    unsafe fn dma_dealloc(
        paddr: PhysAddr,
        vaddr: NonNull<u8>,
        pages: usize,
        _access_platform: bool,
    ) -> i32 {
        let spec = DmaSpec::new(pages * PAGE_SIZE_4K, PAGE_SIZE_4K);
        crate::resource::resource_provider().free_coherent(DmaAllocation {
            cpu_addr: vaddr.as_ptr() as usize,
            bus_addr: paddr,
            spec,
        });
        0
    }

    #[inline]
    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        let region = MmioRegion {
            base: paddr as usize,
            size,
        };
        match crate::resource::resource_provider().map_mmio(region, "virtio-hal") {
            Ok(m) =>
            {
                #[expect(
                    clippy::expect_used,
                    reason = "CG-021-no-panic-on-reachable-failure: The resource-provider \
                              contract guarantees a non-null CPU address on successful DMA \
                              allocation or MMIO mapping"
                )]
                NonNull::new(m.vaddr as *mut u8)
                    .expect("virtio mmio mapping stored a null virtual address")
            }
            #[expect(
                clippy::panic,
                reason = "CG-021-no-panic-on-reachable-failure: TODO(cg): map_mmio can fail with \
                          NoMemory, InvalidResource or MappingFailed during a fallible PCI probe, \
                          but this VirtIO HAL callback can only return a pointer; pre-map the \
                          MMIO regions before constructing the transport and fail the probe on \
                          mapping errors"
            )]
            Err(err) => {
                log::error!(
                    "virtio mmio_phys_to_virt failed: paddr={:#x}, size={:#x}, err={:?}",
                    paddr,
                    size,
                    err
                );
                panic!("virtio mmio_phys_to_virt failed")
            }
        }
    }

    #[inline]
    unsafe fn share(
        buffer: NonNull<[u8]>,
        direction: BufferDirection,
        _access_platform: bool,
    ) -> PhysAddr {
        match crate::resource::resource_provider().map_streaming(buffer, hal_direction(direction)) {
            Ok(m) => m.bus_addr as PhysAddr,
            Err(err) => {
                log::error!("virtio share failed: err={:?}", err);
                0
            }
        }
    }

    #[inline]
    unsafe fn unshare(
        paddr: PhysAddr,
        buffer: NonNull<[u8]>,
        direction: BufferDirection,
        _access_platform: bool,
    ) {
        if paddr == 0 {
            return;
        }

        let dir = hal_direction(direction);
        let p = crate::resource::resource_provider();
        // SAFETY: `buffer` is valid (caller contract); `paddr` / `buffer` come
        // from a prior `share` call, so reconstructing the mapping reverses it.
        let slice = unsafe { buffer.as_ref() };
        let cpu_addr = NonNull::from(slice).cast::<u8>();
        p.unmap_streaming(DmaMapping {
            cpu_addr: cpu_addr.as_ptr() as usize,
            bus_addr: paddr,
            len: slice.len(),
            direction: dir,
        });
    }
}

unittest::path_mod_test!(
    virtio_glue_unittest,
    "../../../ut-tests/virtio_glue_unittest.rs"
);

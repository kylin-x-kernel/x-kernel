//! PCI transport for VirtIO.
//!
//! Supports the modern (virtio 1.0) capability-based layout. The common and
//! device configuration structures must live in memory BARs; the queue notify
//! region and ISR status may live in either a memory BAR or an x86 I/O BAR
//! ("modern PIO notify", as used by the Android emulator ranchu board). I/O-BAR
//! notify/ISR is resolved to port accesses on x86_64; other architectures reject
//! I/O BARs at construction.

pub mod bus;

#[cfg(feature = "alloc")]
use alloc::vec::Vec;
use core::{
    mem::{align_of, size_of},
    ops::Deref,
    ptr::NonNull,
};

use safe_mmio::{
    UniqueMmioPointer, field, field_shared,
    fields::{ReadOnly, ReadPure, ReadPureWrite, WriteOnly},
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use self::bus::{
    ConfigurationAccess, DeviceFunction, DeviceFunctionInfo, PCI_CAP_ID_VNDR, PciError, PciRoot,
};
use super::{DeviceStatus, DeviceType, Doorbell, Transport};
use crate::{
    Error,
    hal::{Hal, PhysAddr},
    transport::InterruptStatus,
};

/// The PCI vendor ID for VirtIO devices.
pub const VIRTIO_VENDOR_ID: u16 = 0x1af4;

/// The offset to add to a VirtIO device ID to get the corresponding PCI device ID.
const PCI_DEVICE_ID_OFFSET: u16 = 0x1040;

const TRANSITIONAL_NETWORK: u16 = 0x1000;
const TRANSITIONAL_BLOCK: u16 = 0x1001;
const TRANSITIONAL_MEMORY_BALLOONING: u16 = 0x1002;
const TRANSITIONAL_CONSOLE: u16 = 0x1003;
const TRANSITIONAL_SCSI_HOST: u16 = 0x1004;
const TRANSITIONAL_ENTROPY_SOURCE: u16 = 0x1005;
const TRANSITIONAL_9P_TRANSPORT: u16 = 0x1009;

/// The offset of the bar field within `virtio_pci_cap`.
pub(crate) const CAP_BAR_OFFSET: u8 = 4;
/// The offset of the offset field with `virtio_pci_cap`.
pub(crate) const CAP_BAR_OFFSET_OFFSET: u8 = 8;
/// The offset of the `length` field within `virtio_pci_cap`.
pub(crate) const CAP_LENGTH_OFFSET: u8 = 12;
/// The offset of the`notify_off_multiplier` field within `virtio_pci_notify_cap`.
pub(crate) const CAP_NOTIFY_OFF_MULTIPLIER_OFFSET: u8 = 16;

/// Common configuration.
pub const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
/// Notifications.
pub const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
/// ISR Status.
pub const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
/// Device specific configuration.
pub const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

pub(crate) fn device_type(pci_device_id: u16) -> Option<DeviceType> {
    match pci_device_id {
        TRANSITIONAL_NETWORK => Some(DeviceType::Network),
        TRANSITIONAL_BLOCK => Some(DeviceType::Block),
        TRANSITIONAL_MEMORY_BALLOONING => Some(DeviceType::MemoryBalloon),
        TRANSITIONAL_CONSOLE => Some(DeviceType::Console),
        TRANSITIONAL_SCSI_HOST => Some(DeviceType::ScsiHost),
        TRANSITIONAL_ENTROPY_SOURCE => Some(DeviceType::EntropySource),
        TRANSITIONAL_9P_TRANSPORT => Some(DeviceType::_9P),
        id if id >= PCI_DEVICE_ID_OFFSET => DeviceType::try_from(id - PCI_DEVICE_ID_OFFSET).ok(),
        _ => None,
    }
}

/// Returns the type of VirtIO device to which the given PCI vendor and device ID corresponds, or
/// `None` if it is not a recognised VirtIO device.
pub fn virtio_device_type(device_function_info: &DeviceFunctionInfo) -> Option<DeviceType> {
    if device_function_info.vendor_id == VIRTIO_VENDOR_ID {
        device_type(device_function_info.device_id)
    } else {
        None
    }
}

/// The queue notification region of a VirtIO PCI device.
///
/// Modern virtio-pci normally places the notify region in a memory BAR, but some
/// hosts (notably the Android emulator `ranchu` board) place it in an I/O BAR
/// ("modern PIO notify"). Both forms write the queue index as a 16-bit value at
/// `notify_off_multiplier * queue_notify_off`; only the access mechanism differs.
#[derive(Debug)]
enum NotifyRegion {
    /// Notify region mapped through a memory BAR.
    Mmio(UniqueMmioPointer<'static, [WriteOnly<u16>]>),
    /// Notify region decoded as x86 I/O ports; `port_base` is the BAR's I/O address.
    Io {
        /// I/O port address of the first notify slot.
        port_base: u16,
    },
}

/// The ISR status register of a VirtIO PCI device, in a memory or I/O BAR.
#[derive(Debug)]
enum IsrRegion {
    /// ISR mapped through a memory BAR.
    Mmio(UniqueMmioPointer<'static, ReadOnly<u8>>),
    /// ISR decoded as an x86 I/O port.
    Io {
        /// I/O port address of the ISR status byte.
        port: u16,
    },
}

/// Writes a 16-bit value to an x86 I/O port.
///
/// # Safety
///
/// The caller must own the target I/O port and have permission to perform the
/// access; `port` must be a valid device register.
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn io_outw(port: u16, value: u16) {
    // SAFETY: the caller promised ownership of `port`; `out dx, ax` only writes
    // the addressed I/O port and clobbers no memory.
    unsafe {
        core::arch::asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Reads an 8-bit value from an x86 I/O port.
///
/// # Safety
///
/// The caller must own the target I/O port and have permission to perform the
/// access; `port` must be a valid device register.
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn io_inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: the caller promised ownership of `port`; `in al, dx` only reads
    // the addressed I/O port and clobbers no memory.
    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            lateout("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Returns the I/O port address of an I/O BAR, or an error if it is not a
/// allocated I/O BAR. Used for notify/ISR regions that the host decodes as ports.
fn io_bar_port<C: ConfigurationAccess>(
    root: &mut PciRoot<C>,
    device_function: DeviceFunction,
    bar: u8,
) -> Result<u16, VirtioPciError> {
    let bar_info = root
        .bar_info(device_function, bar)?
        .ok_or(VirtioPciError::BarNotAllocated(bar))?;
    match bar_info {
        bus::BarInfo::IO { address, .. } => {
            if address == 0 {
                return Err(VirtioPciError::BarNotAllocated(bar));
            }
            u16::try_from(address).map_err(|_| VirtioPciError::IoBarAddressOutOfRange(address))
        }
        _ => Err(VirtioPciError::UnexpectedIoBar),
    }
}

/// PCI transport for VirtIO.
///
/// Ref: 4.1 Virtio Over PCI Bus
#[derive(Debug)]
pub struct PciTransport {
    device_type: DeviceType,
    /// The bus, device and function identifier for the VirtIO device.
    device_function: DeviceFunction,
    /// The common configuration structure within some BAR.
    common_cfg: UniqueMmioPointer<'static, CommonCfg>,
    /// The start of the queue notification region within some BAR.
    notify_region: NotifyRegion,
    notify_off_multiplier: u32,
    /// Queue setup caches register offsets so a kick needs no common-config MMIO.
    #[cfg(feature = "alloc")]
    queue_notify_indices: Vec<Option<usize>>,
    /// The ISR status register within some BAR.
    isr_status: IsrRegion,
    /// The VirtIO device-specific configuration within some BAR.
    config_space: Option<UniqueMmioPointer<'static, [u32]>>,
}

impl PciTransport {
    // queue_select must already identify the queue whose configuration is read.
    fn selected_queue_notify_index(&self) -> usize {
        let queue_notify_off = field_shared!(self.common_cfg, queue_notify_off).read();
        let offset_bytes = usize::from(queue_notify_off) * self.notify_off_multiplier as usize;
        offset_bytes / size_of::<u16>()
    }

    /// Construct a new PCI VirtIO device driver for the given device function on the given PCI
    /// root controller.
    ///
    /// The PCI device must already have had its BARs allocated.
    pub fn new<H: Hal, C: ConfigurationAccess>(
        root: &mut PciRoot<C>,
        device_function: DeviceFunction,
    ) -> Result<Self, VirtioPciError> {
        let device_vendor = root.configuration_access.read_word(device_function, 0);
        let device_id = (device_vendor >> 16) as u16;
        let vendor_id = device_vendor as u16;
        if vendor_id != VIRTIO_VENDOR_ID {
            return Err(VirtioPciError::InvalidVendorId(vendor_id));
        }
        let device_type =
            device_type(device_id).ok_or(VirtioPciError::InvalidDeviceId(device_id))?;

        // Find the PCI capabilities we need.
        let mut common_cfg = None;
        let mut notify_cfg = None;
        let mut notify_off_multiplier = 0;
        let mut isr_cfg = None;
        let mut device_cfg = None;
        for capability in root.capabilities(device_function) {
            if capability.id != PCI_CAP_ID_VNDR {
                continue;
            }
            let cap_len = capability.private_header as u8;
            let cfg_type = (capability.private_header >> 8) as u8;
            if cap_len < 16 {
                continue;
            }
            let struct_info = VirtioCapabilityInfo {
                bar: root
                    .configuration_access
                    .read_word(device_function, capability.offset + CAP_BAR_OFFSET)
                    as u8,
                offset: root
                    .configuration_access
                    .read_word(device_function, capability.offset + CAP_BAR_OFFSET_OFFSET),
                length: root
                    .configuration_access
                    .read_word(device_function, capability.offset + CAP_LENGTH_OFFSET),
            };

            match cfg_type {
                VIRTIO_PCI_CAP_COMMON_CFG if common_cfg.is_none() => {
                    common_cfg = Some(struct_info);
                }
                VIRTIO_PCI_CAP_NOTIFY_CFG if cap_len >= 20 && notify_cfg.is_none() => {
                    notify_cfg = Some(struct_info);
                    notify_off_multiplier = root.configuration_access.read_word(
                        device_function,
                        capability.offset + CAP_NOTIFY_OFF_MULTIPLIER_OFFSET,
                    );
                }
                VIRTIO_PCI_CAP_ISR_CFG if isr_cfg.is_none() => {
                    isr_cfg = Some(struct_info);
                }
                VIRTIO_PCI_CAP_DEVICE_CFG if device_cfg.is_none() => {
                    device_cfg = Some(struct_info);
                }
                _ => {}
            }
        }

        let common_cfg = get_bar_region::<H, _, _>(
            root,
            device_function,
            &common_cfg.ok_or(VirtioPciError::MissingCommonConfig)?,
        )?;
        // SAFETY: `get_bar_region` should always return a valid MMIO region, assuming the PCI root
        // is behaving.
        let common_cfg = unsafe { UniqueMmioPointer::new(common_cfg) };

        let notify_cfg = notify_cfg.ok_or(VirtioPciError::MissingNotifyConfig)?;
        if notify_off_multiplier % 2 != 0 {
            return Err(VirtioPciError::InvalidNotifyOffMultiplier(
                notify_off_multiplier,
            ));
        }
        let notify_region =
            match get_bar_region_slice::<H, _, _>(root, device_function, &notify_cfg) {
                // SAFETY: `get_bar_region` returned a valid MMIO region, assuming the PCI root is
                // behaving.
                Ok(ptr) => NotifyRegion::Mmio(unsafe { UniqueMmioPointer::new(ptr) }),
                // Some hosts (ranchu) decode the notify region as an I/O BAR ("modern PIO notify").
                Err(VirtioPciError::UnexpectedIoBar) => {
                    #[cfg(target_arch = "x86_64")]
                    {
                        let port = io_bar_port(root, device_function, notify_cfg.bar)?;
                        NotifyRegion::Io {
                            port_base: port.wrapping_add(notify_cfg.offset as u16),
                        }
                    }
                    #[cfg(not(target_arch = "x86_64"))]
                    {
                        return Err(VirtioPciError::UnexpectedIoBar);
                    }
                }
                Err(err) => return Err(err),
            };

        let isr_cfg = isr_cfg.ok_or(VirtioPciError::MissingIsrConfig)?;
        let isr_status = match get_bar_region::<H, _, _>(root, device_function, &isr_cfg) {
            // SAFETY: `get_bar_region` returned a valid MMIO region, assuming the PCI root is
            // behaving.
            Ok(ptr) => IsrRegion::Mmio(unsafe { UniqueMmioPointer::new(ptr) }),
            Err(VirtioPciError::UnexpectedIoBar) => {
                #[cfg(target_arch = "x86_64")]
                {
                    let port = io_bar_port(root, device_function, isr_cfg.bar)?;
                    IsrRegion::Io {
                        port: port.wrapping_add(isr_cfg.offset as u16),
                    }
                }
                #[cfg(not(target_arch = "x86_64"))]
                {
                    return Err(VirtioPciError::UnexpectedIoBar);
                }
            }
            Err(err) => return Err(err),
        };

        let config_space = if let Some(device_cfg) = device_cfg {
            // SAFETY: `get_bar_region_slice` should always return a valid MMIO region, assuming the
            // PCI root is behaving.
            Some(unsafe {
                UniqueMmioPointer::new(get_bar_region_slice::<H, _, _>(
                    root,
                    device_function,
                    &device_cfg,
                )?)
            })
        } else {
            None
        };

        Ok(Self {
            device_type,
            device_function,
            common_cfg,
            notify_region,
            notify_off_multiplier,
            #[cfg(feature = "alloc")]
            queue_notify_indices: Vec::new(),
            isr_status,
            config_space,
        })
    }
}

impl Transport for PciTransport {
    fn device_type(&self) -> DeviceType {
        self.device_type
    }

    fn read_device_features(&mut self) -> u64 {
        field!(self.common_cfg, device_feature_select).write(0);
        let mut device_features_bits = field_shared!(self.common_cfg, device_feature).read() as u64;
        field!(self.common_cfg, device_feature_select).write(1);
        device_features_bits |=
            (field_shared!(self.common_cfg, device_feature).read() as u64) << 32;
        device_features_bits
    }

    fn write_driver_features(&mut self, driver_features: u64) {
        field!(self.common_cfg, driver_feature_select).write(0);
        field!(self.common_cfg, driver_feature).write(driver_features as u32);
        field!(self.common_cfg, driver_feature_select).write(1);
        field!(self.common_cfg, driver_feature).write((driver_features >> 32) as u32);
    }

    fn max_queue_size(&mut self, queue: u16) -> u32 {
        field!(self.common_cfg, queue_select).write(queue);
        field_shared!(self.common_cfg, queue_size).read().into()
    }

    fn notify(&mut self, queue: u16) {
        #[cfg(feature = "alloc")]
        let cached = self
            .queue_notify_indices
            .get(usize::from(queue))
            .copied()
            .flatten();
        #[cfg(not(feature = "alloc"))]
        let cached = None;
        let index = cached.unwrap_or_else(|| {
            field!(self.common_cfg, queue_select).write(queue);
            self.selected_queue_notify_index()
        });
        match &mut self.notify_region {
            NotifyRegion::Mmio(region) => {
                region.get(index).unwrap().write(queue);
                // G43: flush the posted notify write so the device observes the
                // doorbell synchronously; see `Doorbell::ring`. The notify slot is
                // write-only, so read a readable register of the same device
                // (config_generation, no side effect) to flush posted writes per
                // the PCI ordering model.
                let _ = field_shared!(self.common_cfg, config_generation).read();
            }
            #[cfg(target_arch = "x86_64")]
            NotifyRegion::Io { port_base } => {
                // Each notify slot is a 16-bit write at `index * 2` bytes into the region.
                let port = port_base.wrapping_add((index as u16).wrapping_mul(2));
                // SAFETY: `port` is within the device's allocated I/O BAR notify region, which
                // this transport owns; the write kicks the selected queue.
                unsafe { io_outw(port, queue) };
                // G43: read back the notify port to flush the posted write to the
                // device (the port is write-only; the value is discarded).
                // SAFETY: `port` is the same allocated notify port owned by this
                // transport; reading it has no side effect beyond flushing posted writes.
                unsafe {
                    let _ = io_inb(port);
                }
            }
            // The I/O variant is only constructed on x86_64 (other arches reject I/O BARs at
            // construction), so this arm is unreachable elsewhere.
            #[cfg(not(target_arch = "x86_64"))]
            NotifyRegion::Io { .. } => {}
        }
    }

    fn doorbell(&mut self, queue: u16) -> Option<Doorbell> {
        // The notify index is cached at queue setup; resolve it the same way
        // `notify` does so the doorbell addresses the identical slot.
        #[cfg(feature = "alloc")]
        let cached = self
            .queue_notify_indices
            .get(usize::from(queue))
            .copied()
            .flatten();
        #[cfg(not(feature = "alloc"))]
        let cached = None;
        let index = cached.unwrap_or_else(|| {
            field!(self.common_cfg, queue_select).write(queue);
            self.selected_queue_notify_index()
        });
        match &mut self.notify_region {
            NotifyRegion::Mmio(region) => {
                // SAFETY: `region` is the mapped notify region owned by this
                // transport; `index` is the queue's slot (u16 stride, matching
                // `notify`'s `region.get(index)`). The resulting address is a
                // valid notify slot for the device lifetime.
                let addr = unsafe { (region.ptr_mut() as *mut u16).add(index) };
                Some(Doorbell::Mmio { addr })
            }
            #[cfg(target_arch = "x86_64")]
            NotifyRegion::Io { port_base } => Some(Doorbell::Io {
                port: port_base.wrapping_add((index as u16).wrapping_mul(2)),
            }),
            #[cfg(not(target_arch = "x86_64"))]
            NotifyRegion::Io { .. } => None,
        }
    }

    fn get_status(&self) -> DeviceStatus {
        let status = field_shared!(self.common_cfg, device_status).read();
        DeviceStatus::from_bits_truncate(status.into())
    }

    fn set_status(&mut self, status: DeviceStatus) {
        #[cfg(feature = "alloc")]
        if status.is_empty() {
            // Queue configuration may change across a device reset.
            self.queue_notify_indices.clear();
        }
        field!(self.common_cfg, device_status).write(status.bits() as u8);
    }

    fn reset(&mut self) {
        // Writing 0 to device_status resets the device. Wait for the readback
        // to flush the status write and device writes; the device-side stop is
        // the release precondition. Host IRQ callbacks are separate.
        self.set_status(DeviceStatus::empty());
        while self.get_status() != DeviceStatus::empty() {}
    }

    fn set_guest_page_size(&mut self, _guest_page_size: u32) {
        // No-op, the PCI transport doesn't care.
    }

    fn requires_legacy_layout(&self) -> bool {
        false
    }

    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        field!(self.common_cfg, queue_select).write(queue);
        field!(self.common_cfg, queue_size).write(size as u16);
        field!(self.common_cfg, queue_desc).write(descriptors);
        field!(self.common_cfg, queue_driver).write(driver_area);
        field!(self.common_cfg, queue_device).write(device_area);
        #[cfg(feature = "alloc")]
        {
            let index = self.selected_queue_notify_index();
            let slot = usize::from(queue);
            if self.queue_notify_indices.len() <= slot {
                self.queue_notify_indices.resize(slot + 1, None);
            }
            self.queue_notify_indices[slot] = Some(index);
        }
        field!(self.common_cfg, queue_enable).write(1);
    }

    fn queue_unset(&mut self, _queue: u16) {
        // The VirtIO spec doesn't allow queues to be unset once they have been set up for the PCI
        // transport, so this is a no-op.
    }

    fn queue_used(&mut self, queue: u16) -> bool {
        field!(self.common_cfg, queue_select).write(queue);
        field_shared!(self.common_cfg, queue_enable).read() == 1
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        // Reading the ISR status resets it to 0 and causes the device to de-assert the interrupt.
        let isr_status = match &mut self.isr_status {
            IsrRegion::Mmio(ptr) => ptr.read(),
            #[cfg(target_arch = "x86_64")]
            IsrRegion::Io { port } => {
                // SAFETY: `port` is the device's allocated I/O BAR ISR register, which this
                // transport owns; reading it acknowledges the interrupt.
                unsafe { io_inb(*port) }
            }
            // The I/O variant is only constructed on x86_64; unreachable elsewhere.
            #[cfg(not(target_arch = "x86_64"))]
            IsrRegion::Io { .. } => 0,
        };
        InterruptStatus::from_bits_retain(isr_status.into())
    }

    fn read_config_generation(&self) -> u32 {
        field_shared!(self.common_cfg, config_generation)
            .read()
            .into()
    }

    fn read_config_space<T: FromBytes + IntoBytes>(&self, offset: usize) -> Result<T, Error> {
        assert!(
            align_of::<T>() <= 4,
            "Driver expected config space alignment of {} bytes, but VirtIO only guarantees 4 \
             byte alignment.",
            align_of::<T>()
        );
        assert_eq!(offset % align_of::<T>(), 0);

        let config_space = self
            .config_space
            .as_ref()
            .ok_or(Error::ConfigSpaceMissing)?;
        if config_space.len() * size_of::<u32>() < offset + size_of::<T>() {
            Err(Error::ConfigSpaceTooSmall)
        } else {
            // SAFETY: If we have a config space pointer it must be valid for its length, and we
            // just checked that the offset and size of the access was within the length and
            // properly aligned. Reading the config space shouldn't have side-effects.
            unsafe {
                let ptr = config_space.ptr().cast::<T>().byte_add(offset);
                Ok(config_space
                    .deref()
                    .child(NonNull::new(ptr.cast_mut()).unwrap())
                    .read_unsafe())
            }
        }
    }

    fn write_config_space<T: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: T,
    ) -> Result<(), Error> {
        assert!(
            align_of::<T>() <= 4,
            "Driver expected config space alignment of {} bytes, but VirtIO only guarantees 4 \
             byte alignment.",
            align_of::<T>()
        );
        assert_eq!(offset % align_of::<T>(), 0);

        let config_space = self
            .config_space
            .as_mut()
            .ok_or(Error::ConfigSpaceMissing)?;
        if config_space.len() * size_of::<u32>() < offset + size_of::<T>() {
            Err(Error::ConfigSpaceTooSmall)
        } else {
            // SAFETY: If we have a config space pointer it must be valid for its length, and we
            // just checked that the offset and size of the access was within the length and
            // properly aligned.
            unsafe {
                let ptr = config_space.ptr_nonnull().cast::<T>().byte_add(offset);
                config_space.child(ptr).write_unsafe(value);
            }
            Ok(())
        }
    }
}

// SAFETY: MMIO can be done from any thread or CPU core.
unsafe impl Send for PciTransport {}

// SAFETY: `&PciTransport` only allows MMIO reads or getting the config space, both of which are
// fine to happen concurrently on different CPU cores.
unsafe impl Sync for PciTransport {}

impl Drop for PciTransport {
    fn drop(&mut self) {
        // Reset the device when the transport is dropped.
        self.reset()
    }
}

/// `virtio_pci_common_cfg`, see 4.1.4.3 "Common configuration structure layout".
#[repr(C)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct CommonCfg {
    pub device_feature_select: ReadPureWrite<u32>,
    pub device_feature: ReadPure<u32>,
    pub driver_feature_select: ReadPureWrite<u32>,
    pub driver_feature: ReadPureWrite<u32>,
    pub msix_config: ReadPureWrite<u16>,
    pub num_queues: ReadPure<u16>,
    pub device_status: ReadPureWrite<u8>,
    pub config_generation: ReadPure<u8>,
    pub queue_select: ReadPureWrite<u16>,
    pub queue_size: ReadPureWrite<u16>,
    pub queue_msix_vector: ReadPureWrite<u16>,
    pub queue_enable: ReadPureWrite<u16>,
    pub queue_notify_off: ReadPureWrite<u16>,
    pub queue_desc: ReadPureWrite<u64>,
    pub queue_driver: ReadPureWrite<u64>,
    pub queue_device: ReadPureWrite<u64>,
}

/// Information about a VirtIO structure within some BAR, as provided by a `virtio_pci_cap`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct VirtioCapabilityInfo {
    /// The bar in which the structure can be found.
    pub bar: u8,
    /// The offset within the bar.
    pub offset: u32,
    /// The length in bytes of the structure within the bar.
    pub length: u32,
}

fn get_bar_region<H: Hal, T, C: ConfigurationAccess>(
    root: &mut PciRoot<C>,
    device_function: DeviceFunction,
    struct_info: &VirtioCapabilityInfo,
) -> Result<NonNull<T>, VirtioPciError> {
    let bar_info = root
        .bar_info(device_function, struct_info.bar)?
        .ok_or(VirtioPciError::BarNotAllocated(struct_info.bar))?;
    let (bar_address, bar_size) = bar_info
        .memory_address_size()
        .ok_or(VirtioPciError::UnexpectedIoBar)?;
    if bar_address == 0 {
        return Err(VirtioPciError::BarNotAllocated(struct_info.bar));
    }
    if u64::from(struct_info.offset + struct_info.length) > bar_size
        || size_of::<T>() > struct_info.length as usize
    {
        return Err(VirtioPciError::BarOffsetOutOfRange);
    }
    let paddr = bar_address as PhysAddr + struct_info.offset as PhysAddr;
    // SAFETY: The paddr and size describe a valid MMIO region, at least according to the PCI bus.
    let vaddr = unsafe { H::mmio_phys_to_virt(paddr, struct_info.length as usize) };
    if !(vaddr.as_ptr() as usize).is_multiple_of(align_of::<T>()) {
        return Err(VirtioPciError::Misaligned {
            address: vaddr.as_ptr() as usize,
            alignment: align_of::<T>(),
        });
    }
    Ok(vaddr.cast())
}

fn get_bar_region_slice<H: Hal, T, C: ConfigurationAccess>(
    root: &mut PciRoot<C>,
    device_function: DeviceFunction,
    struct_info: &VirtioCapabilityInfo,
) -> Result<NonNull<[T]>, VirtioPciError> {
    let ptr = get_bar_region::<H, T, C>(root, device_function, struct_info)?;
    Ok(NonNull::slice_from_raw_parts(
        ptr,
        struct_info.length as usize / size_of::<T>(),
    ))
}

/// An error encountered initialising a VirtIO PCI transport.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum VirtioPciError {
    /// PCI device ID was not a valid VirtIO device ID.
    #[error("PCI device ID {0:#06x} was not a valid VirtIO device ID.")]
    InvalidDeviceId(u16),
    /// PCI device vender ID was not the VirtIO vendor ID.
    #[error("PCI device vender ID {0:#06x} was not the VirtIO vendor ID {VIRTIO_VENDOR_ID:#06x}.")]
    InvalidVendorId(u16),
    /// No valid `VIRTIO_PCI_CAP_COMMON_CFG` capability was found.
    #[error("No valid `VIRTIO_PCI_CAP_COMMON_CFG` capability was found.")]
    MissingCommonConfig,
    /// No valid `VIRTIO_PCI_CAP_NOTIFY_CFG` capability was found.
    #[error("No valid `VIRTIO_PCI_CAP_NOTIFY_CFG` capability was found.")]
    MissingNotifyConfig,
    /// `VIRTIO_PCI_CAP_NOTIFY_CFG` capability has a `notify_off_multiplier` that is not a multiple
    /// of 2.
    #[error(
        "`VIRTIO_PCI_CAP_NOTIFY_CFG` capability has a `notify_off_multiplier` that is not a \
         multiple of 2: {0}"
    )]
    InvalidNotifyOffMultiplier(u32),
    /// No valid `VIRTIO_PCI_CAP_ISR_CFG` capability was found.
    #[error("No valid `VIRTIO_PCI_CAP_ISR_CFG` capability was found.")]
    MissingIsrConfig,
    /// An IO BAR was provided rather than a memory BAR.
    #[error("Unexpected IO BAR (expected memory BAR).")]
    UnexpectedIoBar,
    /// An I/O BAR address does not fit the 16-bit x86 I/O port space.
    #[error("IO BAR address {0:#010x} does not fit the 16-bit I/O port space.")]
    IoBarAddressOutOfRange(u32),
    /// A BAR which we need was not allocated an address.
    #[error("Bar {0} not allocated.")]
    BarNotAllocated(u8),
    /// The offset for some capability was greater than the length of the BAR.
    #[error("Capability offset greater than BAR length.")]
    BarOffsetOutOfRange,
    /// The address was not aligned as expected.
    #[error("Address {address:#018} was not aligned to a {alignment} byte boundary as expected.")]
    Misaligned {
        /// The address in question.
        address: usize,
        /// The expected alignment in bytes.
        alignment: usize,
    },
    /// A generic PCI error,
    #[error(transparent)]
    Pci(PciError),
}

impl From<PciError> for VirtioPciError {
    fn from(error: PciError) -> Self {
        Self::Pci(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_notification_transport(test: impl FnOnce(&mut PciTransport)) {
        let mut common = CommonCfg::default();
        let mut notifications: [WriteOnly<u16>; 16] = core::array::from_fn(|_| WriteOnly(u16::MAX));
        let mut isr = ReadOnly(0u8);
        let mut transport = PciTransport {
            device_type: DeviceType::Block,
            device_function: DeviceFunction {
                bus: 0,
                device: 0,
                function: 0,
            },
            // SAFETY: these disjoint, aligned typed regions outlive transport,
            // including its reset on unwind. Only transport accesses them
            // until it is dropped, before the backing locals leave this scope.
            common_cfg: unsafe { UniqueMmioPointer::new(NonNull::from(&mut common)) },
            // SAFETY: the same scoped ownership retains all notification slots.
            notify_region: NotifyRegion::Mmio(unsafe {
                UniqueMmioPointer::new(NonNull::from(&mut notifications[..]))
            }),
            notify_off_multiplier: 4,
            #[cfg(feature = "alloc")]
            queue_notify_indices: Vec::new(),
            // SAFETY: isr is a separate live byte, exclusively lent to transport.
            isr_status: IsrRegion::Mmio(unsafe { UniqueMmioPointer::new(NonNull::from(&mut isr)) }),
            config_space: None,
        };
        test(&mut transport);
    }

    fn notification_value(transport: &mut PciTransport, index: usize) -> u16 {
        let NotifyRegion::Mmio(region) = &mut transport.notify_region else {
            panic!("test transport uses MMIO notifications");
        };
        let register = region.get(index).unwrap();
        // SAFETY: the test owns this initialized mock region, has checked the
        // slot, and performs no concurrent device access. Reading this fake
        // write-only register has no hardware side effects.
        unsafe { register.ptr().cast::<u16>().read_volatile() }
    }

    #[test]
    fn unconfigured_queue_notifications_use_register_lookup() {
        with_notification_transport(|transport| {
            field!(transport.common_cfg, queue_select).write(9);
            field!(transport.common_cfg, queue_notify_off).write(3);
            transport.notify(2);
            assert_eq!(field_shared!(transport.common_cfg, queue_select).read(), 2);
            assert_eq!(notification_value(transport, 6), 2);

            field!(transport.common_cfg, queue_notify_off).write(5);
            transport.notify(2);
            assert_eq!(notification_value(transport, 10), 2);
        });
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn configured_queue_notifications_do_not_reselect_common_configuration() {
        with_notification_transport(|transport| {
            field!(transport.common_cfg, queue_notify_off).write(3);
            transport.queue_set(0, 16, 0, 0, 0);
            field!(transport.common_cfg, queue_notify_off).write(5);
            transport.queue_set(1, 16, 0, 0, 0);

            // Simulate another queue being selected after both queues' setup.
            field!(transport.common_cfg, queue_select).write(9);
            field!(transport.common_cfg, queue_notify_off).write(7);
            transport.notify(0);
            transport.notify(1);
            transport.notify(0);

            assert_eq!(field_shared!(transport.common_cfg, queue_select).read(), 9);
            assert_eq!(notification_value(transport, 6), 0);
            assert_eq!(notification_value(transport, 10), 1);
            assert_eq!(notification_value(transport, 14), u16::MAX);
        });
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn reset_and_queue_setup_refresh_notification_offsets() {
        with_notification_transport(|transport| {
            field!(transport.common_cfg, queue_notify_off).write(3);
            transport.queue_set(0, 16, 0, 0, 0);
            transport.reset();
            field!(transport.common_cfg, queue_notify_off).write(5);
            // Reset makes the old queue unconfigured, including its cache entry.
            transport.notify(0);
            assert_eq!(notification_value(transport, 6), u16::MAX);
            assert_eq!(notification_value(transport, 10), 0);

            field!(transport.common_cfg, queue_notify_off).write(6);
            transport.queue_set(0, 16, 0, 0, 0);
            field!(transport.common_cfg, queue_select).write(9);
            field!(transport.common_cfg, queue_notify_off).write(7);
            transport.notify(0);

            assert_eq!(field_shared!(transport.common_cfg, queue_select).read(), 9);
            assert_eq!(notification_value(transport, 12), 0);
            assert_eq!(notification_value(transport, 14), u16::MAX);
        });
    }

    #[cfg(feature = "alloc")]
    #[test]
    #[should_panic]
    fn cached_notification_offset_still_checks_bar_bounds() {
        with_notification_transport(|transport| {
            field!(transport.common_cfg, queue_notify_off).write(8);
            transport.queue_set(0, 16, 0, 0, 0);
            transport.notify(0);
        });
    }

    #[test]
    fn transitional_device_ids() {
        assert_eq!(device_type(0x1000), Some(DeviceType::Network));
        assert_eq!(device_type(0x1002), Some(DeviceType::MemoryBalloon));
        assert_eq!(device_type(0x1009), Some(DeviceType::_9P));
    }

    #[test]
    fn offset_device_ids() {
        assert_eq!(device_type(0x1040), None);
        assert_eq!(device_type(0x1045), Some(DeviceType::MemoryBalloon));
        assert_eq!(device_type(0x1049), Some(DeviceType::_9P));
        assert_eq!(device_type(0x1058), Some(DeviceType::Memory));
        assert_eq!(device_type(0x1059), Some(DeviceType::Sound));
        assert_eq!(device_type(0x1060), None);
    }

    #[test]
    fn virtio_device_type_valid() {
        assert_eq!(
            virtio_device_type(&DeviceFunctionInfo {
                vendor_id: VIRTIO_VENDOR_ID,
                device_id: TRANSITIONAL_BLOCK,
                class: 0,
                subclass: 0,
                prog_if: 0,
                revision: 0,
                subsystem_vendor_id: 0,
                subsystem_device_id: 0,
                header_type: bus::HeaderType::Standard,
            }),
            Some(DeviceType::Block)
        );
    }

    #[test]
    fn virtio_device_type_invalid() {
        // Non-VirtIO vendor ID.
        assert_eq!(
            virtio_device_type(&DeviceFunctionInfo {
                vendor_id: 0x1234,
                device_id: TRANSITIONAL_BLOCK,
                class: 0,
                subclass: 0,
                prog_if: 0,
                revision: 0,
                subsystem_vendor_id: 0,
                subsystem_device_id: 0,
                header_type: bus::HeaderType::Standard,
            }),
            None
        );

        // Invalid device ID.
        assert_eq!(
            virtio_device_type(&DeviceFunctionInfo {
                vendor_id: VIRTIO_VENDOR_ID,
                device_id: 0x1040,
                class: 0,
                subclass: 0,
                prog_if: 0,
                revision: 0,
                subsystem_vendor_id: 0,
                subsystem_device_id: 0,
                header_type: bus::HeaderType::Standard,
            }),
            None
        );
    }

    /// Mock PCI CAM exposing one BAR (index 2) with a fixed address/size, used to
    /// exercise I/O-BAR notify/ISR resolution without real hardware. A write of
    /// `0xffffffff` selects the size mask (PCI BAR sizing protocol); any other
    /// write restores the address value.
    struct OneBarCam {
        bdf: DeviceFunction,
        bar_value: u32,
        bar_mask: u32,
        sizing: bool,
    }

    impl ConfigurationAccess for OneBarCam {
        fn read_word(&self, bdf: DeviceFunction, offset: u8) -> u32 {
            assert_eq!(bdf, self.bdf);
            match offset {
                0x18 => {
                    if self.sizing {
                        self.bar_mask
                    } else {
                        self.bar_value
                    }
                }
                // Status/command: decoding enabled, no capabilities list.
                0x04 => 0x0000_0003,
                _ => 0,
            }
        }

        fn write_word(&mut self, bdf: DeviceFunction, offset: u8, data: u32) {
            assert_eq!(bdf, self.bdf);
            if offset == 0x18 {
                self.sizing = data == 0xffff_ffff;
            }
        }

        unsafe fn unsafe_clone(&self) -> Self {
            // SAFETY: the mock has no shared hardware state; cloning copies the
            // fixed BAR description, which is read-only configuration data.
            Self {
                bdf: self.bdf,
                bar_value: self.bar_value,
                bar_mask: self.bar_mask,
                sizing: self.sizing,
            }
        }
    }

    fn one_bar_root(bar_value: u32, bar_mask: u32) -> PciRoot<OneBarCam> {
        PciRoot::new(OneBarCam {
            bdf: DeviceFunction {
                bus: 0,
                device: 3,
                function: 0,
            },
            bar_value,
            bar_mask,
            sizing: false,
        })
    }

    fn one_bar_bdf() -> DeviceFunction {
        DeviceFunction {
            bus: 0,
            device: 3,
            function: 0,
        }
    }

    #[test]
    fn io_bar_port_returns_allocated_io_address() {
        // 4-byte I/O BAR at port 0xC110 (bit 0 marks I/O space).
        let mut root = one_bar_root(0x0000_c111, 0xffff_fffc);
        assert_eq!(io_bar_port(&mut root, one_bar_bdf(), 2).unwrap(), 0xc110);
    }

    #[test]
    fn io_bar_port_rejects_memory_bar() {
        // 4 KiB memory BAR (bit 0 clear) is not an I/O region.
        let mut root = one_bar_root(0xfebe_0000, 0xffff_f000);
        assert_eq!(
            io_bar_port(&mut root, one_bar_bdf(), 2),
            Err(VirtioPciError::UnexpectedIoBar)
        );
    }

    #[test]
    fn io_bar_port_rejects_unallocated_io_bar() {
        // I/O BAR with no address assigned (address 0).
        let mut root = one_bar_root(0x0000_0001, 0xffff_fffc);
        assert_eq!(
            io_bar_port(&mut root, one_bar_bdf(), 2),
            Err(VirtioPciError::BarNotAllocated(2))
        );
    }

    #[test]
    fn io_bar_port_rejects_address_above_port_space() {
        // I/O address 0x10000 does not fit the 16-bit x86 I/O port space.
        let mut root = one_bar_root(0x0001_0001, 0xffff_fffc);
        assert_eq!(
            io_bar_port(&mut root, one_bar_bdf(), 2),
            Err(VirtioPciError::IoBarAddressOutOfRange(0x0001_0000))
        );
    }
}

//! VirtIO transports.

#[cfg(test)]
pub mod fake;
pub mod mmio;
pub mod pci;
mod some;
#[cfg(target_arch = "x86_64")]
pub mod x86_64;

use core::{
    fmt::{self, Debug, Formatter},
    ops::BitAnd,
};

use bitflags::{Flags, bitflags};
use log::debug;
pub use some::SomeTransport;
use thiserror::Error;
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{PAGE_SIZE, PhysAddr, Result};

/// How a device delivers interrupt notifications.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptMode {
    /// A shared status register must be acknowledged.
    Register,
    /// The device uses MSI-X messages; inspect device work without reading ISR.
    Msix,
    /// Interrupt delivery has been permanently disabled after failure or release.
    Disabled,
}

/// A copyable queue doorbell: the fixed notify register address for one queue.
///
/// Ringing it writes the queue index to the device's notify register (a memory
/// BAR write or, on ranchu, an x86 I/O port write). It does **not** touch the
/// virtqueue ring state, so it can be rung outside the device lock once the
/// driver has published `avail.idx`. This keeps the slow notify VM-exit out of
/// the IRQ-disabled critical section: holding a `SpinNoIrq` device lock across a
/// port-write VM-exit lets other CPUs spin IRQ-disabled waiting for it, masking
/// their local timer interrupts and livelocking the guest (G46). The doorbell
/// address is stable for the device lifetime, so the driver caches it at init.
#[derive(Clone, Copy)]
pub enum Doorbell {
    /// Notify slot mapped through a memory BAR; `addr` is the slot's u16 address.
    Mmio {
        /// Raw address of the queue's 16-bit notify slot.
        addr: *mut u16,
    },
    /// Notify slot decoded as an x86 I/O port (ranchu "modern PIO notify").
    Io {
        /// I/O port address of the queue's notify slot.
        port: u16,
    },
}

// SAFETY: a doorbell is a fixed device register address owned by the transport
// for the device lifetime. Ringing it is a single volatile write (MMIO) or port
// write (I/O) that clobbers no memory and needs no mutual exclusion: concurrent
// kicks are idempotent doorbell writes, and the device re-reads `avail.idx` on
// each. The address remains valid until the transport is destroyed, which the
// driver excludes against live kicks via close/drain.
unsafe impl Send for Doorbell {}
// SAFETY: same as `Send`; sharing the address across threads is safe because
// ringing it is an idempotent device doorbell write, not a memory access.
unsafe impl Sync for Doorbell {}

impl Doorbell {
    /// Rings the doorbell for `queue`, notifying the device to re-read the
    /// available ring. Must be called after `avail.idx` is published.
    pub fn ring(self, queue: u16) {
        match self {
            Self::Mmio { addr } => {
                // SAFETY: `addr` is the queue's notify slot in the device's
                // mapped notify region, owned by the transport and valid for the
                // device lifetime; a volatile u16 write is the defined notify
                // operation and clobbers no other memory.
                unsafe { addr.write_volatile(queue) };
                // G43: flush the posted notify write. If the notify region is
                // mapped write-combining, the u16 store lands in a CPU write
                // buffer and the device may not observe the doorbell promptly
                // (the published avail.idx is visible, but the kick that tells
                // the device to re-read it is delayed/lost → the bio stalls with
                // avail.idx advanced but used.idx frozen). A read from the device
                // flushes posted writes per the PCI ordering model; the notify
                // slot is write-only so the read value is discarded. This makes
                // the doorbell reach the host synchronously, closing the
                // clean-timing notify race rather than masking it with delays.
                // SAFETY: `addr` is the same valid notify slot; a volatile read
                // of a write-only register has no architectural side effect beyond
                // flushing posted writes and returns an unspecified value.
                unsafe {
                    let _ = addr.read_volatile();
                }
            }
            #[cfg(target_arch = "x86_64")]
            Self::Io { port } => {
                // SAFETY: `port` is within the device's allocated I/O BAR notify
                // region owned by the transport; `out dx, ax` writes only the
                // addressed port and clobbers no memory.
                unsafe {
                    core::arch::asm!(
                        "out dx, ax",
                        in("dx") port,
                        in("ax") queue,
                        options(nomem, nostack, preserves_flags),
                    );
                }
                // G43: `out` is serializing on x86 (flushes prior stores), but
                // read back the notify port to guarantee the posted-write flush
                // reaches the device before the caller proceeds, mirroring the
                // MMIO path. The notify port is write-only; the input value is
                // discarded.
                // SAFETY: `port` is the same allocated notify port; `in al, dx`
                // reads only that port and clobbers no memory.
                unsafe {
                    let _dummy: u8;
                    core::arch::asm!(
                        "in al, dx",
                        in("dx") port,
                        out("al") _dummy,
                        options(nomem, nostack, preserves_flags),
                    );
                }
            }
            // The I/O variant is only constructed on x86_64 (other arches reject
            // I/O BARs at construction), so this arm is unreachable elsewhere.
            #[cfg(not(target_arch = "x86_64"))]
            Self::Io { .. } => {}
        }
    }
}

/// A VirtIO transport layer.
pub trait Transport {
    /// Gets the device type.
    fn device_type(&self) -> DeviceType;

    /// Reads device features.
    fn read_device_features(&mut self) -> u64;

    /// Writes device features.
    fn write_driver_features(&mut self, driver_features: u64);

    /// Gets the max size of the given queue.
    fn max_queue_size(&mut self, queue: u16) -> u32;

    /// Notifies the given queue on the device.
    fn notify(&mut self, queue: u16);

    /// Returns a copyable doorbell for `queue` so the driver can notify the
    /// device outside the device lock (G46). The address is stable for the
    /// device lifetime. Transports that cannot expose a fixed doorbell return
    /// `None`, and the driver falls back to notifying under the lock.
    fn doorbell(&mut self, _queue: u16) -> Option<Doorbell> {
        None
    }

    /// Gets the device status.
    fn get_status(&self) -> DeviceStatus;

    /// Sets the device status.
    fn set_status(&mut self, status: DeviceStatus);

    /// Stops the device and waits until it acknowledges the reset.
    ///
    /// Returns only after a subsequent status read observes the empty status.
    /// For a compliant device this means it has stopped accessing the old
    /// queues and buffers; that is the device-side precondition for releasing
    /// them. It does **not** mean that host IRQ callbacks already in flight
    /// have returned: IRQ/handler quiescence is a separate host-side
    /// responsibility and is not implied by a status read.
    ///
    /// The wait is a busy poll, not a sleep. If called with interrupts
    /// disabled, a device that never acknowledges causes an unbounded
    /// IRQ-disabled busy wait. There is no timeout.
    ///
    /// Callers must not touch the queues or buffers of this device after this
    /// returns, except to destroy them.
    ///
    /// Ref: virtio 2.6.1 Device Reset; cf. Linux `vp_reset` which waits for
    /// the status readback.
    fn reset(&mut self) {
        self.set_status(DeviceStatus::empty());
        while self.get_status() != DeviceStatus::empty() {}
    }

    /// Sets the guest page size.
    fn set_guest_page_size(&mut self, guest_page_size: u32);

    /// Returns whether the transport requires queues to use the legacy layout.
    ///
    /// Ref: 2.6.2 Legacy Interfaces: A Note on Virtqueue Layout
    fn requires_legacy_layout(&self) -> bool;

    /// Sets up the given queue.
    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    );

    /// Disables and resets the given queue.
    fn queue_unset(&mut self, queue: u16);

    /// Returns whether the queue is in use, i.e. has a nonzero PFN or is marked as ready.
    fn queue_used(&mut self, queue: u16) -> bool;

    /// Returns the device's current interrupt mode. Non-sleeping; valid in IRQ
    /// or task context under the caller's transport serialization.
    fn interrupt_mode(&self) -> InterruptMode {
        InterruptMode::Register
    }

    /// Acknowledges an interrupt.
    ///
    /// Returns true on success.
    fn ack_interrupt(&mut self) -> InterruptStatus;

    /// Begins initializing the device.
    ///
    /// Ref: virtio 3.1.1 Device Initialization
    ///
    /// Returns the negotiated set of features.
    fn begin_init<F: Flags<Bits = u64> + BitAnd<Output = F> + Debug>(
        &mut self,
        supported_features: F,
    ) -> F {
        self.set_status(DeviceStatus::empty());
        // Set ACKNOWLEDGE and DRIVER as separate steps, as the spec has them: some devices, like
        // Firecracker's, reject a write that sets both at once.
        self.set_status(DeviceStatus::ACKNOWLEDGE);
        self.set_status(DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER);

        let device_feature_bits = self.read_device_features();
        let device_features = F::from_bits_truncate(device_feature_bits);
        debug!("Device features: {:?}", device_features);
        let negotiated_features = device_features & supported_features;
        if cfg!(debug_assertions) {
            use crate::device::common::Feature;

            if device_feature_bits & Feature::VERSION_1.bits() > 0 {
                // > 6.1 Driver Requirements: Reserved Feature Bits
                // > A driver MUST accept VIRTIO_F_VERSION_1 if it is offered.
                debug_assert!(
                    negotiated_features.bits() & Feature::VERSION_1.bits() > 0,
                    "Driver must accept VIRTIO_F_VERSION_1 in supported features because it is \
                     offered by the device."
                );
            }
        }
        self.write_driver_features(negotiated_features.bits());

        self.set_status(
            DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER | DeviceStatus::FEATURES_OK,
        );

        self.set_guest_page_size(PAGE_SIZE as u32);

        negotiated_features
    }

    /// Finishes initializing the device.
    fn finish_init(&mut self) {
        self.set_status(
            DeviceStatus::ACKNOWLEDGE
                | DeviceStatus::DRIVER
                | DeviceStatus::FEATURES_OK
                | DeviceStatus::DRIVER_OK,
        );
    }

    /// Reads the configuration space generation.
    fn read_config_generation(&self) -> u32;

    /// Reads a value from the device config space.
    fn read_config_space<T: FromBytes + IntoBytes>(&self, offset: usize) -> Result<T>;

    /// Writes a value to the device config space.
    fn write_config_space<T: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: T,
    ) -> Result<()>;

    /// Safely reads multiple fields from config space by ensuring that the config generation is the
    /// same before and after all reads, and retrying if not.
    fn read_consistent<T>(&self, f: impl Fn() -> Result<T>) -> Result<T> {
        loop {
            let before = self.read_config_generation();
            let result = f();
            let after = self.read_config_generation();
            if before == after {
                break result;
            }
        }
    }
}

/// The device status field. Writing 0 into this field resets the device.
#[derive(Copy, Clone, Default, Eq, FromBytes, Immutable, IntoBytes, PartialEq)]
pub struct DeviceStatus(u32);

impl Debug for DeviceStatus {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(f, "DeviceStatus(")?;
        bitflags::parser::to_writer(self, &mut *f)?;
        write!(f, ")")?;
        Ok(())
    }
}

bitflags! {
    impl DeviceStatus: u32 {
        /// Indicates that the guest OS has found the device and recognized it
        /// as a valid virtio device.
        const ACKNOWLEDGE = 1;

        /// Indicates that the guest OS knows how to drive the device.
        const DRIVER = 2;

        /// Indicates that something went wrong in the guest, and it has given
        /// up on the device. This could be an internal error, or the driver
        /// didn’t like the device for some reason, or even a fatal error
        /// during device operation.
        const FAILED = 128;

        /// Indicates that the driver has acknowledged all the features it
        /// understands, and feature negotiation is complete.
        const FEATURES_OK = 8;

        /// Indicates that the driver is set up and ready to drive the device.
        const DRIVER_OK = 4;

        /// Indicates that the device has experienced an error from which it
        /// can’t recover.
        const DEVICE_NEEDS_RESET = 64;
    }
}

/// The set of interrupts which were pending
///
/// Ref: 4.1.4.5 ISR status capability
#[derive(Copy, Clone, Default, Eq, FromBytes, PartialEq)]
pub struct InterruptStatus(u32);

bitflags! {
    impl InterruptStatus: u32 {
        /// Indicates that a virtqueue buffer was used
        const QUEUE_INTERRUPT = 1 << 0;

        /// Indicates that a virtio device changed its configuration state
        const DEVICE_CONFIGURATION_INTERRUPT = 1 << 1;
    }
}

/// Types of virtio devices.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[allow(missing_docs)]
pub enum DeviceType {
    Network          = 1,
    Block            = 2,
    Console          = 3,
    EntropySource    = 4,
    MemoryBallooning = 5,
    IoMemory         = 6,
    Rpmsg            = 7,
    ScsiHost         = 8,
    _9P              = 9,
    Mac80211         = 10,
    RprocSerial      = 11,
    VirtioCAIF       = 12,
    MemoryBalloon    = 13,
    GPU              = 16,
    Timer            = 17,
    Input            = 18,
    Socket           = 19,
    Crypto           = 20,
    SignalDistributionModule = 21,
    Pstore           = 22,
    IOMMU            = 23,
    Memory           = 24,
    Sound            = 25,
}

/// Errors converting a number to a virtio device type.
#[derive(Copy, Clone, Debug, Eq, Error, PartialEq)]
pub enum DeviceTypeError {
    /// Invalid or unknown virtio device type.
    #[error("Invalid or unknown virtio device type {0}")]
    InvalidDeviceType(u32),
}

impl TryFrom<u32> for DeviceType {
    type Error = DeviceTypeError;

    fn try_from(virtio_device_id: u32) -> core::result::Result<Self, Self::Error> {
        match virtio_device_id {
            1 => Ok(DeviceType::Network),
            2 => Ok(DeviceType::Block),
            3 => Ok(DeviceType::Console),
            4 => Ok(DeviceType::EntropySource),
            5 => Ok(DeviceType::MemoryBalloon),
            6 => Ok(DeviceType::IoMemory),
            7 => Ok(DeviceType::Rpmsg),
            8 => Ok(DeviceType::ScsiHost),
            9 => Ok(DeviceType::_9P),
            10 => Ok(DeviceType::Mac80211),
            11 => Ok(DeviceType::RprocSerial),
            12 => Ok(DeviceType::VirtioCAIF),
            13 => Ok(DeviceType::MemoryBalloon),
            16 => Ok(DeviceType::GPU),
            17 => Ok(DeviceType::Timer),
            18 => Ok(DeviceType::Input),
            19 => Ok(DeviceType::Socket),
            20 => Ok(DeviceType::Crypto),
            21 => Ok(DeviceType::SignalDistributionModule),
            22 => Ok(DeviceType::Pstore),
            23 => Ok(DeviceType::IOMMU),
            24 => Ok(DeviceType::Memory),
            25 => Ok(DeviceType::Sound),
            _ => Err(DeviceTypeError::InvalidDeviceType(virtio_device_id)),
        }
    }
}

impl TryFrom<u16> for DeviceType {
    type Error = DeviceTypeError;

    fn try_from(virtio_device_id: u16) -> core::result::Result<Self, Self::Error> {
        u32::from(virtio_device_id).try_into()
    }
}

impl TryFrom<u8> for DeviceType {
    type Error = DeviceTypeError;

    fn try_from(virtio_device_id: u8) -> core::result::Result<Self, Self::Error> {
        u32::from(virtio_device_id).try_into()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec};
    use std::sync::Mutex;

    use fake::{FakeTransport, State};

    use super::*;
    use crate::device::common::Feature;

    #[test]
    fn debug_device_status() {
        let status = DeviceStatus::from_bits_retain(0x23);
        assert_eq!(
            format!("{:?}", status),
            "DeviceStatus(ACKNOWLEDGE | DRIVER | 0x20)"
        );
    }

    #[test]
    fn init_sets_status_bits_in_order() {
        let state = Arc::new(Mutex::new(State::new(vec![], ())));
        let mut transport = FakeTransport {
            device_type: DeviceType::Network,
            max_queue_size: 0,
            device_features: 0,
            state: state.clone(),
        };

        transport.begin_init(Feature::empty());
        transport.finish_init();

        // Virtio 3.1.1: reset, then set ACKNOWLEDGE, then DRIVER, then FEATURES_OK, then
        // DRIVER_OK, each as a step of its own. Some devices, like Firecracker's, reject a write
        // that sets more than one of them at once.
        let acknowledge = DeviceStatus::ACKNOWLEDGE;
        let driver = acknowledge | DeviceStatus::DRIVER;
        let features_ok = driver | DeviceStatus::FEATURES_OK;
        let driver_ok = features_ok | DeviceStatus::DRIVER_OK;
        assert_eq!(
            state.lock().unwrap().status_history,
            vec![
                DeviceStatus::empty(),
                acknowledge,
                driver,
                features_ok,
                driver_ok
            ]
        );
    }

    #[test]
    fn doorbell_mmio_ring_writes_queue_index_to_slot() {
        // G46: the cached doorbell rings the notify slot with the queue index as
        // a plain volatile write, so the driver can notify outside its IRQ-off
        // lock. Model the notify slot with ordinary memory and verify the write.
        let mut slot: u16 = 0;
        let doorbell = Doorbell::Mmio {
            addr: &mut slot as *mut u16,
        };
        doorbell.ring(3);
        assert_eq!(slot, 3);
        // Idempotent re-ring with the same queue index (concurrent kicks).
        doorbell.ring(3);
        assert_eq!(slot, 3);
        doorbell.ring(0);
        assert_eq!(slot, 0);
    }
}

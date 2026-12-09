// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Connect the dedicated crosvm host-sleep device to guest timekeeping.

use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};

use driver_base::{DriverError, DriverResult};
use driver_os_api::{IrqEvent, IrqResource};
use kdevice::ProbeContext;
use kspin::SpinNoIrq;
use ktime::{HostSleepCounter, HostSleepError, SleepTimeError};
use ktime_types::TimeSpan;
use kworkng::{ArmError, DelayedWorkHandle, SubmitError};
use lazyinit::LazyInit;
use virtio::{InterruptStatus, PciTransport, PvClockPciTransport, VirtIOPvClock, VirtioError};

use super::{activate_pci::arm_pci_intx, glue::VirtIoHalImpl};
use crate::resource::DeviceResourceExt;

// Drop releases the claim after the previous binding's device and counter
// have been dropped. The next successful Acquire observes that teardown before
// establishing a new baseline. A failed claimant uses no previous binding state.
static HAS_SOURCE: AtomicBool = AtomicBool::new(false);

struct SourceClaim;

impl SourceClaim {
    fn acquire() -> DriverResult<Self> {
        HAS_SOURCE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map(|_| Self)
            .map_err(|_| DriverError::AlreadyExists)
    }
}

impl Drop for SourceClaim {
    fn drop(&mut self) {
        HAS_SOURCE.store(false, Ordering::Release);
    }
}

type RetryWork = DelayedWorkHandle<Box<dyn Fn() + Send + Sync>>;

struct GuestClock {
    device: SpinNoIrq<Option<VirtIOPvClock<VirtIoHalImpl, PvClockPciTransport>>>,
    counter: HostSleepCounter,
    _claim: SourceClaim,
}

impl GuestClock {
    fn needs_reread(&self) -> bool {
        // Release the transport lock before timekeeping calls any clock observers.
        let sample = {
            let slot = self.device.lock();
            let Some(device) = slot.as_ref() else {
                return false;
            };
            device.total_suspend_ns()
        };
        match sample {
            Ok(total) => match self.counter.update(total) {
                Ok(()) | Err(HostSleepError::CounterRegressed) => return false,
                Err(HostSleepError::Timekeeper(
                    SleepTimeError::AccountingInProgress | SleepTimeError::InvalidMonotonicBaseline,
                )) => {}
                Err(error) => {
                    log::warn!("virtio-pvclock: rejected host sleep count {total}: {error:?}");
                    return false;
                }
            },
            Err(VirtioError::NotReady) => {}
            Err(error) => {
                log::warn!("virtio-pvclock: unreadable configuration: {error:?}");
                return false;
            }
        }

        true
    }
}

struct ConfigReread<F> {
    read: F,
    work: LazyInit<RetryWork>,
}

impl<F: Fn() -> bool + Send + Sync + 'static> ConfigReread<F> {
    fn new(read: F) -> DriverResult<Arc<Self>> {
        let binding = Arc::new(Self {
            read,
            work: LazyInit::new(),
        });
        let weak = Arc::downgrade(&binding);
        let work = RetryWork::new(Box::new(move || {
            if let Some(binding) = weak.upgrade() {
                binding.update();
            }
        }))
        .map_err(|_| DriverError::NoMemory)?;
        binding.work.init_once(work);
        Ok(binding)
    }

    fn update(&self) {
        if !(self.read)() {
            return;
        }
        // A config IRQ is edge-like once acknowledged. Re-read without waiting
        // for another host suspend; repeated errors coalesce into one timer.
        if let Err(error) = self.work.queue_default(TimeSpan::from_millis(100), None)
            && !matches!(
                error,
                ArmError::Admission(SubmitError::AlreadyQueued | SubmitError::Closed)
            )
        {
            log::warn!("virtio-pvclock: could not schedule config reread: {error:?}");
        }
    }
}

pub(super) fn activate(
    ctx: &ProbeContext<'_>,
    transport: PciTransport,
    irq: IrqResource,
    config: &mut pci::PciConfigAccess,
    bdf: pci::DeviceFunction,
) -> DriverResult<()> {
    // SET_PVCLOCK_PAGE contains a guest physical address. The device backend
    // here is the platform's direct (identity) DMA window; it cannot translate
    // a per-device IOVA, so a non-identity window must not reach this write.
    if kbuild_config::PHYS_BUS_OFFSET != 0
        || ctx.device().dma().is_some_and(|info| {
            info.window() != driver_os_api::DmaWindow::IDENTITY
                || info.mask() != u64::MAX
                || !info.coherent()
        })
    {
        return Err(DriverError::Unsupported);
    }
    let claim = SourceClaim::acquire()?;
    // ARM crosvm routes queue and configuration events on shared INTx.
    let transport = transport
        .into_pvclock_transport()
        .map_err(|_| DriverError::Unsupported)?;
    let start = khal::time::monotonic_time();
    let device = VirtIOPvClock::new(transport, || {
        khal::time::monotonic_time().saturating_duration_since(start) >= TimeSpan::from_secs(2)
    })
    .map_err(|_| DriverError::Io)?;
    let counter = HostSleepCounter::new(device.baseline_ns());
    let clock = Arc::new(GuestClock {
        device: SpinNoIrq::new(Some(device)),
        counter,
        _claim: claim,
    });
    let owner = clock.clone();
    let retry = ConfigReread::new(move || owner.needs_reread())?;
    // LIFO cleanup masks INTx, removes/drains its owner, then closes the retry
    // timer. Each active callback retains the device until it returns.
    let closing = retry.clone();
    let owner = clock.clone();
    ctx.add_cleanup(move || {
        // Revoke register access under the same lock as readers, including
        // teardown re-entered by a clock observer during its own retry.
        let device = owner.device.lock().take();
        if let Err(error) = closing.work.shutdown() {
            log::error!("virtio-pvclock: retry shutdown: {error:?}");
        }
        drop(device);
    })?;
    let irq_retry = retry.clone();
    let virq = irq.virq().raw();
    ctx.devm_request_irq(
        irq,
        Arc::new(move |line| {
            if line != virq {
                return IrqEvent::NOT_HANDLED;
            }
            let status = clock
                .device
                .lock()
                .as_mut()
                .map_or(InterruptStatus::empty(), |device| device.ack_interrupt());
            if status.is_empty() {
                return IrqEvent::NOT_HANDLED;
            }
            if status.contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT) {
                irq_retry.update();
            }
            IrqEvent::HANDLED
        }),
    )?;
    arm_pci_intx(ctx, config, bdf)?;
    // Catch a report delivered between the pre-activation baseline and IRQ setup.
    retry.update();
    log::info!("virtio-pvclock: registered host sleep accounting");
    Ok(())
}

unittest::path_mod_test!(tests, "../../../ut-tests/virtio_pvclock_unittest.rs");

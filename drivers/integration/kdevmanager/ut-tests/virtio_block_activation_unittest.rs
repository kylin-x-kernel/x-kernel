// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Task-context lifecycle tests with real dependency queues and host waiters.
//!
//! c3b: the device interrupt is registered inside the shell's `find_vqs`
//! (during `VirtIoBlkDev::try_new_irq`), not by a separate kdevmanager
//! `request_block_irq` call. These tests therefore build the disk through a
//! provider-injectable builder so the test `PROVIDER`/`ACTIONS` observe the
//! registration and its release-on-close exactly where production performs
//! them, and drive completion by dispatching the shell shim (which acks the
//! transport and fires the wake-slot signal that marks the reclaimer).

use alloc::{collections::BTreeMap, sync::Arc, sync::Weak, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use driver_os_api::{DevIrq, IrqEvent, IrqHandler, IrqHandlerToken, IrqOp, IrqResource, IrqTrigger, ResError, ResResult};
use kdevice::{
    BusId, DeviceId, DeviceIdentity, DeviceKind, DeviceLocation, DeviceObject, DiscoveryOrigin,
    DriverId, PlatformIdentity, ResourceSet,
};
use kirq::context::test_support::ScopedHardIrqContext;
use kspin::SpinNoIrq;
use ksync::{Mutex, static_lock};
use unittest::{assert, assert_eq, assert_ne, def_test};
use virtio::mock_virtio::{MockTransport, block_test_disk_with, block_test_disk_with_hw};

use super::*;

struct TestProvider;
static PROVIDER: TestProvider = TestProvider;
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);
static_lock! {
    static ACTIONS: Mutex<BTreeMap<(usize, usize), Arc<dyn IrqHandler>>> = Mutex::new(BTreeMap::new());
}
const IRQ: usize = 0x5100;
const FAILED_IRQ: usize = 0x5101;

impl IrqOp for TestProvider {
    fn request_irq(
        &self,
        irq: IrqResource,
        handler: Arc<dyn IrqHandler>,
    ) -> ResResult<IrqHandlerToken> {
        if irq.virq().raw() == FAILED_IRQ {
            return Err(ResError::Busy);
        }
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        ACTIONS.lock().insert((irq.virq().raw(), token), handler);
        Ok(IrqHandlerToken::shared_action(token))
    }

    fn release_irq(&self, irq: IrqResource, token: IrqHandlerToken) {
        let IrqHandlerToken::SharedAction(token) = token else {
            panic!("shared action expected")
        };
        core::assert!(ACTIONS.lock().remove(&(irq.virq().raw(), token)).is_some());
    }

    fn set_irq_enabled(&self, _: IrqResource, _: bool) {
        panic!("block close must not mask the shared line");
    }
}

fn resource(number: usize) -> IrqResource {
    IrqResource::plain(driver_os_api::Virq::new(number), IrqTrigger::Unknown(0))
}

/// A wake-slot signal identical to the production `activate()` wiring: the
/// shell shim calls it in hard-IRQ context and it marks the reclaimer whose
/// weak is installed in the slot after construction.
fn wake_signal(slot: &WakeSlot) -> Arc<dyn Fn() + Send + Sync> {
    let slot = slot.clone();
    Arc::new(move || {
        if let Some(reclaimer) = slot.lock().as_ref().and_then(Weak::upgrade) {
            reclaimer.mark_pending();
        }
    })
}

fn parent_with_id(id: u64) -> Arc<DeviceObject> {
    Arc::new(DeviceObject::new(
        DeviceId::new(id),
        BusId::new(u64::MAX),
        DeviceLocation::PlatformStatic { id: 0 },
        DiscoveryOrigin::PlatformStatic,
        DeviceIdentity::Platform(PlatformIdentity {
            alias: Some("blk-activation-test"),
            firmware_id: None,
        }),
        None,
        ResourceSet::new(),
    ))
}

fn parent() -> Arc<DeviceObject> {
    parent_with_id(u64::MAX - 100)
}

/// Detached fixture with a live binding, so activation reaches publication.
fn bound_parent_with_id(id: u64) -> Arc<DeviceObject> {
    let parent = parent_with_id(id);
    parent.install_bound_for_test(
        DriverId::new(u64::MAX - 101),
        "blk-activation-test",
        DeviceKind::Block,
    );
    parent
}

fn bound_parent() -> Arc<DeviceObject> {
    bound_parent_with_id(u64::MAX - 100)
}

fn dispatch() {
    let handlers: Vec<_> = ACTIONS.lock().values().cloned().collect();
    let _irq = ScopedHardIrqContext::enter();
    for handler in handlers {
        handler.handle(IRQ);
    }
}

#[def_test(serial)]
fn failed_irq_and_unbound_parent_close_transport_without_disk() {
    let early_parent = bound_parent();
    assert_eq!(
        kdevice::ProbeContext::with_test_context(early_parent, |ctx| {
            activate(ctx, MockTransport::new(), None, None).err()
        })
        .unwrap(),
        Some(DriverError::InvalidInput)
    );
    // A failed provider.request_irq now surfaces inside establishment (the
    // shell's find_vqs registers the interrupt). What THIS test asserts:
    // the failure propagates with its family intact and no registration
    // survives. The queue-ring release on that path (queue Drop's
    // queue_unset) is observationally pinned in the virtio crate's
    // ring-leak sentinel family — this fixture holds no ring handle
    // (r13, xreview L6ec76001: the comment claimed more than the
    // assertions here can observe).
    {
        let slot: WakeSlot = Arc::new(SpinNoIrq::new(None));
        // r14 (xreview L6ec76001): the hw-handle variant lets this lane
        // OBSERVE the transport side — the comment used to claim ring
        // release that no assertion checked.
        let (failed, hardware) = block_test_disk_with_hw(
            0,
            false,
            resource(FAILED_IRQ),
            &PROVIDER,
            wake_signal(&slot),
        );
        // c8 (xreview L3d60861): the Busy family must survive the seam —
        // the assertion used to accept any error, hiding the ResourceBusy
        // remap to Io.
        assert!(
            matches!(failed, Err(driver_base::DriverError::ResourceBusy)),
            "a Busy IRQ must fail establishment with ResourceBusy"
        );
        // No registration survived the failed establishment.
        assert!(ACTIONS.lock().is_empty());
        // The queue ring built before the shim was released on the
        // failure path (queue_unset zeroed the transport side) — the
        // observation the comment always claimed.
        assert!(
            !hardware.lock().is_queue_live(),
            "failed establishment must release the queue ring"
        );
    }

    // An unbound parent has no probe context; activation cannot be entered.
    assert!(kdevice::ProbeContext::with_test_context(parent(), |_| ()).is_none());
}

#[def_test(serial)]
fn close_drains_pending_and_submitted_calls_before_destroying_retained_disk() {
    if kcpu_id_map::nr_cpus() < 2 {
        return unittest::TestResult::Ignored;
    }
    let slot: WakeSlot = Arc::new(SpinNoIrq::new(None));
    let (device, hardware) =
        block_test_disk_with(0, false, resource(IRQ), &PROVIDER, wake_signal(&slot));
    let operations: Arc<dyn BlockCompletionOperations> = device.clone();
    let reclaimer = BlockIoReclaimer::new(Arc::downgrade(&operations));
    *slot.lock() = Some(Arc::downgrade(&reclaimer));
    let disk = Gendisk::alloc_mq(
        device.name().into(),
        virtio::VIRTIO_BLK_MAJOR,
        device.index() << virtio::VIRTIO_BLK_PART_BITS,
        16,
        device.clone(),
    )
    .unwrap();
    let retained = block::add_disk(disk.clone()).unwrap();
    let number = disk.device_number();
    let activation = BlockActivation {
        device: Arc::clone(&device) as Arc<dyn BlockActivationOps>,
        reclaimer,
        disk: Some(disk),
        closed: false,
    };
    let neighbor_calls = Arc::new(AtomicUsize::new(0));
    let calls = neighbor_calls.clone();
    let neighbor = DevIrq::request_with(
        &PROVIDER,
        resource(IRQ),
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            IrqEvent::HANDLED
        }),
    )
    .unwrap();
    let mut tasks = Vec::new();
    for index in 0..24 {
        let disk = retained.clone();
        let task = ktask::TaskInner::new_kthread(
            move || {
                let mut buffer = [0u8; 512];
                disk.read_block(index, &mut buffer).unwrap();
                core::assert!(buffer.iter().all(|byte| *byte == 0xa5));
            },
            "blk-close-io".into(),
            0x8000,
        )
        .unwrap();
        let mut mask = ktask::KCpuMask::new();
        mask.set(index as usize % 2, true);
        task.set_cpumask(mask);
        tasks.push(ktask::spawn_task(task));
    }
    while !tasks
        .iter()
        .all(|task| task.state() == ktask::TaskState::Blocked)
    {
        ktask::yield_now();
    }
    assert_eq!(hardware.lock().submitted_count(), 5);
    let closer = ktask::spawn_task(
        ktask::TaskInner::new_kthread(move || drop(activation), "blk-close".into(), 0x8000)
            .unwrap(),
    );
    while block::lookup_block_device(number).is_some() {
        ktask::yield_now();
    }
    assert!(hardware.lock().is_queue_live());
    // Device shim + neighbor share the line: two live actions.
    assert_eq!(ACTIONS.lock().len(), 2);
    assert_eq!(retained.read_block(0, &mut [0; 512]), Err(DriverError::Io));
    assert_eq!(retained.write_block(0, &[0; 512]), Err(DriverError::Io));
    assert_eq!(retained.flush(), Err(DriverError::Io));
    let mut completed = 0;
    while completed < 24 {
        let batch = hardware.lock().complete_pending();
        completed += batch;
        if batch != 0 {
            // Firing the shared line runs the shell shim (ack + wake signal).
            dispatch();
            kirq::softirq::run_pending_softirqs();
        }
        ktask::yield_now();
    }
    for task in tasks {
        assert_eq!(task.join(), 0);
    }
    assert_eq!(closer.join(), 0);
    assert!(!hardware.lock().is_queue_live());
    // Close released the device's action; only the neighbor remains.
    assert_eq!(ACTIONS.lock().len(), 1);
    let before = neighbor_calls.load(Ordering::Relaxed);
    dispatch();
    assert_eq!(neighbor_calls.load(Ordering::Relaxed), before + 1);
    assert_eq!(retained.num_sectors(), 1024);
    assert_eq!(retained.block_size(), 512);
    assert_eq!(retained.flush(), Err(DriverError::Io));
    drop(neighbor);
    assert!(ACTIONS.lock().is_empty());
}

struct ClassCleanup(Vec<DeviceId>);

impl Drop for ClassCleanup {
    fn drop(&mut self) {
        for id in &self.0 {
            kclass::remove_class_device_for_tests(*id);
        }
    }
}

/// Builds a disk on the test provider and activates it through the same
/// wake-slot wiring the production `activate()` uses.
fn activate_on_provider(
    ctx: &kdevice::ProbeContext<'_>,
    features: u64,
) -> DriverResult<(BlockActivation, Arc<SpinNoIrq<virtio::mock_virtio::BlockTestHardware>>)> {
    let slot: WakeSlot = Arc::new(SpinNoIrq::new(None));
    let (device, hardware) =
        block_test_disk_with(features, false, resource(IRQ), &PROVIDER, wake_signal(&slot));
    let activation = activate_device(ctx, device, slot)?;
    Ok((activation, hardware))
}

#[def_test(serial)]
fn two_block_activations_close_independently() {
    let parent_a = bound_parent_with_id(u64::MAX - 120);
    let parent_b = bound_parent_with_id(u64::MAX - 121);
    let id_a = parent_a.id();
    let id_b = parent_b.id();
    let _classes = ClassCleanup(alloc::vec![id_a, id_b]);
    let (activation_a, hardware_a) = kdevice::ProbeContext::with_test_context(parent_a, |ctx| {
        activate_on_provider(ctx, 0)
    })
    .unwrap()
    .unwrap();
    let (activation_b, hardware_b) = kdevice::ProbeContext::with_test_context(parent_b, |ctx| {
        activate_on_provider(ctx, 1)
    })
    .unwrap()
    .unwrap();

    assert_ne!(id_a, id_b);
    assert!(hardware_a.lock().is_queue_live());
    assert!(hardware_b.lock().is_queue_live());
    drop(activation_a);
    assert!(!hardware_a.lock().is_queue_live());
    assert!(
        hardware_b.lock().is_queue_live(),
        "closing one activation must not stop the other"
    );
    drop(activation_b);
    assert!(!hardware_b.lock().is_queue_live());
    assert!(
        ACTIONS.lock().is_empty(),
        "both IRQ actions must be released"
    );
}

#[def_test(serial)]
fn disk_alloc_failure_closes_only_the_new_activation() {
    let parent = bound_parent_with_id(u64::MAX - 122);
    let id = parent.id();
    let _classes = ClassCleanup(alloc::vec![id]);
    let (activation, hardware_a) =
        kdevice::ProbeContext::with_test_context(parent.clone(), |ctx| {
            activate_on_provider(ctx, 0)
        })
        .unwrap()
        .unwrap();

    fail_next_disk_alloc();
    let failed = kdevice::ProbeContext::with_test_context(parent, |ctx| {
        activate_on_provider(ctx, 1)
    })
    .unwrap();
    // The second disk's IRQ registered during its builder, then the forced
    // alloc failure unwinds activate_device, whose Drop closes the transport
    // and releases that registration.
    assert!(matches!(failed, Err(DriverError::NoMemory)));
    assert!(hardware_a.lock().is_queue_live());
    assert_eq!(ACTIONS.lock().len(), 1, "only the first activation remains");

    drop(activation);
    assert!(ACTIONS.lock().is_empty());
}

#[def_test(serial)]
fn disk_alloc_failure_closes_irq_and_reclaimer_without_publish() {
    let parent = bound_parent_with_id(u64::MAX - 123);
    let id = parent.id();
    let _classes = ClassCleanup(alloc::vec![id]);
    let disk_number_slot: Arc<SpinNoIrq<Option<kdevice::DeviceNumber>>> =
        Arc::new(SpinNoIrq::new(None));
    let queue_live_after: Arc<AtomicBool> = Arc::new(AtomicBool::new(true));
    fail_next_disk_alloc();
    let result = {
        let q = queue_live_after.clone();
        let d = disk_number_slot.clone();
        kdevice::ProbeContext::with_test_context(parent, move |ctx| {
            let slot: WakeSlot = Arc::new(SpinNoIrq::new(None));
            let (device, hardware) =
                block_test_disk_with(0, false, resource(IRQ), &PROVIDER, wake_signal(&slot));
            *d.lock() = Some(kdevice::DeviceNumber::new(
                virtio::VIRTIO_BLK_MAJOR,
                device.index() << virtio::VIRTIO_BLK_PART_BITS,
            ));
            let r = activate_device(ctx, device, slot);
            // Record (do not assert) inside the closure: the unittest assert!
            // macro returns TestResult, which is incompatible with this
            // closure's DriverResult. The assertion runs outside.
            q.store(hardware.lock().is_queue_live(), Ordering::Release);
            r
        })
        .unwrap()
    };
    assert!(matches!(result, Err(DriverError::NoMemory)));
    assert!(
        !queue_live_after.load(Ordering::Acquire),
        "the local activation must close the transport"
    );
    assert!(
        ACTIONS.lock().is_empty(),
        "IRQ registration must be released before returning"
    );
    let disk_number = disk_number_slot.lock().unwrap();
    assert!(
        block::lookup_block_device(disk_number).is_none(),
        "a failed disk allocation must not publish a class entry"
    );
}

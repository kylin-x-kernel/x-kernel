// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Boot-lifetime owner of the ITS table/queue capability layer.

#[cfg(unittest)]
use core::sync::atomic::{AtomicUsize, Ordering};

use arm_gic_driver::v3::{Its, ItsCommand, VirtAddr as ItsVirtAddr};
use kirq::IrqFlow;
use kspin::{NoOp, SpinLock};
use lazyinit::LazyInit;

use super::{
    super::lpi::LpiPropertyTable,
    ItsBoot,
    device::DeviceAllocator,
    event::EventPool,
    queue::{COMMAND_QUEUE_BYTES, CommandQueue, QueueError},
    tables::{ItsTablePolicy, ItsTableSizing, ItsTables, TableError},
};

static ITS_RUNTIME: LazyInit<ItsRuntime> = LazyInit::new();
#[cfg(unittest)]
static LPI_RETRIGGERS: AtomicUsize = AtomicUsize::new(0);
/// Retains failed table allocations so live ITS/GICR BASERs never point at
/// freed pages after a partially successful boot.
static RETIRED_TABLES: LazyInit<ItsTables> = LazyInit::new();

/// Failure while constructing the ITS runtime capability layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RuntimeError {
    /// Sizing or allocation failed.
    Table(TableError),
    /// The command ring could not be constructed.
    Queue(QueueError),
    /// No redistributor count is available for pending-table sizing.
    MissingRedistributorCount,
}

const MAX_LPI_BINDINGS: usize = 64;

#[derive(Clone, Copy)]
struct LpiBinding {
    hwirq: usize,
    devid: u32,
    event: u32,
}

struct LpiBindings {
    entries: [Option<LpiBinding>; MAX_LPI_BINDINGS],
}

impl LpiBindings {
    const fn new() -> Self {
        Self {
            entries: [None; MAX_LPI_BINDINGS],
        }
    }

    fn get(&self, hwirq: usize) -> Option<LpiBinding> {
        self.entries
            .iter()
            .flatten()
            .find(|binding| binding.hwirq == hwirq)
            .copied()
    }

    fn insert(&mut self, binding: LpiBinding) -> bool {
        if self.get(binding.hwirq).is_some() {
            return false;
        }
        let Some(slot) = self.entries.iter_mut().find(|slot| slot.is_none()) else {
            return false;
        };
        *slot = Some(binding);
        true
    }

    fn remove(&mut self, hwirq: usize) -> Option<LpiBinding> {
        let slot = self
            .entries
            .iter_mut()
            .find(|slot| slot.is_some_and(|binding| binding.hwirq == hwirq))?;
        slot.take()
    }
}

struct ItsRuntime {
    tables: ItsTables,
    queue: SpinLock<NoOp, CommandQueue<'static, Its>>,
    property: LpiPropertyTable,
    lpi_bindings: SpinLock<NoOp, LpiBindings>,
    events: SpinLock<NoOp, EventPool>,
    devices: SpinLock<NoOp, DeviceAllocator>,
    sync_target: u64,
    translater_address: u64,
}

/// Builds the six contiguous tables, programs/verifies the ITS and GICR BASERs,
/// and constructs the command queue over the command-table `PageRef`.
///
/// No command is sent, no devid is claimed and no flow is enabled. Failure
/// leaves the B2b domain registered but publishes no runtime.
pub(super) fn init(boot: ItsBoot) -> Result<(), RuntimeError> {
    let capabilities = boot.capabilities;
    let cpus = super::super::gicv3::redistributor_count()
        .ok_or(RuntimeError::MissingRedistributorCount)?;
    let sizing = ItsTableSizing::from_caps(
        capabilities.device_id_bits,
        capabilities.event_id_bits,
        usize::from(capabilities.itt_entry_size),
        usize::from(capabilities.device_entry_size),
        usize::from(capabilities.collection_entry_size),
        capabilities.collections,
        ItsTablePolicy {
            max_devices: 256,
            max_vectors: 2,
            cpus,
        },
    )
    .map_err(RuntimeError::Table)?;
    let mut tables = ItsTables::allocate(sizing).map_err(RuntimeError::Table)?;

    // SAFETY: `probe` already mapped this exact ITS frame for the kernel
    // lifetime and `boot.descriptor.base` is its physical base. The runtime
    // retains the `PageRef`s and the `Its` for the kernel lifetime as well.
    let mut its = unsafe { Its::new(ItsVirtAddr::new(boot.virt_base), boot.descriptor.base) };
    if let Err(error) = tables.program_its(&mut its) {
        retire(tables);
        return Err(RuntimeError::Table(error));
    }
    if let Err(error) = tables.program_lpi() {
        retire(tables);
        return Err(RuntimeError::Table(error));
    }
    its.init_command_queue(tables.command_phys() as u64, COMMAND_QUEUE_BYTES);
    its.enable();

    // SAFETY: `tables.command_phys()` is an exact, zeroed contiguous command
    // PageRef retained by `runtime`; `p2v` is the direct map for that physical
    // range. The slice is exclusively owned by this command queue for the
    // runtime's kernel lifetime.
    let ring = unsafe {
        core::slice::from_raw_parts_mut(
            kaddr_layout::p2v(tables.command_phys()) as *mut u8,
            COMMAND_QUEUE_BYTES,
        )
    };
    let sync_target = its.phys_base();
    let mut queue = match CommandQueue::new(its, ring) {
        Ok(queue) => queue,
        Err(error) => {
            retire(tables);
            return Err(RuntimeError::Queue(error));
        }
    };
    queue.reset_cursor();
    if let Err(error) = queue.submit(&[ItsCommand::sync(sync_target)]) {
        retire(tables);
        return Err(RuntimeError::Queue(error));
    }
    let status = queue.status();
    let (property_phys, property_bytes) = tables.property_window();
    let property = LpiPropertyTable::new(kaddr_layout::p2v(property_phys), property_bytes);
    let (_, max_vectors) = tables.key_capacity();
    let events = EventPool::new(max_vectors);
    let (max_devices, _) = tables.key_capacity();
    let devices = DeviceAllocator::new(max_devices, max_vectors);
    let translater_address = boot.descriptor.base + 0x10040;
    let runtime = ItsRuntime {
        tables,
        queue: SpinLock::new(queue),
        property,
        lpi_bindings: SpinLock::new(LpiBindings::new()),
        events: SpinLock::new(events),
        devices: SpinLock::new(devices),
        sync_target,
        translater_address,
    };
    // Read the guarded field in a separate statement so the lock guard is
    // dropped before console I/O (CG-013).
    let queue_faulted = runtime.queue.lock().is_faulted();
    khal::kprintln!(
        "ITS: runtime tables ready command={:#x} device={:#x} collection={:#x} itt={:#x} \
         queue_faulted={}",
        runtime.tables.command_phys(),
        runtime.tables.device_phys(),
        runtime.tables.collection_phys(),
        runtime.tables.itt_phys(),
        queue_faulted,
    );
    khal::kprintln!("ITS: sync target={:#x}", runtime.sync_target);
    khal::kprintln!(
        "ITS: queue status write={} write_abs={} read={} epoch={} read_abs={} creadr={:#x} ring={}",
        status.0,
        status.1,
        status.2,
        status.3,
        status.4,
        status.5,
        status.6
    );
    khal::kprintln!(
        "ITS: runtime table total={} bytes",
        runtime.tables.sizing().total_bytes().unwrap_or(0)
    );
    khal::kprintln!(
        "ITS: event pool capacity={} translater={:#x}",
        max_vectors,
        translater_address
    );
    ITS_RUNTIME.init_once(runtime);
    Ok(())
}

fn retire(tables: ItsTables) {
    let _ = RETIRED_TABLES.init_once(tables);
    khal::kprintln!("ITS: runtime failed; table pages retained for live BASERs");
}

#[cfg(unittest)]
pub(super) fn registered() -> bool {
    ITS_RUNTIME.get().is_some()
}

#[cfg(unittest)]
pub(super) fn qemu_mapc(icid: u16, target: u64) -> Result<(), QueueError> {
    // SAFETY: guest unittest execution is single-threaded for this fixture and
    // this runtime is immutable after boot. No production path calls this.
    let runtime = ITS_RUNTIME.get().ok_or(QueueError::Faulted)?;
    runtime.queue.lock().submit(&[
        ItsCommand::mapc(icid, target, true),
        ItsCommand::sync(runtime.sync_target),
    ])
}

#[cfg(unittest)]
pub(super) fn test_int(devid: u32, event: u32) -> bool {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return false;
    };
    runtime
        .queue
        .lock()
        .submit(&[
            ItsCommand::int(devid, event),
            ItsCommand::sync(runtime.sync_target),
        ])
        .is_ok()
}

#[cfg(unittest)]
pub(super) fn qemu_creadr() -> Option<u64> {
    ITS_RUNTIME
        .get()
        .map(|runtime| runtime.queue.lock().creadr())
}

#[cfg(unittest)]
pub(super) fn qemu_device_entry(devid: u32) -> Option<u64> {
    let runtime = ITS_RUNTIME.get()?;
    let phys = runtime.tables.device_entry_phys(devid as usize)?;
    let virt = kaddr_layout::p2v(phys);
    // The ITS writes the device table through the interconnect; drop this
    // CPU's stale zero-line copy before reading the entry.
    karch::invalidate_dcache_range_to_poc(memaddr::VirtAddr::from_usize(virt), 8);
    // SAFETY: the device-table PageRef is retained by the runtime and the
    // direct map is read-only here; the entry lies within its allocation.
    Some(unsafe { core::ptr::read_volatile(virt as *const u64) })
}

#[cfg(unittest)]
pub(super) fn qemu_itt_phys(devid: u32) -> Option<usize> {
    ITS_RUNTIME.get()?.tables.itt_device_phys(devid as usize)
}

/// Binds one already-completed MAPTI event to its architectural LPI number.
///
/// B2d [2] calls this only after MAPTI+SYNC completes; the flow gate uses the
/// binding presence so an LPI cannot be mapped without its INV/SYNC identity.
pub(super) fn bind_lpi(hwirq: usize, devid: u32, event: u32) -> bool {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return false;
    };
    if hwirq < 8192 || hwirq >= 8192 + runtime.tables.lpi_count() {
        return false;
    }
    runtime.lpi_bindings.lock().insert(LpiBinding {
        hwirq,
        devid,
        event,
    })
}

/// Removes an LPI binding after DISCARD+SYNC has completed.
pub(super) fn unbind_lpi(hwirq: usize) -> bool {
    ITS_RUNTIME
        .get()
        .and_then(|runtime| runtime.lpi_bindings.lock().remove(hwirq))
        .is_some()
}

/// Flow returned only for an LPI with a completed MAPTI binding.
pub(super) fn lpi_flow(hwirq: usize) -> Option<IrqFlow> {
    let runtime = ITS_RUNTIME.get()?;
    if hwirq < 8192 || hwirq >= 8192 + runtime.tables.lpi_count() {
        return None;
    }
    runtime
        .lpi_bindings
        .lock()
        .get(hwirq)
        .map(|_| IrqFlow::Fasteoi(&LPI_CHIP))
}

pub(super) fn lpi_chip() -> &'static kirq::FasteoiChip {
    &LPI_CHIP
}

static LPI_CHIP: kirq::FasteoiChip = kirq::FasteoiChip {
    mask: lpi_mask,
    unmask: lpi_unmask,
    resend: kirq::FasteoiResend::HardwareOnly(lpi_retrigger),
};

fn lpi_mask(desc: kirq::IrqDesc) {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return;
    };
    if !runtime.property.disable(desc.hwirq) {
        khal::kprintln!("ITS: LPI mask rejected hwirq={:#x}", desc.hwirq);
        return;
    }
    let binding = runtime.lpi_bindings.lock().get(desc.hwirq);
    if let Some(binding) = binding {
        send_inv(binding);
    }
}

fn lpi_unmask(desc: kirq::IrqDesc) {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return;
    };
    if !runtime.property.enable(desc.hwirq) {
        khal::kprintln!("ITS: LPI unmask rejected hwirq={:#x}", desc.hwirq);
        return;
    }
    let binding = runtime.lpi_bindings.lock().get(desc.hwirq);
    if let Some(binding) = binding {
        send_inv(binding);
    }
}

fn send_inv(binding: LpiBinding) {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return;
    };
    let result = runtime.queue.lock().submit(&[
        ItsCommand::inv(binding.devid, binding.event),
        ItsCommand::sync(runtime.sync_target),
    ]);
    if let Some(error) = result.err() {
        khal::kprintln!(
            "ITS: LPI INV failed devid={} event={}: {:?}",
            binding.devid,
            binding.event,
            error
        );
    }
}

fn lpi_retrigger(desc: kirq::IrqDesc) -> bool {
    let Some(runtime) = ITS_RUNTIME.get() else {
        return false;
    };
    let binding = runtime.lpi_bindings.lock().get(desc.hwirq);
    let Some(binding) = binding else {
        return false;
    };
    let submitted = runtime
        .queue
        .lock()
        .submit(&[
            ItsCommand::int(binding.devid, binding.event),
            ItsCommand::sync(runtime.sync_target),
        ])
        .is_ok();
    #[cfg(unittest)]
    if submitted {
        LPI_RETRIGGERS.fetch_add(1, Ordering::Relaxed);
    }
    submitted
}

#[cfg(unittest)]
pub(super) fn test_lpi_retrigger(hwirq: usize) -> bool {
    lpi_retrigger(kirq::IrqDesc::new(hwirq, kirq::IrqTrigger::Unknown(0)))
}

#[cfg(unittest)]
pub(super) fn retrigger_count() -> usize {
    LPI_RETRIGGERS.load(Ordering::Relaxed)
}

/// Failure from the adapter-facing ITS binding API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BindError {
    /// Runtime is not published.
    NotReady,
    /// devid/event is zero-level invalid or outside capacity.
    InvalidKey,
    /// The event ID was not allocated by the KIRQ backend.
    EventNotAllocated,
    /// The same event/LPI is already bound to another devid.
    EventConflict,
    /// A command failed; no state transition is claimed.
    Command(QueueError),
    /// The property table rejected the LPI index.
    Property,
}

fn log_sync(label: &str, runtime: &ItsRuntime) {
    let creadr = runtime.queue.lock().creadr();
    khal::kprintln!("ITS: {label} SYNC complete creadr={creadr:#x}");
}

/// Binds `(devid,eventid,icid)` through the B2d state machine.
///
/// MAPD completes before Bound; MAPTI completes before Active; the LPI
/// binding and property enable are published only after those commands. The
/// event ID remains owned by the KIRQ backend and is not freed here.
pub(super) fn bind_event(devid: u32, eventid: u32, icid: u16) -> Result<(), BindError> {
    let runtime = ITS_RUNTIME.get().ok_or(BindError::NotReady)?;
    if devid == 0 || eventid as usize >= runtime.tables.lpi_count() {
        return Err(BindError::InvalidKey);
    }
    if !runtime.events.lock().is_allocated(eventid) {
        return Err(BindError::EventNotAllocated);
    }
    let hwirq = 8192 + eventid as usize;
    if hwirq >= 8192 + runtime.tables.lpi_count() {
        return Err(BindError::InvalidKey);
    }
    if runtime.lpi_bindings.lock().get(hwirq).is_some() {
        return Err(BindError::EventConflict);
    }

    let (_, max_vectors) = runtime.tables.key_capacity();
    let mapd_size = u32::try_from(max_vectors).map_err(|_| BindError::InvalidKey)?;
    // Query the device state and reserve the devid under one guard. Splitting
    // these lets a concurrent bind reserve or quiesce the slot between the
    // state read and the transition.
    let need_mapd = {
        let mut devices = runtime.devices.lock();
        match devices.state(devid) {
            None => {
                if !devices.reserve_devid(devid, max_vectors) {
                    return Err(BindError::InvalidKey);
                }
                true
            }
            Some(super::device::DeviceState::Bound | super::device::DeviceState::Active) => false,
            Some(_) => return Err(BindError::InvalidKey),
        }
    };
    if need_mapd {
        let itt_phys = runtime
            .tables
            .itt_device_phys(devid as usize)
            .ok_or(BindError::InvalidKey)?;
        if let Err(error) = runtime.queue.lock().submit(&[
            ItsCommand::mapd(devid, itt_phys as u64, mapd_size, true),
            ItsCommand::sync(runtime.sync_target),
        ]) {
            let _ = runtime.devices.lock().abort_devid(devid);
            return Err(BindError::Command(error));
        }
        log_sync("MAPD", runtime);
        if !runtime.devices.lock().mark_bound(devid) {
            return Err(BindError::InvalidKey);
        }
    }

    if !runtime.devices.lock().bind_event(devid, eventid) {
        return Err(BindError::EventConflict);
    }
    if let Err(error) = runtime.queue.lock().submit(&[
        ItsCommand::mapti(devid, eventid, hwirq as u32, icid),
        ItsCommand::sync(runtime.sync_target),
    ]) {
        let _ = runtime.devices.lock().release_event(devid, eventid);
        return Err(BindError::Command(error));
    }
    log_sync("MAPTI", runtime);
    if !runtime.property.enable(hwirq) {
        abort_event_bind(runtime, devid, eventid, hwirq);
        return Err(BindError::Property);
    }
    if let Err(error) = runtime.queue.lock().submit(&[
        ItsCommand::inv(devid, eventid),
        ItsCommand::sync(runtime.sync_target),
    ]) {
        abort_event_bind(runtime, devid, eventid, hwirq);
        return Err(BindError::Command(error));
    }
    log_sync("INV", runtime);
    if !bind_lpi(hwirq, devid, eventid) {
        abort_event_bind(runtime, devid, eventid, hwirq);
        return Err(BindError::EventConflict);
    }
    if !runtime.devices.lock().mark_active(devid) {
        abort_event_bind(runtime, devid, eventid, hwirq);
        return Err(BindError::InvalidKey);
    }
    Ok(())
}

fn abort_event_bind(runtime: &ItsRuntime, devid: u32, eventid: u32, hwirq: usize) {
    let _ = runtime.property.disable(hwirq);
    let _ = runtime
        .queue
        .lock()
        .submit(&super::device::event_teardown_commands(
            devid,
            eventid,
            runtime.sync_target,
        ));
    let _ = runtime.devices.lock().release_event(devid, eventid);
}

/// Full adapter teardown after the device owner has stopped production.
pub(super) fn teardown_event(devid: u32, eventid: u32) -> Result<(), BindError> {
    let runtime = ITS_RUNTIME.get().ok_or(BindError::NotReady)?;
    let hwirq = 8192 + eventid as usize;
    let binding = runtime
        .lpi_bindings
        .lock()
        .get(hwirq)
        .ok_or(BindError::InvalidKey)?;
    if binding.devid != devid {
        return Err(BindError::InvalidKey);
    }
    if !runtime.property.disable(hwirq) {
        return Err(BindError::Property);
    }
    runtime
        .queue
        .lock()
        .submit(&super::device::event_teardown_commands(
            devid,
            eventid,
            runtime.sync_target,
        ))
        .map_err(BindError::Command)?;
    log_sync("teardown", runtime);
    unbind_lpi(hwirq);
    let is_last = runtime
        .devices
        .lock()
        .release_event_and_quiesce_if_last(devid, eventid)
        .ok_or(BindError::InvalidKey)?;
    if !is_last {
        return Ok(());
    }
    let itt_phys = runtime
        .tables
        .itt_device_phys(devid as usize)
        .ok_or(BindError::InvalidKey)?;
    runtime
        .queue
        .lock()
        .submit(&super::device::device_invalidate_commands(
            devid,
            itt_phys as u64,
            runtime.sync_target,
        ))
        .map_err(BindError::Command)?;
    log_sync("MAPD-invalid", runtime);
    if !runtime.devices.lock().release_devid(devid) {
        return Err(BindError::InvalidKey);
    }
    Ok(())
}

#[cfg(unittest)]
pub(super) fn test_lpi_mask(hwirq: usize) {
    lpi_mask(kirq::IrqDesc::new(hwirq, kirq::IrqTrigger::Unknown(0)));
}

#[cfg(unittest)]
pub(super) fn test_lpi_unmask(hwirq: usize) {
    lpi_unmask(kirq::IrqDesc::new(hwirq, kirq::IrqTrigger::Unknown(0)));
}

#[cfg(unittest)]
pub(super) fn test_lpi_enabled(hwirq: usize) -> bool {
    ITS_RUNTIME
        .get()
        .is_some_and(|runtime| runtime.property.is_enabled(hwirq))
}

/// Allocates one device-visible event ID for the MSI backend.
pub(super) fn alloc_event_id() -> Option<u32> {
    ITS_RUNTIME.get()?.events.lock().alloc()
}

/// Releases an event ID after the ITS binding has completed DISCARD+SYNC.
pub(super) fn free_event_id(event: u32) -> bool {
    ITS_RUNTIME
        .get()
        .is_some_and(|runtime| runtime.events.lock().free(event))
}

/// Physical `GITS_TRANSLATER` address shared by every device.
pub(super) fn translater_address() -> Option<u64> {
    ITS_RUNTIME.get().map(|runtime| runtime.translater_address)
}

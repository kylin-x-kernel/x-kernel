// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The job engine: programming the cores, and waiting for them to answer.
//!
//! A submission is one round trip through the hardware — arm each core's
//! expected interrupt status, write its slice of the descriptor chain, start
//! it, and wait. The three interrupt lines are independent, so each core's
//! line carries its own completion and the wait ends when all of them have
//! reported.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering, fence};

use khal::time::monotonic_time_nanos;
use ksync::Mutex;
use log::{info, warn};
use rknpu_drm::{
    abi,
    engine::{EngineError, NpuEngine, SubmitDone, SubmitRequest},
};

use super::regs::{self, CoreRegs, RknpuTask};

/// The core has not reported since the job was armed.
const PENDING: i32 = 0;
/// The core reported the status its slice expected.
const DONE: i32 = 1;
/// The core reported something else; the interrupt handler has already said
/// what.
const MISMATCH: i32 = -1;

/// Upper bound on a user-supplied submit timeout.
///
/// The ABI field is a `u32` of milliseconds, so without a cap a caller could
/// keep a syscall inside the engine for weeks. Ten seconds is far beyond any
/// real RK3588 job while still bounding the wait.
const MAX_TIMEOUT_MS: u32 = 10_000;

/// One core: its window, and the handshake with its interrupt line.
///
/// `expect` and `state` are the whole of the submitter/ISR protocol. They are
/// per core because a multi-core job gives each core a different slice, and
/// therefore a different expected status — sharing one would let the core that
/// finishes first mark the ones still running as mismatched.
pub(crate) struct NpuCore {
    pub(crate) index: usize,
    pub(crate) regs: CoreRegs,
    /// The status this core's slice expects, saturated. Written before the
    /// core is started.
    expect: AtomicU32,
    /// One of [`PENDING`], [`DONE`], [`MISMATCH`].
    state: AtomicI32,
    /// Whether this core has ever raised its line; the first time is worth a
    /// line of log, the rest are not.
    irq_seen: AtomicBool,
    /// The interrupt number, for the log above.
    pub(crate) irq: usize,
}

impl NpuCore {
    pub(crate) fn new(index: usize, regs: CoreRegs, irq: usize) -> Self {
        Self {
            index,
            regs,
            expect: AtomicU32::new(0),
            state: AtomicI32::new(PENDING),
            irq_seen: AtomicBool::new(false),
            irq,
        }
    }

    /// Wipes every interrupt bit left set by firmware or a previous owner.
    pub(crate) fn clear_interrupts(&self) {
        self.regs.clear_interrupts();
    }

    /// Blocks every interrupt source. Teardown and wedge only.
    ///
    /// `INT_MASK` is an enable mask: the vendor driver writes the expected
    /// completion bits to arm a core. Zero therefore blocks every source;
    /// writing all ones would enable all seventeen.
    pub(crate) fn mask_all(&self) {
        self.regs.mask_all();
    }

    /// Reads the identification pair. `None` when the core does not answer.
    pub(crate) fn version(&self) -> Option<(u32, u32)> {
        let version = self.regs.version();
        (version == regs::VERSION_MAGIC).then(|| (version, self.regs.version_num()))
    }
}

/// One core's share of a submission, resolved.
struct CoreJob {
    core: usize,
    start: u32,
    number: u32,
    first: RknpuTask,
    last: RknpuTask,
}

pub(crate) struct Engine {
    cores: Vec<NpuCore>,
    /// Serializes submissions: the core state and MMIO below are a single
    /// protocol, not reentrant. Sleepable because a submit waits on hardware.
    submit_lock: Mutex<()>,
    /// Set when a job timed out or reported a mismatch; the cores could not be
    /// reset from here, so no further job may reuse them until rebind.
    wedged: AtomicBool,
}

impl Engine {
    pub(crate) fn new(cores: Vec<NpuCore>) -> Arc<Self> {
        Arc::new(Self {
            cores,
            submit_lock: Mutex::new(()),
            wedged: AtomicBool::new(false),
        })
    }

    pub(crate) fn cores(&self) -> &[NpuCore] {
        &self.cores
    }

    fn core(&self, index: usize) -> Option<&NpuCore> {
        self.cores.iter().find(|core| core.index == index)
    }

    /// One core's interrupt line fired.
    ///
    /// Runs in hardirq context, so it says nothing unless something is wrong:
    /// a job finishes in microseconds, and at 1.5 Mbaud a line of log costs
    /// more than the job did.
    pub(crate) fn handle_irq(&self, core: usize) {
        let Some(core_ref) = self.core(core) else {
            return;
        };
        let status = core_ref.regs.int_status();
        // Acquire pairs with the Release store in `submit`, so the expected
        // mask is visible before the core was started.
        let expect = core_ref.expect.load(Ordering::Acquire);

        if !core_ref.irq_seen.swap(true, Ordering::Relaxed) {
            // Once per core per boot. Three lines, and they are the plainest
            // evidence that each core is running its own slice and raising its
            // own line — rather than that we wrote registers and the hardware
            // did nothing.
            info!(
                "rknpu: core{core} answered on IRQ {} first time, status {status:#x}",
                core_ref.irq
            );
        }

        // Release publishes the result to the submitter, whose poll loads the
        // state with Acquire. `expect` itself is only read here after the
        // submitter stored it with Release and fenced before starting the core.
        if fuzz_status(status) != expect {
            core_ref.state.store(MISMATCH, Ordering::Release);
            warn!(
                "rknpu: core{core} status {status:#x} does not match expected {expect:#x} (raw \
                 {:#x}, done {:#x})",
                core_ref.regs.int_raw_status(),
                core_ref.regs.task_status() & regs::PC_TASK_NUMBER_MASK,
            );
        } else {
            core_ref.state.store(DONE, Ordering::Release);
        }

        // Clear this core's own bits. The EOI is written by the exception
        // frame after the handler returns.
        core_ref.regs.clear_interrupts();
    }

    /// Resolves the requested core slices into descriptor pairs.
    ///
    /// A slice outside the buffer is refused here: the descriptors are
    /// dereferenced, so a bad slice must fail instead of faulting later.
    fn prepare_jobs(&self, req: &SubmitRequest<'_>) -> Result<Vec<CoreJob>, EngineError> {
        let params = req.params;
        let picked = pick_cores(params.core_mask, &self.cores)?;
        // The slice index follows the *requested* mask, not the number of
        // cores that answered to it: `AUTO` is rewritten to a single core by
        // the vendor driver, and only then do the two agree.
        let use_core_num = if params.core_mask == abi::RKNPU_CORE_AUTO_MASK {
            1
        } else {
            picked.len()
        };

        let max_tasks = req.tasks_len / core::mem::size_of::<RknpuTask>();
        let mut jobs = Vec::with_capacity(picked.len());
        for &core in &picked {
            // With three cores the slices live at [2..4]; with one or two they
            // live at [0..1]. That offset is the vendor's, and a single-core
            // job cannot tell it from the alternative.
            let slice = if use_core_num == 3 { core + 2 } else { core };
            let share = params.subcore_task[slice];
            let (start, number) = (share.task_start, share.task_number);

            // The only check made against the slices, and it is the kernel's
            // own safety floor rather than a reading of the runtime's intent:
            // the descriptors are dereferenced, so a slice outside the buffer
            // must fail here instead of faulting later. A job that is refused
            // is quick to explain; one the hardware stalled partway through is
            // not.
            //
            // In particular there is deliberately **no** check that the slice
            // lies inside `[task_start, task_start + task_number)`. That rule
            // was tried and is wrong: the runtime packs each core's share into
            // its own region of the task array, so the correct slices sit
            // outside the job's nominal range, and enforcing it rejected the
            // right answer and then stalled the core.
            if number == 0 || start as usize + number as usize > max_tasks {
                warn!(
                    "rknpu: slice {slice} out of bounds (start={start} number={number} \
                     max={max_tasks}) -- refusing the submission"
                );
                return Err(EngineError::Invalid);
            }

            jobs.push(CoreJob {
                core,
                start,
                number,
                first: task_at(req.tasks, req.tasks_len, start as usize)?,
                last: task_at(req.tasks, req.tasks_len, (start + number - 1) as usize)?,
            });
        }
        Ok(jobs)
    }

    /// Writes core `job`'s slice into the submission registers and starts it.
    ///
    /// The sequence is the vendor driver's, and three details in it are not
    /// guessable:
    ///
    /// * `PC_DATA_ADDR` is written `1` first to select slave mode;
    /// * the single-register group selector carries the **core number**
    ///   ([`regs::s_pointer_for`]) — writing the bare group constant happens to
    ///   be right on core 0 and sends cores 1 and 2 somewhere else;
    /// * `PC_DMA_BASE_ADDR` is written `0`, which is what the runtime puts in
    ///   `task_base_addr` anyway.
    ///
    /// There is deliberately no read-back check. `PC_DATA_ADDR` and
    /// `PC_TASK_CONTROL` are consumed by the hardware, so a read immediately
    /// after the write races the device and reports a mismatch that is not
    /// one; see the vendor bring-up, which added that check and removed it
    /// again for exactly this reason.
    fn commit(&self, job: &CoreJob, flags: u32) {
        let regs = &self.cores[job.core].regs;
        let scale = regs::PC_DATA_AMOUNT_SCALE;
        let pingpong = u32::from(flags & abi::RKNPU_JOB_PINGPONG != 0);

        regs.set_data_addr(1);

        let selector = regs::s_pointer_for(job.core);
        regs.set_cna_pointer(selector);
        regs.set_core_pointer(selector);

        regs.set_data_addr(job.first.regcmd_addr as u32);
        let amount = (job.first.regcfg_amount + regs::PC_DATA_EXTRA_AMOUNT).div_ceil(scale) - 1;
        regs.set_data_amount(amount);

        regs.set_int_mask(job.last.int_mask);
        regs.set_int_clear(job.first.int_mask);

        let control =
            ((regs::PC_TASK_COMMAND | pingpong) << regs::PC_TASK_NUMBER_BITS) | job.number;
        regs.set_task_control(control);

        regs.set_dma_base(0);

        regs.set_op_en(1);
        regs.set_op_en(0);
    }

    /// Prints what the cores look like after a job that did not finish.
    ///
    /// Only on the failure path: a stalled core is the one case where the
    /// registers still hold the evidence, and where the alternative to
    /// printing them is guessing.
    fn dump_after_timeout(&self, jobs: &[CoreJob]) {
        for job in jobs {
            let regs = &self.cores[job.core].regs;
            // Copied out of the packed descriptors before they reach a format
            // argument: a `warn!` argument is a reference, and taking one into
            // a packed field is undefined behaviour.
            let first = job.first;
            let last = job.last;
            let (regcmd, cfg_amount) = (first.regcmd_addr, first.regcfg_amount);
            let expect = last.int_mask;
            warn!(
                "rknpu: core{} stalled: op_en={:#x} status={:#x} task_status={:#x} \
                 pc_data_addr={:#x} amount={:#x} control={:#x}",
                job.core,
                regs.op_en(),
                regs.int_status(),
                regs.task_status() & regs::PC_TASK_NUMBER_MASK,
                regs.data_addr(),
                regs.data_amount(),
                regs.task_control(),
            );
            warn!(
                "rknpu:   core{} slice tasks[{}..{}] regcmd={regcmd:#x} amount={cfg_amount} \
                 expect={expect:#x}",
                job.core,
                job.start,
                job.start + job.number - 1,
            );
        }
    }
}

/// Reads the `index`-th task descriptor out of the submission buffer.
///
/// Unaligned: the descriptor is packed and the device reads it at its own
/// offsets, so the array has no alignment promise inside the buffer.
fn task_at(tasks: *const u8, tasks_len: usize, index: usize) -> Result<RknpuTask, EngineError> {
    let task_size = core::mem::size_of::<RknpuTask>();
    let offset = index.checked_mul(task_size).ok_or(EngineError::Invalid)?;
    let end = offset.checked_add(task_size).ok_or(EngineError::Invalid)?;
    if tasks.is_null() || end > tasks_len {
        return Err(EngineError::Invalid);
    }
    // SAFETY: the card guarantees `tasks` is the live linear mapping of at
    // least `tasks_len` bytes for the duration of the call, and `end` was
    // checked against that length. `RknpuTask` is packed and the device reads
    // it unaligned; `read_unaligned` imposes no alignment. The buffer is also
    // user-mapped, so a concurrent write may tear the descriptor; that is a
    // data value the caller owns, and no reference is retained here.
    let source = unsafe { tasks.add(offset) };
    // SAFETY: as above; `source` points at one readable `RknpuTask` inside the
    // caller-owned buffer.
    Ok(unsafe { core::ptr::read_unaligned(source.cast::<RknpuTask>()) })
}

/// The cores a `core_mask` asks for.
///
/// `AUTO` means "you choose", and the choice is exactly one core — the same
/// one the vendor driver picks. The other accepted masks are the single cores
/// and the pairs and triple the hardware has; anything else is refused rather
/// than rounded to something that would run a different job than the caller
/// asked for.
fn pick_cores(mask: u32, cores: &[NpuCore]) -> Result<Vec<usize>, EngineError> {
    use abi::{RKNPU_CORE_AUTO_MASK, RKNPU_CORE0_MASK, RKNPU_CORE1_MASK, RKNPU_CORE2_MASK};

    if mask == RKNPU_CORE_AUTO_MASK {
        return Ok(alloc::vec![0]);
    }
    let supported = RKNPU_CORE0_MASK
        | RKNPU_CORE1_MASK
        | RKNPU_CORE2_MASK
        | RKNPU_CORE0_MASK
        | RKNPU_CORE1_MASK
        | RKNPU_CORE0_MASK
        | RKNPU_CORE2_MASK
        | RKNPU_CORE1_MASK
        | RKNPU_CORE2_MASK;
    if mask & !supported != 0 {
        return Err(EngineError::Invalid);
    }
    let picked: Vec<usize> = (0..abi::MAX_CORES)
        .filter(|i| mask & (1 << i) != 0)
        .collect();
    if picked.is_empty() || picked.iter().any(|&c| c >= cores.len()) {
        return Err(EngineError::Invalid);
    }
    Ok(picked)
}

/// Saturates each two-bit pair of the interrupt status.
///
/// Only "did this pair report" matters, and the low twelve bits of
/// `INT_STATUS` carry parts that move as a job progresses — comparing the raw
/// status against the expected mask never matches, and the symptom is a job
/// that visibly completed being reported as a status mismatch. Saturating a
/// pair absorbs that.
///
/// The low twelve bits are **not** a completion count, whatever the reference
/// bring-up calls them: the accepted interrupt mask only passes bits 8 and 9,
/// and a status that really carried bits 10 and 11 would saturate to `0xf00`
/// and mismatch on every job, which does not happen. For a count, read
/// task-status register — and only while a job is stuck, because the
/// hardware clears it once the job completes.
const fn fuzz_status(status: u32) -> u32 {
    let mut fuzz = 0;
    let mut pair = 0;
    while pair < 12 {
        if status & (0x3 << pair) != 0 {
            fuzz |= 0x3 << pair;
        }
        pair += 2;
    }
    fuzz
}

impl NpuEngine for Engine {
    fn hw_version(&self) -> u32 {
        regs::VERSION_MAGIC
    }

    fn submit(&self, req: SubmitRequest<'_>) -> Result<SubmitDone, EngineError> {
        // One job at a time: the per-core handshake and the MMIO sequence are
        // a single protocol, and two submitters interleaving them would let
        // one job's completion satisfy the other's wait.
        let _guard = self.submit_lock.lock();
        if self.wedged.load(Ordering::Acquire) {
            warn!("rknpu: submit refused: the cores are wedged after a failed job");
            return Err(EngineError::Wedged);
        }

        let params = req.params;
        if params.task_number == 0 || req.tasks.is_null() {
            return Err(EngineError::Invalid);
        }

        let jobs = self.prepare_jobs(&req)?;

        // Arm every core before starting any of them. Arming one and starting
        // it before the next is armed lets the fast one interrupt into a core
        // whose expected status has not been written yet, and that reads as a
        // mismatch on a machine that is merely quick.
        for job in &jobs {
            let core = &self.cores[job.core];
            // Release: the ISR on another CPU must see the expected mask and
            // the PENDING reset before it can classify a completion. The fence
            // below orders these Normal-memory stores before the Device-nGnRnE
            // register writes that start the core.
            core.expect
                .store(fuzz_status(job.last.int_mask), Ordering::Release);
            core.state.store(PENDING, Ordering::Release);
        }

        // `commit` writes MMIO with volatile stores, not the kernel's
        // barrier-adding `Mmio` wrapper, so order the handshake stores before
        // the Device writes explicitly.
        fence(Ordering::Release);
        let started_at = monotonic_time_nanos();
        for job in &jobs {
            self.commit(job, params.flags);
        }

        let budget_ms = if params.timeout == 0 {
            abi::DEFAULT_TIMEOUT_MS
        } else {
            params.timeout.min(MAX_TIMEOUT_MS)
        };
        if params.timeout > MAX_TIMEOUT_MS {
            warn!(
                "rknpu: timeout {} ms capped to {MAX_TIMEOUT_MS} ms",
                params.timeout
            );
        }
        let deadline_ns = started_at.saturating_add(budget_ms as u64 * 1_000_000);

        // Spin briefly, then yield: a real job finishes in microseconds, but a
        // user-supplied timeout must not turn into an unbounded busy wait.
        let mut spins = 0u32;
        loop {
            let mut all_done = true;
            for job in &jobs {
                match self.cores[job.core].state.load(Ordering::Acquire) {
                    MISMATCH => {
                        warn!("rknpu: core{} reported a mismatched status", job.core);
                        self.wedge(&jobs);
                        return Err(EngineError::Status);
                    }
                    PENDING => all_done = false,
                    _ => {}
                }
            }
            if all_done {
                let elapsed_ns = monotonic_time_nanos().saturating_sub(started_at);
                return Ok(SubmitDone {
                    task_counter: params.task_number,
                    hw_elapse_time_ns: elapsed_ns as i64,
                });
            }
            if monotonic_time_nanos() >= deadline_ns {
                warn!(
                    "rknpu: job did not finish within {budget_ms} ms (mask {:#x}, {} core(s))",
                    params.core_mask,
                    jobs.len()
                );
                self.dump_after_timeout(&jobs);
                self.wedge(&jobs);
                return Err(EngineError::Timeout);
            }
            if spins < 32 {
                core::hint::spin_loop();
                spins += 1;
            } else {
                ktask::yield_now();
            }
        }
    }
}

impl Engine {
    /// Blocks and clears the cores a failed job used, and refuses further
    /// submissions.
    ///
    /// The port has no CRU reset provider, so a core that is still running
    /// cannot be stopped here; masking its line and rejecting later jobs is
    /// the strongest safe action. The timed-out job may still write its output,
    /// so the caller must treat the buffer as invalid (the ioctl returns EIO).
    fn wedge(&self, jobs: &[CoreJob]) {
        for job in jobs {
            self.cores[job.core].mask_all();
            self.cores[job.core].clear_interrupts();
        }
        self.wedged.store(true, Ordering::Release);
    }
}

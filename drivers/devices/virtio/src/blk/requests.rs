// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Device-owned requests. Boxes retain protocol and data memory until DMA retirement.

use alloc::{boxed::Box, vec};
use core::{ptr::NonNull, sync::atomic::fence};

use block::{
    BioOperation,
    completion::{BlockCompletionOperations, BlockCompletionStatus},
};
use driver_os_api::{IrqEvent, IrqHandler};
use intrusive_collections::{LinkedList, LinkedListAtomicLink, intrusive_adapter};
use virtio_drivers::{
    Error,
    device::blk::{BlkReq, BlkResp, MAX_DATA_SEGMENTS, ring_doorbell},
};

use super::*;

// Drain available completions in one softirq pass instead of a single transfer.
// Each reclaim publishes `used_event`; processing only one transfer per pass
// (the old budget) multiplied the softirq round-trips and widened the
// event-index lost-interrupt window under concurrent PMS-scan I/O (G42). The
// per-pass batch is bounded by the hardware queue size; the pass count bounds
// total work so a saturated device cannot monopolize the softirq.
const COMPLETION_DRAIN_BATCH: usize = 16;
const COMPLETION_MAX_PASSES: usize = 4;

/// Gated block-I/O stall diagnostic (G42). When enabled, `queue_rq` periodically
/// logs the in-flight request count and whether the device used ring holds
/// unprocessed completions, distinguishing a lost driver→device notify (used
/// ring empty) from a lost device→driver IRQ/softirq (used ring non-empty).
static BLK_DIAG: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static BLK_SUBMIT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// G43: counts doorbell rings (notify_device) so a stuck queue can be checked
/// against whether kicks were actually issued versus the device ignoring them.
static BLK_DOORBELL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// G43: sampled IRQ counter (log every 8192nd IRQ to limit observer overhead).
static BLK_IRQ_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// G43: idle-poll heartbeat counter (log every 5000th drained poll, ~10s).
static BLK_IDLE_POLL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Enables the G42 block-I/O stall diagnostic.
pub fn enable_blk_diag() {
    BLK_DIAG.store(true, Ordering::Relaxed);
}

struct VirtioRequest {
    links: LinkedListAtomicLink,
    header: BlkReq,
    response: BlkResp,
    request: block::Request,
    // A single sector is staged only if hardware cannot describe its fragments.
    bounce: Option<Box<[u8]>>,
    result: DriverResult,
}

intrusive_adapter!(RequestAdapter = Box<VirtioRequest>: VirtioRequest {
    links => LinkedListAtomicLink
});

type RequestList = LinkedList<RequestAdapter>;

impl VirtioRequest {
    fn new(mut request: block::Request, max_segments: usize) -> Box<Self> {
        let count = request.vectors_mut().len();
        let needs_bounce = count > max_segments
            && request
                .vectors_mut()
                .any(|vector| !vector.bytes().len().is_multiple_of(SECTOR_SIZE));
        Box::new(Self {
            links: LinkedListAtomicLink::new(),
            header: BlkReq::default(),
            response: BlkResp::default(),
            request,
            bounce: needs_bounce.then(|| vec![0; SECTOR_SIZE].into_boxed_slice()),
            result: Ok(()),
        })
    }

    fn finish(self) {
        self.request.complete(self.result);
    }

    // VirtIOBlk::new bounds max_segments by MAX_DATA_SEGMENTS; this adapter's
    // init_device ensures max_size can hold the single-sector fallback.
    // Select a sector-aligned prefix fitting the actual device segment limits.
    // This is deterministic until advance(), so completion rebuilds exactly the
    // submitted descriptor list, without retaining a second payload allocation.
    fn transfer_segments(
        &mut self,
        max_segments: usize,
        max_size: usize,
        output: &mut [Option<NonNull<[u8]>>],
    ) -> (usize, usize) {
        let operation = self.request.operation();
        let (mut count, mut len) = (0, 0);
        for mut vector in self.request.vectors_mut() {
            let segment = if operation == BioOperation::Read {
                NonNull::from(vector.bytes_mut().expect("validated read extent"))
            } else {
                NonNull::from(vector.bytes())
            };
            let mut offset = 0;
            while offset < segment.len() && count < max_segments {
                let size = (segment.len() - offset).min(max_size);
                let data = segment.as_ptr().cast::<u8>().wrapping_add(offset);
                output[count] = Some(NonNull::slice_from_raw_parts(
                    NonNull::new(data).unwrap(),
                    size,
                ));
                count += 1;
                len += size;
                offset += size;
            }
            if count == max_segments {
                break;
            }
        }
        let mut tail = len % SECTOR_SIZE;
        len -= tail;
        while tail != 0 {
            let segment = output[count - 1].take().unwrap();
            if segment.len() <= tail {
                tail -= segment.len();
                count -= 1;
            } else {
                output[count - 1] = Some(NonNull::slice_from_raw_parts(
                    segment.cast(),
                    segment.len() - tail,
                ));
                tail = 0;
            }
        }
        (count, len)
    }

    fn copy_sector(&mut self, to_bounce: bool) {
        let bytes = self.bounce.as_mut().expect("fragmented sector staging");
        let mut copied = 0;
        for mut vector in self.request.vectors_mut() {
            let len = vector.bytes().len().min(SECTOR_SIZE - copied);
            if to_bounce {
                bytes[copied..copied + len].copy_from_slice(&vector.bytes()[..len]);
            } else {
                vector.bytes_mut().expect("validated read extent")[..len]
                    .copy_from_slice(&bytes[copied..copied + len]);
            }
            copied += len;
            if copied == SECTOR_SIZE {
                break;
            }
        }
        assert_eq!(copied, SECTOR_SIZE);
    }

    // The node is raw-owned across calls; the device lock excludes all competing
    // submit/reclaim accesses. complete is called only after peek_used.
    fn transfer<H: Hal, T: Transport>(
        &mut self,
        device: &mut InnerDev<H, T>,
        token: Option<u16>,
    ) -> Result<(Option<u16>, usize), Error> {
        if self.request.operation() == BioOperation::Flush {
            return match token {
                // SAFETY: the raw-owned node retains these protocol fields
                // through the later completion under the same device lock.
                None => unsafe { device.flush_nb(&mut self.header, &mut self.response) }
                    .map(|token| (token, 0)),
                Some(token) => {
                    // SAFETY: this is token's original storage after peek_used,
                    // and the device lock excludes another reclaimer.
                    unsafe { device.complete_flush(token, &self.header, &mut self.response) }
                        .map(|()| (None, 0))
                }
            };
        }
        let sector = usize::try_from(self.request.sector()).map_err(|_| Error::InvalidParam)?;
        let mut segments = [None; MAX_DATA_SEGMENTS];
        let (mut count, mut len) = self.transfer_segments(
            device.max_segments(),
            device.max_segment_size(),
            &mut segments,
        );
        let is_bounced = len == 0;
        if is_bounced {
            if token.is_none() && self.request.operation() == BioOperation::Write {
                self.copy_sector(true);
            }
            segments[0] = Some(NonNull::from(
                &mut **self.bounce.as_mut().expect("fragmented sector staging"),
            ));
            count = 1;
            len = SECTOR_SIZE;
        }
        let result = match self.request.operation() {
            BioOperation::Read => {
                let mut buffers: [&mut [u8]; MAX_DATA_SEGMENTS] =
                    core::array::from_fn(|_| &mut [][..]);
                for (buffer, segment) in buffers.iter_mut().zip(&mut segments[..count]) {
                    // SAFETY: validated read bios own these disjoint destinations;
                    // no hardware accesses them before submission or after peek_used.
                    *buffer = unsafe { segment.as_mut().unwrap().as_mut() };
                }
                match token {
                    // SAFETY: the raw-owned node retains disjoint protocol and
                    // data buffers until the exact descriptor list is reclaimed.
                    None => unsafe {
                        device.read_blocks_sg_nb(
                            sector,
                            &mut self.header,
                            &mut buffers[..count],
                            &mut self.response,
                        )
                    }
                    .map(Some),
                    // SAFETY: peek_used reported this token and these are its
                    // original buffers; the device lock serializes reclamation.
                    Some(token) => unsafe {
                        device.complete_read_blocks_sg(
                            token,
                            &self.header,
                            &mut buffers[..count],
                            &mut self.response,
                        )
                    }
                    .map(|()| None),
                }
            }
            BioOperation::Write => {
                let mut buffers = [&[][..]; MAX_DATA_SEGMENTS];
                for (buffer, segment) in buffers.iter_mut().zip(&segments[..count]) {
                    // SAFETY: write sources remain initialized and shared-only;
                    // request ownership retains them through descriptor retirement.
                    *buffer = unsafe { segment.unwrap().as_ref() };
                }
                match token {
                    // SAFETY: the raw-owned node retains disjoint protocol and
                    // data buffers until the exact descriptor list is reclaimed.
                    None => unsafe {
                        device.write_blocks_sg_nb(
                            sector,
                            &mut self.header,
                            &buffers[..count],
                            &mut self.response,
                        )
                    }
                    .map(Some),
                    // SAFETY: peek_used reported this token and these are its
                    // original buffers; the device lock serializes reclamation.
                    Some(token) => unsafe {
                        device.complete_write_blocks_sg(
                            token,
                            &self.header,
                            &buffers[..count],
                            &mut self.response,
                        )
                    }
                    .map(|()| None),
                }
            }
            BioOperation::Flush => unreachable!(),
        };
        if token.is_some()
            && is_bounced
            && result.is_ok()
            && self.request.operation() == BioOperation::Read
        {
            self.copy_sector(false);
        }
        result.map(|token| (token, len))
    }
}

/// Owns queued and submitted requests, including their protocol allocations.
pub(super) struct BlockRequests {
    pending: RequestList,
    // Each non-null token owns one Box transferred before DMA publication.
    in_flight: Box<[Option<NonNull<VirtioRequest>>]>,
}

impl BlockRequests {
    pub(super) fn new(descriptors: u16) -> Self {
        Self {
            pending: RequestList::new(RequestAdapter::NEW),
            in_flight: (0..descriptors).map(|_| None).collect(),
        }
    }

    pub(super) fn is_drained(&self) -> bool {
        self.pending.is_empty() && self.in_flight.iter().all(Option::is_none)
    }

    /// G42 diagnostic: number of BIOs queued but not yet submitted to the device.
    pub(super) fn pending_len(&self) -> usize {
        self.pending.iter().count()
    }

    /// G42 diagnostic: number of descriptors currently in flight on the device.
    pub(super) fn in_flight_count(&self) -> usize {
        self.in_flight.iter().filter(|slot| slot.is_some()).count()
    }

    fn dispatch<H: Hal, T: Transport>(
        &mut self,
        device: &mut InnerDev<H, T>,
        completed: &mut RequestList,
    ) {
        while let Some(node) = self.pending.pop_front() {
            // End Box's exclusive ownership before exposing protocol addresses;
            // no Box move/retag occurs while hardware may access these bytes.
            let pointer = NonNull::new(Box::into_raw(node)).expect("non-null request allocation");
            // SAFETY: this is the freshly transferred unique Box, not yet submitted.
            // The device lock protects its transition into the owning token table.
            let node = unsafe { &mut *pointer.as_ptr() };
            let submitted = node.transfer(device, None).map(|(token, _)| token);
            match submitted {
                Err(Error::QueueFull) => {
                    // SAFETY: QueueFull publishes no descriptors. This pointer
                    // still owns the Box transferred above, with no device access.
                    self.pending
                        .push_front(unsafe { Box::from_raw(pointer.as_ptr()) });
                    break;
                }
                Ok(Some(token)) => {
                    assert!(
                        self.in_flight[usize::from(token)]
                            .replace(pointer)
                            .is_none()
                    );
                }
                result => {
                    node.result = result.map(|_| ()).map_err(as_driver_error);
                    // SAFETY: an error or no-op flush has no live DMA references;
                    // ownership was never transferred into the token table.
                    completed.push_back(unsafe { Box::from_raw(pointer.as_ptr()) });
                }
            }
        }
    }

    fn reclaim<H: Hal, T: Transport>(
        &mut self,
        device: &mut InnerDev<H, T>,
        completed: &mut RequestList,
        budget: usize,
    ) {
        for _ in 0..budget {
            let Some(token) = device.peek_used() else {
                break;
            };
            let pointer = self.in_flight[usize::from(token)]
                .take()
                .expect("owned submitted token");
            // SAFETY: the token owns this allocation. peek_used ended device
            // writes; the held lock excludes other reclaimers. The raw owner is
            // retained until complete_* proves descriptor/mapping retirement.
            let node = unsafe { &mut *pointer.as_ptr() };
            let result = node.transfer(device, Some(token));
            node.result = match result {
                Ok((_, len)) => {
                    node.request
                        .advance(len)
                        .expect("retired sector-aligned prefix");
                    Ok(())
                }
                Err(Error::IoError) => Err(DriverError::Io),
                Err(Error::Unsupported) => Err(DriverError::Unsupported),
                #[expect(
                    clippy::panic,
                    reason = "CG-021-no-panic-on-reachable-failure: any other completion error \
                              leaves DMA reclamation ambiguous; panic aborts before freeing live \
                              buffers"
                )]
                Err(error) => panic!("virtio block descriptor reclamation failed: {error:?}"),
            };
            // SAFETY: complete_* retired the original buffers; reconstruct the
            // sole Box owned by the token and transfer it to terminal callbacks.
            let node = unsafe { Box::from_raw(pointer.as_ptr()) };
            if node.result.is_ok() && !node.request.is_data_complete() {
                self.pending.push_back(node);
            } else {
                completed.push_back(node);
            }
        }
    }
}

impl<H: Hal, T: Transport> VirtIoBlkDev<H, T> {
    /// Notifies the device after `avail.idx` is published, OUTSIDE the
    /// IRQ-disabled `state` lock (G46). The notify VM-exit (a ranchu I/O port
    /// write, or a memory BAR write) must not be held IRQ-off: holding the
    /// `SpinNoIrq` device lock across it lets other CPUs spin IRQ-disabled
    /// waiting for the lock, masking their local timer interrupts and
    /// livelocking the guest (all vCPUs 100%, guest time frozen). The doorbell
    /// is a fixed idempotent register write, so it needs no lock once the ring
    /// is published. Falls back to an under-lock kick only when the transport
    /// exposes no fixed doorbell.
    fn notify_device(&self) {
        BLK_DOORBELL.fetch_add(1, Ordering::Relaxed);
        // G43: make every prior store (notably the avail.idx / descriptor
        // publication, which may have been issued by another CPU under the
        // device lock) globally visible before the doorbell write reaches the
        // device. On x86 TSO this is redundant for the submitting CPU, but the
        // doorbell can be rung by the poll/softirq path on a different CPU than
        // the publisher; the full fence closes any cross-CPU store→doorbell
        // ordering gap so the device never reads a stale avail.idx after a kick.
        fence(Ordering::SeqCst);
        if let Some(doorbell) = self.doorbell {
            ring_doorbell(doorbell);
        } else {
            let mut state = self.state.lock();
            if let Some(device) = state.device.as_mut() {
                device.kick();
            }
        }
    }

    /// G42 always-on completion safety net. Retires orphaned used entries whose
    /// device→driver completion IRQ was lost (event-index suppression racing the
    /// driver going idle, or a ranchu INTx edge) even when no new I/O is
    /// submitted. The submission-time net in `queue_rq` cannot fire once every
    /// waiter is blocked on the stalled bio, so a host poll thread calls this
    /// periodically. Idle-guarded: a healthy, drained queue incurs no kick.
    pub(super) fn poll_completions(&self) {
        {
            let mut state = self.state.lock();
            // Polling-mode devices already reclaim inline in `queue_rq`; a
            // closing/suspended device must not resubmit. Skip both.
            if !state.is_irq_driven || !state.is_accepting {
                return;
            }
            let BlockState {
                device,
                requests,
                stall_last_used,
                stall_polls,
                stall_dumped,
                ..
            } = &mut *state;
            let Some(device) = device else {
                return;
            };
            if requests.is_drained() && device.peek_used().is_none() {
                *stall_polls = 0;
                *stall_dumped = false;
                // G43 idle heartbeat (~10s): confirms the poll thread is alive and
                // the virtio queue is drained. If a guest freeze coincides with
                // BLKIDLE (inflight=0), the stall is downstream of virtio (folio
                // retire / stacked dm / waiter wake), not a stuck virtio bio.
                let n = BLK_IDLE_POLL.fetch_add(1, Ordering::Relaxed);
                if n.is_multiple_of(5000) {
                    log::warn!(
                        "BLKIDLE {} inflight=0 used_mem={} doorbells={}",
                        self.name,
                        device.ring_state()[2],
                        BLK_DOORBELL.load(Ordering::Relaxed)
                    );
                }
                return;
            }
            // G43 always-on one-shot stall capture (minimal overhead: a compare
            // and counter under the lock the poll already holds, no per-poll
            // logging). When in-flight work exists but the device's `used.idx`
            // stops advancing for ~2s, report the ring state once. This catches
            // a clean-timing freeze without the periodic logging that itself
            // perturbs the race it is meant to observe.
            if device.peek_used().is_none() {
                let used_mem = device.ring_state()[2];
                if used_mem == *stall_last_used {
                    *stall_polls = stall_polls.saturating_add(1);
                } else {
                    *stall_last_used = used_mem;
                    *stall_polls = 0;
                    *stall_dumped = false;
                }
                if *stall_polls >= 1000 && !*stall_dumped {
                    *stall_dumped = true;
                    let rs = device.ring_state();
                    log::warn!(
                        "BLKSTALL {} inflight={} pend={} doorbells={} ring[avail_pub={} \
                         avail_mem={} used_mem={} last_used={} used_event={} avail_event={}]",
                        self.name,
                        requests.in_flight_count(),
                        requests.pending_len(),
                        BLK_DOORBELL.load(Ordering::Relaxed),
                        rs[0],
                        rs[1],
                        rs[2],
                        rs[3],
                        rs[4],
                        rs[5]
                    );
                }
            } else {
                *stall_polls = 0;
                *stall_dumped = false;
            }
        }
        // Outstanding work exists (in-flight, queued replenishment, or an
        // unclaimed used entry): drain it through the same bounded path the
        // Block softirq uses, releasing any stalled waiter.
        let _status = self.process_completed_requests();
    }

    fn finish_requests(&self, mut completed: RequestList) {
        while let Some(node) = completed.pop_front() {
            node.finish();
            let notification = {
                let mut state = self.state.lock();
                state.active_requests -= 1;
                if state.active_requests == 0 && !state.is_accepting {
                    state.drain_notification.take()
                } else {
                    None
                }
            };
            if let Some(notification) = notification {
                notification.notify_completion();
            }
        }
    }
}

impl<H: Hal, T: Transport> block::BlkMqOperations for VirtIoBlkDev<H, T> {
    fn queue_rq(&self, request: block::Request) {
        let max_segments = {
            let state = self.state.lock();
            let Some(device) = state.device.as_ref().filter(|_| state.is_accepting) else {
                drop(state);
                request.complete(Err(DriverError::Io));
                return;
            };
            device.max_segments()
        };
        let node = VirtioRequest::new(request, max_segments);
        let mut completed = RequestList::new(RequestAdapter::NEW);
        let irq_driven;
        {
            let mut state = self.state.lock();
            if !state.is_accepting {
                drop(state);
                node.request.complete(Err(DriverError::Io));
                return;
            }
            state.active_requests += 1;
            let diag_active = state.active_requests;
            let BlockState {
                device,
                requests,
                is_irq_driven,
                ..
            } = &mut *state;
            let device = device.as_mut().expect("accepting transport");
            irq_driven = *is_irq_driven;
            requests.pending.push_back(node);
            // G43: reclaim already-completed used entries BEFORE dispatching new
            // work. A burst of completions can sit in the used ring while the
            // completion IRQ/softirq is delayed (shared-INTx claim race or
            // event-index suppression); if descriptors stay exhausted, dispatch
            // hits QueueFull and the submitting task stalls with the folio still
            // locked. Draining first frees descriptors and retires the finished
            // bios (releasing their folio waiters) on the submitting task itself,
            // independent of the intermittent deferred drain. Bounded; the
            // softirq/blkpoll drain the rest.
            requests.reclaim(device, &mut completed, COMPLETION_DRAIN_BATCH);
            requests.dispatch(device, &mut completed);
            if BLK_DIAG.load(Ordering::Relaxed) {
                let n = BLK_SUBMIT.fetch_add(1, Ordering::Relaxed);
                if n.is_multiple_of(256) {
                    let used_pending = device.peek_used().is_some();
                    let pend = requests.pending_len();
                    let inflight = requests.in_flight_count();
                    let rs = device.ring_state();
                    log::warn!(
                        "BLKDIAG {} active={} used_pending={} pend={} inflight={} irq_driven={} \
                         ring[avail_pub={} avail_mem={} used_mem={} last_used={} used_event={} \
                         avail_event={}]",
                        self.name,
                        diag_active,
                        used_pending,
                        pend,
                        inflight,
                        irq_driven,
                        rs[0],
                        rs[1],
                        rs[2],
                        rs[3],
                        rs[4],
                        rs[5]
                    );
                }
            }
            if !irq_driven {
                // Early boot has no completion executor and runs single-CPU, so
                // the notify VM-exit under the lock cannot livelock other CPUs.
                // Kick, then poll the same owned queue to retirement; no second
                // request or waiting object.
                device.kick();
                while !requests.is_drained() {
                    requests.reclaim(device, &mut completed, usize::MAX);
                    requests.dispatch(device, &mut completed);
                    device.kick();
                    core::hint::spin_loop();
                }
            } else if device.peek_used().is_some() {
                // Lost-IRQ safety net (G42): under event-index suppression the
                // device→driver interrupt can race with the driver going idle,
                // leaving a completed used entry unclaimed until the next IRQ
                // that never arrives. Reclaim any already-completed entries at
                // submission time so a stalled waiter is released even if its
                // completion IRQ was lost. Bounded; the softirq drains the rest.
                // The notify is deferred to `notify_device` outside the lock.
                requests.reclaim(device, &mut completed, COMPLETION_DRAIN_BATCH);
                requests.dispatch(device, &mut completed);
            }
        }
        // IRQ-driven submission: notify the device OUTSIDE the IRQ-off lock
        // (G46), closing the event-index lost-notify window (G42) without
        // holding the slow notify VM-exit IRQ-disabled. Polling mode already
        // kicked under the lock above.
        if irq_driven {
            self.notify_device();
        }
        self.finish_requests(completed);
    }
}

impl<H: Hal, T: Transport> IrqHandler for VirtIoBlkDev<H, T> {
    fn handle(&self, irq: usize) -> IrqEvent {
        let isr = self
            .state
            .lock()
            .device
            .as_mut()
            .map(|device| device.ack_interrupt());
        let handled = isr.is_some_and(|status| !status.is_empty());
        // G43: sampled IRQ trace (every 8192nd) to avoid per-IRQ logging overhead
        // perturbing the clean-timing stall it is meant to observe.
        if BLK_DIAG.load(Ordering::Relaxed) {
            let n = BLK_IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
            if n.is_multiple_of(8192) {
                log::warn!(
                    "BLKIRQ {} irq={} isr={:?} handled={}",
                    self.name,
                    irq,
                    isr.map(|s| s.bits()),
                    handled
                );
            }
        }
        if handled {
            IrqEvent::HANDLED
        } else {
            IrqEvent::NOT_HANDLED
        }
    }
}

impl<H: Hal, T: Transport> BlockCompletionOperations for VirtIoBlkDev<H, T> {
    fn process_completed_requests(&self) -> BlockCompletionStatus {
        let mut completed = RequestList::new(RequestAdapter::NEW);
        let status;
        {
            let mut state = self.state.lock();
            let BlockState {
                device, requests, ..
            } = &mut *state;
            let Some(device) = device else {
                return BlockCompletionStatus::CaughtUp;
            };
            // Drain available completions and resubmit replenishment within one
            // pass. Replenishment uses existing request nodes and nonblocking
            // transport operations; no submitting task has to wake to advance the
            // FIFO. The bounded loop drains a burst without monopolizing the
            // softirq (G42). The ring lives in DMA memory, so reclaim/dispatch
            // are fast memory ops; the slow notify VM-exit is deferred to
            // `notify_device` after the lock is released (G46).
            let mut passes = 0;
            loop {
                requests.reclaim(device, &mut completed, COMPLETION_DRAIN_BATCH);
                requests.dispatch(device, &mut completed);
                passes += 1;
                if device.peek_used().is_none() || passes >= COMPLETION_MAX_PASSES {
                    break;
                }
            }
            // Full barrier before deciding the queue is empty: the device must
            // observe our `used_event` update (published by the last pop_used)
            // before we read `used.idx` again. Release/Acquire on different ring
            // locations does not order this store→load pair on x86; without the
            // fence the driver can read a stale empty used ring, go idle, and miss
            // a completion the device then produces without re-evaluating
            // `used_event` — the event-index lost-interrupt stall (G42). Mirrors
            // Linux virtio_mb() + virtqueue_poll().
            fence(Ordering::SeqCst);
            status = if device.peek_used().is_some() {
                BlockCompletionStatus::MorePending
            } else {
                BlockCompletionStatus::CaughtUp
            };
        }
        // Single unconditional re-kick after the drain, outside the IRQ-off lock
        // (G46): forces the device to re-read avail.idx for any replenishment
        // submitted above, closing the event-index lost-notify window (G42)
        // without holding the slow notify VM-exit IRQ-disabled. One kick suffices
        // — the device processes every available descriptor on a single notify.
        self.notify_device();
        self.finish_requests(completed);
        status
    }
}

unittest::path_mod_test!(
    pub(super) mod requests_unittest,
    "../../ut-tests/blk_requests_unittest.rs",
);

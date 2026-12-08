// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Goldfish pipe v2 **host transport** and `/dev/goldfish_pipe` device.
//!
//! This module supplies the transport half of the v2 protocol whose pure
//! framing lives in [`crate::pipe_v2`]: a [`HostChannel`] implemented over the
//! device's MMIO register window plus the device-level shared pages, and a
//! [`GoldfishPipeDevice`] (`DeviceFileOps`) that drives the per-open pipe
//! lifecycle (open on first use, the first write carries the NUL-terminated
//! service name the host connects on, read/write scatter-gather, close on
//! release).
//!
//! # Enumeration boundary
//!
//! Discovering the ranchu goldfish-pipe MMIO base/IRQ, mapping the register
//! window (`ioremap`) and registering the completion IRQ are integration glue
//! owned outside this crate (see `WIRING.md` §9). That glue maps the registers,
//! builds a [`MmioRegs`] over the mapped window and calls
//! [`register_mmio_pipe_device`]. Until then the [`crate::pipe::GoldfishPipe`]
//! stub keeps answering `ENODEV`. Command submission polls the shared status
//! word with the pipe lock released, so it never sleeps holding a lock the IRQ
//! handler also takes.
//!
//! # Execution context
//!
//! `open`/`read`/`write`/`release`/`poll` run in sleepable syscall context. The
//! shared command/status pages are guest RAM the host also maps; the register
//! window is device MMIO accessed only through [`PipeRegsAccess`].

use alloc::{collections::BTreeMap, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use kalloc::{PageRef, UsageKind, alloc_zeroed_pages_exact_ref};
use kpoll::{IoEvents, PollContext, PollRegisterError, PollSet, Pollable};
use ksync::{Mutex, static_lock};
use ktask::future::{block_on, poll_io, timeout};
use kvfs::{DeviceFileOps, VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult};
use memaddr::PAGE_SIZE_4K;

use crate::pipe_v2::{
    self, HostChannel, MAX_BUFFERS_PER_COMMAND, MAX_SIGNALLED_PIPES, PIPE_DRIVER_VERSION, PipeCmd,
    cmd_offset, encode_header, encode_rw_params, error, reg, status_to_result, wake,
};

/// G53 gated host-RPC latency diagnostic (`xkernel.g53lat=1`, default off, zero
/// hot-path cost when unused). Measures per-command host completion latency and
/// read AGAIN/OK counts to distinguish host-renderer slowness from a kernel
/// wake delay in the display-commit path. Dumped periodically by `pipepoll`.
mod lat {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    pub(super) static ENABLED: AtomicBool = AtomicBool::new(false);
    static CMD_TOTAL: AtomicU32 = AtomicU32::new(0);
    static CMD_SLOW: AtomicU32 = AtomicU32::new(0);
    static CMD_MAX_US: AtomicU32 = AtomicU32::new(0);
    static READ_AGAIN: AtomicU32 = AtomicU32::new(0);
    static READ_OK: AtomicU32 = AtomicU32::new(0);

    pub(super) fn enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    pub(super) fn start() -> u64 {
        if enabled() {
            khal::time::monotonic_time_nanos()
        } else {
            0
        }
    }

    pub(super) fn record_cmd(start: u64) {
        if !enabled() || start == 0 {
            return;
        }
        let us = ((khal::time::monotonic_time_nanos().saturating_sub(start)) / 1_000) as u32;
        CMD_TOTAL.fetch_add(1, Ordering::Relaxed);
        CMD_MAX_US.fetch_max(us, Ordering::Relaxed);
        if us > 100_000 {
            CMD_SLOW.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn read_again() {
        if enabled() {
            READ_AGAIN.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn read_ok() {
        if enabled() {
            READ_OK.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Logs and resets the window counters; called periodically by `pipepoll`.
    pub(super) fn dump_reset() {
        if !enabled() {
            return;
        }
        let total = CMD_TOTAL.swap(0, Ordering::Relaxed);
        let slow = CMD_SLOW.swap(0, Ordering::Relaxed);
        let max_us = CMD_MAX_US.swap(0, Ordering::Relaxed);
        let again = READ_AGAIN.swap(0, Ordering::Relaxed);
        let ok = READ_OK.swap(0, Ordering::Relaxed);
        log::info!(
            "[g53lat] cmd total={total} slow>100ms={slow} max={}us | read ok={ok} again={again}",
            max_us
        );
    }
}

/// G43 gated gfxstream command-opcode trace (`xkernel.gfxtrace=1`, default off,
/// zero hot-path cost when unused). Logs the leading bytes of each opengles
/// pipe write so the guest→host gfxstream command stream (e.g. the
/// host-composer `rcSetVSyncEnabled` / `rcPresentDisplay` opcodes) can be
/// correlated with the host present-complete response. The goldfish pipe v2
/// transport only carries bytes (Linux `goldfish_pipe.c` has no fd passing);
/// the gfxstream opcode lives in the write payload, so tracing the payload
/// head shows whether the vsync-enable / present commands are submitted.
mod gfxtrace {
    use core::sync::atomic::{AtomicBool, Ordering};

    pub(super) static ENABLED: AtomicBool = AtomicBool::new(false);

    pub(super) fn enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    /// Logs the pipe id, payload length and leading opcode bytes of a write.
    pub(super) fn write_cmd(id: u32, buf: &[u8]) {
        if !enabled() {
            return;
        }
        let head = buf
            .iter()
            .take(16)
            .fold(0u128, |acc, &b| (acc << 8) | u128::from(b));
        log::info!(
            "[gfxtrace] write pipe={id} len={} head={head:#034x}",
            buf.len()
        );
    }
}

/// G43 gated adb-pipe IN-wake diagnostic (`xkernel.adbtrace=1`, default off,
/// zero hot-path cost when unused). The guest `adbd` reaches the host adb
/// server over the goldfish "adb" qemud service and waits in `epoll` for the
/// transport fd to become readable (the host CNXN handshake). Unlike the
/// graphics opengles pipe — whose RenderEngine does blocking reads that arm
/// `WakeOnRead` on `AGAIN` — an epoll-only waiter never enters the read path, so
/// before the G43 fix nothing armed the host READ wake and the cached IN bit
/// never set: adbd's epoll slept forever and adb stayed offline. These traces
/// confirm the service-name connect, the epoll-IN arming and the host signal
/// drain so the IN-wake path can be verified against the working opengles pipe.
mod adbtrace {
    use core::sync::atomic::{AtomicBool, Ordering};

    pub(super) static ENABLED: AtomicBool = AtomicBool::new(false);

    pub(super) fn enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    /// Logs the NUL-terminated service name a pipe's first write connects to.
    pub(super) fn connect(id: u32, buf: &[u8]) {
        if !enabled() {
            return;
        }
        let end = buf
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(buf.len().min(32));
        let name = core::str::from_utf8(&buf[..end]).unwrap_or("<binary>");
        log::warn!("[adbtrace] connect pipe={id} service={name}");
    }

    /// Logs an epoll-IN registration arming the host READ wake.
    pub(super) fn arm_in(id: u32, issued: bool) {
        if enabled() {
            log::warn!("[adbtrace] epoll-IN arm pipe={id} issued={issued}");
        }
    }

    /// Logs a host signalled-buffer entry drained into the per-pipe cache.
    pub(super) fn signal(id: u32, flags: u32, new_signal: bool) {
        if enabled() {
            log::warn!("[adbtrace] signal pipe={id} flags={flags:#x} new={new_signal}");
        }
    }
}

/// MMIO register access seam. The transport reads/writes 32-bit device
/// registers only through this trait so it can be unit-tested with a mock and
/// driven by a mapped window (`MmioRegs`) in production.
pub trait PipeRegsAccess: Send + Sync {
    /// Reads the 32-bit register at byte offset `off`.
    fn read32(&self, off: u32) -> u32;
    /// Writes `val` to the 32-bit register at byte offset `off`.
    fn write32(&self, off: u32, val: u32);
}

impl<T: PipeRegsAccess> PipeRegsAccess for Arc<T> {
    fn read32(&self, off: u32) -> u32 {
        (**self).read32(off)
    }

    fn write32(&self, off: u32, val: u32) {
        (**self).write32(off, val)
    }
}

/// Volatile MMIO register window over a mapped base address.
///
/// The base must be a mapped device register window (the integration glue
/// `ioremap`s the ranchu goldfish-pipe MMIO region). Offsets are the v2
/// [`reg`] constants.
pub struct MmioRegs {
    base: usize,
}

impl MmioRegs {
    /// Wraps a mapped register window at kernel virtual address `base`.
    ///
    /// # Safety
    /// `base` must point to a mapped, exclusive goldfish-pipe v2 register
    /// window of at least 64 bytes that stays valid for this value's lifetime.
    pub unsafe fn new(base: usize) -> Self {
        Self { base }
    }
}

impl PipeRegsAccess for MmioRegs {
    fn read32(&self, off: u32) -> u32 {
        // SAFETY: the constructor guarantees a mapped register window; `off`
        // is a v2 register offset (< 64) and the access is 4-byte aligned.
        unsafe { core::ptr::read_volatile((self.base + off as usize) as *const u32) }
    }

    fn write32(&self, off: u32, val: u32) {
        // SAFETY: same mapped-window guarantee as `read32`; a volatile store
        // rings the host or publishes a shared-buffer address.
        unsafe { core::ptr::write_volatile((self.base + off as usize) as *mut u32, val) }
    }
}

/// Kernel virtual address of a shared page's backing RAM.
fn page_va(page: &PageRef) -> usize {
    kaddr_layout::p2v(page.phys_addr().as_usize())
}

/// A command page shared with the host for one pipe id. The full 336-buffer
/// parameter set (`cmd_offset::SIZE` = 4056 bytes) fits in one 4 KiB page.
struct CommandPage {
    page: PageRef,
    /// Cached host wake flags ([`wake`]) for this pipe, accumulated by the
    /// periodic signalled-buffer drain. `poll` reports readiness from this
    /// cache instead of issuing a synchronous host `Poll` round-trip on every
    /// `epoll` re-check: the ranchu opengles pipe answers `Poll` always-ready,
    /// so a level-triggered `epoll` driven by the unconditional 2 ms wake spun
    /// surfaceflinger's render thread and starved the scheduler (G49). The
    /// cache is edge-driven — a bit is set only when the host signals it and
    /// cleared when the I/O it signalled can no longer proceed (read/write
    /// returns `AGAIN`), mirroring Linux `goldfish_pipe`'s signalled-event wake.
    signalled: AtomicU32,
    /// Monotonic ns of the last `WakeOnRead`/`WakeOnWrite` arming issued for this
    /// pipe (G61). The ranchu host signals readiness once per arming; re-arming
    /// on every `AGAIN` retry made the always-ready opengles pipe re-publish a
    /// signal immediately, driving a continuous re-arm/re-signal wake cycle that
    /// saturated the shared swiftshader host renderer under high host load (the
    /// load-sensitive residual graphics freeze). A cooldown bounds the re-arm
    /// rate; the arming persists host-side until it fires, and the 1 s
    /// `PIPE_IO_POLL_US` timeout safety net re-issues the command (and re-arms)
    /// if a signal is lost, so forward progress is preserved.
    last_arm_ns: AtomicU64,
    /// Set once an `epoll`/`poll` waiter registers IN interest on this pipe
    /// (G43 adb IN-wake). An epoll-only waiter (the guest `adbd` awaiting the
    /// host CNXN handshake) never enters the blocking-read `AGAIN` path that
    /// arms `WakeOnRead`, so the host never signals READ and the cached IN bit
    /// never sets. `register_poll` arms the host READ wake on IN registration
    /// and marks this flag; the periodic poll thread re-arms it as a lost-signal
    /// safety net (mirroring `PIPE_IO_POLL_US` for blocking readers) so a parked
    /// epoll waiter always makes progress.
    in_interest: AtomicBool,
    /// Whether the first write (the NUL-terminated service-name connect) has
    /// been issued on this pipe; used only to gate the `adbtrace` connect log.
    connected: AtomicBool,
}

impl CommandPage {
    fn alloc() -> VfsResult<Self> {
        let page = alloc_zeroed_pages_exact_ref(1, PAGE_SIZE_4K, UsageKind::Dma)
            .map_err(|_| VfsError::NoMemory)?;
        Ok(Self {
            page,
            signalled: AtomicU32::new(0),
            last_arm_ns: AtomicU64::new(0),
            in_interest: AtomicBool::new(false),
            connected: AtomicBool::new(false),
        })
    }

    fn va(&self) -> usize {
        page_va(&self.page)
    }

    fn phys(&self) -> u64 {
        self.page.phys_addr().as_usize() as u64
    }

    fn buf(&mut self) -> &mut [u8] {
        // SAFETY: the page is exclusive owned RAM of 1 page, unpublished to
        // any other kernel owner; the host accesses it only via its physical
        // address after the command is rung.
        unsafe { core::slice::from_raw_parts_mut(self.va() as *mut u8, PAGE_SIZE_4K) }
    }
}

/// Goldfish pipe v2 host channel over a register window.
pub struct MmioHostChannel<R: PipeRegsAccess> {
    regs: R,
    /// Device-level open-command parameter page (`command_buffer_ptr` +
    /// `rw_params_max_count`), published once via `OPEN_BUFFER[_HIGH]`.
    open_params: PageRef,
    /// Device-level signalled-pipe buffer (`MAX_SIGNALLED_PIPES` entries).
    signalled: PageRef,
    /// Per-pipe command pages, keyed by host pipe id.
    pipes: Mutex<BTreeMap<u32, CommandPage>>,
}

impl<R: PipeRegsAccess> MmioHostChannel<R> {
    /// Builds the channel, publishes the shared pages and handshakes version.
    ///
    /// # Errors
    /// Returns `NoMemory` if a shared page cannot be allocated, or `Io` if the
    /// device reports an unsupported version.
    pub fn new(regs: R) -> VfsResult<Self> {
        let open_params = alloc_zeroed_pages_exact_ref(1, PAGE_SIZE_4K, UsageKind::Dma)
            .map_err(|_| VfsError::NoMemory)?;
        let signalled = alloc_zeroed_pages_exact_ref(1, PAGE_SIZE_4K, UsageKind::Dma)
            .map_err(|_| VfsError::NoMemory)?;

        // open-command params: command_buffer_ptr (u64) + rw_params_max_count (u32).
        let op_va = page_va(&open_params);
        // SAFETY: exclusive owned zeroed page; the host reads it only after the
        // address is published below.
        unsafe { core::ptr::write_unaligned(op_va as *mut u64, 0) };
        // SAFETY: same exclusive owned page, the rw_params_max_count field at +8.
        unsafe { core::ptr::write_unaligned((op_va + 8) as *mut u32, MAX_BUFFERS_PER_COMMAND) };

        let chan = Self {
            regs,
            open_params,
            signalled,
            pipes: Mutex::new(BTreeMap::new()),
        };
        chan.publish_buffers();
        chan.handshake_version()?;
        Ok(chan)
    }

    fn publish_buffers(&self) {
        let op = self.open_params.phys_addr().as_usize() as u64;
        let sg = self.signalled.phys_addr().as_usize() as u64;
        self.regs.write32(reg::OPEN_BUFFER, op as u32);
        self.regs.write32(reg::OPEN_BUFFER_HIGH, (op >> 32) as u32);
        self.regs.write32(reg::SIGNAL_BUFFER, sg as u32);
        self.regs
            .write32(reg::SIGNAL_BUFFER_HIGH, (sg >> 32) as u32);
        self.regs
            .write32(reg::SIGNAL_BUFFER_COUNT, MAX_SIGNALLED_PIPES);
    }

    fn handshake_version(&self) -> VfsResult<()> {
        self.regs.write32(reg::VERSION, PIPE_DRIVER_VERSION);
        let device = self.regs.read32(reg::VERSION);
        if device < pipe_v2::PIPE_CURRENT_DEVICE_VERSION {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    /// Allocates the command page for a freshly opened pipe id.
    pub fn alloc_pipe(&self, id: u32) -> VfsResult<()> {
        let page = CommandPage::alloc()?;
        self.pipes.lock().insert(id, page);
        Ok(())
    }

    /// Releases a pipe's command page.
    pub fn free_pipe(&self, id: u32) {
        self.pipes.lock().remove(&id);
    }

    /// Drains the signalled-pipe buffer, returning `(id, flags)` pairs.
    pub fn take_signalled(&self) -> Vec<(u32, u32)> {
        let count = self.regs.read32(reg::GET_SIGNALLED);
        let n = (count as usize).min(MAX_SIGNALLED_PIPES as usize);
        let mut out = Vec::with_capacity(n);
        let base = page_va(&self.signalled) as *const u64;
        for i in 0..n {
            // SAFETY: exclusive owned signalled page the host fills with u64
            // entries; `i < n <= MAX_SIGNALLED_PIPES` stays within the page.
            let entry = unsafe { core::ptr::read_unaligned(base.wrapping_add(i)) };
            out.push(((entry >> 32) as u32, entry as u32));
        }
        out
    }

    /// Drains the device signalled-pipe buffer into the per-pipe cached wake
    /// flags, returning whether any pipe received a new host signal.
    ///
    /// This is the Linux `goldfish_pipe_interrupt` → `signalled_pipes_add_locked`
    /// equivalent: the host publishes `(id, flags)` entries and reading
    /// `GET_SIGNALLED` claims (clears) the pending count. Only a real signal
    /// sets a cache bit, so the periodic poll thread wakes `epoll` waiters just
    /// on host events rather than unconditionally (G49).
    pub fn drain_signalled(&self) -> bool {
        let entries = self.take_signalled();
        if entries.is_empty() {
            return false;
        }
        let pipes = self.pipes.lock();
        let mut new_signal = false;
        for (id, flags) in entries {
            if let Some(page) = pipes.get(&id) {
                // G56: only treat a host signal as "new" when it sets a bit that
                // was not already cached. The ranchu opengles pipe is
                // always-ready and re-signals the same READ/WRITE bits every
                // poll; waking the epoll poll source on every re-signal of an
                // already-latched bit produced a wake storm that drove a
                // level-triggered `epoll` userspace busy-loop (the residual
                // ~60s graphics freeze). Edge-trigger the wake on the 0->1
                // transition so a waiter is woken once per genuinely new event;
                // the cached bit still reports readiness until the I/O consumes
                // it (clear-on-drain), so a blocking read/write is unaffected.
                let old = page.signalled.fetch_or(flags, Ordering::Relaxed);
                if flags & !old != 0 {
                    new_signal = true;
                }
                adbtrace::signal(id, flags, flags & !old != 0);
            }
        }
        new_signal
    }

    /// Returns the cached host wake flags ([`wake`]) for pipe `id`.
    pub fn poll_events(&self, id: u32) -> u32 {
        self.pipes
            .lock()
            .get(&id)
            .map_or(0, |page| page.signalled.load(Ordering::Relaxed))
    }

    /// Sets a cached wake bit for pipe `id` (used to seed initial writability).
    pub fn seed_event(&self, id: u32, bit: u32) {
        if let Some(page) = self.pipes.lock().get(&id) {
            page.signalled.fetch_or(bit, Ordering::Relaxed);
        }
    }

    /// Clears a cached wake bit for pipe `id` once the I/O it signalled can no
    /// longer proceed (read/write returned `AGAIN`), so `poll` stops reporting
    /// readiness until the host signals the event again (clear-on-drain).
    pub fn clear_event(&self, id: u32, bit: u32) {
        if let Some(page) = self.pipes.lock().get(&id) {
            page.signalled.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// Arms a host readiness wake (`WakeOnRead`/`WakeOnWrite`) for pipe `id`,
    /// rate-limited per pipe (G61).
    ///
    /// The ranchu host publishes a readiness signal once per arming and the
    /// arming persists host-side until it fires, so re-arming on every `AGAIN`
    /// retry is redundant. On the always-ready opengles pipe a redundant re-arm
    /// makes the host re-publish a signal immediately, which `pipepoll` drains
    /// into a fresh 0->1 cached-bit transition and wakes the blocked reader,
    /// which retries `AGAIN` and re-arms again — a continuous re-arm/re-signal
    /// cycle. Under high host load several surfaceflinger threads doing this
    /// saturate the shared swiftshader renderer and freeze the guest (the
    /// load-sensitive residual graphics freeze). The cooldown caps the re-arm
    /// rate; a genuine host signal still wakes the reader promptly, and the
    /// `PIPE_IO_POLL_US` timeout safety net re-issues the command (and re-arms
    /// once the cooldown expires) if a signal is lost, preserving forward
    /// progress. Returns whether an arming command was actually issued.
    pub fn arm_wake(&self, id: u32, cmd: PipeCmd) -> bool {
        let now = khal::time::monotonic_time_nanos();
        {
            let pipes = self.pipes.lock();
            let Some(page) = pipes.get(&id) else {
                return false;
            };
            let last = page.last_arm_ns.load(Ordering::Relaxed);
            if last != 0 && now.saturating_sub(last) < PIPE_ARM_COOLDOWN_NS {
                return false;
            }
            page.last_arm_ns.store(now, Ordering::Relaxed);
        }
        let _ = self.run_simple(id, cmd);
        true
    }

    /// Records epoll IN interest on pipe `id` and arms the host READ wake (G43
    /// adb IN-wake). An epoll-only waiter never enters the blocking-read `AGAIN`
    /// path that arms `WakeOnRead`, so without this the host never signals READ
    /// and the cached IN bit never sets — the guest `adbd` epoll slept forever
    /// and adb stayed offline. The arming is rate-limited by [`Self::arm_wake`];
    /// the periodic [`Self::rearm_in_interest`] safety net recovers a lost signal.
    pub fn note_in_interest(&self, id: u32) {
        if let Some(page) = self.pipes.lock().get(&id) {
            page.in_interest.store(true, Ordering::Relaxed);
        }
        let issued = self.arm_wake(id, PipeCmd::WakeOnRead);
        adbtrace::arm_in(id, issued);
    }

    /// Lost-signal safety net for epoll-IN waiters (G43): re-arms `WakeOnRead`
    /// for every pipe that has registered IN interest but no cached READ signal,
    /// so a parked epoll waiter (e.g. `adbd` awaiting CNXN) makes progress even
    /// if a host signal was lost or an arming was suppressed by the cooldown.
    /// Called periodically by the poll thread; [`Self::arm_wake`]'s cooldown
    /// bounds the host re-arm rate. Mirrors `PIPE_IO_POLL_US` for blocking readers.
    pub fn rearm_in_interest(&self) {
        let ids: Vec<u32> = {
            let pipes = self.pipes.lock();
            pipes
                .iter()
                .filter(|(_, page)| {
                    page.in_interest.load(Ordering::Relaxed)
                        && page.signalled.load(Ordering::Relaxed) & wake::READ == 0
                })
                .map(|(&id, _)| id)
                .collect()
        };
        for id in ids {
            self.arm_wake(id, PipeCmd::WakeOnRead);
        }
    }

    /// Logs the service-name connect on a pipe's first write (`adbtrace` gated).
    pub fn trace_connect(&self, id: u32, buf: &[u8]) {
        if !adbtrace::enabled() {
            return;
        }
        if let Some(page) = self.pipes.lock().get(&id)
            && !page.connected.swap(true, Ordering::Relaxed)
        {
            adbtrace::connect(id, buf);
        }
    }

    /// Encodes, publishes and rings a command on pipe `id`, then polls its
    /// shared status word to completion, returning the host status word.
    ///
    /// `encode` fills the pipe's command buffer (header + read/write params, or
    /// a pre-framed command). It runs **under the pipes lock together with the
    /// `command_buffer_ptr` publish and the `CMD` ring**: `command_buffer_ptr`
    /// is a *device-global* field the host reads synchronously when `CMD` is
    /// written, so the (buffer address, `CMD`) pair must be atomic against other
    /// pipes' submissions. The previous code dropped the lock before ringing
    /// `CMD`, so a concurrent pipe could overwrite `command_buffer_ptr` in that
    /// window and the host executed the *wrong* command buffer on this pipe — a
    /// clobbered `WakeOnRead` arming never reached the host, the host never
    /// signalled this pipe, and a blocking read slept forever (the hwcomposer
    /// display-init deadlock that stalled `system_server` at phase 100, G55).
    /// Encoding under the same lock also serializes a single pipe's own
    /// read/write command-buffer content against a concurrent reader/writer.
    ///
    /// The lock is released before [`Self::poll_status`], which may sleep up to
    /// the host-completion timeout, so a slow host never blocks other pipes'
    /// submission. The host captures `command_buffer_ptr` during the `CMD`
    /// write's VM exit, so releasing the lock right after the ring is safe.
    fn run_command_encoded(
        &self,
        id: u32,
        encode: impl FnOnce(&mut [u8]) -> VfsResult<()>,
    ) -> VfsResult<i32> {
        let lat_start = lat::start();
        let status_ptr;
        {
            let mut pipes = self.pipes.lock();
            let page = pipes.get_mut(&id).ok_or(VfsError::NoSuchDevice)?;
            encode(page.buf())?;
            status_ptr = (page.va() + cmd_offset::STATUS) as *const i32;
            // Seed a sentinel so a host-written success status of 0 is
            // distinguishable from "not yet completed".
            // SAFETY: exclusive owned command page status word.
            unsafe { core::ptr::write_unaligned(status_ptr as *mut i32, STATUS_PENDING) };
            let phys = page.phys();
            // Publish this pipe's command buffer and ring the host while still
            // holding the lock, so the pair is atomic (see the method doc).
            // SAFETY: exclusive owned open-params page command_buffer_ptr field.
            unsafe { core::ptr::write_unaligned(page_va(&self.open_params) as *mut u64, phys) };
            self.regs.write32(reg::CMD, id);
        }
        let result = self.poll_status(status_ptr);
        lat::record_cmd(lat_start);
        result
    }

    /// Polls the shared host-completion status word: a short bounded fast spin
    /// then a sleep-poll slow path that yields the CPU (G46 residual).
    fn poll_status(&self, status_ptr: *const i32) -> VfsResult<i32> {
        // Poll the shared status word the host writes on completion.
        //
        // Fast path: a short bounded spin catches the common case where the
        // host completes within microseconds, avoiding a scheduler round-trip.
        for _ in 0..COMMAND_SPIN_FAST {
            // SAFETY: the host writes this status word via the published
            // physical address; a volatile read observes the latest value.
            let status = unsafe { core::ptr::read_volatile(status_ptr) };
            if status != STATUS_PENDING {
                return Ok(status);
            }
            core::hint::spin_loop();
        }
        // Slow path: the host is a separate process and may be loaded (the
        // ranchu renderer shares the host with other work). Busy-spinning here
        // would monopolize this vCPU and, with the 2 ms pipe-poll safety net
        // re-running `poll` plus several surfaceflinger threads issuing pipe
        // commands concurrently, livelock the guest — every vCPU pinned at 100%
        // while boot starves (G46 residual). Sleep between polls so other tasks
        // run; bound the total wait so a missing host backend cannot hang the
        // caller forever. `run_command` runs in sleepable syscall context with
        // no lock held (the pipes lock was dropped before ringing), so sleeping
        // is safe and yields the CPU instead of spinning it.
        for _ in 0..COMMAND_POLL_MAX {
            // SAFETY: the same exclusive owned status word as the fast path.
            let status = unsafe { core::ptr::read_volatile(status_ptr) };
            if status != STATUS_PENDING {
                return Ok(status);
            }
            ktask::sleep(ktime_types::TimeSpan::from_micros(COMMAND_POLL_SLEEP_US));
        }
        Err(VfsError::Io)
    }

    /// Encodes a header into pipe `id`'s buffer, rings it and returns the
    /// syscall result (byte count or poll flags).
    fn run_simple(&self, id: u32, cmd: PipeCmd) -> VfsResult<usize> {
        status_to_result(self.run_command_encoded(id, |buf| encode_header(buf, id, cmd))?)
    }
}

impl<R: PipeRegsAccess> HostChannel for MmioHostChannel<R> {
    fn submit(&self, id: u32, command: &[u8]) -> i32 {
        match self.run_command_encoded(id, |buf| {
            if command.len() > buf.len() {
                return Err(VfsError::InvalidInput);
            }
            buf[..command.len()].copy_from_slice(command);
            Ok(())
        }) {
            Ok(status) => status,
            // Unknown pipe or an over-long command is an invalid argument, as
            // before; a host-completion failure maps to IO.
            Err(VfsError::NoSuchDevice | VfsError::InvalidInput) => error::INVAL,
            Err(_) => error::IO,
        }
    }
}

/// Sentinel seeded into a command's status word before ringing the host, so a
/// host-written success status of 0 is distinguishable from "not completed".
const STATUS_PENDING: i32 = i32::MIN;

/// Fast-path spin budget for a host pipe-command completion (G46 residual).
/// Catches the common microsecond-scale host response without a scheduler
/// round-trip; beyond this the wait sleeps so it cannot monopolize a vCPU.
const COMMAND_SPIN_FAST: u32 = 2_000;
/// Slow-path sleep interval between host-completion polls. Short enough to
/// keep pipe latency low, long enough to yield the CPU to other tasks.
const COMMAND_POLL_SLEEP_US: u64 = 100;
/// Slow-path poll budget: 50_000 × 100 µs ≈ 5 s total host-completion timeout,
/// bounding the wait so a missing host backend cannot hang the caller forever.
const COMMAND_POLL_MAX: u32 = 50_000;

/// Bounded yield after a read/write returns `AGAIN` (G51 residual freeze).
///
/// The ranchu opengles pipe is always-ready: arming `WakeOnRead`/`WakeOnWrite`
/// on `AGAIN` can make the host publish a fresh readiness signal immediately,
/// which `pipepoll` drains into the cached bit and wakes the poll source, so
/// `poll_io` re-runs the host command without ever sleeping. With several
/// surfaceflinger threads doing this concurrently the guest livelocks (every
/// vCPU pinned, guest time frozen — the intermittent ~52s freeze). A short
/// sleep on `AGAIN` forces the caller to yield the CPU each iteration, capping
/// the retry rate and leaving the scheduler free even when the host re-signals
/// spuriously. The host response is still picked up promptly (within one
/// backoff) once it arrives; this is a bring-up accommodation for the ranchu
/// host-renderer transport, not a change to the edge-driven readiness model.
const PIPE_AGAIN_BACKOFF_US: u64 = 2_000;

/// Per-pipe cooldown between `WakeOnRead`/`WakeOnWrite` arming commands (G61).
///
/// Bounds the redundant re-arm/re-signal cycle on the always-ready ranchu
/// opengles pipe that saturated the shared swiftshader host renderer under high
/// host load (the load-sensitive residual graphics freeze). 20 ms caps the
/// arming rate at ~50 Hz per pipe while a genuine host signal still wakes the
/// reader immediately; the 1 s `PIPE_IO_POLL_US` timeout re-arms after the
/// cooldown if a signal is lost, so forward progress is preserved.
const PIPE_ARM_COOLDOWN_NS: u64 = 20_000_000;

/// G58 forward-progress safety net for a blocking pipe read/write.
///
/// A blocking reader/writer parks in `poll_io` until the host publishes a
/// READ/WRITE signal into the signalled buffer. That signal can be lost: the
/// ranchu host only re-signals on a fresh readiness transition, so a
/// `clear_event` that drops the cached bit *after* the host already signalled
/// (or a `WakeOnRead` arming the host does not re-honour because data is already
/// pending) leaves the parked caller waiting for an event that never comes.
/// This parked `surfaceflinger`/`hwcomposer` main threads in a goldfish-pipe
/// `read`, so they never replied to `ISurfaceComposer.getCompositionColorSpaces`
/// and `system_server`'s `DisplayManagerService.<init>` blocked until the
/// Watchdog killed it — the clean-probe boot loop.
///
/// Wrapping `poll_io` in a bounded `timeout` re-issues the host Read/Write
/// command periodically even when no signal arrives, so the caller always makes
/// progress (the host is polled directly, like the virtio block-poll safety net).
/// The fast path is unchanged: a genuine host signal wakes `poll_io` and the
/// command completes well before the timeout. The interval bounds the retry rate
/// and yields the CPU each iteration, so a missing/lost signal cannot monopolize
/// a vCPU (the G51 freeze was a *userspace* tight retry loop on returned
/// EAGAIN/0; this read blocks in-kernel and never returns EAGAIN/0 to userspace).
///
/// The interval is deliberately coarse (1 s): the fast path is the host signal
/// waking `poll_io` immediately, so this timeout only fires when no signal
/// arrives (the lost-signal case). A coarse interval is essential — every
/// timeout re-poll re-issues Read *and re-arms* `WakeOnRead`, and on the
/// always-ready ranchu opengles pipe a re-arm makes the host re-publish a READ
/// signal, so a short (1–10 ms) timeout drove a continuous re-arm/re-signal
/// cycle from every blocked reader that saturated the shared swiftshader host
/// renderer and froze the guest (~58–86 s, qemu ~500–650 % CPU). At 1 s the
/// re-poll rate is ~1/s per blocked reader (negligible host load) while still
/// recovering a lost signal well within the system_server Watchdog window.
///
/// NOTE (G43 graphics-stall investigation): shortening this interval does NOT
/// fix the composer `presentDisplay` stall. There the blocking read returns
/// `AGAIN` in a loop because the host never delivers the vsync-synchronized
/// frame-completion event (the guest `display_0_vsync_thread` sits idle in
/// `nanosleep`), not because a readiness signal was lost; a faster re-poll just
/// re-issues `AGAIN` reads and adds host load. The stall is a vsync-enable /
/// host-completion delivery gap, not a transport timeout gap.
const PIPE_IO_POLL_US: u64 = 1_000_000;

/// Per-open file state for `/dev/goldfish_pipe`.
struct PipeFile {
    id: u32,
}

/// `/dev/goldfish_pipe` device backed by a v2 host channel.
pub struct GoldfishPipeDevice<R: PipeRegsAccess> {
    channel: Arc<MmioHostChannel<R>>,
    next_id: AtomicU32,
    /// Woken periodically (and on host signals) so `epoll`/`poll` waiters
    /// re-check [`Self::poll`], which queries the host for current readiness.
    /// Without a registered poll source the default `register_poll` is a no-op
    /// and an `epoll_wait` on the opengles pipe sleeps forever even once the
    /// host renderer has data (G47: surfaceflinger main blocked in epoll).
    poll_set: Arc<PollSet>,
}

impl<R: PipeRegsAccess> GoldfishPipeDevice<R> {
    /// Creates the device over a host channel.
    pub fn new(channel: Arc<MmioHostChannel<R>>) -> Self {
        Self {
            channel,
            next_id: AtomicU32::new(1),
            poll_set: Arc::new(PollSet::new()),
        }
    }

    /// Builds the scatter-gather list for a kernel buffer, one entry per page
    /// chunk, using the direct-map physical address of each page.
    fn sg_list(buf: &[u8]) -> (Vec<u64>, Vec<u32>) {
        let mut ptrs = Vec::new();
        let mut sizes = Vec::new();
        let mut va = buf.as_ptr() as usize;
        let mut remaining = buf.len();
        while remaining > 0 && ptrs.len() < MAX_BUFFERS_PER_COMMAND as usize {
            let page_off = va % PAGE_SIZE_4K;
            let chunk = (PAGE_SIZE_4K - page_off).min(remaining);
            ptrs.push(kaddr_layout::v2p(va) as u64);
            sizes.push(chunk as u32);
            va += chunk;
            remaining -= chunk;
        }
        (ptrs, sizes)
    }

    fn rw_command(&self, id: u32, cmd: PipeCmd, buf: &[u8]) -> VfsResult<usize> {
        let (ptrs, sizes) = Self::sg_list(buf);
        status_to_result(self.channel.run_command_encoded(id, |cbuf| {
            encode_header(cbuf, id, cmd)?;
            encode_rw_params(cbuf, &ptrs, &sizes, MAX_BUFFERS_PER_COMMAND)
        })?)
    }
}

/// Per-pipe [`Pollable`] adapter used to block a read/write on the cached host
/// readiness (G50). `poll_io` retries the host command until it stops returning
/// `AGAIN`, waiting on the device poll source between attempts; this is what
/// makes a *blocking* fd sleep for host data instead of returning `EAGAIN` to
/// userspace (which spun surfaceflinger's RenderEngine in a read/epoll busy-loop
/// at ~100k syscalls/s, starving the guest — the G50 freeze).
struct PipeIoWait<'a, R: PipeRegsAccess> {
    dev: &'a GoldfishPipeDevice<R>,
    id: u32,
}

impl<R: PipeRegsAccess> Pollable for PipeIoWait<'_, R> {
    fn poll(&self) -> IoEvents {
        let flags = self.dev.channel.poll_events(self.id);
        let mut ev = IoEvents::empty();
        if flags & wake::READ != 0 {
            ev |= IoEvents::IN;
        }
        if flags & wake::WRITE != 0 {
            ev |= IoEvents::OUT;
        }
        if flags & wake::CLOSED != 0 {
            ev |= IoEvents::HUP;
        }
        ev
    }

    fn register(
        &self,
        context: &mut PollContext<'_>,
        _events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        context.register(&self.dev.poll_set)
    }
}

impl<R: PipeRegsAccess + 'static> DeviceFileOps for GoldfishPipeDevice<R> {
    fn open(&self, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.channel.alloc_pipe(id)?;
        self.channel.run_simple(id, PipeCmd::Open)?;
        // A freshly opened pipe is writable: seed the cached OUT event so the
        // first write (the service-name connect) and any `epoll(EPOLLOUT)`
        // bootstrap proceed without waiting for a host WRITE signal. READ stays
        // edge-driven (set only when the host signals data) to avoid the
        // always-ready level-triggered busy-loop (G49).
        self.channel.seed_event(id, wake::WRITE);
        file.set_private_data(Arc::new(Mutex::new(PipeFile { id })));
        Ok(())
    }

    fn supports_read(&self) -> bool {
        true
    }

    fn supports_write(&self) -> bool {
        true
    }

    fn write(&self, file: &VfsFile, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        let state = file
            .private_data_get::<Mutex<PipeFile>>()
            .ok_or(VfsError::NoSuchDevice)?;
        let id = state.lock().id;
        // The first write carries the NUL-terminated service name; the host
        // connects on it. It is still a WRITE command (the payload is the
        // name), so the same path serves connect and subsequent data writes.
        //
        // A blocking fd sleeps for host WRITE readiness instead of returning
        // EAGAIN to userspace (G50): returning EAGAIN on a blocking fd spun the
        // caller in a write/epoll busy-loop.
        //
        // OUT is edge-driven (G51): the cached WRITE bit is dropped after every
        // write attempt that consumed the event — a successful write as well as
        // an AGAIN. The ranchu opengles pipe is always writable, so leaving OUT
        // latched after a successful write made a level-triggered
        // `epoll(EPOLLIN|EPOLLOUT)` return ready forever: surfaceflinger's
        // RenderEngine woke on the permanently-ready OUT, issued a read that
        // returned EAGAIN (no host data yet), and re-armed epoll in a ~100k
        // syscalls/s userspace busy-loop that starved the scheduler (the
        // intermittent ~52s post-dexopt freeze, G50LOOP RenderEngine read/EAGAIN).
        // OUT is re-set only by a fresh host WRITE signal via the signalled-buffer
        // drain; RenderEngine still wakes for host responses on EPOLLIN (host
        // READ signal) and sends commands with direct blocking writes, so a
        // blocked EPOLLOUT cannot stall forward progress. `poll_io` runs the host
        // command directly before waiting on readiness, so clearing OUT does not
        // block the write itself.
        let wait = PipeIoWait { dev: self, id };
        // The ranchu goldfish pipe is a host-RPC channel, not a regular fd:
        // surfaceflinger's RenderEngine opens it O_NONBLOCK and then *retries
        // read() in a tight userspace loop* waiting for the host renderer's
        // response. Returning EAGAIN immediately (the literal non-blocking
        // contract) let that loop spin at ~100k reads/s, monopolizing a vCPU and
        // starving the guest — the intermittent ~52s post-dexopt freeze
        // (G50LOOP RenderEngine read fd=opengles ret=-EAGAIN, G51 residual).
        // Blocking on AGAIN makes the caller sleep for the host READ signal
        // instead of spinning, regardless of O_NONBLOCK. The host command still
        // runs first (poll_io), so a ready response returns immediately; only a
        // genuinely pending response sleeps. This is a deliberate bring-up
        // accommodation for the ranchu host-renderer transport.
        //
        // G52: arm `WakeOnWrite` on AGAIN so the host signals WRITE readiness via
        // the signalled buffer (a blocking writer that sleeps without arming would
        // never be woken). OUT stays edge-driven (cleared on every consumed write),
        // so this cannot re-create the always-ready level-triggered busy-loop.
        // G58: bounded-timeout safety net around the blocking write so a lost
        // host WRITE signal cannot park the caller forever (see PIPE_IO_POLL_US).
        loop {
            let poll = poll_io(&wait, IoEvents::OUT, false, || {
                self.channel.trace_connect(id, buf);
                gfxtrace::write_cmd(id, buf);
                let result = self.rw_command(id, PipeCmd::Write, buf);
                match result {
                    Ok(0) => {
                        // Symmetric to the read `Ok(0)` case (G56): a zero-byte
                        // write on the always-ready ranchu pipe means "the host
                        // did not consume the payload yet", not success. Returning
                        // 0 let a userspace writer retry write() in a tight loop
                        // (the `Ok` path had no backoff), spinning a vCPU. Treat it
                        // as AGAIN: arm the host WRITE wake, back off, and let
                        // poll_io retry so the blocking writer sleeps for the host
                        // signal instead of returning 0 into a userspace spin.
                        self.channel.clear_event(id, wake::WRITE);
                        self.channel.arm_wake(id, PipeCmd::WakeOnWrite);
                        ktask::sleep(ktime_types::TimeSpan::from_micros(PIPE_AGAIN_BACKOFF_US));
                        return Err(VfsError::WouldBlock);
                    }
                    Ok(_) => self.channel.clear_event(id, wake::WRITE),
                    Err(VfsError::WouldBlock) => {
                        self.channel.clear_event(id, wake::WRITE);
                        self.channel.arm_wake(id, PipeCmd::WakeOnWrite);
                        // G51 residual: yield so a spurious host WRITE re-signal on
                        // the always-ready pipe cannot spin this caller (see
                        // `PIPE_AGAIN_BACKOFF_US`).
                        ktask::sleep(ktime_types::TimeSpan::from_micros(PIPE_AGAIN_BACKOFF_US));
                    }
                    _ => {}
                }
                result
            });
            match block_on(timeout(
                Some(ktime_types::TimeSpan::from_micros(PIPE_IO_POLL_US)),
                poll,
            )) {
                Ok(result) => return result,
                // Timeout: re-issue the Write command so a lost host WRITE
                // signal cannot park the writer forever (G58, see read).
                Err(_elapsed) => continue,
            }
        }
    }

    fn read(&self, file: &VfsFile, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        let state = file
            .private_data_get::<Mutex<PipeFile>>()
            .ok_or(VfsError::NoSuchDevice)?;
        let id = state.lock().id;
        // A blocking fd sleeps for host READ readiness instead of returning
        // EAGAIN to userspace (G50). Returning EAGAIN on a blocking fd spun
        // surfaceflinger's RenderEngine in a read/epoll busy-loop at ~100k
        // syscalls/s (read fd=opengles pipe, ret=-EAGAIN), monopolizing a vCPU
        // and starving the guest — the intermittent post-dexopt freeze.
        // clear-on-drain drops cached IN on AGAIN so the wait blocks until the
        // host signals READ again (G49); `epoll` still reports IN only while
        // data is pending. Arming `WakeOnRead` is deliberately avoided (an armed
        // wake on the always-ready pipe makes the host re-signal immediately,
        // re-creating the busy-loop).
        let wait = PipeIoWait { dev: self, id };
        // Block on AGAIN regardless of O_NONBLOCK (see `write`): RenderEngine
        // retries read() in a tight userspace loop on EAGAIN, spinning a vCPU
        // (G51 residual freeze). Sleeping for the host READ signal removes the
        // spin. clear-on-drain drops cached IN once the pending data is consumed
        // (a successful read as well as an AGAIN), so readiness is fully
        // edge-driven: `epoll` reports IN only while the host has signalled data
        // not yet read, and a fresh host READ signal re-sets it (G49).
        //
        // G52 forward progress: the ranchu host only publishes a READ signal into
        // the signalled buffer when `WakeOnRead` is armed. A blocking reader that
        // sleeps on AGAIN without arming would never be woken (the host produces
        // the response but never signals it), deadlocking surfaceflinger's
        // RenderEngine and hence system_server's "Waited one second for
        // SurfaceFlinger". Arm `WakeOnRead` on AGAIN so the host signals when the
        // response arrives. This does NOT re-create the G49/G51 busy-loop: IN is
        // edge-driven (cleared on every consumed read), so the reader wakes only
        // on a fresh host signal, consumes the data and clears the bit; the earlier
        // busy-loop was the always-ready *OUT* latched level-triggered, not IN.
        // G58: bounded-timeout safety net around the blocking read so a lost
        // host READ signal cannot park the caller forever (see PIPE_IO_POLL_US).
        loop {
            let poll = poll_io(&wait, IoEvents::IN, false, || {
                let result = self.rw_command(id, PipeCmd::Read, buf);
                match result {
                    Ok(0) => {
                        // A zero-byte read on the always-ready ranchu opengles pipe
                        // means "no response ready yet", not end-of-file. Returning
                        // 0 let surfaceflinger's RenderEngine retry read() in a tight
                        // userspace loop — the `Ok` path has no backoff — spinning a
                        // vCPU and starving the guest (G51 residual freeze). Treat it
                        // as AGAIN: arm the host READ wake, back off, and let poll_io
                        // retry so the blocking reader sleeps for the host signal
                        // instead of returning 0 into the userspace spin.
                        lat::read_again();
                        self.channel.clear_event(id, wake::READ);
                        self.channel.arm_wake(id, PipeCmd::WakeOnRead);
                        ktask::sleep(ktime_types::TimeSpan::from_micros(PIPE_AGAIN_BACKOFF_US));
                        return Err(VfsError::WouldBlock);
                    }
                    Ok(_) => {
                        lat::read_ok();
                        self.channel.clear_event(id, wake::READ)
                    }
                    Err(VfsError::WouldBlock) => {
                        lat::read_again();
                        self.channel.clear_event(id, wake::READ);
                        self.channel.arm_wake(id, PipeCmd::WakeOnRead);
                        // G51 residual: yield so a spurious host READ re-signal on
                        // the always-ready pipe cannot spin this caller (see
                        // `PIPE_AGAIN_BACKOFF_US`).
                        ktask::sleep(ktime_types::TimeSpan::from_micros(PIPE_AGAIN_BACKOFF_US));
                    }
                    _ => {}
                }
                result
            });
            match block_on(timeout(
                Some(ktime_types::TimeSpan::from_micros(PIPE_IO_POLL_US)),
                poll,
            )) {
                Ok(result) => return result,
                // Timeout: no host signal arrived within the interval. Re-issue
                // the Read command (loop) so the host is polled directly and the
                // reader makes progress even if the signalled-buffer event was
                // lost. The interval yields the CPU, bounding the retry rate.
                Err(_elapsed) => continue,
            }
        }
    }

    fn poll(&self, file: &VfsFile) -> Option<kpoll::IoEvents> {
        let state = file.private_data_get::<Mutex<PipeFile>>()?;
        let id = state.lock().id;
        // Report readiness from the cached host wake flags, not a synchronous
        // host `Poll` round-trip. The ranchu opengles pipe answers `Poll`
        // always-ready; querying it on every level-triggered `epoll` re-check
        // (driven by the periodic poll wake) spun the render thread (G49). The
        // cache is edge-driven by the signalled-buffer drain.
        let flags = self.channel.poll_events(id);
        let mut ev = kpoll::IoEvents::empty();
        if flags & wake::READ != 0 {
            ev |= kpoll::IoEvents::IN;
        }
        if flags & wake::WRITE != 0 {
            ev |= kpoll::IoEvents::OUT;
        }
        if flags & wake::CLOSED != 0 {
            ev |= kpoll::IoEvents::HUP;
        }
        Some(ev)
    }

    fn register_poll(
        &self,
        file: &VfsFile,
        context: &mut PollContext<'_>,
        events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        // G43 adb IN-wake: an epoll waiter interested in IN (the guest `adbd`
        // awaiting the host CNXN handshake) never enters the blocking-read
        // `AGAIN` path that arms `WakeOnRead`. Arm the host READ wake here so the
        // host signals when data arrives, the signalled-buffer drain sets the
        // cached IN bit and wakes this waiter. Without it the host never signals
        // READ, epoll never reports IN, and adb stays offline. The arming is
        // rate-limited (arm_wake cooldown) and the poll thread re-arms as a
        // lost-signal safety net, so this cannot re-create the G49 busy-loop:
        // the wake stays edge-driven (0->1) and `poll` reports cached readiness.
        if events.contains(IoEvents::IN)
            && let Some(state) = file.private_data_get::<Mutex<PipeFile>>()
        {
            let id = state.lock().id;
            self.channel.note_in_interest(id);
        }
        // Register the epoll/poll waker against the device poll source. The
        // periodic pipe-poll thread drains the host signalled buffer and wakes
        // it on a real host signal, so the waiter re-runs `poll`, which reports
        // the cached per-pipe readiness. The killable-wait predicate recheck
        // makes a spurious wake harmless.
        context.register(&self.poll_set)
    }

    fn release(&self, _inode: &VfsInode, file: &VfsFile) -> VfsResult<()> {
        if let Some(state) = file.private_data_get::<Mutex<PipeFile>>() {
            let id = state.lock().id;
            let _ = self.channel.run_simple(id, PipeCmd::Close);
            self.channel.free_pipe(id);
        }
        Ok(())
    }
}

static_lock! {
    static PIPE_DEVICE: Mutex<Option<Arc<dyn DeviceFileOps>>> = Mutex::new(None);
}

/// Registers the live goldfish-pipe device (integration glue, after the ranchu
/// register window is mapped). Replaces any previous registration.
pub fn register_pipe_device(dev: Arc<dyn DeviceFileOps>) {
    *PIPE_DEVICE.lock() = Some(dev);
}

/// The live goldfish-pipe device, if the host transport has been registered.
pub fn pipe_device() -> Option<Arc<dyn DeviceFileOps>> {
    PIPE_DEVICE.lock().clone()
}

/// Builds a production device over a mapped ranchu register window and
/// registers it. The integration glue calls this once it has `ioremap`ed the
/// goldfish-pipe MMIO base discovered from the ranchu device description.
///
/// # Safety
/// `regs_base` must be a mapped, exclusive goldfish-pipe v2 register window
/// that stays valid for the kernel lifetime.
pub unsafe fn register_mmio_pipe_device(regs_base: usize) -> VfsResult<()> {
    lat::ENABLED.store(
        khal::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.g53lat=1"),
        Ordering::Relaxed,
    );
    gfxtrace::ENABLED.store(
        khal::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.gfxtrace=1"),
        Ordering::Relaxed,
    );
    adbtrace::ENABLED.store(
        khal::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.adbtrace=1"),
        Ordering::Relaxed,
    );
    // SAFETY: the caller guarantees a mapped, exclusive, lifetime-stable
    // register window.
    let regs = unsafe { MmioRegs::new(regs_base) };
    let channel = Arc::new(MmioHostChannel::new(regs)?);
    let dev = Arc::new(GoldfishPipeDevice::new(channel.clone()));
    start_pipe_poll_thread(channel, dev.poll_set.clone());
    register_pipe_device(dev);
    Ok(())
}

/// Spawns the always-on pipe poll thread (G47, G49).
///
/// The ranchu goldfish-pipe completion IRQ is integration glue not yet wired
/// (see `WIRING.md` §9), so a periodic drain guarantees forward progress for
/// `epoll`/`poll` waiters. Every 2 ms it drains the device signalled-pipe buffer
/// into the per-pipe cached wake flags and wakes the device poll source **only
/// when a real host signal arrived** (`drain_signalled` returns true) and a
/// waiter is registered. Waking unconditionally re-triggered a level-triggered
/// `epoll` whose `poll` answered always-ready, spinning surfaceflinger's render
/// thread and starving the scheduler (G49); the edge-driven wake plus cached
/// readiness removes that busy-loop. This mirrors the virtio-blk `blkpoll`
/// safety net (§63.3); an IRQ-driven signal drain is the Linux-faithful
/// optimization left as follow-up.
fn start_pipe_poll_thread<R: PipeRegsAccess + 'static>(
    channel: Arc<MmioHostChannel<R>>,
    set: Arc<PollSet>,
) {
    use core::sync::atomic::{AtomicBool, Ordering};
    static POLL_STARTED: AtomicBool = AtomicBool::new(false);
    if POLL_STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    ktask::spawn_with_name(
        move || {
            let period = ktime_types::TimeSpan::from_millis(2);
            let mut ticks: u32 = 0;
            loop {
                ktask::sleep(period);
                // Drain host signals into the per-pipe cache; only a real
                // signal (and a registered waiter) warrants an epoll wake. An
                // idle device with no host events is left kick-free.
                if channel.drain_signalled() && set.has_waiters() {
                    set.wake();
                }
                ticks = ticks.wrapping_add(1);
                // G43 adb IN-wake safety net: ~1 s re-arm of the host READ wake
                // for epoll-IN pipes with no cached signal, so a parked epoll
                // waiter (adbd awaiting CNXN) recovers a lost/suppressed signal.
                if ticks.is_multiple_of(500) {
                    channel.rearm_in_interest();
                }
                if ticks.is_multiple_of(2_500) {
                    lat::dump_reset();
                }
            }
        },
        "pipepoll".to_string(),
    );
}

unittest::path_mod_test!(tests, "../ut-tests/pipe_transport.rs");

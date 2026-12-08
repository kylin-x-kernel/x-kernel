// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Transport tests with a mock register window that simulates the host:
//! on a `CMD` ring it reads the published command buffer and writes a
//! completion status, exactly as the ranchu goldfish-pipe device does.

use alloc::{sync::Arc, vec};

use ksync::Mutex;
use unittest::{assert, assert_eq, def_test};

use super::*;
use crate::pipe_v2::{cmd_offset, poll, reg, wake};

/// Mock register window + host completion side effects.
struct MockHost {
    inner: Mutex<MockState>,
}

struct MockState {
    open_params_phys: u64,
    signalled_phys: u64,
    signal_count: u32,
    version_written: u32,
    /// Pending signalled entries the host has published but the guest has not
    /// yet claimed via `GET_SIGNALLED`.
    pending_signals: u32,
    /// G52: when set, a `Read` returns `AGAIN` until the guest arms `WakeOnRead`,
    /// modelling the ranchu host that only delivers a response once notified.
    read_again_until_armed: bool,
    /// Whether `WakeOnRead` has been armed for the pending read.
    read_armed: bool,
    /// Count of `WakeOnRead`/`WakeOnWrite` commands the host has seen.
    wake_on_read_count: u32,
    wake_on_write_count: u32,
    /// Pipe id of the most recent `CMD` ring (the value written to `reg::CMD`).
    last_cmd_id: u32,
    /// Count of rings whose published command buffer belonged to a *different*
    /// pipe than the rung id — the device-global `command_buffer_ptr`/`CMD`
    /// pairing invariant the G55 fix preserves by ringing under the pipes lock.
    cmd_id_mismatch: u32,
}

impl MockHost {
    fn new() -> Self {
        Self {
            inner: Mutex::new(MockState {
                open_params_phys: 0,
                signalled_phys: 0,
                signal_count: 0,
                version_written: 0,
                pending_signals: 0,
                read_again_until_armed: false,
                read_armed: false,
                wake_on_read_count: 0,
                wake_on_write_count: 0,
                last_cmd_id: 0,
                cmd_id_mismatch: 0,
            }),
        }
    }

    /// Simulates the host signalling a pipe: publishes an `(id, flags)` entry
    /// into the shared signalled buffer and bumps the pending count the guest
    /// claims by reading `GET_SIGNALLED`.
    fn signal(&self, id: u32, flags: u32) {
        let mut st = self.inner.lock();
        let n = st.pending_signals;
        if n >= MAX_SIGNALLED_PIPES {
            return;
        }
        let base = kaddr_layout::p2v(st.signalled_phys as usize) as *mut u64;
        let entry = ((id as u64) << 32) | flags as u64;
        // SAFETY: the signalled page is live owned RAM published by the channel;
        // `n < MAX_SIGNALLED_PIPES` (64) × 8 bytes stays within the 4 KiB page.
        unsafe { core::ptr::write_unaligned(base.wrapping_add(n as usize), entry) };
        st.pending_signals = n + 1;
    }

    /// Simulates the host completing the command currently published in the
    /// open-params page: reads the command buffer and writes a status word.
    fn complete(&self) {
        let mut st = self.inner.lock();
        let op = kaddr_layout::p2v(st.open_params_phys as usize);
        // SAFETY: the open-params page is live owned RAM published by the
        // channel; reading its command_buffer_ptr is the host's contract.
        let cmd_phys = unsafe { core::ptr::read_unaligned(op as *const u64) };
        let cmd_va = kaddr_layout::p2v(cmd_phys as usize);
        // SAFETY: the command page is live owned RAM of one page; the host
        // accesses it as a byte buffer to read the code and write the status.
        let buf = unsafe { core::slice::from_raw_parts_mut(cmd_va as *mut u8, PAGE_SIZE_4K) };
        let code = i32::from_le_bytes(buf[cmd_offset::CMD..cmd_offset::CMD + 4].try_into().unwrap());
        let buf_id = i32::from_le_bytes(buf[cmd_offset::ID..cmd_offset::ID + 4].try_into().unwrap());
        if buf_id != st.last_cmd_id as i32 {
            st.cmd_id_mismatch += 1;
        }
        let status = if code == PipeCmd::WakeOnRead as i32 {
            st.wake_on_read_count += 1;
            st.read_armed = true;
            0
        } else if code == PipeCmd::WakeOnWrite as i32 {
            st.wake_on_write_count += 1;
            0
        } else if code == PipeCmd::Read as i32 && st.read_again_until_armed && !st.read_armed {
            // G52: the host has no response ready and the guest has not armed
            // WakeOnRead, so the read would block.
            error::AGAIN
        } else if code == PipeCmd::Read as i32 || code == PipeCmd::Write as i32 {
            let count = u32::from_le_bytes(
                buf[cmd_offset::BUFFERS_COUNT..cmd_offset::BUFFERS_COUNT + 4].try_into().unwrap(),
            ) as usize;
            let mut total = 0i32;
            for i in 0..count {
                let off = cmd_offset::SIZES + i * 4;
                total += u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as i32;
            }
            buf[cmd_offset::CONSUMED_SIZE..cmd_offset::CONSUMED_SIZE + 4]
                .copy_from_slice(&total.to_le_bytes());
            total
        } else if code == PipeCmd::Poll as i32 {
            poll::IN | poll::OUT
        } else {
            0
        };
        buf[cmd_offset::STATUS..cmd_offset::STATUS + 4].copy_from_slice(&status.to_le_bytes());
    }
}

impl PipeRegsAccess for MockHost {
    fn read32(&self, off: u32) -> u32 {
        match off {
            reg::VERSION => 2,
            reg::GET_SIGNALLED => {
                let mut st = self.inner.lock();
                let n = st.pending_signals;
                st.pending_signals = 0;
                n
            }
            _ => 0,
        }
    }

    fn write32(&self, off: u32, val: u32) {
        let mut st = self.inner.lock();
        match off {
            reg::OPEN_BUFFER => st.open_params_phys = (st.open_params_phys & !0xffff_ffff) | val as u64,
            reg::OPEN_BUFFER_HIGH => {
                st.open_params_phys = (st.open_params_phys & 0xffff_ffff) | ((val as u64) << 32)
            }
            reg::SIGNAL_BUFFER => st.signalled_phys = (st.signalled_phys & !0xffff_ffff) | val as u64,
            reg::SIGNAL_BUFFER_HIGH => {
                st.signalled_phys = (st.signalled_phys & 0xffff_ffff) | ((val as u64) << 32)
            }
            reg::SIGNAL_BUFFER_COUNT => st.signal_count = val,
            reg::VERSION => st.version_written = val,
            reg::CMD => {
                st.last_cmd_id = val;
                drop(st);
                self.complete();
            }
            _ => {}
        }
    }
}

#[def_test]
fn new_publishes_shared_buffers_and_handshakes() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    let st = host.inner.lock();
    assert!(st.open_params_phys != 0);
    assert!(st.signalled_phys != 0);
    assert_eq!(st.signal_count, MAX_SIGNALLED_PIPES);
    assert_eq!(st.version_written, PIPE_DRIVER_VERSION);
    drop(st);
    drop(chan);
}

#[def_test]
fn open_command_completes_with_success() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host).unwrap();
    chan.alloc_pipe(7).unwrap();
    let mut cmd = [0u8; cmd_offset::SIZE];
    encode_header(&mut cmd, 7, PipeCmd::Open).unwrap();
    assert_eq!(chan.submit(7, &cmd), 0);
    chan.free_pipe(7);
}

#[def_test]
fn write_command_reports_consumed_size() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host).unwrap();
    chan.alloc_pipe(3).unwrap();
    {
        let mut pipes = chan.pipes.lock();
        let page = pipes.get_mut(&3).unwrap();
        let cbuf = page.buf();
        encode_header(cbuf, 3, PipeCmd::Write).unwrap();
        encode_rw_params(cbuf, &[0x1000], &[16u32], MAX_BUFFERS_PER_COMMAND).unwrap();
    }
    assert_eq!(chan.run_command_encoded(3, |_| Ok(())).unwrap(), 16);
    chan.free_pipe(3);
}

#[def_test]
fn sg_list_splits_buffer_per_page() {
    let buf = vec![0u8; PAGE_SIZE_4K + 100];
    let (ptrs, sizes) = GoldfishPipeDevice::<MockHost>::sg_list(&buf);
    assert_eq!(ptrs.len(), 2);
    assert_eq!(sizes[0] as usize, PAGE_SIZE_4K - (buf.as_ptr() as usize % PAGE_SIZE_4K));
    assert_eq!(sizes.iter().map(|&s| s as usize).sum::<usize>(), buf.len());
}

#[def_test]
fn submit_unknown_pipe_is_invalid() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host).unwrap();
    let mut cmd = [0u8; cmd_offset::SIZE];
    encode_header(&mut cmd, 99, PipeCmd::Open).unwrap();
    assert_eq!(chan.submit(99, &cmd), error::INVAL);
}

struct PipeWakeCount(core::sync::atomic::AtomicUsize);

impl alloc::task::Wake for PipeWakeCount {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// G47: the device exposes a wakeable poll source so `register_poll` (which
/// delegates to `PollContext::register(&self.poll_set)`) gives `epoll` a waker
/// that the periodic pipe-poll thread fires. Without it the default no-op
/// `register_poll` left surfaceflinger's `epoll_wait` on the opengles pipe
/// asleep forever even once the host renderer had data.
#[def_test]
fn device_poll_source_registers_and_wakes_epoll_waiter() {
    let host = Arc::new(MockHost::new());
    let chan = Arc::new(MmioHostChannel::new(host).unwrap());
    let dev = GoldfishPipeDevice::new(chan);
    assert!(!dev.poll_set.has_waiters());

    let wakes = Arc::new(PipeWakeCount(core::sync::atomic::AtomicUsize::new(0)));
    let waker = core::task::Waker::from(wakes.clone());
    let registration = dev.poll_set.register(&waker).unwrap();
    assert!(dev.poll_set.has_waiters());

    // The periodic poll thread's wake fires the registered epoll waker.
    assert_eq!(dev.poll_set.wake(), 1);
    assert!(wakes.0.load(core::sync::atomic::Ordering::Relaxed) > 0);

    // After the wake detaches the registration the source is idle again, so an
    // idle device is left kick-free by the `has_waiters` guard.
    drop(registration);
    assert!(!dev.poll_set.has_waiters());
    assert_eq!(dev.poll_set.wake(), 0);
}

/// G49: the periodic drain accumulates host wake flags into the per-pipe cache
/// and claims (clears) the device pending count, so a second drain with no new
/// host signal reports nothing. This is what lets the poll thread wake `epoll`
/// only on real host events instead of unconditionally every 2 ms.
#[def_test]
fn drain_signalled_accumulates_per_pipe_cache_and_claims() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(5).unwrap();
    chan.alloc_pipe(6).unwrap();

    // No host signal yet: the drain reports nothing (idle, kick-free).
    assert!(!chan.drain_signalled());
    assert_eq!(chan.poll_events(5), 0);

    host.signal(5, wake::READ);
    host.signal(6, wake::WRITE | wake::CLOSED);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(5), wake::READ);
    assert_eq!(chan.poll_events(6), wake::WRITE | wake::CLOSED);

    // The pending count was claimed: a second drain with no new signal is empty.
    assert!(!chan.drain_signalled());

    // A later READ signal accumulates onto the existing cache bits.
    host.signal(6, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(6), wake::WRITE | wake::CLOSED | wake::READ);
    chan.free_pipe(5);
    chan.free_pipe(6);
}

/// G56: the always-ready ranchu pipe re-signals the same READ/WRITE bits every
/// poll. `drain_signalled` must report a *new* event only on a 0->1 bit
/// transition, so the periodic poll thread wakes the epoll source once per
/// genuinely new signal rather than on every re-signal of an already-latched
/// bit (the wake storm that drove the residual level-triggered epoll busy-loop).
#[def_test]
fn drain_signalled_edge_triggers_wake_on_new_bit_only() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(7).unwrap();

    // First READ signal is a 0->1 transition: a new event warrants a wake.
    host.signal(7, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(7), wake::READ);

    // The host re-signals READ while the bit is still latched (the I/O has not
    // consumed it yet): no new transition, so no wake (kick-free re-signal).
    host.signal(7, wake::READ);
    assert!(!chan.drain_signalled());
    assert_eq!(chan.poll_events(7), wake::READ);

    // Consuming the I/O clears the bit (clear-on-drain).
    chan.clear_event(7, wake::READ);
    assert_eq!(chan.poll_events(7), 0);

    // A fresh READ signal after the clear is a new 0->1 transition again.
    host.signal(7, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(7), wake::READ);

    // A different bit (WRITE) is new even while READ stays latched.
    host.signal(7, wake::READ | wake::WRITE);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(7), wake::READ | wake::WRITE);
    chan.free_pipe(7);
}

/// G49: a cached wake bit is cleared once the I/O it signalled can no longer
/// proceed (clear-on-drain), so `poll` stops reporting readiness until the host
/// signals again. Seeding initial writability and clearing it round-trips.
#[def_test]
fn seed_and_clear_cached_event_roundtrip() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host).unwrap();
    chan.alloc_pipe(9).unwrap();

    // A freshly opened pipe is seeded writable.
    chan.seed_event(9, wake::WRITE);
    assert_eq!(chan.poll_events(9), wake::WRITE);

    // A host READ signal sets IN alongside the seeded OUT.
    chan.seed_event(9, wake::READ);
    assert_eq!(chan.poll_events(9), wake::WRITE | wake::READ);

    // read() returning AGAIN clears READ; OUT remains until a write blocks.
    chan.clear_event(9, wake::READ);
    assert_eq!(chan.poll_events(9), wake::WRITE);
    chan.clear_event(9, wake::WRITE);
    assert_eq!(chan.poll_events(9), 0);
    chan.free_pipe(9);
}

/// G49: an unknown pipe id contributes no cached readiness (the drain skips
/// entries whose pipe is not allocated), so a stale host signal cannot panic or
/// fabricate readiness for a closed pipe.
#[def_test]
fn drain_skips_unknown_pipe_id() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(1).unwrap();
    host.signal(42, wake::READ);
    host.signal(1, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(1), wake::READ);
    assert_eq!(chan.poll_events(42), 0);
    chan.free_pipe(1);
}

/// G51: OUT is edge-driven. A freshly opened pipe is seeded writable so the
/// bootstrap connect write proceeds, but a *successful* write consumes that
/// event and clears OUT (the write closure clears `wake::WRITE` on `Ok` as well
/// as `AGAIN`). `poll` then reports no OUT until the host signals WRITE again.
/// Leaving OUT latched after a successful write made a level-triggered
/// `epoll(EPOLLIN|EPOLLOUT)` on the always-writable opengles pipe return ready
/// forever, spinning surfaceflinger's RenderEngine in a read/EAGAIN busy-loop
/// (the intermittent ~52s freeze). READ stays independent so host responses
/// still wake EPOLLIN.
#[def_test]
fn write_success_clears_out_until_host_resignals() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(3).unwrap();

    // open() seeds initial writability for the bootstrap connect write.
    chan.seed_event(3, wake::WRITE);
    assert_eq!(chan.poll_events(3), wake::WRITE);

    // A successful write consumes the cached OUT event (write closure clears
    // wake::WRITE on Ok). poll no longer reports OUT.
    chan.clear_event(3, wake::WRITE);
    assert_eq!(chan.poll_events(3), 0);

    // A host READ signal wakes EPOLLIN independently of the cleared OUT.
    host.signal(3, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(3), wake::READ);

    // Only a fresh host WRITE signal re-arms OUT (edge-driven), not the mere
    // fact that the pipe is writable.
    host.signal(3, wake::WRITE);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(3), wake::READ | wake::WRITE);
    chan.free_pipe(3);
}

/// G51 residual: IN is edge-driven on a *successful* read too. The read closure
/// clears `wake::READ` on `Ok` as well as `AGAIN`, so once the host-signalled
/// response is consumed `poll` stops reporting IN until the host signals READ
/// again. Together with blocking-on-AGAIN regardless of `O_NONBLOCK` (the read
/// closure passes `non_blocking = false` to `poll_io`), this removes the
/// RenderEngine `read`/EAGAIN tight retry spin on the non-blocking opengles pipe
/// that starved the guest (the intermittent ~52s freeze, G50LOOP RenderEngine
/// read fd=opengles ret=-EAGAIN). A blocking read sleeps for the next host READ
/// signal instead of returning EAGAIN into a userspace retry loop.
#[def_test]
fn read_success_clears_in_until_host_resignals() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(4).unwrap();

    // The host signals a pending response: IN is reported.
    host.signal(4, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(4), wake::READ);

    // A successful read consumes the cached IN event (read closure clears
    // wake::READ on Ok). poll no longer reports IN.
    chan.clear_event(4, wake::READ);
    assert_eq!(chan.poll_events(4), 0);

    // Only a fresh host READ signal re-arms IN (edge-driven); the pipe being
    // readable again is not implied until the host signals more data.
    host.signal(4, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(4), wake::READ);
    chan.free_pipe(4);
}
/// G52: a blocking read that returns `AGAIN` must arm `WakeOnRead` so the host
/// publishes a READ signal into the signalled buffer when the response arrives.
/// Without arming, the G50/G51 blocking-on-AGAIN reader slept forever (the host
/// produced the response but never signalled it), deadlocking surfaceflinger's
/// RenderEngine and system_server's "Waited one second for SurfaceFlinger". This
/// exercises the read-AGAIN -> arm -> host-signal -> read-success contract the
/// read closure implements, with a host that withhold the response until armed.
#[def_test]
fn read_again_arms_wake_on_read_then_host_signals() {
    let host = Arc::new(MockHost::new());
    host.inner.lock().read_again_until_armed = true;
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(4).unwrap();

    // Encode a read command into the pipe's shared buffer.
    let buf = [0u8; 16];
    let (ptrs, sizes) = GoldfishPipeDevice::<MockHost>::sg_list(&buf);
    {
        let mut pipes = chan.pipes.lock();
        let page = pipes.get_mut(&4).unwrap();
        let cbuf = page.buf();
        encode_header(cbuf, 4, PipeCmd::Read).unwrap();
        encode_rw_params(cbuf, &ptrs, &sizes, MAX_BUFFERS_PER_COMMAND).unwrap();
    }

    // The host has no response yet and WakeOnRead is not armed: read returns AGAIN.
    assert_eq!(chan.run_command_encoded(4, |_| Ok(())).unwrap(), error::AGAIN);
    assert_eq!(host.inner.lock().wake_on_read_count, 0);

    // The read closure arms WakeOnRead on AGAIN (forward-progress guarantee).
    chan.run_simple(4, PipeCmd::WakeOnRead).unwrap();
    assert_eq!(host.inner.lock().wake_on_read_count, 1);

    // The armed host now publishes a READ signal; the drain caches IN and the
    // poll thread would wake the blocked reader.
    host.signal(4, wake::READ);
    assert!(chan.drain_signalled());
    assert_eq!(chan.poll_events(4), wake::READ);

    // Re-issuing the read now succeeds (the host delivers the response).
    {
        let mut pipes = chan.pipes.lock();
        let page = pipes.get_mut(&4).unwrap();
        let cbuf = page.buf();
        encode_header(cbuf, 4, PipeCmd::Read).unwrap();
        encode_rw_params(cbuf, &ptrs, &sizes, MAX_BUFFERS_PER_COMMAND).unwrap();
    }
    assert_eq!(chan.run_command_encoded(4, |_| Ok(())).unwrap(), buf.len() as i32);

    // Consuming the response clears IN (edge-driven); no busy-loop latch.
    chan.clear_event(4, wake::READ);
    assert_eq!(chan.poll_events(4), 0);
    chan.free_pipe(4);
}

/// G61: `arm_wake` rate-limits redundant `WakeOnRead`/`WakeOnWrite` arming per
/// pipe. Re-arming on every AGAIN retry made the always-ready opengles pipe
/// re-publish a readiness signal immediately, driving a re-arm/re-signal wake
/// cycle that saturated the shared swiftshader host renderer under high host
/// load (the load-sensitive residual graphics freeze). Two rapid arms on the
/// same pipe issue only one host command; a different pipe arms independently.
#[def_test]
fn arm_wake_cooldown_bounds_redundant_rearm() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(4).unwrap();
    chan.alloc_pipe(5).unwrap();

    // First arming reaches the host; an immediate second arming is coalesced by
    // the per-pipe cooldown (no redundant host command / re-signal storm).
    assert!(chan.arm_wake(4, PipeCmd::WakeOnRead));
    assert!(!chan.arm_wake(4, PipeCmd::WakeOnRead));
    assert!(!chan.arm_wake(4, PipeCmd::WakeOnWrite));
    assert_eq!(host.inner.lock().wake_on_read_count, 1);
    assert_eq!(host.inner.lock().wake_on_write_count, 0);

    // The cooldown is per pipe: a different pipe arms independently.
    assert!(chan.arm_wake(5, PipeCmd::WakeOnRead));
    assert_eq!(host.inner.lock().wake_on_read_count, 2);

    // An unknown pipe is a no-op (no host command).
    assert!(!chan.arm_wake(99, PipeCmd::WakeOnRead));
    assert_eq!(host.inner.lock().wake_on_read_count, 2);

    chan.free_pipe(4);
    chan.free_pipe(5);
}

/// G58: a blocking read must make progress even when the host READ signal is
/// *lost*. The ranchu host only re-signals on a fresh readiness transition, so a
/// `clear_event` that drops the cached bit after the host already signalled (or a
/// `WakeOnRead` the host does not re-honour because data is already pending)
/// leaves the signalled buffer empty forever. The read closure's bounded-timeout
/// safety net (`PIPE_IO_POLL_US`) re-issues the Read command periodically, so the
/// host is polled directly and the response is delivered without any signalled
/// event. This models that lost-signal case: the host withholds the response
/// until armed, then delivers it on the next Read, but never publishes a READ
/// signal — `drain_signalled` stays false and `poll_events` stays 0, yet the
/// re-issued read succeeds. Before the fix the reader parked in `poll_io` waiting
/// for an event that never came, deadlocking surfaceflinger/hwcomposer main and
/// hence `system_server`'s `DisplayManagerService.<init>` (the clean-probe boot
/// loop).
#[def_test]
fn read_reissues_after_lost_signal_without_host_event() {
    let host = Arc::new(MockHost::new());
    host.inner.lock().read_again_until_armed = true;
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    chan.alloc_pipe(7).unwrap();

    let buf = [0u8; 16];
    let (ptrs, sizes) = GoldfishPipeDevice::<MockHost>::sg_list(&buf);
    let encode_read = |cbuf: &mut [u8]| {
        encode_header(cbuf, 7, PipeCmd::Read)?;
        encode_rw_params(cbuf, &ptrs, &sizes, MAX_BUFFERS_PER_COMMAND)
    };

    // First read: host has no response and WakeOnRead is not armed -> AGAIN.
    assert_eq!(chan.run_command_encoded(7, encode_read).unwrap(), error::AGAIN);
    // The read closure arms WakeOnRead on AGAIN.
    chan.run_simple(7, PipeCmd::WakeOnRead).unwrap();
    assert_eq!(host.inner.lock().wake_on_read_count, 1);

    // Lost signal: the host never publishes a READ entry into the signalled
    // buffer (no `host.signal`). The drain reports nothing and no readiness is
    // cached, so a purely event-driven reader would park forever.
    assert!(!chan.drain_signalled());
    assert_eq!(chan.poll_events(7), 0);

    // The timeout safety net re-issues the Read command; the armed host now
    // delivers the response even though no signalled event arrived.
    assert_eq!(chan.run_command_encoded(7, encode_read).unwrap(), buf.len() as i32);
    // Still no host signal was needed for forward progress.
    assert!(!chan.drain_signalled());
    chan.free_pipe(7);
}

/// G55: the device-global `command_buffer_ptr` must be paired with the `CMD`
/// ring atomically. `run_command_encoded` encodes, publishes the buffer address
/// and rings `CMD` under the pipes lock, so the host always executes the buffer
/// belonging to the rung pipe. The mock host flags any ring whose published
/// buffer id differs from the rung id (`cmd_id_mismatch`). Interleaving distinct
/// read/write commands across several pipes must complete each against its own
/// buffer (correct consumed size) with zero pairing mismatches. Before the fix
/// the lock was dropped before the ring, so a concurrent pipe could overwrite
/// `command_buffer_ptr` and the host ran the wrong buffer on this pipe — a
/// clobbered `WakeOnRead` never reached the host and a blocking read slept
/// forever (the hwcomposer display-init deadlock).
#[def_test]
fn command_buffer_ptr_paired_with_cmd_id_across_pipes() {
    let host = Arc::new(MockHost::new());
    let chan = MmioHostChannel::new(host.clone()).unwrap();
    for id in [1u32, 2, 3] {
        chan.alloc_pipe(id).unwrap();
    }
    // Interleave distinct write commands; each must report its own buffer size,
    // proving the host read the buffer published for the rung pipe.
    for (id, size) in [(1u32, 8u32), (2, 32), (3, 64), (1, 16), (2, 48)] {
        let status = chan
            .run_command_encoded(id, |buf| {
                encode_header(buf, id, PipeCmd::Write)?;
                encode_rw_params(buf, &[0x1000], &[size], MAX_BUFFERS_PER_COMMAND)
            })
            .unwrap();
        assert_eq!(status, size as i32);
    }
    // A WakeOnRead arming on one pipe must reach the host as WakeOnRead (not be
    // clobbered into another pipe's read/write), the exact failure that stalled
    // hwcomposer.
    chan.run_simple(2, PipeCmd::WakeOnRead).unwrap();
    assert_eq!(host.inner.lock().wake_on_read_count, 1);
    assert_eq!(host.inner.lock().cmd_id_mismatch, 0);
    for id in [1u32, 2, 3] {
        chan.free_pipe(id);
    }
}

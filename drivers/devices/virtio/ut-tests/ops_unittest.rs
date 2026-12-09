// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Seam witness: a third transport implements `VirtioDeviceOps` with zero
//! OS-service types (purity gate) and a generic consumer compiles against
//! the trait alone (design §6 criterion, c1 in-crate half).

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::fmt::Debug;

use driver_base::DriverResult;
use unittest::{assert_eq, def_test};

use super::*;
use crate::{
    BufferDirection, DeviceStatus, DeviceType, PhysAddr, VirtioError as VirtIoError,
    VirtioResult,
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

/// Snapshot shape matching the shell's `Pending` record.
type ChainSnapshot = (Vec<(*const u8, usize)>, Vec<(*const u8, usize)>);

#[expect(
    unreachable_pub,
    reason = "test fixtures reachable via cfg(unittest) modules only; pub(super) would \
              trip E0446 on the trait impls below"
)]
pub struct FakeQueue {
    index: u16,
    notified: usize,
    armed: bool,
    /// Outstanding chains in SUBMISSION order (shell `pending` mirror):
    /// (caller_token, per-segment (ptr,len) snapshot).
    outstanding: VecDeque<(usize, ChainSnapshot)>,
    /// Device completion order (test-injected; front = used-ring head).
    /// This is what makes the out-of-order success scenario expressible
    /// without a real device (c3a refreeze ruling, tri-state matrix).
    completed: VecDeque<usize>,
    /// Two-step reclaim state: the unconsumed peeked caller token.
    peeked: Option<usize>,
    /// Test-injected short device report (written length for the next
    /// completion); None = the default 8.
    short_report: Option<u32>,
    restored: usize,
}

// SAFETY: the fake is only ever used on one test thread (serial tests);
// the recorded raw pointers are comparison keys, never dereferenced.
unsafe impl Send for FakeQueue {}

impl VirtqueueOps for FakeQueue {
    fn index(&self) -> u16 {
        self.index
    }
    fn queue_depth(&self) -> u16 {
        64
    }
    fn notify(&mut self) {
        self.notified += 1;
    }
    fn arm_interrupt(&mut self) {
        self.armed = true;
    }
    fn mask_interrupt(&mut self) {
        self.armed = false;
    }

    fn has_used(&mut self) -> bool {
        false
    }
    unsafe fn add_chain<'r: 'w, 'w>(
        &mut self,
        readable: &[&'r [u8]],
        writable: &mut [&'w mut [u8]],
        token: usize,
    ) -> VirtioResult<bool> {
        // Empty-chain rejection replicates the shell (design §2 v3).
        if readable.is_empty() && writable.is_empty() {
            return Err(VirtIoError::InvalidParam);
        }
        self.outstanding.push_back((
            token,
            (
                readable.iter().map(|b| (b.as_ptr(), b.len())).collect(),
                writable.iter().map(|b| (b.as_ptr(), b.len())).collect(),
            ),
        ));
        Ok(true)
    }
    unsafe fn add_write(
        &mut self,
        _r: &[u8],
        _w: &mut [u8],
        _t: usize,
    ) -> VirtioResult<bool> {
        Ok(true)
    }
    unsafe fn add_read(&mut self, _b: &[u8], _t: usize) -> VirtioResult<bool> {
        Ok(true)
    }
    fn peek_used(&mut self) -> VirtioResult<Option<usize>> {
        // Used head = front of the injected completion order; resolve it
        // back through the outstanding table (out-of-order capable, the
        // same mapping the shell performs on real ring ids).
        let Some(head) = self.completed.front().copied() else {
            self.peeked = None;
            return Ok(None);
        };
        let Some(&(token, _)) = self.outstanding.iter().find(|(t, _)| *t == head) else {
            return Err(VirtIoError::WrongToken);
        };
        self.peeked = Some(token);
        Ok(Some(token))
    }
    unsafe fn complete_used<'r: 'w, 'w>(
        &mut self,
        caller_token: usize,
        readable: &[&'r [u8]],
        writable: &mut [&'w mut [u8]],
    ) -> VirtioResult<u32> {
        // Hard requirement 1: complete exactly what was peeked.
        if self.peeked != Some(caller_token) {
            return Err(VirtIoError::NotReady);
        }
        // Hard requirement 2: head first — the completed front must be this
        // token (mirrors the vendor head-only pop_used contract).
        if self.completed.front() != Some(&caller_token) {
            self.peeked = None;
            return Err(VirtIoError::WrongToken);
        }
        let pos = self
            .outstanding
            .iter()
            .position(|(t, _)| *t == caller_token)
            .ok_or(VirtIoError::WrongToken)?;
        let (_, (r, w)) = &self.outstanding[pos];
        // Chain-reuse invariant: same counts and same (ptr, len) per
        // segment (compared, never dereferenced).
        let same = r.len() == readable.len()
            && w.len() == writable.len()
            && r.iter()
                .zip(readable)
                .all(|((p, n), b)| *p == b.as_ptr() && *n == b.len())
            && w.iter()
                .zip(writable.iter_mut())
                .all(|((p, n), b)| *p == b.as_ptr() && *n == b.len());
        if !same {
            return Err(VirtIoError::InvalidParam);
        }
        self.outstanding.remove(pos);
        self.completed.pop_front();
        self.peeked = None;
        Ok(self.short_report.take().unwrap_or(8))
    }
    fn discard_used(&mut self, _d: BufferDirection, _a: PhysAddr, _l: u32) {}
    unsafe fn discard_chain<'r: 'w, 'w>(
        &mut self,
        caller_token: usize,
        _readable: &'w [&'r [u8]],
        _writable: &'w mut [&'w mut [u8]],
    ) -> VirtioResult<bool> {
        // Family member 2 replicated: retire the outstanding chain without
        // touching the (simulated) used ring.
        let before = self.outstanding.len();
        self.outstanding.retain(|(t, _)| *t != caller_token);
        Ok(self.outstanding.len() != before)
    }
    fn restore_empty(&mut self) -> VirtioResult<()> {
        // Precondition mirror: an outstanding chain is NotReady.
        if !self.outstanding.is_empty() {
            return Err(VirtIoError::NotReady);
        }
        self.restored += 1;
        Ok(())
    }
}

#[expect(
    unreachable_pub,
    reason = "test fixtures reachable via cfg(unittest) modules only; pub(super) would \
              trip E0446 on the trait impls below"
)]
pub struct FakeDeviceOps {
    vqs: usize,
    deleted: usize,
    has_irq: bool,
    log: kspin::SpinNoIrq<Vec<&'static str>>,
}

impl FakeDeviceOps {
    fn new() -> Self {
        Self {
            vqs: 0,
            deleted: 0,
            has_irq: true,
            log: kspin::SpinNoIrq::new(Vec::new()),
        }
    }
}

impl VirtioDeviceOps for FakeDeviceOps {
    type Queue = FakeQueue;

    fn device_type(&self) -> DeviceType {
        DeviceType::EntropySource
    }
    fn interrupt_present(&self) -> bool {
        self.has_irq
    }
    fn interrupt_line(&self) -> Option<usize> {
        if self.has_irq {
            Some(0x5A5)
        } else {
            None
        }
    }
    fn begin_init(&mut self, supported: u64) -> u64 {
        self.log.lock().push("begin_init");
        supported & 0xff
    }
    fn finish_init(&mut self) {
        self.log.lock().push("finish_init");
    }
    fn status(&self) -> DeviceStatus {
        DeviceStatus::DRIVER_OK
    }
    fn set_status(&mut self, _s: DeviceStatus) {}
    fn reset(&mut self) {}
    fn ack_interrupt(&self) -> crate::InterruptStatus {
        // The fake has no ISR register; the empty status keeps the suspend
        // building-block sequence exercisable in pins.
        crate::InterruptStatus::empty()
    }
    fn config_generation(&self) -> u32 {
        0
    }
    unsafe fn read_config<T>(&self, _o: usize) -> VirtioResult<T>
    where
        T: Copy + Default + IntoBytes + Immutable + FromBytes,
    {
        Ok(T::default())
    }
    unsafe fn write_config<T>(&mut self, _o: usize, _v: &T) -> VirtioResult<()>
    where
        T: IntoBytes + FromBytes + Copy + Debug + Immutable,
    {
        Ok(())
    }
    fn max_queue_size(&mut self, _index: u16) -> u32 {
        64
    }
    fn find_vqs(&mut self, specs: &[QueueSpec]) -> DriverResult<Vec<Self::Queue>> {
        self.vqs += specs.len();
        Ok(specs
            .iter()
            .map(|s| FakeQueue {
                index: s.index,
                notified: 0,
                armed: false,
                outstanding: VecDeque::new(),
                completed: VecDeque::new(),
                peeked: None,
                short_report: None,
                restored: 0,
            })
            .collect())
    }
    fn del_vqs(&mut self, queues: Vec<Self::Queue>) {
        self.log.lock().push("del_vqs");
        self.deleted += queues.len();
    }
}

#[def_test]
fn fake_ops_satisfy_the_seam_without_os_services() {
    let mut ops = FakeDeviceOps::new();
    let mut queues = ops
        .find_vqs(&[QueueSpec {
            index: 0,
            depth: 16,
            mode: IrqMode::Polled,
        }])
        .expect("fake find_vqs");
    queues[0].notify();
    assert_eq!(queues[0].notified, 1);
    ops.del_vqs(queues);
    assert_eq!(ops.vqs, 1);
    assert_eq!(ops.deleted, 1);

    // A generic consumer compiles against the trait alone (Q2 monomorphism).
    fn drain<D: VirtioDeviceOps>(d: &mut D, qs: &mut Vec<D::Queue>) {
        for q in qs.iter_mut() {
            let _ = q.has_used();
        }
        d.del_vqs(core::mem::take(qs));
    }
    let mut ops2 = FakeDeviceOps::new();
    let mut qs = ops2
        .find_vqs(&[QueueSpec {
            index: 1,
            depth: 8,
            mode: IrqMode::Irq(Arc::new(|| {})),
        }])
        .unwrap();
    drain(&mut ops2, &mut qs);
    assert_eq!(ops2.deleted, 1);
}

#[def_test]
fn chain_invariants_reject_bad_shapes() {
    // c3a ruling: the fake replicates both invariants so generic device
    // code sees the same rejections as production (design §2 v3).
    let mut queue = new_fake_queue();
    // Empty chain (no readable, no writable) is rejected.
    let mut no_outputs: [&mut [u8]; 0] = [];
    // SAFETY: the rejection path touches no buffers (fake stores none).
    let empty = unsafe { queue.add_chain(&[], &mut no_outputs, 1) };
    assert!(matches!(empty, Err(VirtIoError::InvalidParam)));
    // Three-segment chain (header + data + status): submit ok...
    let header = [1u8; 16];
    let mut data = [0u8; 8];
    let mut status = [0xffu8; 1];
    let readables: [&[u8]; 1] = [&header];
    let mut outputs: [&mut [u8]; 2] = [&mut data, &mut status];
    // SAFETY: header/data/status are live locals kept unaliased for the
    // rest of the test scope (the fake's outstanding contract).
    assert!(unsafe { queue.add_chain(&readables, &mut outputs, 7) }.unwrap());
    assert_eq!(snapshot_lengths(&queue), Some((1, 2)));
    // Device posts 7; peek then a mismatched reaper (wrong writable count)
    // is rejected and the submission stays outstanding...
    queue.completed.push_back(7);
    assert_eq!(queue.peek_used(), Ok(Some(7)));
    let mut short_outputs: [&mut [u8]; 1] = [&mut status];
    // SAFETY: rejected at the snapshot gate before buffer use.
    let refused = unsafe { queue.complete_used(7, &readables, &mut short_outputs) };
    assert!(matches!(refused, Err(VirtIoError::InvalidParam)));
    assert_eq!(snapshot_lengths(&queue), Some((1, 2)));
    // The failed attempt retains the peek state: retry with the correct layout.
    let mut ok_outputs: [&mut [u8]; 2] = [&mut data, &mut status];
    // SAFETY: same buffers as submitted.
    assert_eq!(unsafe { queue.complete_used(7, &readables, &mut ok_outputs) }, Ok(8));
    assert!(queue.outstanding.is_empty());
    // Completing a token that was never peeked is refused (hard requirement 1).
    // SAFETY: buffers still live; this second submission is reaped nowhere
    // but the fake only tracks the snapshot.
    assert!(unsafe { queue.add_chain(&readables, &mut ok_outputs, 9) }.unwrap());
    let mut stray: [&mut [u8]; 2] = [&mut data, &mut status];
    // SAFETY: refused at the peek-state gate before buffer use.
    let refused2 = unsafe { queue.complete_used(9, &readables, &mut stray) };
    assert!(matches!(refused2, Err(VirtIoError::NotReady)));
}

fn new_fake_queue() -> FakeQueue {
    FakeQueue {
        index: 0,
        notified: 0,
        armed: false,
        outstanding: VecDeque::new(),
        completed: VecDeque::new(),
        peeked: None,
        short_report: None,
        restored: 0,
    }
}

fn snapshot_lengths(q: &FakeQueue) -> Option<(usize, usize)> {
    q.outstanding
        .front()
        .map(|(_, (r, w))| (r.len(), w.len()))
}

/// c3a refreeze tri-state matrix (the ruling's shape pin, and the exact
/// capability the original get_used silently dropped):
///   state 1 — in-order completion reaps normally;
///   state 2 — OUT-OF-ORDER success: two outstanding chains, the device
///             completes the SECOND first; peek must resolve to that
///             chain's caller_token and completing it must succeed while
///             the first stays outstanding;
///   state 3 — completing a non-head (never-peeked-ahead) token is refused.
#[def_test]
fn tri_state_completion_order_matrix() {
    let mut queue = new_fake_queue();
    let header_a = [10u8; 16];
    let header_b = [20u8; 16];
    let mut data_a = [0u8; 8];
    let mut data_b = [0u8; 8];
    let mut status_a = [0xffu8; 1];
    let mut status_b = [0xffu8; 1];

    // Submit A then B (two outstanding chains).
    let ra: [&[u8]; 1] = [&header_a];
    let mut oa: [&mut [u8]; 2] = [&mut data_a, &mut status_a];
    // SAFETY: locals live until both reaps below.
    assert!(unsafe { queue.add_chain(&ra, &mut oa, 1) }.unwrap());
    let rb: [&[u8]; 1] = [&header_b];
    let mut ob: [&mut [u8]; 2] = [&mut data_b, &mut status_b];
    // SAFETY: same scope as above.
    assert!(unsafe { queue.add_chain(&rb, &mut ob, 2) }.unwrap());

    // STATE 1 (in-order baseline): device completes A first.
    queue.completed.push_back(1);
    assert_eq!(queue.peek_used(), Ok(Some(1)));
    // SAFETY: re-presenting A's own buffers.
    assert_eq!(unsafe { queue.complete_used(1, &ra, &mut oa) }, Ok(8));
    assert_eq!(queue.outstanding.len(), 1);

    // STATE 2 (out-of-order success): with B now the only chain, submit C
    // then have the device complete C BEFORE B.
    let header_c = [30u8; 16];
    let mut data_c = [0u8; 8];
    let mut status_c = [0xffu8; 1];
    let rc: [&[u8]; 1] = [&header_c];
    let mut oc: [&mut [u8]; 2] = [&mut data_c, &mut status_c];
    // SAFETY: C's buffers live until its reap.
    assert!(unsafe { queue.add_chain(&rc, &mut oc, 3) }.unwrap());
    // Device order: C (token 3) completes while B (token 2) is still running.
    queue.completed.push_back(3);
    assert_eq!(
        queue.peek_used(),
        Ok(Some(3)),
        "peek must resolve the used head to ITS chain, not the submission head"
    );
    // Completing the head (C) succeeds even though B is older.
    // SAFETY: C's exact buffers.
    assert_eq!(unsafe { queue.complete_used(3, &rc, &mut oc) }, Ok(8));
    // B survives untouched.
    assert_eq!(queue.outstanding.len(), 1);
    assert_eq!(queue.outstanding.front().map(|(t, _)| *t), Some(2));
    queue.completed.push_back(2);
    assert_eq!(queue.peek_used(), Ok(Some(2)));
    // SAFETY: B's exact buffers.
    assert_eq!(unsafe { queue.complete_used(2, &rb, &mut ob) }, Ok(8));
    assert!(queue.outstanding.is_empty());

    // STATE 3 (non-head refusal): submit D then E; device completes E;
    // peek resolves E; attempting to complete D (not the head, never
    // peeked) is refused without disturbing the E peek.
    let header_d = [40u8; 16];
    let header_e = [50u8; 16];
    let mut data_d = [0u8; 8];
    let mut data_e = [0u8; 8];
    let mut st_d = [0xffu8; 1];
    let mut st_e = [0xffu8; 1];
    let rd: [&[u8]; 1] = [&header_d];
    let mut od: [&mut [u8]; 2] = [&mut data_d, &mut st_d];
    let re: [&[u8]; 1] = [&header_e];
    let mut oe: [&mut [u8]; 2] = [&mut data_e, &mut st_e];
    // SAFETY: D buffers live to the end of the test.
    assert!(unsafe { queue.add_chain(&rd, &mut od, 4) }.unwrap());
    // SAFETY: E buffers live to the end of the test.
    assert!(unsafe { queue.add_chain(&re, &mut oe, 5) }.unwrap());
    queue.completed.push_back(5);
    assert_eq!(queue.peek_used(), Ok(Some(5)));
    // Attempt D (not head): refused at the peek gate, head state intact.
    // SAFETY: refused before any buffer use (peek gate).
    let refused = unsafe { queue.complete_used(4, &rd, &mut od) };
    assert!(matches!(refused, Err(VirtIoError::NotReady)));
    assert_eq!(queue.peeked, Some(5));
    // The peeked head still completes.
    // SAFETY: E's exact buffers, head of the completion order.
    assert_eq!(unsafe { queue.complete_used(5, &re, &mut oe) }, Ok(8));
    assert_eq!(queue.outstanding.len(), 1);
}

#[def_test]
fn resume_republish_keeps_the_dispatch_slot_alive() {
    // c3a ruling point 2: suspend (mask) and resume (restore_empty + arm)
    // reuse the published queue and its ISR slot unchanged — only the ring
    // is republished, with zero allocation.
    let mut ops = FakeDeviceOps::new();
    let mut queues = ops
        .find_vqs(&[QueueSpec {
            index: 0,
            depth: 16,
            mode: IrqMode::Irq(Arc::new(|| {})),
        }])
        .unwrap();
    let queue = &mut queues[0];
    queue.arm_interrupt();
    assert!(queue.armed);
    // suspend: mask interrupts (producers excluded by the device layer).
    queue.mask_interrupt();
    assert!(!queue.armed);
    // resume: ring republish then re-arm (vendor device/blk.rs:124-143
    // order; the reset handshake itself is device-layer work).
    assert_eq!(queue.restore_empty(), Ok(()));
    queue.arm_interrupt();
    assert!(queue.armed);
    assert_eq!(queue.restored, 1);
    ops.del_vqs(queues);
    assert_eq!(ops.deleted, 1);
}

/// c3b-supplement pin 1 (slot-reuse race guard, architect-mandated): a
/// retired slot's caller_token may be reused by a NEW generation; a stale
/// reaper still holding the OLD generation's buffers must be rejected by
/// the (ptr,len) snapshot even though the token matches, and the new
/// generation's submission must stay untouched until its own buffers are
/// re-presented.
#[def_test]
fn reused_slot_rejects_stale_generation_buffers() {
    let mut queue = new_fake_queue();
    // Generation 1: buffers A under caller_token 7.
    let a_data = [0xAu8; 8];
    let mut a_status = [0u8; 1];
    let ra: [&[u8]; 1] = [&a_data];
    let mut oa: [&mut [u8]; 1] = [&mut a_status];
    // SAFETY: A buffers live through both generations in this test.
    assert!(unsafe { queue.add_chain(&ra, &mut oa, 7) }.unwrap());
    queue.completed.push_back(7);
    assert_eq!(queue.peek_used(), Ok(Some(7)));
    // SAFETY: A's own buffers retire generation 1.
    assert_eq!(unsafe { queue.complete_used(7, &ra, &mut oa) }, Ok(8));
    assert!(queue.outstanding.is_empty());

    // Generation 2: DIFFERENT buffers (different addresses — the ruling's
    // validity precondition) under the SAME caller_token 7.
    let b_data = [0xBu8; 16];
    let mut b_status = [0u8; 1];
    let rb: [&[u8]; 1] = [&b_data];
    let mut ob: [&mut [u8]; 1] = [&mut b_status];
    // SAFETY: B buffers live to the end of the test.
    assert!(unsafe { queue.add_chain(&rb, &mut ob, 7) }.unwrap());
    queue.completed.push_back(7);
    assert_eq!(queue.peek_used(), Ok(Some(7)));

    // The stale reaper: same token, OLD buffers — the snapshot must reject
    // it and leave generation 2 outstanding.
    let mut stale: [&mut [u8]; 1] = [&mut a_status];
    // SAFETY: rejected at the snapshot gate; no buffer is touched.
    let refused = unsafe { queue.complete_used(7, &ra, &mut stale) };
    assert!(
        matches!(refused, Err(VirtIoError::InvalidParam)),
        "stale-generation buffers must not retire the new submission"
    );
    assert_eq!(queue.outstanding.len(), 1, "generation 2 stays outstanding");

    // The correct reaper still works afterwards.
    // SAFETY: B's own buffers.
    assert_eq!(unsafe { queue.complete_used(7, &rb, &mut ob) }, Ok(8));
    assert!(queue.outstanding.is_empty());
}

/// c3b-supplement pin 2 (short-completion semantics): the device-reported
/// written length is NOT a progress signal — blk advancement is planned
/// (all-or-error). The seam surfaces whatever length the device claimed;
/// the consumer contract (documented on get_used/complete_used and pinned
/// here at the fake level) is that a short report does not re-open the
/// submission: the chain is retired exactly once.
#[def_test]
fn short_device_report_retires_chain_exactly_once() {
    let mut queue = new_fake_queue();
    let header = [1u8; 16];
    let mut data = [0u8; 512];
    let mut status = [0u8; 1];
    let readables: [&[u8]; 1] = [&header];
    let mut outputs: [&mut [u8]; 2] = [&mut data, &mut status];
    // SAFETY: buffers live to the end of the test.
    assert!(unsafe { queue.add_chain(&readables, &mut outputs, 3) }.unwrap());
    queue.completed.push_back(3);
    // The fake reports a SHORT length (3 of 512 planned) — deliberately
    // different from the fake's default report (8), so an implementation
    // that ignored the device-reported length would return 8 and fail here
    // (c8 xreview Ld71bec77: the pin used to inject exactly the default).
    // The retirement still consumes the chain once; a second attempt finds
    // nothing.
    queue.short_report = Some(3);
    assert_eq!(queue.peek_used(), Ok(Some(3)));
    // SAFETY: exact submitted buffers.
    assert_eq!(unsafe { queue.complete_used(3, &readables, &mut outputs) }, Ok(3));
    assert!(queue.outstanding.is_empty());
    assert_eq!(queue.peek_used(), Ok(None), "retired chain must not reappear");
}

#[def_test]
fn ring_leak_sentinel_lives_in_del_vqs() {
    // Existence pin (c4 review: a grep-blind reviewer and a misfired
    // sensor are the same failure; the sentinel must be CHECKED, not
    // assumed). Static-shape family (precedent: the drvcore ledger
    // critical-section pin): read the real source, assert the warning
    // string is present AS A CONTIGUOUS, GREPPABLE LITERAL (multi-line
    // string continuations defeat grep — that exact mistake motivated
    // this pin) and located inside the del_vqs body, not floating
    // elsewhere where a refactor could strand it.
    let src = include_str!("../src/ops_shell.rs");
    assert!(
        src.contains("possible ring leak"),
        "del_vqs leak warning literal must stay greppable (single piece)"
    );
    let del_vqs = src
        .split("fn del_vqs(")
        .nth(1)
        .expect("del_vqs exists");
    let body_end = del_vqs
        .find("\n    fn ")
        .or_else(|| del_vqs.find("\n}\n"))
        .unwrap_or(del_vqs.len());
    let body = &del_vqs[..body_end];
    assert!(
        body.contains("possible ring leak"),
        "the ring-leak sentinel must fire from within del_vqs itself"
    );
    // r7d (xreview Ldb196c236): not just any occurrence of the condition
    // — the warning must sit INSIDE the guard that tests it. Assert the
    // nesting shape: `if !...pending.is_empty()` precedes the log line
    // with only the warn call in between.
    let gate = body
        .find("if !queue.pending.is_empty()")
        .expect("outstanding-chains guard present");
    let warn = body
        .find("possible ring leak")
        .expect("sentinel literal present");
    assert!(
        warn > gate && warn - gate < 200,
        "the sentinel must fire from within the pending-nonempty guard,          not merely coexist with it in the body"
    );
}

#[def_test]
fn add_chain_snapshots_allocate_without_sleeping() {
    // r7a/F3 static-shape pin (sentinel family): add_chain's pending
    // snapshots must carry NOWAIT flags — callers hold their state
    // SpinNoIrq across add_chain (blk queue_rq, net xmit), and the c2
    // ruling forbids sleeping calls inside that lease. The snapshot-first
    // ordering (r1) closes the NOWAIT-failure lane before publication;
    // the two knives are a co-lock (r1×r7).
    let src = include_str!("../src/ops_shell.rs");
    let lane = src
        .split("fn add_chain")
        .nth(1)
        .and_then(|tail| tail.split("fn add_write").next())
        .expect("add_chain body found");
    // r8 (xreview L060319d99): the snapshots must not route through any
    // default-allocator intermediate (collect::<Vec>) — add_chain builds
    // both via the NOWAIT snapshot helper.
    let helper_calls = lane.matches("snapshot_nowait(").count();
    assert!(
        helper_calls == 2,
        "both pending snapshots must go through snapshot_nowait (found {helper_calls})"
    );
    assert!(
        !lane.contains("collect::<Vec"),
        "no default-allocator intermediate may remain inside add_chain"
    );
    let helper_src = include_str!("../src/ops_shell.rs");
    let helper = helper_src
        .split("fn snapshot_nowait")
        .nth(1)
        .and_then(|tail| tail.split("unsafe impl").next())
        .expect("snapshot_nowait body found");
    assert_eq!(
        helper.matches("AllocFlags::NOWAIT").count(),
        1,
        "the helper allocates exactly once, NOWAIT"
    );
}

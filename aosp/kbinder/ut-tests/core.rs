// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Core state-machine tests with a recording mock host.
//!
//! These mirror the assertions of zeroemu `guest/binder*.c` at the state-machine
//! level (the guest-level raw-protocol tests need uapps/harness; see WIRING.md).

use alloc::{collections::BTreeMap, vec, vec::Vec};

use unittest::{assert, assert_eq, def_test};

use super::{BThread, Host, LOOPER_ENTERED, Outgoing, ProcId, SgBuffer, Tid, World};
use crate::uapi::{
    BR_ACQUIRE, BR_DEAD_BINDER, BR_DEAD_REPLY, BR_FAILED_REPLY, BR_INCREFS, BR_REPLY,
    BR_SPAWN_LOOPER, BR_TRANSACTION, BR_TRANSACTION_COMPLETE, TF_ONE_WAY, TYPE_BINDER, TYPE_FD,
    TYPE_FDA, TYPE_HANDLE, TYPE_PTR,
};

#[derive(Default)]
struct MockHost {
    alive: BTreeMap<ProcId, bool>,
    written: Vec<(ProcId, u64, Vec<u8>)>,
    fds: BTreeMap<(ProcId, u32), u64>,
    installed: Vec<(ProcId, u64, u32)>,
    closed: Vec<(ProcId, u32)>,
    next_fd: u32,
    wakes: Vec<(ProcId, Tid)>,
    proc_wakes: Vec<ProcId>,
    polls: Vec<ProcId>,
    nice: BTreeMap<(ProcId, Tid), i32>,
    fail_write: bool,
    fail_install: bool,
}

impl Host for MockHost {
    fn write_receive(&mut self, proc: ProcId, addr: u64, bytes: &[u8]) -> bool {
        if self.fail_write {
            return false;
        }
        self.written.push((proc, addr, bytes.to_vec()));
        true
    }

    fn lookup_fd(&mut self, proc: ProcId, fd: u32) -> Option<u64> {
        self.fds.get(&(proc, fd)).copied()
    }

    fn install_fd(&mut self, proc: ProcId, file: u64) -> Option<u32> {
        if self.fail_install {
            return None;
        }
        self.next_fd += 1;
        let fd = self.next_fd;
        self.installed.push((proc, file, fd));
        Some(fd)
    }

    fn close_fd(&mut self, proc: ProcId, fd: u32) {
        self.closed.push((proc, fd));
    }

    fn is_alive(&self, proc: ProcId) -> bool {
        self.alive.get(&proc).copied().unwrap_or(false)
    }

    fn wake_thread(&mut self, proc: ProcId, tid: Tid) {
        self.wakes.push((proc, tid));
    }

    fn wake_proc(&mut self, proc: ProcId) {
        self.proc_wakes.push(proc);
    }

    fn poll_bump(&mut self, proc: ProcId) {
        self.polls.push(proc);
    }

    fn nice(&self, proc: ProcId, tid: Tid) -> i32 {
        self.nice.get(&(proc, tid)).copied().unwrap_or(0)
    }

    fn set_nice(&mut self, proc: ProcId, tid: Tid, nice: i32) {
        self.nice.insert((proc, tid), nice);
    }
}

fn setup() -> (World, MockHost, ProcId, ProcId) {
    let mut w = World::default();
    let mut h = MockHost::default();
    let a = w.open_proc(0, 1, 0, 0);
    let b = w.open_proc(0, 2, 0, 0);
    w.set_area(a, 0x1000_0000, 0x10_0000);
    w.set_area(b, 0x2000_0000, 0x10_0000);
    h.alive.insert(a, true);
    h.alive.insert(b, true);
    (w, h, a, b)
}

fn call(target: u64, code: u32, data: &[u8]) -> Outgoing {
    Outgoing {
        reply: false,
        target,
        code,
        flags: 0,
        data: data.to_vec(),
        offsets: vec![],
        sg: Vec::new(),
        too_big: false,
    }
}

fn first_cmd(out: &[u8]) -> u32 {
    out.first_chunk::<4>()
        .map(|b| u32::from_le_bytes(*b))
        .unwrap_or(0)
}

#[def_test]
fn context_manager_set_once() {
    let (mut w, _h, _a, b) = setup();
    assert!(w.set_context_manager(b, 0));
    assert!(!w.set_context_manager(b, 0));
}

#[def_test]
fn set_parked_keeps_idle_free_of_duplicates_and_stale_entries() {
    let (mut w, _h, _a, b) = setup();
    // Repeated park must not accumulate duplicate idle entries: a stale entry
    // lets wake_proc consume a wake without waking the parked reader (G34).
    w.set_parked(b, 1, true);
    w.set_parked(b, 1, true);
    assert_eq!(w.procs[&b].idle, vec![1]);
    // Unpark removes the entry so wake_proc only sees actually-parked loopers.
    w.set_parked(b, 1, false);
    assert!(w.procs[&b].idle.is_empty());
    // Re-park lists the thread exactly once again.
    w.set_parked(b, 1, true);
    assert_eq!(w.procs[&b].idle, vec![1]);
}

#[def_test]
fn single_looper_with_deferred_work_wakes_for_process_work() {
    // G35: a single-threaded HAL looper parked with only deferred work (a
    // coalesced BR_TRANSACTION_COMPLETE, process_todo=false) must still be woken
    // for process-targeted work and drain it. Treating deferred todo as busy left
    // idle=0 so wake_proc never woke the parked reader (system_suspend ping stall).
    let mut w = World::default();
    let mut h = MockHost::default();
    let p = w.open_proc(1, 1, 0, 0);
    h.alive.insert(p, true);
    {
        let th = BThread {
            looper: LOOPER_ENTERED,
            ..Default::default()
        };
        w.procs.get_mut(&p).unwrap().threads.insert(1, th);
    }
    // Deferred work: rides with the next push, does not set process_todo.
    w.thread(p, 1).defer(super::Work::Complete);
    assert!(!w.thread(p, 1).process_todo);
    // Park: the looper is idle despite deferred todo, so it lands in the idle list.
    w.set_parked(p, 1, true);
    assert_eq!(w.procs[&p].idle, vec![1]);
    // No process work yet: the read blocks.
    assert!(w.read_would_block(p, 1));
    // Process-targeted work arrives (e.g. a ping to the single-thread HAL).
    w.procs
        .get_mut(&p)
        .unwrap()
        .todo
        .push_back(super::Work::Complete);
    // The parked reader must now be wakeable and wake_proc must wake it.
    assert!(!w.read_would_block(p, 1));
    w.wake_proc(&mut h, p);
    assert_eq!(h.wakes, vec![(p, 1)]);
    // The read drains the deferred Complete and then the process work.
    let out = w.read_pass(&mut h, p, 1, 256, false);
    assert_eq!(
        out.windows(4)
            .filter(|c| *c == BR_TRANSACTION_COMPLETE.to_le_bytes())
            .count(),
        2
    );
    assert!(w.thread(p, 1).todo.is_empty());
    assert!(w.procs[&p].todo.is_empty());
}

#[def_test]
fn busy_sole_looper_spawns_for_process_work() {
    // G53: a proc whose only looper is busy holding an incoming transaction
    // (stack non-empty) and whose main thread is not a looper cannot deliver
    // process-targeted work to an idle looper. wake_proc must wake the busy
    // parked looper so its read_pass emits BR_SPAWN_LOOPER (started < max_threads),
    // letting userspace start a fresh looper to drain the process todo. Without
    // this, apexd/surfaceflinger service-init deadlocks: the sole looper holds an
    // incoming call and waits for a callback that needs a new looper.
    let mut w = World::default();
    let mut h = MockHost::default();
    let p = w.open_proc(1, 1, 0, 0);
    h.alive.insert(p, true);
    w.procs.get_mut(&p).unwrap().max_threads = 4;
    // Main thread (tid 1): not a looper, idle.
    w.procs
        .get_mut(&p)
        .unwrap()
        .threads
        .insert(1, BThread::default());
    // Sole looper (tid 2): entered, busy holding an incoming transaction.
    let txn = w.id();
    {
        let th = BThread {
            looper: LOOPER_ENTERED,
            ..Default::default()
        };
        w.procs.get_mut(&p).unwrap().threads.insert(2, th);
    }
    w.thread(p, 2).stack.push(txn);
    assert!(!w.thread(p, 2).is_idle());
    // Both threads park; only the idle main lands in the idle list, but it is
    // ineligible (looper=0, not single-thread), so no idle looper can take work.
    w.set_parked(p, 1, true);
    w.set_parked(p, 2, true);
    assert!(!w.procs[&p].idle.contains(&2));
    // Process-targeted work arrives (a callback needing a looper).
    w.procs
        .get_mut(&p)
        .unwrap()
        .todo
        .push_back(super::Work::Complete);
    w.wake_proc(&mut h, p);
    // The busy looper is woken to emit the spawn request.
    assert!(h.wakes.contains(&(p, 2)));
    // Its read_pass does not take the process work (not idle) but emits
    // BR_SPAWN_LOOPER because the proc can still start loopers.
    let out = w.read_pass(&mut h, p, 2, 256, false);
    assert_eq!(first_cmd(&out), BR_SPAWN_LOOPER);
    assert_eq!(w.procs[&p].requested, 1);
    // The process work is still queued for the fresh looper.
    assert!(!w.procs[&p].todo.is_empty());
}

#[def_test]
fn reply_wakes_transitioning_caller_not_yet_parked() {
    // G45: a sync reply delivered while the caller is transitioning into its park
    // (parked flag not yet set, or cleared by a prior wake, but immediate work
    // pending) must still notify the waitq. The killable-wait predicate recheck
    // makes a spurious notify harmless; this closes the lost-reply-wake window.
    let mut w = World::default();
    let mut h = MockHost::default();
    let p = w.open_proc(1, 1, 0, 0);
    h.alive.insert(p, true);
    w.procs
        .get_mut(&p)
        .unwrap()
        .threads
        .insert(1, BThread::default());
    // Immediate work pending, but the thread is not marked parked (transition).
    w.thread(p, 1).push(super::Work::Complete);
    assert!(w.thread(p, 1).process_todo);
    assert!(!w.thread(p, 1).parked);
    w.wake_thread(&mut h, p, 1);
    assert_eq!(h.wakes, vec![(p, 1)]);
}

#[def_test]
fn call_delivers_transaction_and_data() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    w.transact(&mut h, a, 1, call(0, 7, b"ping"));
    // Receiver reads BR_TRANSACTION.
    let out = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_TRANSACTION);
    // Payload landed in the receiver's arena.
    assert!(
        h.written
            .iter()
            .any(|(p, _, bytes)| *p == b && bytes == b"ping")
    );
    // Sender's BR_TRANSACTION_COMPLETE is deferred until the reply.
    let sender_out = w.read_pass(&mut h, a, 1, 256, false);
    assert!(sender_out.is_empty());
}

#[def_test]
fn sg_transaction_copies_payload_and_patches_descriptor() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // One flat binder_buffer_object descriptor (40 bytes) referencing a 4-byte
    // payload; the sender buffer pointer is meaningless to the receiver.
    let mut desc = vec![0u8; 40];
    desc[0..4].copy_from_slice(&TYPE_PTR.to_le_bytes());
    desc[8..16].copy_from_slice(&0xAAAAu64.to_le_bytes());
    desc[16..24].copy_from_slice(&4u64.to_le_bytes());
    let out = Outgoing {
        reply: false,
        target: 0,
        code: 7,
        flags: 0,
        data: desc,
        offsets: vec![0],
        sg: vec![SgBuffer {
            offset: 0,
            embedded: false,
            parent: 0,
            parent_offset: 0,
            data: b"ping".to_vec(),
        }],
        too_big: false,
    };
    w.transact(&mut h, a, 1, out);
    let br = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&br), BR_TRANSACTION);
    // The payload buffer is copied into the receiver arena.
    let payload = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == b"ping");
    assert!(payload.is_some());
    let payload_addr = payload.map(|(_, at, _)| *at).unwrap_or(0);
    // The descriptor's buffer pointer is patched to that arena address.
    let desc_write = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() == 40);
    assert!(desc_write.is_some());
    let patched = desc_write
        .map(|(_, _, bytes)| u64::from_le_bytes(bytes[8..16].try_into().unwrap_or([0; 8])))
        .unwrap_or(0);
    assert_eq!(patched, payload_addr);
}

#[def_test]
fn sg_parent_embedded_buffer_points_into_parent_payload() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // Two 40-byte descriptors: a top-level parent payload "abcdef" at offset 0,
    // and a child "cde" at offset 40 whose arena address is embedded into the
    // parent at parent_offset 2 (Linux binder_fixup_parent writes a *pointer*).
    let mut data = vec![0u8; 80];
    data[0..4].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[8..16].copy_from_slice(&0xAAAAu64.to_le_bytes());
    data[16..24].copy_from_slice(&6u64.to_le_bytes());
    data[40..44].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[44..48].copy_from_slice(&1u32.to_le_bytes()); // HAS_PARENT
    data[64..72].copy_from_slice(&0u64.to_le_bytes()); // parent index 0 -> offset 0
    data[72..80].copy_from_slice(&2u64.to_le_bytes()); // parent_offset = 2
    let out = Outgoing {
        reply: false,
        target: 0,
        code: 7,
        flags: 0,
        data,
        offsets: vec![0, 40],
        sg: vec![
            SgBuffer {
                offset: 0,
                embedded: false,
                parent: 0,
                parent_offset: 0,
                data: b"abcdef".to_vec(),
            },
            SgBuffer {
                offset: 40,
                embedded: true,
                parent: 0,
                parent_offset: 2,
                data: b"cde".to_vec(),
            },
        ],
        too_big: false,
    };
    w.transact(&mut h, a, 1, out);
    let br = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&br), BR_TRANSACTION);
    // Every buffer gets its own region: parent "abcdef" and child "cde".
    let parent_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == b"abcdef")
        .map(|(_, at, _)| *at)
        .expect("parent payload copied");
    let child_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == b"cde")
        .map(|(_, at, _)| *at)
        .expect("child payload copied to its own region");
    assert_ne!(parent_addr, child_addr);
    // The child's arena address is embedded into the parent at parent_offset.
    assert!(h.written.iter().any(|(p, at, bytes)| {
        *p == b && *at == parent_addr + 2 && bytes == &child_addr.to_le_bytes()
    }));
    // The child descriptor's buffer pointer is patched to its own region.
    let desc_write = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() == 80)
        .expect("descriptor data copied");
    let child_ptr = u64::from_le_bytes(desc_write.2[48..56].try_into().unwrap_or([0; 8]));
    assert_eq!(child_ptr, child_addr);
}

#[def_test]
fn self_call_is_failed_reply() {
    let (mut w, mut h, a, _b) = setup();
    w.set_context_manager(a, 0);
    w.transact(&mut h, a, 1, call(0, 1, b"x"));
    let out = w.read_pass(&mut h, a, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_FAILED_REPLY);
}

#[def_test]
fn dead_handle_is_dead_reply() {
    let (mut w, mut h, a, _b) = setup();
    // No context manager: handle 0 resolves to nothing.
    w.transact(&mut h, a, 1, call(0, 1, b"x"));
    let out = w.read_pass(&mut h, a, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_DEAD_REPLY);
}

#[def_test]
fn reply_round_trip() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    w.transact(&mut h, a, 1, call(0, 7, b"ping"));
    // Receiver handles the call, then replies.
    let _ = w.read_pass(&mut h, b, 1, 256, false);
    let reply = Outgoing {
        reply: true,
        target: 0,
        code: 0,
        flags: 0,
        data: b"pong".to_vec(),
        offsets: vec![],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, b, 1, reply);
    // Caller now reads BR_TRANSACTION_COMPLETE then BR_REPLY in one pass.
    let out = w.read_pass(&mut h, a, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_TRANSACTION_COMPLETE);
    assert!(out.windows(4).any(|w| w == BR_REPLY.to_le_bytes()));
}

#[def_test]
fn binder_object_becomes_handle_and_announces_owner() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // Sender a embeds a local binder object (ptr 0x100, cookie 0xdead).
    let mut data = vec![0u8; 24];
    data[0..4].copy_from_slice(&TYPE_BINDER.to_le_bytes());
    data[8..16].copy_from_slice(&0x100u64.to_le_bytes());
    data[16..24].copy_from_slice(&0xdeadu64.to_le_bytes());
    let out_obj = Outgoing {
        reply: false,
        target: 0,
        code: 1,
        flags: 0,
        data,
        offsets: vec![0],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, a, 1, out_obj);
    // The receiver's copy was translated to a handle.
    let translated = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() >= 24)
        .unwrap();
    assert_eq!(
        u32::from_le_bytes([
            translated.2[0],
            translated.2[1],
            translated.2[2],
            translated.2[3]
        ]),
        TYPE_HANDLE
    );
    // Owner a is told BR_INCREFS/BR_ACQUIRE about its node. The announcement is
    // deferred on the sending thread and rides back with the reply (zeroemu
    // binder_read: a sync call's BR_TRANSACTION_COMPLETE waits for its reply), so
    // drive the round trip before reading the owner.
    let _ = w.read_pass(&mut h, b, 1, 256, false);
    let reply = Outgoing {
        reply: true,
        target: 0,
        code: 0,
        flags: 0,
        data: vec![],
        offsets: vec![],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, b, 1, reply);
    let owner_out = w.read_pass(&mut h, a, 1, 256, false);
    assert!(owner_out.windows(4).any(|w| w == BR_INCREFS.to_le_bytes()));
    assert!(owner_out.windows(4).any(|w| w == BR_ACQUIRE.to_le_bytes()));
}

#[def_test]
fn death_notification_and_done() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // a acquires handle 0 (the manager node owned by b) through the real command
    // path: BC_ACQUIRE first creates the handle-0 reference (ref_for), then counts
    // it. A bare inc_ref would find no existing reference and do nothing.
    w.command(
        &mut h,
        a,
        1,
        crate::uapi::BC_ACQUIRE,
        &0u32.to_le_bytes(),
        None,
    );
    // a requests death notification on handle 0, cookie 0xbeef.
    let mut arg = vec![0u8; 12];
    arg[0..4].copy_from_slice(&0u32.to_le_bytes());
    arg[4..12].copy_from_slice(&0xbeefu64.to_le_bytes());
    w.command(
        &mut h,
        a,
        1,
        crate::uapi::BC_REQUEST_DEATH_NOTIFICATION,
        &arg,
        None,
    );
    // b dies.
    w.release(&mut h, b);
    // a reads BR_DEAD_BINDER with the cookie.
    let out = w.read_pass(&mut h, a, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_DEAD_BINDER);
    // a acknowledges; then reads CLEAR_DEATH_NOTIFICATION_DONE. A clear requested
    // after the obituary marks the pending death true; BC_DEAD_BINDER_DONE then
    // yields the DONE (zeroemu ordering: a plain death without a clear does not).
    w.command(
        &mut h,
        a,
        1,
        crate::uapi::BC_CLEAR_DEATH_NOTIFICATION,
        &arg,
        None,
    );
    let done = 0xbeefu64.to_le_bytes();
    w.command(&mut h, a, 1, crate::uapi::BC_DEAD_BINDER_DONE, &done, None);
    let out2 = w.read_pass(&mut h, a, 1, 256, false);
    assert!(
        out2.windows(4)
            .any(|w| w == crate::uapi::BR_CLEAR_DEATH_NOTIFICATION_DONE.to_le_bytes())
    );
}

#[def_test]
fn oneway_second_call_waits_for_free() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    let mut c1 = call(0, 1, b"async");
    c1.flags = TF_ONE_WAY;
    let mut c2 = call(0, 2, b"again");
    c2.flags = TF_ONE_WAY;
    w.transact(&mut h, a, 1, c1);
    w.transact(&mut h, a, 1, c2);
    // Only the first one-way call is delivered now.
    let out = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_TRANSACTION);
    let out2 = w.read_pass(&mut h, b, 1, 256, false);
    assert!(out2.is_empty());
}

#[def_test]
fn process_work_wakes_one_thread_per_piece() {
    let mut w = World::default();
    let mut h = MockHost::default();
    let p = w.open_proc(0, 1, 0, 0);
    h.alive.insert(p, true);
    for tid in 1..=8 {
        let th = BThread {
            parked: true,
            looper: LOOPER_ENTERED,
            ..Default::default()
        };
        w.procs.get_mut(&p).unwrap().threads.insert(tid, th);
        w.procs.get_mut(&p).unwrap().idle.push(tid);
    }
    w.wake_proc(&mut h, p);
    assert!(h.wakes.is_empty());
    for txn in 1..=3 {
        w.procs
            .get_mut(&p)
            .unwrap()
            .todo
            .push_back(super::Work::Txn(txn));
        w.wake_proc(&mut h, p);
    }
    assert_eq!(h.wakes.len(), 3);
    let proc = &w.procs[&p];
    assert_eq!(proc.idle, vec![1, 2, 3, 4, 5]);
}

#[def_test]
fn write_failure_rolls_back_fds() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    h.fds.insert((a, 5), 99);
    h.fail_write = true;
    let mut data = vec![0u8; 24];
    data[0..4].copy_from_slice(&crate::uapi::TYPE_FD.to_le_bytes());
    data[8..12].copy_from_slice(&5u32.to_le_bytes());
    let out_obj = Outgoing {
        reply: false,
        target: 0,
        code: 1,
        flags: 0,
        data,
        offsets: vec![0],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, a, 1, out_obj);
    // The installed fd was closed again because the copy failed.
    assert_eq!(h.installed.len(), 1);
    assert_eq!(h.closed.len(), 1);
    let out = w.read_pass(&mut h, a, 1, 256, false);
    assert_eq!(first_cmd(&out), BR_FAILED_REPLY);
}

#[def_test]
fn fd_object_translated_to_receiver() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // Sender a owns fd 5 (opaque token 99).
    h.fds.insert((a, 5), 99);
    let mut data = vec![0u8; 24];
    data[0..4].copy_from_slice(&TYPE_FD.to_le_bytes());
    data[8..12].copy_from_slice(&5u32.to_le_bytes());
    let out_obj = Outgoing {
        reply: false,
        target: 0,
        code: 1,
        flags: 0,
        data,
        offsets: vec![0],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, a, 1, out_obj);
    // The file was installed into the receiver b.
    assert_eq!(h.installed.len(), 1);
    assert_eq!(h.installed[0].0, b);
    assert_eq!(h.installed[0].1, 99);
    // The receiver's payload carries the new descriptor number at offset 8.
    let translated = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() >= 24)
        .unwrap();
    let new_fd = u32::from_le_bytes([
        translated.2[8],
        translated.2[9],
        translated.2[10],
        translated.2[11],
    ]);
    assert_eq!(new_fd, h.installed[0].2);
}

#[def_test]
fn flush_wakes_parked_reader_and_marks_eof() {
    let (mut w, mut h, a, _b) = setup();
    w.set_parked(a, 1, true);
    // With no work the parked read would block.
    assert!(w.read_would_block(a, 1));
    w.flush(&mut h, a);
    // flush wakes the parked reader and marks its read EOF (K1: close/exit).
    assert!(!w.read_would_block(a, 1));
    assert!(h.wakes.iter().any(|&(p, t)| p == a && t == 1));
    assert!(w.take_need_return(a, 1));
}

#[def_test]
fn flush_wakes_every_parked_reader() {
    let mut w = World::default();
    let mut h = MockHost::default();
    let p = w.open_proc(0, 1, 0, 0);
    h.alive.insert(p, true);
    for tid in 1..=3 {
        w.set_parked(p, tid, true);
    }
    w.flush(&mut h, p);
    for tid in 1..=3 {
        assert!(h.wakes.iter().any(|&(pp, tt)| pp == p && tt == tid));
        assert!(w.take_need_return(p, tid));
    }
}

#[def_test]
fn released_proc_read_returns_eof_without_panic() {
    let (mut w, mut h, a, _b) = setup();
    w.set_parked(a, 1, true);
    w.release(&mut h, a);
    // After release the instance is gone: a read returns EOF rather than
    // blocking, and the parked-state helpers must not panic on the missing proc.
    assert!(!w.read_would_block(a, 1));
    assert!(w.take_need_return(a, 1));
    w.set_parked(a, 1, false);
    assert!(w.read_pass(&mut h, a, 1, 256, false).is_empty());
}

#[def_test]
fn flush_is_per_instance() {
    let (mut w, mut h, a, b) = setup();
    w.set_parked(a, 1, true);
    w.set_parked(b, 1, true);
    // Closing one binder fd flushes only its own instance (K1 per-fd wake);
    // the other instance's parked reader is untouched.
    w.flush(&mut h, b);
    assert!(w.take_need_return(b, 1));
    assert!(h.wakes.iter().any(|&(p, t)| p == b && t == 1));
    assert!(!h.wakes.iter().any(|&(p, t)| p == a && t == 1));
    assert!(w.read_would_block(a, 1));
}

#[def_test]
fn reply_with_binder_object_translates_to_handle() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    w.transact(&mut h, a, 1, call(0, 7, b"ping"));
    let _ = w.read_pass(&mut h, b, 1, 256, false);
    // b replies carrying a local binder object at offset 4 (keystore2 shape:
    // data_size 32, offsets [4]). The caller must receive TYPE_HANDLE.
    let mut data = vec![0u8; 32];
    data[4..8].copy_from_slice(&TYPE_BINDER.to_le_bytes());
    data[12..20].copy_from_slice(&0x200u64.to_le_bytes());
    data[20..28].copy_from_slice(&0xbeefu64.to_le_bytes());
    let reply = Outgoing {
        reply: true,
        target: 0,
        code: 0,
        flags: 0,
        data,
        offsets: vec![4],
        sg: Vec::new(),
        too_big: false,
    };
    w.transact(&mut h, b, 1, reply);
    let translated = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == a && bytes.len() == 32)
        .expect("reply data written to caller");
    assert_eq!(
        u32::from_le_bytes(translated.2[4..8].try_into().unwrap()),
        TYPE_HANDLE
    );
}

#[def_test]
fn sg_parent_embedded_child_bytes_copied_into_parent_region() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // getTransport shape: a 16-byte parent structure {ptr, len, flags} at offset
    // 0 and a UTF-16LE String16 child at offset 40 embedded at parent_offset 0.
    // The child must keep its full UTF-16 bytes in its own region; the parent's
    // first 8 bytes become the child's arena address (not the child's bytes).
    let mut data = vec![0u8; 80];
    data[0..4].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[8..16].copy_from_slice(&0xAAAAu64.to_le_bytes());
    data[16..24].copy_from_slice(&16u64.to_le_bytes());
    data[40..44].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[44..48].copy_from_slice(&1u32.to_le_bytes()); // HAS_PARENT
    data[64..72].copy_from_slice(&0u64.to_le_bytes()); // parent index 0 -> offset 0
    data[72..80].copy_from_slice(&0u64.to_le_bytes()); // parent_offset 0
    let string16: Vec<u8> = "default"
        .encode_utf16()
        .chain(core::iter::once(0))
        .flat_map(|c| c.to_le_bytes())
        .collect();
    let parent_struct = {
        let mut v = vec![0u8; 16];
        v[8..12].copy_from_slice(&7u32.to_le_bytes()); // length
        v[12..16].copy_from_slice(&1u32.to_le_bytes());
        v
    };
    let out = Outgoing {
        reply: false,
        target: 0,
        code: 3,
        flags: 0,
        data,
        offsets: vec![0, 40],
        sg: vec![
            SgBuffer {
                offset: 0,
                embedded: false,
                parent: 0,
                parent_offset: 0,
                data: parent_struct,
            },
            SgBuffer {
                offset: 40,
                embedded: true,
                parent: 0,
                parent_offset: 0,
                data: string16.clone(),
            },
        ],
        too_big: false,
    };
    w.transact(&mut h, a, 1, out);
    let br = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&br), BR_TRANSACTION);
    // The full UTF-16LE child payload survives in its own region.
    let child_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == &string16[..])
        .map(|(_, at, _)| *at)
        .expect("String16 child copied intact");
    // The parent's first 8 bytes hold the child's arena address.
    let parent_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() == 16 && bytes[8..12] == 7u32.to_le_bytes())
        .map(|(_, at, _)| *at)
        .expect("parent structure copied");
    assert!(h.written.iter().any(|(p, at, bytes)| {
        *p == b && *at == parent_addr && bytes == &child_addr.to_le_bytes()
    }));
}

#[def_test]
fn sg_register_service_mixed_objects_and_nested_children() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // registerService shape: the offsets array mixes a TYPE_BINDER service
    // object (24B) with SG buffer descriptors (40B), and a child is embedded in
    // an *earlier embedded* buffer (nested parent chain). Linux accepts both.
    let mut data = vec![0u8; 144];
    // offset 0: TYPE_BINDER service object.
    data[0..4].copy_from_slice(&TYPE_BINDER.to_le_bytes());
    data[8..16].copy_from_slice(&0x100u64.to_le_bytes());
    data[16..24].copy_from_slice(&0xdeadu64.to_le_bytes());
    // offset 24: top-level parent buffer (16B).
    data[24..28].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[40..48].copy_from_slice(&16u64.to_le_bytes());
    // offset 64: child1 embedded in parent index 1 (offsets[1] = 24).
    data[64..68].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[68..72].copy_from_slice(&1u32.to_le_bytes()); // HAS_PARENT
    data[80..88].copy_from_slice(&8u64.to_le_bytes());
    data[88..96].copy_from_slice(&1u64.to_le_bytes()); // parent index 1
    // offset 104: child2 embedded in child1 (parent index 2 -> offsets[2] = 64).
    data[104..108].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[108..112].copy_from_slice(&1u32.to_le_bytes()); // HAS_PARENT
    data[120..128].copy_from_slice(&8u64.to_le_bytes());
    data[128..136].copy_from_slice(&2u64.to_le_bytes()); // parent index 2
    let out = Outgoing {
        reply: false,
        target: 0,
        code: 0x0c,
        flags: 0,
        data,
        offsets: vec![0, 24, 64, 104],
        sg: vec![
            SgBuffer { offset: 24, embedded: false, parent: 0, parent_offset: 0, data: vec![0u8; 16] },
            SgBuffer { offset: 64, embedded: true, parent: 24, parent_offset: 0, data: vec![1u8; 8] },
            SgBuffer { offset: 104, embedded: true, parent: 64, parent_offset: 0, data: vec![2u8; 8] },
        ],
        too_big: false,
    };
    w.transact(&mut h, a, 1, out);
    let br = w.read_pass(&mut h, b, 1, 512, false);
    assert_eq!(first_cmd(&br), BR_TRANSACTION);
    // The service binder object is translated to a handle for the receiver.
    let desc = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() == 144)
        .expect("registerService data copied");
    assert_eq!(u32::from_le_bytes(desc.2[0..4].try_into().unwrap()), TYPE_HANDLE);
    // Nested child2's arena address is embedded into child1's region.
    let child1_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == &[1u8; 8])
        .map(|(_, at, _)| *at)
        .expect("child1 copied");
    let child2_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes == &[2u8; 8])
        .map(|(_, at, _)| *at)
        .expect("child2 copied");
    assert!(h.written.iter().any(|(p, at, bytes)| {
        *p == b && *at == child1_addr && bytes == &child2_addr.to_le_bytes()
    }));
}

#[def_test]
fn fda_translates_fds_into_parent_sg_region() {
    let (mut w, mut h, a, b) = setup();
    w.set_context_manager(b, 0);
    // A top-level SG parent buffer at offset 0 holds two sender fds (10, 11).
    // A TYPE_FDA object at offset 40 references parent INDEX 0 (offsets[0]=0),
    // parent_offset 0, num_fds 2 (Linux binder_fd_array_object).
    let mut data = vec![0u8; 80];
    data[0..4].copy_from_slice(&TYPE_PTR.to_le_bytes());
    data[8..16].copy_from_slice(&0xAAAAu64.to_le_bytes());
    data[16..24].copy_from_slice(&8u64.to_le_bytes());
    data[40..44].copy_from_slice(&TYPE_FDA.to_le_bytes());
    data[48..56].copy_from_slice(&2u64.to_le_bytes()); // num_fds
    data[56..64].copy_from_slice(&0u64.to_le_bytes()); // parent index 0
    data[64..72].copy_from_slice(&0u64.to_le_bytes()); // parent_offset
    let mut parent_payload = vec![0u8; 8];
    parent_payload[0..4].copy_from_slice(&10u32.to_le_bytes());
    parent_payload[4..8].copy_from_slice(&11u32.to_le_bytes());
    h.fds.insert((a, 10), 100);
    h.fds.insert((a, 11), 101);
    let out = Outgoing {
        reply: false,
        target: 0,
        code: 7,
        flags: 0,
        data,
        offsets: vec![0, 40],
        sg: vec![SgBuffer {
            offset: 0,
            embedded: false,
            parent: 0,
            parent_offset: 0,
            data: parent_payload,
        }],
        too_big: false,
    };
    w.transact(&mut h, a, 1, out);
    let br = w.read_pass(&mut h, b, 1, 256, false);
    assert_eq!(first_cmd(&br), BR_TRANSACTION);
    // Both sender fds are installed into the receiver.
    assert!(h.installed.iter().any(|(p, f, _)| *p == b && *f == 100));
    assert!(h.installed.iter().any(|(p, f, _)| *p == b && *f == 101));
    let parent_addr = h
        .written
        .iter()
        .find(|(p, _, bytes)| *p == b && bytes.len() == 8 && bytes[0..4] == 10u32.to_le_bytes())
        .map(|(_, at, _)| *at)
        .expect("parent payload copied");
    // The translated receiver fd numbers are patched into the parent's region.
    let fd0 = h.installed.iter().find(|(p, f, _)| *p == b && *f == 100).map(|(_, _, fd)| *fd).unwrap_or(0);
    let fd1 = h.installed.iter().find(|(p, f, _)| *p == b && *f == 101).map(|(_, _, fd)| *fd).unwrap_or(0);
    assert!(h.written.iter().any(|(p, at, bytes)| {
        *p == b && *at == parent_addr && bytes == &fd0.to_le_bytes()
    }));
    assert!(h.written.iter().any(|(p, at, bytes)| {
        *p == b && *at == parent_addr + 4 && bytes == &fd1.to_le_bytes()
    }));
}

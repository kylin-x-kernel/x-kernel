// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Binder character-device adapter (spike T4–T10 wiring).
//!
//! Implements [`DeviceFileOps`] for `/dev/binder`, `/dev/hwbinder` and
//! `/dev/vndbinder`. devfs owns the nodes; this adapter owns the per-open binder
//! instance and drives the provider-agnostic [`crate::core`] state machine.
//!
//! # Lock order
//!
//! `WORLD` (the binder lock) is taken first, then `HOST` (the side tables), then
//! address-space / wait-queue / poll locks inside [`KernelHost`] effects:
//! **binder → host → address spaces → fd tables**. Nothing may hold an
//! address-space or fd-table lock and then take `WORLD`. `release` is invoked
//! from the exit hook (task context, no fd/mm lock held) and from the device
//! release hook; both take `WORLD` before `HOST`.
//!
//! `WORLD` is a sleeping mutex and must never be held in IRQ/softirq context.
//! Blocking reads release `WORLD` while waiting on a per-thread wait queue.
//!
//! # Deferred to WIRING.md
//!
//! Real scheduler priority inheritance needs a `ksched` hook specified in
//! `WIRING.md`; until it lands, priority is tracked in a side table. The
//! one-copy arena VMA lifecycle is wired through `MmapMapper::map_binder_arena`
//! (see `mmap`/`release_proc`); cross-process descriptor installation uses
//! `kprocess::{lookup,install,close}_fd_in_process`.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use kpoll::{IoEvents, PollContext, PollRegisterError, PollSet};
use kprocess::{AsThread, NiceValue, Process};
use ksync::{Mutex, static_lock};
use ktask::WaitQueue;
use kvfs::{DeviceFileOps, MmapMapper, VfsError, VfsFile, VfsFileBuilder, VfsResult};
use log::debug;
use posix_types::UserPtr;

use crate::{
    core::{CommandOutcome, Host, Outgoing, ProcId, SgBuffer, Tid, World},
    uapi::{
        BC_REPLY, BC_REPLY_SG, BC_TRANSACTION, BC_TRANSACTION_SG, BINDER_BUFFER_FLAG_HAS_PARENT,
        BINDER_ENABLE_ONEWAY_SPAM_DETECTION, BINDER_GET_NODE_INFO_FOR_REF, BINDER_PROTOCOL_VERSION,
        BINDER_SET_CONTEXT_MGR, BINDER_SET_CONTEXT_MGR_EXT, BINDER_SET_MAX_THREADS,
        BINDER_THREAD_EXIT, BINDER_VERSION, BINDER_WRITE_READ, BinderWriteRead, TYPE_PTR,
    },
};

static_lock! {
    static WORLD: Mutex<World> = Mutex::new(World::new());
}

static_lock! {
    static HOST: Mutex<HostState> = Mutex::new(HostState::new());
}

/// Per-process kernel handles the core effects need.
struct ProcHandle {
    pid: u32,
    process: Arc<Process>,
    waitqs: BTreeMap<Tid, Arc<WaitQueue>>,
    poll: PollSet,
    nice: BTreeMap<Tid, i32>,
    exit_handle: u64,
    /// One-copy receive arena mapped through this instance, released exactly
    /// once when the instance is torn down (after the exit hook).
    arena: Option<(memaddr::VirtAddr, usize)>,
}

/// Side tables mapping binder instance ids to kernel objects.
struct HostState {
    procs: BTreeMap<ProcId, ProcHandle>,
    /// Opaque file tokens handed to the core, mapped back to open files.
    tokens: BTreeMap<u64, Arc<VfsFile>>,
    next_token: u64,
}

impl HostState {
    const fn new() -> Self {
        Self {
            procs: BTreeMap::new(),
            tokens: BTreeMap::new(),
            next_token: 0,
        }
    }

    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    fn waitq(&mut self, proc: ProcId, tid: Tid) -> Arc<WaitQueue> {
        self.procs
            .get_mut(&proc)
            .unwrap()
            .waitqs
            .entry(tid)
            .or_default()
            .clone()
    }
}

/// The [`Host`] implementation backed by X-Kernel providers.
struct KernelHost<'a> {
    state: &'a mut HostState,
}

impl Host for KernelHost<'_> {
    fn write_receive(&mut self, proc: ProcId, addr: u64, bytes: &[u8]) -> bool {
        let Some(ph) = self.state.procs.get(&proc) else {
            return false;
        };
        let Ok(aspace) = ph.process.address_space() else {
            return false;
        };
        let mm = aspace.lock();
        mm.write(memaddr::VirtAddr::from(addr as usize), bytes)
            .is_ok()
    }

    fn lookup_fd(&mut self, proc: ProcId, fd: u32) -> Option<u64> {
        let ph = self.state.procs.get(&proc)?;
        let file = kprocess::lookup_fd_in_process(&ph.process, fd as i32).ok()?;
        self.state.next_token += 1;
        let token = self.state.next_token;
        self.state.tokens.insert(token, file);
        Some(token)
    }

    fn install_fd(&mut self, proc: ProcId, file: u64) -> Option<u32> {
        let file = self.state.tokens.get(&file)?.clone();
        let ph = self.state.procs.get(&proc)?;
        let fd = kprocess::install_fd_in_process(&ph.process, file, true).ok()?;
        Some(fd as u32)
    }

    fn close_fd(&mut self, proc: ProcId, fd: u32) {
        if let Some(ph) = self.state.procs.get(&proc) {
            let _ = kprocess::close_fd_in_process(&ph.process, fd as i32);
        }
    }

    fn is_alive(&self, proc: ProcId) -> bool {
        self.state.procs.contains_key(&proc)
    }

    fn wake_thread(&mut self, proc: ProcId, tid: Tid) {
        if let Some(ph) = self.state.procs.get(&proc)
            && let Some(wq) = ph.waitqs.get(&tid)
        {
            wq.notify_one(false);
        }
    }

    fn wake_proc(&mut self, _proc: ProcId) {}

    fn poll_bump(&mut self, proc: ProcId) {
        if let Some(ph) = self.state.procs.get(&proc) {
            ph.poll.wake();
        }
    }

    fn nice(&self, proc: ProcId, tid: Tid) -> i32 {
        // Read the target thread's real scheduler nice so a caller's
        // `setpriority` is observed when its priority is lent to a handler.
        if let Ok(task) = kprocess::task_by_tid(tid as u32)
            && let Some(thread) = task.try_as_thread()
        {
            return thread.nice().as_i32();
        }
        self.state
            .procs
            .get(&proc)
            .and_then(|p| p.nice.get(&tid))
            .copied()
            .unwrap_or(0)
    }

    fn set_nice(&mut self, proc: ProcId, tid: Tid, nice: i32) {
        // Apply priority inheritance to the real scheduler (EEVDF fair weight)
        // and the thread's nice value, not just a side table; restored on reply.
        if let Ok(task) = kprocess::task_by_tid(tid as u32)
            && let Some(thread) = task.try_as_thread()
        {
            let value = NiceValue::new_clamped(nice);
            thread.set_nice(value);
            if !ktask::set_task_prio(&task, value.fair_scheduler_priority()) {
                debug!("binder: scheduler did not apply PI nice={nice} to tid {tid}");
            }
        }
        if let Some(ph) = self.state.procs.get_mut(&proc) {
            ph.nice.insert(tid, nice);
        }
    }
}

/// One open of a binder device.
pub struct BinderDevice {
    ctx: usize,
}

/// Per-open private data installed on the `VfsFile`.
struct BinderFile {
    proc: ProcId,
}

impl BinderDevice {
    /// Creates a device instance for context `ctx` (0 binder, 1 hwbinder, 2 vndbinder).
    pub fn new(ctx: usize) -> Self {
        // Ensure the binderfs type/devices are registered. The devfs binder
        // nodes call this at boot, which guarantees registration is linked and
        // run even though the binderfs rlib member has no other referenced
        // symbol. Idempotent and re-entrancy-safe.
        crate::binderfs::ensure_registered();
        Self { ctx }
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// Reads `len` user bytes into a kernel vector (spike: byte-wise; see WIRING.md
/// for a bulk kuaccess copy). Returns `BadAddress` on any fault.
fn read_user_bytes(addr: u64, len: usize) -> VfsResult<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let ptr = UserPtr::<u8>::from(addr as usize + i);
        out.push(ptr.read_vm().map_err(|_| VfsError::BadAddress)?);
    }
    Ok(out)
}

fn write_user_bytes(addr: u64, bytes: &[u8]) -> VfsResult<()> {
    for (i, b) in bytes.iter().enumerate() {
        let ptr = UserPtr::<u8>::from(addr as usize + i);
        ptr.write_vm(*b).map_err(|_| VfsError::BadAddress)?;
    }
    Ok(())
}

/// Releases a binder instance: fails waiters, notifies death watchers, and
/// unmaps the one-copy arena exactly once (after the exit hook has run).
fn release_proc(id: ProcId) {
    let mut w = WORLD.lock();
    let mut h = HOST.lock();
    // Wake every parked reader of this instance and mark its reads EOF before
    // tearing the state down (Linux `binder_release` wakes the proc wait queue),
    // so a blocking `BINDER_WRITE_READ` returns instead of hanging on close/exit.
    w.flush(&mut KernelHost { state: &mut h }, id);
    w.release(&mut KernelHost { state: &mut h }, id);
    if let Some(ph) = h.procs.remove(&id) {
        kprocess::unregister_exit_hook(ph.pid, ph.exit_handle);
        if let Some((start, size)) = ph.arena {
            posix_mm::binder_arena_unmap(&ph.process, start, size);
        }
    }
}

/// Parses a `binder_transaction_data` argument and reads its payload.
fn parse_outgoing(a: &[u8], reply: bool) -> VfsResult<Outgoing> {
    if a.len() < 64 {
        return Err(VfsError::InvalidInput);
    }
    let target = u64_at(a, 0);
    let code = u32_at(a, 16);
    let flags = u32_at(a, 20);
    let data_size = u64_at(a, 32);
    let offsets_size = u64_at(a, 40);
    let data_ptr = u64_at(a, 48);
    let offsets_ptr = u64_at(a, 56);
    if data_size > crate::uapi::MAX_AREA || offsets_size > crate::uapi::MAX_AREA {
        return Ok(Outgoing {
            reply,
            target,
            code,
            flags,
            data: Vec::new(),
            offsets: Vec::new(),
            sg: Vec::new(),
            too_big: true,
        });
    }
    let data = read_user_bytes(data_ptr, data_size as usize)?;
    let raw = read_user_bytes(offsets_ptr, offsets_size as usize)?;
    let offsets: Vec<u64> = raw.chunks_exact(8).map(u64_at_chunk).collect();
    Ok(Outgoing {
        reply,
        target,
        code,
        flags,
        data,
        offsets,
        sg: Vec::new(),
        too_big: false,
    })
}

/// Parses a `binder_transaction_data_sg` argument: the data buffer is an array
/// of 40-byte `binder_buffer_object` descriptors; each top-level payload buffer
/// is read into `Outgoing::sg`. Parent-embedded buffers (`HAS_PARENT`) carry no
/// separate payload — the receiver's descriptor points into the parent's arena
/// region at `parent_offset` (resolved by `transact`). The descriptor array is
/// kept as `data`; `transact` patches the `buffer` pointers.
fn parse_outgoing_sg(a: &[u8], reply: bool) -> VfsResult<Outgoing> {
    if a.len() < 72 {
        return Err(VfsError::InvalidInput);
    }
    let target = u64_at(a, 0);
    let code = u32_at(a, 16);
    let flags = u32_at(a, 20);
    let data_size = u64_at(a, 32);
    let offsets_size = u64_at(a, 40);
    let data_ptr = u64_at(a, 48);
    let offsets_ptr = u64_at(a, 56);
    let buffers_size = u64_at(a, 64);
    let too_big = Outgoing {
        reply,
        target,
        code,
        flags,
        data: Vec::new(),
        offsets: Vec::new(),
        sg: Vec::new(),
        too_big: true,
    };
    if data_size > crate::uapi::MAX_AREA
        || offsets_size > crate::uapi::MAX_AREA
        || buffers_size > crate::uapi::MAX_AREA
    {
        return Ok(too_big);
    }
    let data = read_user_bytes(data_ptr, data_size as usize)?;
    let raw = read_user_bytes(offsets_ptr, offsets_size as usize)?;
    let offsets: Vec<u64> = raw.chunks_exact(8).map(u64_at_chunk).collect();
    // Linux SG layout: EVERY `binder_buffer_object` (TYPE_PTR) named by the
    // offsets array carries its own payload bytes and gets its own receive-arena
    // region — top-level and parent-embedded alike. Offsets that name other
    // object types (the TYPE_BINDER service object in `registerService`) are not
    // SG buffers; they stay in `data` for the ordinary object loop in `transact`.
    // A parent-embedded child names its parent by an INDEX into the offsets array
    // (`binder_validate_ptr`); the parent must be an *earlier* buffer. The child's
    // arena address is later written into the parent's region at `parent_offset`
    // (`binder_fixup_parent` embeds a pointer, not the child bytes).
    let mut sg: Vec<SgBuffer> = Vec::new();
    let mut lens: BTreeMap<u64, u64> = BTreeMap::new();
    let mut sg_size = 0u64;
    for (index, &o) in offsets.iter().enumerate() {
        let off = o as usize;
        if off.saturating_add(4) > data.len() {
            return Err(VfsError::InvalidInput);
        }
        if u32_at(&data, off) != TYPE_PTR {
            continue;
        }
        if off.saturating_add(40) > data.len() {
            return Err(VfsError::InvalidInput);
        }
        let bo_flags = u32_at(&data, off + 4);
        let buffer = u64_at(&data, off + 8);
        let length = u64_at(&data, off + 16);
        let parent = u64_at(&data, off + 24);
        let parent_offset = u64_at(&data, off + 32);
        let aligned = (length + 7) & !7;
        if length > crate::uapi::MAX_AREA || sg_size + aligned > crate::uapi::MAX_AREA {
            return Ok(too_big);
        }
        sg_size += aligned;
        let bytes = read_user_bytes(buffer, length as usize)?;
        lens.insert(o, length);
        let embedded = bo_flags & BINDER_BUFFER_FLAG_HAS_PARENT != 0;
        let parent_obj_off = if embedded {
            // The parent must be an earlier offsets entry (Linux requires the
            // parent buffer to precede the child so its region already exists).
            if parent as usize >= index {
                return Err(VfsError::InvalidInput);
            }
            parent_descriptor_offset(&offsets, parent)?
        } else {
            0
        };
        sg.push(SgBuffer {
            offset: o,
            embedded,
            parent: parent_obj_off,
            parent_offset,
            data: bytes,
        });
    }
    // The parent region must have room for the 8-byte fixup pointer at
    // parent_offset; the child's own length is not bounded by the parent's.
    for s in &sg {
        if !s.embedded {
            continue;
        }
        let parent_len = lens.get(&s.parent).copied().ok_or(VfsError::InvalidInput)?;
        if !s.parent_offset.is_multiple_of(4) || s.parent_offset.saturating_add(8) > parent_len {
            return Err(VfsError::InvalidInput);
        }
    }
    Ok(Outgoing {
        reply,
        target,
        code,
        flags,
        data,
        offsets,
        sg,
        too_big: false,
    })
}

/// Resolves a parent-embedded buffer's `parent` field, which Linux treats as an
/// INDEX into the offsets array (`binder_validate_ptr`), to the parent
/// descriptor's byte offset within `data`.
fn parent_descriptor_offset(offsets: &[u64], index: u64) -> VfsResult<u64> {
    offsets
        .get(index as usize)
        .copied()
        .ok_or(VfsError::InvalidInput)
}

fn u64_at_chunk(c: &[u8]) -> u64 {
    u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]])
}

impl DeviceFileOps for BinderDevice {
    fn open(&self, _inode: &kvfs::VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        let pid = kprocess::current_user_pid();
        let process = kprocess::current_user_process();
        // Linux `binder_open` pins the opener's credentials (`proc->cred`) and
        // reports their euid as every transaction's `sender_euid`. Android's
        // ActivityManager compares it with the app's start uid and drops any
        // process whose binder identity does not match (all apps looked like
        // root while this was hard-coded to 0).
        let euid = kprocess::current_cred().euid();
        let id = WORLD.lock().open_proc(self.ctx, pid, euid, 0);
        let exit_handle = kprocess::register_exit_hook(pid, Arc::new(move || release_proc(id)));
        HOST.lock().procs.insert(
            id,
            ProcHandle {
                pid,
                process,
                waitqs: BTreeMap::new(),
                poll: PollSet::new(),
                nice: BTreeMap::new(),
                exit_handle,
                arena: None,
            },
        );
        file.set_private_data(Arc::new(BinderFile { proc: id }));
        Ok(())
    }

    fn release(&self, _inode: &kvfs::VfsInode, file: &VfsFile) -> VfsResult<()> {
        if let Some(bf) = file.private_data_get::<BinderFile>() {
            release_proc(bf.proc);
        }
        Ok(())
    }

    fn flush(&self, file: &VfsFile) -> VfsResult<()> {
        // Called on every close() of this fd, even while another thread holds
        // the file parked in BINDER_WRITE_READ (so `release` is deferred). Wake
        // this instance's parked readers and mark their reads EOF, matching
        // Linux `binder_flush`. Full teardown stays in `release` (last ref), so
        // a dup'd descriptor sharing this open file description keeps working.
        if let Some(bf) = file.private_data_get::<BinderFile>() {
            let mut w = WORLD.lock();
            let mut h = HOST.lock();
            w.flush(&mut KernelHost { state: &mut h }, bf.proc);
        }
        Ok(())
    }

    fn mmap(&self, file: &VfsFile, mapper: &mut dyn MmapMapper) -> VfsResult<()> {
        let bf = file
            .private_data_get::<BinderFile>()
            .ok_or(VfsError::NoSuchDevice)?;
        let start = mapper.start();
        let len = mapper.length();
        posix_mm::binder_arena_validate(len)?;
        // The syscall layer installs the VMA (user read-only, DontCopy,
        // populated); the device only records the arena for one-copy allocs.
        mapper.map_binder_arena()?;
        WORLD
            .lock()
            .set_area(bf.proc, start.as_usize() as u64, len as u64);
        if let Some(ph) = HOST.lock().procs.get_mut(&bf.proc) {
            ph.arena = Some((start, len));
        }
        Ok(())
    }

    fn ioctl(&self, file: &VfsFile, _cred: &kcred::Cred, cmd: u32, arg: usize) -> VfsResult<usize> {
        let bf = file
            .private_data_get::<BinderFile>()
            .ok_or(VfsError::BadAddress)?;
        let me = bf.proc;
        let tid = kprocess::current_user_tid() as i32;
        match cmd {
            BINDER_VERSION => {
                UserPtr::<i32>::from(arg)
                    .write_vm(BINDER_PROTOCOL_VERSION as i32)
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            BINDER_SET_CONTEXT_MGR | BINDER_SET_CONTEXT_MGR_EXT => {
                let flags = if cmd == BINDER_SET_CONTEXT_MGR_EXT {
                    UserPtr::<u32>::from(arg + 4)
                        .read_vm()
                        .map_err(|_| VfsError::BadAddress)?
                } else {
                    0
                };
                let mut w = WORLD.lock();
                if w.set_context_manager(me, flags) {
                    Ok(0)
                } else {
                    Err(VfsError::ResourceBusy)
                }
            }
            BINDER_SET_MAX_THREADS => {
                let n = UserPtr::<u32>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                let mut w = WORLD.lock();
                if let Some(p) = w.procs.get_mut(&me) {
                    p.max_threads = n;
                }
                Ok(0)
            }
            BINDER_ENABLE_ONEWAY_SPAM_DETECTION => {
                let enable = UserPtr::<u32>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                let mut w = WORLD.lock();
                if let Some(p) = w.procs.get_mut(&me) {
                    p.oneway_spam_detection = enable != 0;
                }
                Ok(0)
            }
            BINDER_THREAD_EXIT => {
                let mut w = WORLD.lock();
                let mut h = HOST.lock();
                w.thread_exit(&mut KernelHost { state: &mut h }, me, tid);
                Ok(0)
            }
            BINDER_GET_NODE_INFO_FOR_REF => {
                let handle = UserPtr::<u32>::from(arg)
                    .read_vm()
                    .map_err(|_| VfsError::BadAddress)?;
                let w = WORLD.lock();
                let (strong, weak) = w
                    .node_info_for_ref(me, handle)
                    .ok_or(VfsError::InvalidInput)?;
                UserPtr::<u32>::from(arg + 4)
                    .write_vm(strong)
                    .map_err(|_| VfsError::BadAddress)?;
                UserPtr::<u32>::from(arg + 8)
                    .write_vm(weak)
                    .map_err(|_| VfsError::BadAddress)?;
                Ok(0)
            }
            BINDER_WRITE_READ => write_read(me, tid, arg, file.is_nonblocking()),
            _ => {
                debug!("binder(ctx {}): unsupported ioctl {cmd:#010x}", self.ctx);
                Err(VfsError::InvalidInput)
            }
        }
    }

    fn poll(&self, file: &VfsFile) -> Option<IoEvents> {
        let bf = file.private_data_get::<BinderFile>()?;
        let tid = kprocess::current_user_tid() as i32;
        let mut w = WORLD.lock();
        if let Some(p) = w.procs.get_mut(&bf.proc) {
            p.polled = true;
        }
        let ready = !w.read_would_block(bf.proc, tid);
        Some(if ready {
            IoEvents::IN
        } else {
            IoEvents::empty()
        })
    }

    fn register_poll(
        &self,
        file: &VfsFile,
        context: &mut PollContext<'_>,
        _events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        let Some(bf) = file.private_data_get::<BinderFile>() else {
            return Ok(());
        };
        let h = HOST.lock();
        if let Some(ph) = h.procs.get(&bf.proc) {
            context.register(&ph.poll)?;
        }
        Ok(())
    }
}

/// `BINDER_WRITE_READ`: consume BC commands, then produce BR work.
fn write_read(me: ProcId, tid: Tid, arg: usize, nonblocking: bool) -> VfsResult<usize> {
    let mut bwr = UserPtr::<BinderWriteRead>::from(arg)
        .read_vm()
        .map_err(|_| VfsError::BadAddress)?;

    if bwr.write_size > bwr.write_consumed {
        let len = (bwr.write_size - bwr.write_consumed).min(1 << 20) as usize;
        let cmds = read_user_bytes(bwr.write_buffer + bwr.write_consumed, len)?;
        let mut off = 0usize;
        while off + 4 <= cmds.len() {
            let cmd = u32_at(&cmds, off);
            let size = ((cmd >> 16) & 0x3fff) as usize;
            if off + 4 + size > cmds.len() {
                break;
            }
            let a = &cmds[off + 4..off + 4 + size];
            let outgoing = match cmd {
                BC_TRANSACTION => Some(parse_outgoing(a, false)?),
                BC_REPLY => Some(parse_outgoing(a, true)?),
                BC_TRANSACTION_SG => Some(parse_outgoing_sg(a, false)?),
                BC_REPLY_SG => Some(parse_outgoing_sg(a, true)?),
                _ => None,
            };
            {
                let mut w = WORLD.lock();
                let mut h = HOST.lock();
                let outcome =
                    w.command(&mut KernelHost { state: &mut h }, me, tid, cmd, a, outgoing);
                if matches!(outcome, CommandOutcome::Failed) {
                    return Err(VfsError::InvalidInput);
                }
            }
            off += 4 + size;
            bwr.write_consumed += (4 + size) as u64;
        }
    }

    if bwr.read_size > bwr.read_consumed {
        let max = (bwr.read_size - bwr.read_consumed) as usize;
        let out = read_blocking(me, tid, max, nonblocking)?;
        write_user_bytes(bwr.read_buffer + bwr.read_consumed, &out)?;
        bwr.read_consumed += out.len() as u64;
    }

    UserPtr::<BinderWriteRead>::from(arg)
        .write_vm(bwr)
        .map_err(|_| VfsError::BadAddress)?;
    Ok(0)
}

/// Produces BR work, blocking on a per-thread wait queue when empty.
fn read_blocking(me: ProcId, tid: Tid, max: usize, nonblocking: bool) -> VfsResult<Vec<u8>> {
    let wq = HOST.lock().waitq(me, tid);
    loop {
        let out = {
            let mut w = WORLD.lock();
            let mut h = HOST.lock();
            w.read_pass(&mut KernelHost { state: &mut h }, me, tid, max, false)
        };
        if !out.is_empty() {
            return Ok(out);
        }
        let must_return = {
            let mut w = WORLD.lock();
            w.take_need_return(me, tid)
        };
        if must_return {
            return Ok(Vec::new());
        }
        if nonblocking {
            return Err(VfsError::WouldBlock);
        }
        {
            let mut w = WORLD.lock();
            w.set_parked(me, tid, true);
        }
        // Killable wait: a fatal signal (SIGKILL / exit_group) ends the read
        // with EINTR; fd close / release wakes it to return EOF (need_return).
        let killed = wq.wait_until_killable(|| {
            let mut w = WORLD.lock();
            !w.read_would_block(me, tid)
        });
        {
            let mut w = WORLD.lock();
            w.set_parked(me, tid, false);
        }
        if killed {
            return Err(VfsError::Interrupted);
        }
    }
}

unittest::path_mod_test!(tests, "../ut-tests/device.rs");

/// G42 stall diagnostic: dump pending sync callers and their targets under the
/// binder lock. Called by the boot heap monitor when `xkernel.bindertrace=1`.
pub fn dump_pending() {
    WORLD.lock().dump_pending();
}

/// G43 delivery trace gate: enables per-txn `BR_TRANSACTION` delivery / reply
/// hop logging (`xkernel.binderdeliver=1`). Wired from the cmdline by the host
/// (see `core::set_binderdeliver`). A target stack entry is pushed only after the
/// `BR_TRANSACTION` bytes reach userspace, so this trace distinguishes a
/// userspace handler stall (DELIVER logged, no TARGET_REPLY) from a kernel
/// delivery/wake loss (no DELIVER).
pub fn set_binderdeliver(on: bool) {
    crate::core::set_binderdeliver(on);
}

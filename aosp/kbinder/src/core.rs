// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Binder core state machine (spike T4/T6/T7/T8/T9/T10).
//!
//! This module is the provider-agnostic heart of the driver: processes, threads,
//! nodes, references, transactions, the BC_/BR_ command loop, refcount protocol,
//! death notifications and the looper protocol. It owns no kernel resources
//! directly. Every cross-process effect (writing a receive buffer, installing or
//! closing a descriptor in another task's table, waking a thread, bumping poll,
//! reading/setting scheduling priority) goes through the [`Host`] trait, so the
//! state machine can be exercised by unit tests with a recording mock and wired
//! to X-Kernel by the device layer.
//!
//! # Lock order
//!
//! The caller guards this state with the binder lock (see `device.rs`). While it
//! is held, [`Host`] effects may take address-space, fd-table, wait-queue and
//! poll locks: the order is **binder → address spaces → fd tables** (and binder
//! → wait/poll). Nothing may hold an address-space or fd-table lock and then take
//! the binder lock. In particular `release` must not run under an fd/mm lock;
//! the device layer defers teardown to a safe context (see WIRING.md).
//!
//! # Reference
//!
//! Behavior mirrors [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/binder.rs` (Apache-2.0, commit `752b8ca9`). The upstream Linux
//! Rust Binder is GPL-2.0-only and is not copied. Scatter-gather (`TYPE_PTR`,
//! `BC_TRANSACTION_SG`/`BC_REPLY_SG`) and fd arrays (`TYPE_FDA`) are translated:
//! every SG buffer gets its own receive-arena region, parent-embedded children
//! are pointer-fixed into the parent, and `TYPE_FDA` descriptors translate each
//! sender fd into the receiver and patch the new numbers into the parent SG
//! region (Linux `binder_translate_fd_array`).

use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::uapi::{
    BR_ACQUIRE, BR_CLEAR_DEATH_NOTIFICATION_DONE, BR_DEAD_BINDER, BR_DEAD_REPLY, BR_DECREFS,
    BR_FAILED_REPLY, BR_INCREFS, BR_NOOP, BR_RELEASE, BR_REPLY, BR_SPAWN_LOOPER, BR_TRANSACTION,
    BR_TRANSACTION_COMPLETE, BR_TRANSACTION_SEC_CTX, FLAT_BINDER_FLAG_TXN_SECURITY_CTX, TF_ONE_WAY,
    TYPE_BINDER, TYPE_FD, TYPE_FDA, TYPE_HANDLE, TYPE_PTR, TYPE_WEAK_BINDER, TYPE_WEAK_HANDLE,
};

/// G43 delivery trace gate (`xkernel.binderdeliver=1`). When set, every
/// `BR_TRANSACTION` emit (delivery to a target thread) and every reply hop is
/// logged with the txn id, pid/tid and code. A target thread's binder stack
/// entry is pushed *only* by `emit` after the `BR_TRANSACTION` bytes are written
/// to userspace, so `stack >= 1` always means the txn was already delivered;
/// this trace makes that delivery observable to distinguish a userspace handler
/// stall (delivered, no reply) from a kernel delivery/wake loss (no delivery).
static BINDERDELIVER: AtomicBool = AtomicBool::new(false);

/// Enables/disables the G43 delivery trace (wired from the cmdline by the host).
pub fn set_binderdeliver(on: bool) {
    BINDERDELIVER.store(on, Ordering::Relaxed);
}

/// Whether the G43 delivery trace is enabled.
fn deliver_trace() -> bool {
    BINDERDELIVER.load(Ordering::Relaxed)
}

/// A process's binder instance id (one per open of a binder device).
pub type ProcId = u64;
/// A thread id within its process (the kernel TID).
pub type Tid = i32;
/// A binder node id.
pub type NodeId = u64;
/// A transaction id.
pub type TxnId = u64;
/// An opaque file handle the host maps to a real open file.
pub type FileToken = u64;

/// Cross-process effects the core needs from the kernel.
///
/// Implementations must respect the lock order documented at the module level:
/// these are called with the binder lock held, so they may take address-space,
/// fd-table, wait-queue and poll locks, but must not take the binder lock.
pub trait Host {
    /// Writes `bytes` into `proc`'s receive arena at user address `addr`.
    /// Returns false if the address space is gone or the write faults.
    fn write_receive(&mut self, proc: ProcId, addr: u64, bytes: &[u8]) -> bool;
    /// Looks up `fd` in `proc`'s descriptor table, returning an opaque token.
    fn lookup_fd(&mut self, proc: ProcId, fd: u32) -> Option<FileToken>;
    /// Installs `file` into `proc`'s descriptor table (close-on-exec), returning
    /// the new descriptor number, or None on failure.
    fn install_fd(&mut self, proc: ProcId, file: FileToken) -> Option<u32>;
    /// Closes `fd` in `proc`'s descriptor table.
    fn close_fd(&mut self, proc: ProcId, fd: u32);
    /// Whether `proc`'s binder instance is still alive.
    fn is_alive(&self, proc: ProcId) -> bool;
    /// Wakes thread `tid` of `proc` if it is parked in a binder read.
    fn wake_thread(&mut self, proc: ProcId, tid: Tid);
    /// Wakes one idle looper of `proc` to take process work.
    fn wake_proc(&mut self, proc: ProcId);
    /// Bumps poll readiness for `proc`'s binder fd.
    fn poll_bump(&mut self, proc: ProcId);
    /// The current nice of thread `tid` in `proc`.
    fn nice(&self, proc: ProcId, tid: Tid) -> i32;
    /// Sets the nice of thread `tid` in `proc` (priority inheritance).
    fn set_nice(&mut self, proc: ProcId, tid: Tid, nice: i32);
}

/// Work queued for a thread or process to read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Work {
    /// Deliver transaction `TxnId`.
    Txn(TxnId),
    /// Deliver reply `TxnId`.
    Reply(TxnId),
    /// `BR_TRANSACTION_COMPLETE`.
    Complete,
    /// `BR_DEAD_REPLY`.
    DeadReply,
    /// `BR_FAILED_REPLY`.
    FailedReply,
    /// Tell the owner what changed about this node.
    Node(NodeId),
    /// `BR_DEAD_BINDER` with this cookie.
    DeadBinder(u64),
    /// `BR_CLEAR_DEATH_NOTIFICATION_DONE` with this cookie.
    ClearDeathDone(u64),
}

/// What a receive buffer holds until it is freed.
#[derive(Clone, Copy, Debug)]
pub enum Held {
    /// A reference in the receiving process.
    Ref { handle: u32, strong: bool },
    /// A local node count.
    Node { node: NodeId, strong: bool },
}

/// One allocation in a process's receive area.
pub struct Alloc {
    /// Aligned size in bytes.
    pub size: u64,
    /// The node whose next one-way call starts when this is freed.
    pub async_node: Option<NodeId>,
    /// The node this transaction was sent to, held strong while in flight.
    pub target: Option<NodeId>,
    /// References/counts released when the buffer is freed.
    pub held: Vec<Held>,
    /// Receiver fds installed for `TYPE_FDA` objects; the buffer owns them and
    /// `BC_FREE_BUFFER` closes them (Linux `binder_transaction_buffer_release`
    /// -> `binder_deferred_fd_close`). libhwbinder relies on this: it never
    /// closes `native_handle` fds read from a received parcel.
    pub fda_fds: Vec<u32>,
}

/// A local binder node owned by a process.
pub struct Node {
    /// Owning process.
    pub owner: ProcId,
    /// The owner's user pointer for the object.
    pub ptr: u64,
    /// The owner's cookie for the object.
    pub cookie: u64,
    /// Object flags (`FLAT_BINDER_FLAG_*`).
    pub flags: u32,
    /// Strong references from other processes.
    pub refs_strong: u32,
    /// All references from other processes.
    pub refs: u32,
    /// Strong counts held by buffers and the owner until acknowledgement.
    pub local_strong: u32,
    /// Weak counts held locally.
    pub local_weak: u32,
    /// What the owner has been told it holds.
    pub has_strong: bool,
    /// What the owner has been told it holds (weak).
    pub has_weak: bool,
    /// A `Work::Node` is already queued for the owner.
    pub queued: bool,
    /// A one-way transaction is in flight for this node.
    pub async_busy: bool,
    /// One-way transactions waiting for the current one to finish.
    pub async_todo: VecDeque<TxnId>,
    /// Death watchers: (watcher process, cookie).
    pub deaths: Vec<(ProcId, u64)>,
    /// The owner has gone.
    pub dead: bool,
}

/// A process's reference to a node, keyed by handle.
#[derive(Clone, Copy)]
pub struct Ref {
    /// The node referenced.
    pub node: NodeId,
    /// Strong count on this handle.
    pub strong: u32,
    /// Weak count on this handle.
    pub weak: u32,
}

/// Per-thread binder state.
#[derive(Default)]
pub struct BThread {
    /// Asleep in a binder read.
    pub parked: bool,
    /// The fd was closed: the next read returns with nothing.
    pub need_return: bool,
    /// Work for this thread.
    pub todo: VecDeque<Work>,
    /// Something in `todo` is to be read now.
    pub process_todo: bool,
    /// Transactions this thread is in: incoming being handled, outgoing on top.
    pub stack: Vec<TxnId>,
    /// Looper flags (`LOOPER_*`).
    pub looper: u32,
}

/// `BC_REGISTER_LOOPER` was seen.
pub const LOOPER_REGISTERED: u32 = 1;
/// `BC_ENTER_LOOPER` was seen.
pub const LOOPER_ENTERED: u32 = 2;

impl BThread {
    /// Work for this thread to read now.
    pub fn push(&mut self, work: Work) {
        self.todo.push_back(work);
        self.process_todo = true;
    }

    /// Work that goes back with the next work pushed, without waking the thread.
    pub fn defer(&mut self, work: Work) {
        self.todo.push_back(work);
    }

    /// Whether this thread is an idle looper able to take process work.
    ///
    /// A thread is idle when it is not inside a transaction (`stack` empty) and
    /// has no *immediate* work. Deferred work (`todo` non-empty but
    /// `process_todo` false, e.g. a coalesced `BR_TRANSACTION_COMPLETE`) does not
    /// make it busy: a single-threaded looper parked with only deferred work must
    /// still be woken for, and drain, process-targeted work. Treating deferred
    /// work as busy left such a reader parked with `idle=0`, so `wake_proc` never
    /// woke it and `read_would_block` stayed true even with process work queued
    /// (the G35 single-thread HAL lost wakeup).
    pub fn is_idle(&self) -> bool {
        self.stack.is_empty() && (self.todo.is_empty() || !self.process_todo)
    }
}

/// An in-flight transaction.
pub struct Txn {
    /// The calling thread, for a sync call; None for reply/one-way.
    pub from: Option<(ProcId, Tid)>,
    /// What the calling thread was itself answering when it made this call.
    pub from_parent: Option<TxnId>,
    /// The caller's nice, lent to a sync handler if higher.
    pub caller_nice: i32,
    /// The handler's own nice, restored after it answers.
    pub saved_nice: i32,
    /// The target node, for a call.
    pub node: Option<NodeId>,
    /// Transaction code.
    pub code: u32,
    /// Transaction flags.
    pub flags: u32,
    /// Sender PID (0 for reply/one-way).
    pub sender_pid: u32,
    /// Sender effective UID.
    pub sender_euid: u32,
    /// Receive buffer user address.
    pub buffer: u64,
    /// Data bytes.
    pub data_size: u64,
    /// Offsets bytes.
    pub offsets_size: u64,
    /// Security-context address (0 when none).
    pub secctx: u64,
    /// Whether this is a reply.
    pub reply: bool,
}

/// Per-process binder state.
pub struct BProc {
    /// Device context index (0 binder, 1 hwbinder, 2 vndbinder).
    pub ctx: usize,
    /// The kernel PID, for reporting.
    pub pid: u32,
    /// Threads that have used binder.
    pub threads: BTreeMap<Tid, BThread>,
    /// Process-wide work.
    pub todo: VecDeque<Work>,
    /// Idle loopers, last to sleep last.
    pub idle: Vec<Tid>,
    /// References by handle.
    pub refs: BTreeMap<u32, Ref>,
    /// Handle for a node, if this process has one.
    pub node_refs: BTreeMap<NodeId, u32>,
    /// Local nodes by user pointer.
    pub nodes: BTreeMap<u64, NodeId>,
    /// mmap'd receive area (user VA, size).
    pub area: Option<(u64, u64)>,
    /// Allocations by offset within the area.
    pub allocs: BTreeMap<u64, Alloc>,
    /// Maximum looper threads requested.
    pub max_threads: u32,
    /// The opener's nice, restored to idle loopers.
    pub default_nice: i32,
    /// Loopers requested but not yet started.
    pub requested: u32,
    /// Loopers started.
    pub started: u32,
    /// The instance has been released.
    pub dead: bool,
    /// Somebody polled this fd.
    pub polled: bool,
    /// The opener's effective UID.
    pub euid: u32,
    /// Death notifications not yet acknowledged, by cookie; true once a clear
    /// asked for its DONE.
    pub deaths_pending: BTreeMap<u64, bool>,
    /// Oneway spam detection enabled via `BINDER_ENABLE_ONEWAY_SPAM_DETECTION`.
    pub oneway_spam_detection: bool,
}

impl BProc {
    fn new(ctx: usize, pid: u32, euid: u32, default_nice: i32) -> Self {
        Self {
            ctx,
            pid,
            threads: BTreeMap::new(),
            todo: VecDeque::new(),
            idle: Vec::new(),
            refs: BTreeMap::new(),
            node_refs: BTreeMap::new(),
            nodes: BTreeMap::new(),
            area: None,
            allocs: BTreeMap::new(),
            max_threads: 0,
            default_nice,
            requested: 0,
            started: 0,
            dead: false,
            polled: false,
            euid,
            deaths_pending: BTreeMap::new(),
            oneway_spam_detection: false,
        }
    }
}

/// The whole binder state, guarded by the binder lock in the device layer.
#[derive(Default)]
pub struct World {
    /// Processes by instance id.
    pub procs: BTreeMap<ProcId, BProc>,
    /// Nodes by id.
    pub nodes: BTreeMap<NodeId, Node>,
    /// Transactions by id.
    pub txns: BTreeMap<TxnId, Txn>,
    /// Id allocator.
    pub next: u64,
    /// Context manager node per device context.
    pub mgr: [Option<NodeId>; 3],
}

/// One scatter-gather buffer descriptor resolved from the sender.
///
/// Top-level buffers (`parent == 0`) carry their payload in `data` and get a
/// dedicated region in the receive arena. Parent-embedded buffers
/// (`parent != 0`) carry their own payload bytes too; `transact` copies them
/// into the parent's arena region at `parent_offset` and points the receiver's
/// descriptor there (Linux `binder_fixup_parent`).
pub struct SgBuffer {
    /// Descriptor offset into the transaction `data` buffer.
    pub offset: u64,
    /// Whether this buffer is embedded in a parent (`BINDER_BUFFER_FLAG_HAS_PARENT`).
    pub embedded: bool,
    /// Parent descriptor offset within `data` (valid when `embedded`).
    pub parent: u64,
    /// Offset within the parent buffer's payload.
    pub parent_offset: u64,
    /// Payload bytes (top-level: own region; embedded: copied into parent region).
    pub data: Vec<u8>,
}

/// A transaction read from the sender, before translation.
pub struct Outgoing {
    /// Whether this is a reply.
    pub reply: bool,
    /// Target handle (call) or ignored (reply).
    pub target: u64,
    /// Transaction code.
    pub code: u32,
    /// Transaction flags.
    pub flags: u32,
    /// Payload bytes.
    pub data: Vec<u8>,
    /// Object offsets into `data`.
    pub offsets: Vec<u64>,
    /// Scatter-gather buffers (`BC_TRANSACTION_SG`/`BC_REPLY_SG`); empty for
    /// flat transactions.
    pub sg: Vec<SgBuffer>,
    /// More than any receive area holds.
    pub too_big: bool,
}

fn align8(v: u64) -> u64 {
    (v + 7) & !7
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

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// The unlabeled security context handed to a context manager's callers.
pub const SECCTX_UNLABELED: &[u8] = b"u:r:kernel:s0\0";

/// The NUL-terminated security context a transaction carries for its sender.
///
/// With the SELinux personality enabled this is the sender's current context;
/// otherwise (or when the sender has no label yet) it is the unlabeled context.
pub fn sender_secctx(pid: u32) -> Vec<u8> {
    #[cfg(feature = "aosp-selinux")]
    {
        if let Some(mut bytes) = kselinux::context_bytes(kselinux::process_current(pid)) {
            if bytes.last() != Some(&0) {
                bytes.push(0);
            }
            return bytes;
        }
    }
    #[cfg(not(feature = "aosp-selinux"))]
    let _ = pid;
    SECCTX_UNLABELED.to_vec()
}

impl World {
    /// Creates an empty binder world. Const so it can initialize a static lock.
    pub const fn new() -> Self {
        Self {
            procs: BTreeMap::new(),
            nodes: BTreeMap::new(),
            txns: BTreeMap::new(),
            next: 0,
            mgr: [None; 3],
        }
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Registers a new process instance for an open of device context `ctx`.
    pub fn open_proc(&mut self, ctx: usize, pid: u32, euid: u32, default_nice: i32) -> ProcId {
        let id = self.id();
        self.procs
            .insert(id, BProc::new(ctx, pid, euid, default_nice));
        id
    }

    /// Records the mmap'd receive area; fails if one is already set.
    pub fn set_area(&mut self, proc: ProcId, start: u64, size: u64) -> bool {
        let Some(p) = self.procs.get_mut(&proc) else {
            return false;
        };
        if p.area.is_some() {
            return false;
        }
        p.area = Some((start, size));
        true
    }

    /// Registers the calling process as context manager of its device context.
    ///
    /// The context manager's node starts referenced: its owner is never sent
    /// `BR_INCREFS`/`BR_ACQUIRE` (pointer 0 has no RefBase behind it). Returns
    /// false if a live context manager already exists (`EBUSY`).
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn set_context_manager(&mut self, me: ProcId, flags: u32) -> bool {
        let Some(ctx) = self.procs.get(&me).map(|p| p.ctx) else {
            return false;
        };
        if self.mgr[ctx].is_some_and(|n| self.nodes.get(&n).is_some_and(|n| !n.dead)) {
            return false;
        }
        let n = self.node_for(me, 0, 0, flags);
        let node = self.nodes.get_mut(&n).unwrap();
        node.has_strong = true;
        node.has_weak = true;
        node.local_strong = 1;
        node.local_weak = 1;
        self.mgr[ctx] = Some(n);
        true
    }

    /// The node counts behind a handle, for `BINDER_GET_NODE_INFO_FOR_REF`.
    pub fn node_info_for_ref(&self, me: ProcId, handle: u32) -> Option<(u32, u32)> {
        let r = self.procs.get(&me)?.refs.get(&handle)?;
        let n = self.nodes.get(&r.node)?;
        Some((n.local_strong + n.refs_strong, n.local_weak))
    }

    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    fn thread(&mut self, p: ProcId, tid: Tid) -> &mut BThread {
        self.procs
            .get_mut(&p)
            .unwrap()
            .threads
            .entry(tid)
            .or_default()
    }

    /// Wakes thread `tid` of `proc` if parked, and bumps poll if watched.
    pub fn wake_thread(&mut self, host: &mut dyn Host, id: ProcId, tid: Tid) {
        let Some(p) = self.procs.get_mut(&id) else {
            return;
        };
        if let Some(th) = p.threads.get_mut(&tid) {
            if th.parked {
                th.parked = false;
                p.idle.retain(|&x| x != tid);
                host.wake_thread(id, tid);
            } else if th.process_todo {
                // Lost-wakeup guard (G45): immediate work (e.g. a sync reply) was
                // delivered while the thread is transitioning into its park — the
                // parked flag is not yet set, or was cleared by a prior wake before
                // the listener registered. Notify unconditionally; the killable-wait
                // predicate recheck makes a spurious notify harmless, and this closes
                // the window where a reply wake lands before the reader sleeps.
                host.wake_thread(id, tid);
            }
        }
        if p.polled {
            host.poll_bump(id);
        }
    }

    /// Wakes one idle looper of `proc` to take process work, last to sleep first.
    pub fn wake_proc(&mut self, host: &mut dyn Host, id: ProcId) {
        let Some(p) = self.procs.get_mut(&id) else {
            return;
        };
        let single = p.threads.len() <= 1;
        let mut want = usize::from(!p.todo.is_empty());
        // Scan from the last to sleep; record indices to drop, then rebuild once.
        // Removing inside the scan would shift the Vec on every step (CG-009).
        let mut removed: Vec<usize> = Vec::new();
        let mut i = p.idle.len();
        while want > 0 && i > 0 {
            i -= 1;
            let tid = p.idle[i];
            let Some(th) = p.threads.get_mut(&tid).filter(|th| th.parked) else {
                removed.push(i);
                continue;
            };
            if !(th.is_idle() && (th.looper != 0 || single)) {
                continue;
            }
            removed.push(i);
            th.parked = false;
            host.wake_thread(id, tid);
            want -= 1;
        }
        if !removed.is_empty() {
            removed.sort_unstable();
            let mut drop_at = removed.into_iter().peekable();
            let mut cursor = 0usize;
            p.idle.retain(|_| {
                let keep = drop_at.peek() != Some(&cursor);
                if !keep {
                    drop_at.next();
                }
                cursor += 1;
                keep
            });
        }
        // Lost-wakeup guard (G35): a looper may be transitioning into its park
        // (parked flag already cleared by a prior wake, but not yet waiting on
        // the waitq). If process work is still pending after the scan, notify
        // every idle looper's waitq unconditionally; the killable-wait predicate
        // recheck makes a spurious notify harmless, and this closes the race
        // where a notify lands before the listener registers and the parked
        // flag no longer reflects the actual wait.
        if want > 0 {
            let tids: Vec<Tid> = p
                .threads
                .iter()
                .filter(|(_, th)| th.is_idle() && (th.looper != 0 || single))
                .map(|(t, _)| *t)
                .collect();
            for tid in tids {
                host.wake_thread(id, tid);
            }
        }
        // G53: process work is pending but no idle looper can take it (every
        // looper is busy handling an incoming transaction, and a non-looper
        // main thread is ineligible). A busy parked looper never re-enters
        // `read_pass` on its own, so `BR_SPAWN_LOOPER` would never be emitted
        // and the process todo would starve — the apexd / surfaceflinger
        // service-init deadlock where the sole looper holds an incoming call
        // and waits for a process-targeted callback that needs a fresh looper.
        // Wake one busy parked looper so its `read_pass` emits `BR_SPAWN_LOOPER`
        // (`requested == 0`, `started < max_threads`); userspace then starts a
        // new looper to drain the process todo. The busy looper's `read_pass`
        // does not take the process work itself (it is not idle), so its
        // in-flight incoming transaction is undisturbed.
        if want > 0 && p.requested == 0 && p.started < p.max_threads {
            let busy_looper = p
                .threads
                .iter()
                .find(|(_, th)| th.parked && th.looper != 0 && !th.is_idle())
                .map(|(&t, _)| t);
            if let Some(tid) = busy_looper {
                host.wake_thread(id, tid);
            }
        }
        if p.polled {
            host.poll_bump(id);
        }
    }

    /// Wakes every thread of `id` with its own work, and one for process work.
    pub fn wake_all(&mut self, host: &mut dyn Host, id: ProcId) {
        let Some(p) = self.procs.get(&id) else { return };
        let tids: Vec<Tid> = p
            .threads
            .iter()
            .filter(|(_, th)| th.parked && th.process_todo)
            .map(|(&tid, _)| tid)
            .collect();
        for tid in tids {
            self.wake_thread(host, id, tid);
        }
        self.wake_proc(host, id);
    }

    /// The node for `ptr` in process `p`, created on first use.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn node_for(&mut self, p: ProcId, ptr: u64, cookie: u64, flags: u32) -> NodeId {
        if let Some(&n) = self.procs[&p].nodes.get(&ptr) {
            return n;
        }
        let n = self.id();
        self.nodes.insert(
            n,
            Node {
                owner: p,
                ptr,
                cookie,
                flags,
                refs_strong: 0,
                refs: 0,
                local_strong: 0,
                local_weak: 0,
                has_strong: false,
                has_weak: false,
                queued: false,
                async_busy: false,
                async_todo: VecDeque::new(),
                deaths: Vec::new(),
                dead: false,
            },
        );
        self.procs.get_mut(&p).unwrap().nodes.insert(ptr, n);
        n
    }

    /// Process `p`'s handle for `node`, created on first use with no counts.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn ref_for(&mut self, p: ProcId, node: NodeId) -> u32 {
        let proc = self.procs.get_mut(&p).unwrap();
        if let Some(&h) = proc.node_refs.get(&node) {
            return h;
        }
        let is_mgr = self.mgr[proc.ctx] == Some(node);
        let h = if is_mgr {
            0
        } else {
            proc.refs.keys().next_back().map_or(1, |&k| (k + 1).max(1))
        };
        proc.refs.insert(
            h,
            Ref {
                node,
                strong: 0,
                weak: 0,
            },
        );
        proc.node_refs.insert(node, h);
        self.nodes.get_mut(&node).unwrap().refs += 1;
        h
    }

    /// A counted handle for `node` in process `p`, if it can have one.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn handle_for(
        &mut self,
        host: &mut dyn Host,
        p: ProcId,
        node: NodeId,
        strong: bool,
        by: Option<(ProcId, Tid)>,
    ) -> Option<u32> {
        let h = self.ref_for(p, node);
        if self.inc_ref(host, p, h, strong, by) {
            return Some(h);
        }
        let proc = self.procs.get_mut(&p).unwrap();
        if proc
            .refs
            .get(&h)
            .is_some_and(|r| r.strong == 0 && r.weak == 0)
        {
            proc.refs.remove(&h);
            proc.node_refs.remove(&node);
            self.drop_ref(p, node);
        }
        None
    }

    /// Increments a handle's count, announcing the node to its owner if first.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn inc_ref(
        &mut self,
        host: &mut dyn Host,
        p: ProcId,
        handle: u32,
        strong: bool,
        by: Option<(ProcId, Tid)>,
    ) -> bool {
        let Some(r) = self
            .procs
            .get_mut(&p)
            .and_then(|proc| proc.refs.get_mut(&handle))
        else {
            return false;
        };
        let node = r.node;
        let first = if strong { r.strong == 0 } else { r.weak == 0 };
        if first && !self.inc_node(host, node, strong, true, by) {
            return false;
        }
        let r = self
            .procs
            .get_mut(&p)
            .unwrap()
            .refs
            .get_mut(&handle)
            .unwrap();
        if strong {
            r.strong += 1;
        } else {
            r.weak += 1;
        }
        true
    }

    /// Decrements a handle's count; the last count gives it up.
    pub fn dec_ref(&mut self, host: &mut dyn Host, p: ProcId, handle: u32, strong: bool) {
        let Some(proc) = self.procs.get_mut(&p) else {
            return;
        };
        let Some(r) = proc.refs.get_mut(&handle) else {
            return;
        };
        let node = r.node;
        let count = if strong { &mut r.strong } else { &mut r.weak };
        if *count == 0 {
            return;
        }
        *count -= 1;
        let (now, gone) = (*count, r.strong == 0 && r.weak == 0);
        if gone {
            proc.refs.remove(&handle);
            proc.node_refs.remove(&node);
        }
        if strong && now == 0 {
            self.dec_node(host, node, true, true);
        }
        if gone {
            self.drop_ref(p, node);
        }
    }

    fn drop_ref(&mut self, p: ProcId, node: NodeId) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.refs = n.refs.saturating_sub(1);
            n.deaths.retain(|&(watcher, _)| watcher != p);
        }
        // dec_node with a no-op host: dropping a reference only queues owner work,
        // which wake_proc below delivers; use a dummy that records nothing.
        self.dec_node(&mut NullHost, node, false, true);
    }

    /// binder_inc_node. False if a strong reference may not be had.
    pub fn inc_node(
        &mut self,
        host: &mut dyn Host,
        node: NodeId,
        strong: bool,
        internal: bool,
        by: Option<(ProcId, Tid)>,
    ) -> bool {
        let owner_ctx = self
            .nodes
            .get(&node)
            .and_then(|n| self.procs.get(&n.owner))
            .map(|p| p.ctx);
        let is_mgr = owner_ctx.is_some_and(|ctx| self.mgr[ctx] == Some(node));
        let Some(n) = self.nodes.get_mut(&node) else {
            return false;
        };
        if strong {
            if internal {
                if by.is_none() && n.refs_strong == 0 && !(is_mgr && n.has_strong) {
                    return false;
                }
                n.refs_strong += 1;
            } else {
                n.local_strong += 1;
            }
        } else if !internal {
            n.local_weak += 1;
        }
        let unannounced = if strong { !n.has_strong } else { !n.has_weak };
        if !unannounced || n.dead {
            return true;
        }
        let owner = n.owner;
        match by {
            Some((bp, tid)) if bp == owner => {
                n.queued = true;
                self.thread(owner, tid).defer(Work::Node(node));
                let _ = host;
                true
            }
            _ if n.queued || strong => true,
            _ => false,
        }
    }

    /// binder_dec_node: when nothing of a kind is left, the owner hears of it.
    pub fn dec_node(&mut self, host: &mut dyn Host, node: NodeId, strong: bool, internal: bool) {
        let Some(n) = self.nodes.get_mut(&node) else {
            return;
        };
        if strong {
            if internal {
                n.refs_strong = n.refs_strong.saturating_sub(1);
            } else {
                n.local_strong = n.local_strong.saturating_sub(1);
            }
            if n.local_strong > 0 || n.refs_strong > 0 {
                return;
            }
        } else {
            if !internal {
                n.local_weak = n.local_weak.saturating_sub(1);
            }
            if n.local_weak > 0 || n.refs > 0 {
                return;
            }
        }
        if !n.dead && (n.has_strong || n.has_weak) {
            self.queue_node(host, node);
        } else if n.refs == 0 && n.local_strong == 0 && n.local_weak == 0 {
            self.remove_node(node);
        }
    }

    fn queue_node(&mut self, host: &mut dyn Host, node: NodeId) {
        let Some(n) = self.nodes.get_mut(&node) else {
            return;
        };
        if n.queued {
            return;
        }
        n.queued = true;
        let owner = n.owner;
        if let Some(p) = self.procs.get_mut(&owner) {
            p.todo.push_back(Work::Node(node));
        }
        self.wake_proc(host, owner);
    }

    fn remove_node(&mut self, node: NodeId) {
        let Some(n) = self.nodes.remove(&node) else {
            return;
        };
        if let Some(p) = self.procs.get_mut(&n.owner)
            && p.nodes.get(&n.ptr) == Some(&node)
        {
            p.nodes.remove(&n.ptr);
        }
    }

    fn release_held(&mut self, host: &mut dyn Host, p: ProcId, held: Vec<Held>) {
        for h in held {
            match h {
                Held::Ref { handle, strong } => self.dec_ref(host, p, handle, strong),
                Held::Node { node, strong } => self.dec_node(host, node, strong, false),
            }
        }
    }

    /// Carves space for `size` bytes out of `p`'s receive area.
    pub fn alloc(&mut self, p: ProcId, size: u64) -> Option<u64> {
        let proc = self.procs.get_mut(&p)?;
        let (start, total) = proc.area?;
        let size = align8(size.max(8));
        let mut cursor = 0;
        for (&off, a) in &proc.allocs {
            if off - cursor >= size {
                break;
            }
            cursor = off + a.size;
        }
        if cursor + size > total {
            return None;
        }
        proc.allocs.insert(
            cursor,
            Alloc {
                size,
                async_node: None,
                target: None,
                held: Vec::new(),
                fda_fds: Vec::new(),
            },
        );
        Some(start + cursor)
    }

    fn free(&mut self, p: ProcId, addr: u64) -> Option<Alloc> {
        let proc = self.procs.get_mut(&p)?;
        let (start, _) = proc.area?;
        proc.allocs.remove(&addr.checked_sub(start)?)
    }

    /// A transaction from `me` could not go through.
    fn transaction_failed(
        &mut self,
        host: &mut dyn Host,
        me: ProcId,
        tid: Tid,
        answering: Option<TxnId>,
        to: ProcId,
        to_thread: Option<Tid>,
    ) {
        match (answering, to_thread) {
            (Some(call), Some(caller)) => {
                self.thread(me, tid).push(Work::Complete);
                let th = self.thread(to, caller);
                th.stack.retain(|&x| x != call);
                th.push(Work::FailedReply);
                self.wake_thread(host, to, caller);
            }
            _ => {
                self.thread(me, tid).push(Work::FailedReply);
            }
        }
    }

    /// `call` will never be answered; tell its caller, or walk up the chain.
    fn send_dead_reply(&mut self, host: &mut dyn Host, mut call: TxnId) {
        while let Some(txn) = self.txns.remove(&call) {
            if let Some((p, tid)) = txn.from
                && let Some(th) = self.procs.get_mut(&p).and_then(|x| x.threads.get_mut(&tid))
            {
                th.stack.retain(|&x| x != call);
                th.push(Work::DeadReply);
                self.wake_thread(host, p, tid);
                return;
            }
            let Some(next) = txn.from_parent else { return };
            call = next;
        }
    }

    /// Releases a thread that has left its process.
    fn release_thread(&mut self, host: &mut dyn Host, id: ProcId, tid: Tid, th: BThread) {
        let me = Some((id, tid));
        let top = th
            .stack
            .last()
            .copied()
            .filter(|c| self.txns.get(c).is_some_and(|x| x.from != me));
        for c in &th.stack {
            if let Some(x) = self.txns.get_mut(c)
                && x.from == me
            {
                x.from = None;
                x.sender_pid = 0;
            }
        }
        if let Some(call) = top {
            self.send_dead_reply(host, call);
        }
        self.release_work(host, th.todo);
    }

    fn release_work(&mut self, host: &mut dyn Host, todo: VecDeque<Work>) {
        for w in todo {
            match w {
                Work::Txn(c) => {
                    if self.txns.get(&c).is_some_and(|x| x.flags & TF_ONE_WAY == 0) {
                        self.send_dead_reply(host, c);
                    } else {
                        self.txns.remove(&c);
                    }
                }
                Work::Reply(r) => {
                    self.txns.remove(&r);
                }
                _ => {}
            }
        }
    }

    /// A process (its binder fd) went away: fail what waits on it, tell death
    /// watchers, forget its threads and work.
    pub fn release(&mut self, host: &mut dyn Host, id: ProcId) {
        let Some(mut p) = self.procs.remove(&id) else {
            return;
        };
        p.dead = true;
        let owned: Vec<NodeId> = p.nodes.values().copied().collect();
        for n in owned {
            let Some(node) = self.nodes.get_mut(&n) else {
                continue;
            };
            node.dead = true;
            let unreferenced = node.refs == 0;
            for (watcher, cookie) in core::mem::take(&mut node.deaths) {
                if let Some(w) = self.procs.get_mut(&watcher) {
                    w.deaths_pending.insert(cookie, false);
                    w.todo.push_back(Work::DeadBinder(cookie));
                    self.wake_proc(host, watcher);
                }
            }
            if self.mgr[p.ctx] == Some(n) {
                self.mgr[p.ctx] = None;
            }
            if unreferenced {
                self.remove_node(n);
            }
        }
        for r in p.refs.values() {
            if r.strong > 0 {
                self.dec_node(host, r.node, true, true);
            }
            self.drop_ref(id, r.node);
        }
        for (tid, th) in core::mem::take(&mut p.threads) {
            self.release_thread(host, id, tid, th);
        }
        self.release_work(host, core::mem::take(&mut p.todo));
    }

    /// Marks a process dead and wakes its parked threads (fd close / flush).
    pub fn flush(&mut self, host: &mut dyn Host, id: ProcId) {
        let Some(p) = self.procs.get_mut(&id) else {
            return;
        };
        p.idle.clear();
        let tids: Vec<Tid> = p.threads.keys().copied().collect();
        for tid in tids {
            if let Some(th) = p.threads.get_mut(&tid) {
                th.need_return = true;
                if th.parked {
                    th.parked = false;
                    host.wake_thread(id, tid);
                }
            }
        }
    }
}

/// A [`Host`] that performs no effects, for internal count-only transitions.
struct NullHost;

impl Host for NullHost {
    fn write_receive(&mut self, _: ProcId, _: u64, _: &[u8]) -> bool {
        false
    }

    fn lookup_fd(&mut self, _: ProcId, _: u32) -> Option<FileToken> {
        None
    }

    fn install_fd(&mut self, _: ProcId, _: FileToken) -> Option<u32> {
        None
    }

    fn close_fd(&mut self, _: ProcId, _: u32) {}

    fn is_alive(&self, _: ProcId) -> bool {
        false
    }

    fn wake_thread(&mut self, _: ProcId, _: Tid) {}

    fn wake_proc(&mut self, _: ProcId) {}

    fn poll_bump(&mut self, _: ProcId) {}

    fn nice(&self, _: ProcId, _: Tid) -> i32 {
        0
    }

    fn set_nice(&mut self, _: ProcId, _: Tid, _: i32) {}
}

/// Result of consuming one BC command.
pub enum CommandOutcome {
    /// Command handled.
    Ok,
    /// Command failed with this errno-style code (mapped by the device layer).
    Failed,
}

impl World {
    /// Routes one outgoing transaction (call or reply) to its receiver.
    ///
    /// `me`/`tid` identify the sender. Scatter-gather objects are not translated
    /// in this spike: their presence fails the transaction gracefully.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "CG-024-lint-exceptions: cohesive Binder state-machine pass; splitting would \
                  obscure the protocol order"
    )]
    pub fn transact(&mut self, host: &mut dyn Host, me: ProcId, tid: Tid, mut out: Outgoing) {
        let ctx = self.procs[&me].ctx;

        // Where is it going?
        let mut answering: Option<TxnId> = None;
        let (to, to_thread, node) = if out.reply {
            let Some(&txn) = self.thread(me, tid).stack.last() else {
                self.thread(me, tid).push(Work::FailedReply);
                return;
            };
            if self
                .txns
                .get(&txn)
                .is_some_and(|x| x.from == Some((me, tid)))
            {
                self.thread(me, tid).push(Work::FailedReply);
                return;
            }
            self.thread(me, tid).stack.pop();
            answering = Some(txn);
            if deliver_trace() {
                let p = self.procs.get(&me).map_or(0, |p| p.pid);
                log::warn!(
                    "[binderdeliver] TARGET_REPLY txn={} pid={} tid={} (BC_REPLY received, \
                     forwarding to caller)",
                    txn,
                    p,
                    tid,
                );
            }
            if let Some(x) = self.txns.get(&txn) {
                host.set_nice(me, tid, x.saved_nice);
            }
            match self
                .txns
                .get(&txn)
                .and_then(|x| x.from)
                .filter(|(fp, _)| self.procs.contains_key(fp))
            {
                Some((fp, ft)) => {
                    if self.procs[&fp]
                        .threads
                        .get(&ft)
                        .and_then(|th| th.stack.last())
                        != Some(&txn)
                    {
                        self.thread(me, tid).push(Work::FailedReply);
                        return;
                    }
                    self.txns.remove(&txn);
                    (fp, Some(ft), None)
                }
                None => {
                    self.thread(me, tid).push(Work::Complete);
                    self.send_dead_reply(host, txn);
                    return;
                }
            }
        } else {
            let handle = out.target as u32;
            let node = if handle == 0 {
                self.mgr[ctx]
            } else {
                self.procs[&me]
                    .refs
                    .get(&handle)
                    .filter(|r| r.strong > 0)
                    .map(|r| r.node)
            };
            let Some(node) = node.filter(|n| {
                self.nodes
                    .get(n)
                    .is_some_and(|n| !n.dead && self.procs.contains_key(&n.owner))
            }) else {
                self.thread(me, tid).push(Work::DeadReply);
                return;
            };
            let owner = self.nodes[&node].owner;
            let mut back = None;
            if out.flags & TF_ONE_WAY == 0 {
                let top = self.thread(me, tid).stack.last().copied();
                if owner == me
                    || top
                        .and_then(|x| self.txns.get(&x))
                        .is_some_and(|x| x.from == Some((me, tid)))
                {
                    self.thread(me, tid).push(Work::FailedReply);
                    return;
                }
                let mut at = top;
                while let Some(x) = at.and_then(|c| self.txns.get(&c)) {
                    if let Some((fp, ft)) = x.from
                        && fp == owner
                    {
                        back = Some(ft);
                        break;
                    }
                    at = x.from_parent;
                }
            }
            (owner, back, Some(node))
        };

        // Room in the receiver's buffer.
        let want_secctx =
            node.is_some_and(|n| self.nodes[&n].flags & FLAT_BINDER_FLAG_TXN_SECURITY_CTX != 0);
        let secctx_bytes = if want_secctx {
            sender_secctx(self.procs[&me].pid)
        } else {
            Vec::new()
        };
        let data_len = align8(out.data.len() as u64);
        let offs_len = align8(out.offsets.len() as u64 * 8);
        // Scatter-gather: EVERY buffer (top-level and parent-embedded) gets its
        // own 8-byte-aligned arena region holding its payload bytes (Linux
        // `binder_alloc` SG layout). A parent-embedded child additionally has its
        // arena address written into the parent's region at `parent_offset`
        // (Linux `binder_fixup_parent` writes a *pointer*, not the child bytes).
        let sg_size: u64 = out.sg.iter().map(|s| align8(s.data.len() as u64)).sum();
        let total = data_len
            + offs_len
            + sg_size
            + if want_secctx {
                align8(secctx_bytes.len() as u64)
            } else {
                0
            };
        let buffer = if out.too_big {
            None
        } else {
            self.alloc(to, total)
        };
        let Some(buffer) = buffer else {
            self.transaction_failed(host, me, tid, answering, to, to_thread);
            return;
        };

        // Translate objects for the receiver.
        let offsets = out.offsets.clone();
        let mut failed = false;
        let mut held: Vec<Held> = Vec::new();
        let mut fd_work: Vec<(usize, FileToken)> = Vec::new();
        // TYPE_FDA: (parent SG-buffer offset, byte offset of the fd within that
        // buffer's payload, sender file token). The translated receiver fd is
        // written back into the parent's arena region after the payload copy.
        let mut fda_work: Vec<(u64, u64, FileToken)> = Vec::new();
        let mut floor = 0usize;
        for &o in &offsets {
            let o = o as usize;
            if o.saturating_add(8) > out.data.len() || o < floor || !o.is_multiple_of(4) {
                failed = true;
                break;
            }
            let ty = u32_at(&out.data, o);
            floor = o + 24;
            match ty {
                TYPE_BINDER | TYPE_WEAK_BINDER if o + 24 <= out.data.len() => {
                    let flags = u32_at(&out.data, o + 4);
                    let ptr = u64_at(&out.data, o + 8);
                    let cookie = u64_at(&out.data, o + 16);
                    let n = self.node_for(me, ptr, cookie, flags);
                    let Some(h) = self.handle_for(host, to, n, ty == TYPE_BINDER, Some((me, tid)))
                    else {
                        failed = true;
                        break;
                    };
                    held.push(Held::Ref {
                        handle: h,
                        strong: ty == TYPE_BINDER,
                    });
                    let new_ty = if ty == TYPE_BINDER {
                        TYPE_HANDLE
                    } else {
                        TYPE_WEAK_HANDLE
                    };
                    out.data[o..o + 4].copy_from_slice(&new_ty.to_le_bytes());
                    out.data[o + 8..o + 16].copy_from_slice(&(h as u64).to_le_bytes());
                    out.data[o + 16..o + 24].fill(0);
                }
                TYPE_HANDLE | TYPE_WEAK_HANDLE if o + 24 <= out.data.len() => {
                    let handle = u32_at(&out.data, o + 8);
                    let n = if handle == 0 {
                        self.mgr[ctx]
                    } else {
                        self.procs[&me]
                            .refs
                            .get(&handle)
                            .filter(|r| ty == TYPE_WEAK_HANDLE || r.strong > 0)
                            .map(|r| r.node)
                    };
                    let Some(n) = n else {
                        failed = true;
                        break;
                    };
                    let (owner, ptr, cookie) = {
                        let node = &self.nodes[&n];
                        (node.owner, node.ptr, node.cookie)
                    };
                    if owner == to {
                        let new_ty = if ty == TYPE_HANDLE {
                            TYPE_BINDER
                        } else {
                            TYPE_WEAK_BINDER
                        };
                        out.data[o..o + 4].copy_from_slice(&new_ty.to_le_bytes());
                        out.data[o + 8..o + 16].copy_from_slice(&ptr.to_le_bytes());
                        out.data[o + 16..o + 24].copy_from_slice(&cookie.to_le_bytes());
                        self.inc_node(host, n, ty == TYPE_HANDLE, false, None);
                        held.push(Held::Node {
                            node: n,
                            strong: ty == TYPE_HANDLE,
                        });
                    } else {
                        let Some(h) = self.handle_for(host, to, n, ty == TYPE_HANDLE, None) else {
                            failed = true;
                            break;
                        };
                        out.data[o + 8..o + 16].copy_from_slice(&(h as u64).to_le_bytes());
                        held.push(Held::Ref {
                            handle: h,
                            strong: ty == TYPE_HANDLE,
                        });
                    }
                }
                TYPE_FD if o + 24 <= out.data.len() => {
                    let fd = u32_at(&out.data, o + 8);
                    match host.lookup_fd(me, fd) {
                        Some(f) => fd_work.push((o + 8, f)),
                        None => {
                            failed = true;
                            break;
                        }
                    }
                }
                TYPE_PTR
                    if o + 40 <= out.data.len() && out.sg.iter().any(|s| s.offset == o as u64) =>
                {
                    // Scatter-gather buffer descriptor (40B): top-level payloads
                    // are copied into the arena separately; parent-embedded
                    // buffers point into the parent's region. The `buffer`
                    // pointer is patched below; the descriptor stays in `data`.
                    floor = o + 40;
                }
                TYPE_FDA if o + 32 <= out.data.len() => {
                    // binder_fd_array_object: { type, pad, num_fds, parent,
                    // parent_offset }. The `num_fds` descriptors live in the
                    // parent SG buffer's payload at `parent_offset`; each is
                    // translated sender->receiver and written back there.
                    let num_fds = u64_at(&out.data, o + 8);
                    let parent_index = u64_at(&out.data, o + 16);
                    let parent_offset = u64_at(&out.data, o + 24);
                    // `parent` is an INDEX into the offsets array (Linux
                    // binder_validate_ptr), resolving to the parent SG buffer's
                    // byte offset in `data`.
                    let Some(&parent) = offsets.get(parent_index as usize) else {
                        failed = true;
                        break;
                    };
                    let Some(parent_buf) = out.sg.iter().find(|s| s.offset == parent) else {
                        failed = true;
                        break;
                    };
                    let Some(end) = parent_offset
                        .checked_add(num_fds.saturating_mul(4))
                        .filter(|&e| e <= parent_buf.data.len() as u64)
                    else {
                        failed = true;
                        break;
                    };
                    let _ = end;
                    for i in 0..num_fds {
                        let at = parent_offset + i * 4;
                        let fd = u32_at(&parent_buf.data, at as usize);
                        match host.lookup_fd(me, fd) {
                            Some(f) => fda_work.push((parent, at, f)),
                            None => {
                                failed = true;
                                break;
                            }
                        }
                    }
                    if failed {
                        break;
                    }
                    floor = o + 32;
                }
                _ => {
                    // TYPE_PTR without an SG buffer / unknown: deferred.
                    failed = true;
                    break;
                }
            }
        }

        if failed || !host.is_alive(to) {
            self.free(to, buffer);
            self.release_held(host, to, held);
            self.transaction_failed(host, me, tid, answering, to, to_thread);
            return;
        }

        // Install descriptors in the receiver's table; roll back on failure.
        let mut installed: Vec<u32> = Vec::new();
        for (at, f) in fd_work {
            match host.install_fd(to, f) {
                Some(fd) => {
                    out.data[at..at + 4].copy_from_slice(&fd.to_le_bytes());
                    installed.push(fd);
                }
                None => {
                    failed = true;
                    break;
                }
            }
        }

        // Install TYPE_FDA descriptors into the receiver's table; the new fd
        // numbers are patched into the parent SG buffer's arena region below.
        let mut fda_patch: Vec<(u64, u64, u32)> = Vec::new();
        for (parent, at, f) in fda_work {
            match host.install_fd(to, f) {
                Some(fd) => {
                    fda_patch.push((parent, at, fd));
                    installed.push(fd);
                }
                None => {
                    failed = true;
                    break;
                }
            }
        }

        // Copy the payload into the receiver's arena.
        let offs_bytes: Vec<u8> = out.offsets.iter().flat_map(|o| o.to_le_bytes()).collect();
        // Give every SG buffer (top-level and parent-embedded) its own arena
        // region after the offsets, and patch each descriptor's `buffer` pointer
        // to that region. A parent-embedded child then has its arena address
        // written into the parent's region at `parent_offset` (Linux
        // `binder_fixup_parent` embeds a *pointer* to the child, not its bytes).
        let mut sg_cursor = buffer + data_len + offs_len;
        let mut sg_addrs: BTreeMap<u64, u64> = BTreeMap::new();
        for s in &out.sg {
            sg_addrs.insert(s.offset, sg_cursor);
            sg_cursor += align8(s.data.len() as u64);
        }
        for s in &out.sg {
            let addr = sg_addrs.get(&s.offset).copied().unwrap_or(0);
            let o = s.offset as usize;
            out.data[o + 8..o + 16].copy_from_slice(&addr.to_le_bytes());
        }
        let secctx = if want_secctx { sg_cursor } else { 0 };
        let mut copied = host.write_receive(to, buffer, &out.data);
        if copied {
            copied = host.write_receive(to, buffer + data_len, &offs_bytes);
        }
        for s in &out.sg {
            if !copied {
                break;
            }
            if let Some(at) = sg_addrs.get(&s.offset) {
                copied = host.write_receive(to, *at, &s.data);
            }
        }
        // Embed each child's arena address into its parent's region.
        for s in &out.sg {
            if !copied {
                break;
            }
            if s.embedded
                && let (Some(child), Some(parent)) =
                    (sg_addrs.get(&s.offset), sg_addrs.get(&s.parent))
            {
                copied = host.write_receive(to, parent + s.parent_offset, &child.to_le_bytes());
            }
        }
        // Patch translated TYPE_FDA receiver fds into the parent's arena region.
        for (parent, at, fd) in &fda_patch {
            if !copied {
                break;
            }
            if let Some(base) = sg_addrs.get(parent) {
                copied = host.write_receive(to, base + at, &fd.to_le_bytes());
            }
        }
        if copied && want_secctx {
            copied = host.write_receive(to, secctx, &secctx_bytes);
        }
        if !copied || failed {
            for fd in installed {
                host.close_fd(to, fd);
            }
            self.free(to, buffer);
            self.release_held(host, to, held);
            self.transaction_failed(host, me, tid, answering, to, to_thread);
            return;
        }

        if let Some(n) = node {
            self.inc_node(host, n, true, false, None);
        }
        if let Some(p) = self.procs.get_mut(&to)
            && let Some(area) = p.area
            && let Some(a) = p.allocs.get_mut(&(buffer - area.0))
        {
            a.held = held;
            a.target = node;
            a.fda_fds = fda_patch.iter().map(|(_, _, fd)| *fd).collect();
        }

        let txn = self.id();
        let oneway = out.flags & TF_ONE_WAY != 0 && !out.reply;
        let from_parent = if out.reply || oneway {
            None
        } else {
            self.thread(me, tid).stack.last().copied()
        };
        let caller_nice = host.nice(me, tid);
        self.txns.insert(
            txn,
            Txn {
                from: (!out.reply && !oneway).then_some((me, tid)),
                from_parent,
                caller_nice,
                saved_nice: 0,
                node,
                code: out.code,
                flags: out.flags,
                sender_pid: if out.reply || oneway {
                    0
                } else {
                    self.procs[&me].pid
                },
                sender_euid: self.procs[&me].euid,
                buffer,
                data_size: out.data.len() as u64,
                offsets_size: out.offsets.len() as u64 * 8,
                secctx,
                reply: out.reply,
            },
        );

        let th = self.thread(me, tid);
        if out.reply || oneway {
            th.push(Work::Complete);
        } else {
            th.defer(Work::Complete);
        }
        if out.reply {
            let caller = self.thread(to, to_thread.unwrap());
            caller.stack.retain(|&x| Some(x) != answering);
            caller.push(Work::Reply(txn));
            self.wake_thread(host, to, to_thread.unwrap());
            if deliver_trace() {
                let cp = self.procs.get(&to).map_or(0, |p| p.pid);
                log::warn!(
                    "[binderdeliver] REPLY_DELIVER txn={} caller_pid={} caller_tid={} ptodo={} \
                     (Reply pushed + wake_thread)",
                    txn,
                    cp,
                    to_thread.unwrap(),
                    self.thread(to, to_thread.unwrap()).process_todo,
                );
            }
        } else if oneway {
            if let Some(p) = self.procs.get_mut(&to)
                && let Some(area) = p.area
                && let Some(a) = p.allocs.get_mut(&(buffer - area.0))
            {
                a.async_node = node;
            }
            let n = self.nodes.get_mut(&node.unwrap()).unwrap();
            if n.async_busy {
                n.async_todo.push_back(txn);
            } else {
                n.async_busy = true;
                self.procs
                    .get_mut(&to)
                    .unwrap()
                    .todo
                    .push_back(Work::Txn(txn));
                self.wake_proc(host, to);
            }
        } else {
            self.thread(me, tid).stack.push(txn);
            match to_thread {
                Some(th) => {
                    self.thread(to, th).push(Work::Txn(txn));
                    self.wake_thread(host, to, th);
                }
                None => {
                    self.procs
                        .get_mut(&to)
                        .unwrap()
                        .todo
                        .push_back(Work::Txn(txn));
                    self.wake_proc(host, to);
                }
            }
        }
    }

    /// Consumes one BC command. `a` is the command argument bytes; `out` carries
    /// the parsed transaction for `BC_TRANSACTION`/`BC_REPLY` and is None otherwise.
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "CG-024-lint-exceptions: cohesive Binder state-machine pass; splitting would \
                  obscure the protocol order"
    )]
    #[expect(
        clippy::excessive_nesting,
        reason = "CG-024-lint-exceptions: transaction routing mirrors the nested Binder \
                  object/proc/thread structure"
    )]
    pub fn command(
        &mut self,
        host: &mut dyn Host,
        me: ProcId,
        tid: Tid,
        cmd: u32,
        a: &[u8],
        out: Option<Outgoing>,
    ) -> CommandOutcome {
        use crate::uapi::{
            BC_ACQUIRE, BC_ACQUIRE_DONE, BC_CLEAR_DEATH_NOTIFICATION, BC_DEAD_BINDER_DONE,
            BC_DECREFS, BC_ENTER_LOOPER, BC_EXIT_LOOPER, BC_FREE_BUFFER, BC_INCREFS,
            BC_INCREFS_DONE, BC_REGISTER_LOOPER, BC_RELEASE, BC_REPLY, BC_REPLY_SG,
            BC_REQUEST_DEATH_NOTIFICATION, BC_TRANSACTION, BC_TRANSACTION_SG,
        };
        match cmd {
            BC_TRANSACTION | BC_REPLY | BC_TRANSACTION_SG | BC_REPLY_SG => {
                let Some(out) = out else {
                    return CommandOutcome::Failed;
                };
                self.transact(host, me, tid, out);
                CommandOutcome::Ok
            }
            BC_FREE_BUFFER => {
                if a.len() < 8 {
                    return CommandOutcome::Failed;
                }
                if let Some(alloc) = self.free(me, u64_at(a, 0)) {
                    if let Some(n) = alloc.async_node.and_then(|node| self.nodes.get_mut(&node)) {
                        n.async_busy = false;
                        if let Some(next) = n.async_todo.pop_front() {
                            n.async_busy = true;
                            let owner = n.owner;
                            if let Some(p) = self.procs.get_mut(&owner) {
                                p.todo.push_back(Work::Txn(next));
                            }
                            self.wake_proc(host, owner);
                        }
                    }
                    for fd in &alloc.fda_fds {
                        host.close_fd(me, *fd);
                    }
                    self.release_held(host, me, alloc.held);
                    if let Some(target) = alloc.target {
                        self.dec_node(host, target, true, false);
                    }
                }
                CommandOutcome::Ok
            }
            BC_INCREFS | BC_ACQUIRE | BC_RELEASE | BC_DECREFS => {
                if a.len() < 4 {
                    return CommandOutcome::Failed;
                }
                let handle = u32_at(a, 0);
                let ctx = self.procs[&me].ctx;
                if handle == 0
                    && !self.procs[&me].refs.contains_key(&0)
                    && let Some(mgr) = self.mgr[ctx]
                {
                    self.ref_for(me, mgr);
                }
                match cmd {
                    BC_INCREFS => {
                        self.inc_ref(host, me, handle, false, None);
                    }
                    BC_ACQUIRE => {
                        self.inc_ref(host, me, handle, true, None);
                    }
                    BC_RELEASE => self.dec_ref(host, me, handle, true),
                    _ => self.dec_ref(host, me, handle, false),
                }
                CommandOutcome::Ok
            }
            BC_INCREFS_DONE | BC_ACQUIRE_DONE => {
                if a.len() < 8 {
                    return CommandOutcome::Failed;
                }
                let ptr = u64_at(a, 0);
                if let Some(&n) = self.procs.get(&me).and_then(|p| p.nodes.get(&ptr)) {
                    self.dec_node(host, n, cmd == BC_ACQUIRE_DONE, false);
                }
                CommandOutcome::Ok
            }
            BC_DEAD_BINDER_DONE => {
                if a.len() < 8 {
                    return CommandOutcome::Failed;
                }
                let cookie = u64_at(a, 0);
                let cleared = self
                    .procs
                    .get_mut(&me)
                    .and_then(|p| p.deaths_pending.remove(&cookie));
                if cleared == Some(true) {
                    self.thread(me, tid).push(Work::ClearDeathDone(cookie));
                    self.wake_thread(host, me, tid);
                }
                CommandOutcome::Ok
            }
            BC_REGISTER_LOOPER | BC_ENTER_LOOPER | BC_EXIT_LOOPER => {
                {
                    let th = self.thread(me, tid);
                    match cmd {
                        BC_REGISTER_LOOPER => th.looper |= LOOPER_REGISTERED,
                        BC_ENTER_LOOPER => th.looper |= LOOPER_ENTERED,
                        _ => th.looper = 0,
                    }
                }
                let p = self.procs.get_mut(&me).unwrap();
                if cmd == BC_REGISTER_LOOPER {
                    p.requested = p.requested.saturating_sub(1);
                    p.started += 1;
                }
                CommandOutcome::Ok
            }
            BC_REQUEST_DEATH_NOTIFICATION | BC_CLEAR_DEATH_NOTIFICATION => {
                if a.len() < 12 {
                    return CommandOutcome::Failed;
                }
                let (handle, cookie) = (u32_at(a, 0), u64_at(a, 4));
                let Some(node) = self
                    .procs
                    .get(&me)
                    .and_then(|p| p.refs.get(&handle))
                    .map(|r| r.node)
                else {
                    return CommandOutcome::Ok;
                };
                let n = self.nodes.get_mut(&node).unwrap();
                if cmd == BC_REQUEST_DEATH_NOTIFICATION {
                    if n.dead {
                        let p = self.procs.get_mut(&me).unwrap();
                        p.deaths_pending.insert(cookie, false);
                        p.todo.push_back(Work::DeadBinder(cookie));
                    } else {
                        n.deaths.push((me, cookie));
                    }
                } else {
                    n.deaths.retain(|&(p, c)| !(p == me && c == cookie));
                    let p = self.procs.get_mut(&me).unwrap();
                    if let Some(clear) = p.deaths_pending.get_mut(&cookie) {
                        *clear = true;
                    } else {
                        match p.threads.get_mut(&tid) {
                            Some(th) if th.looper != 0 => th.push(Work::ClearDeathDone(cookie)),
                            _ => p.todo.push_back(Work::ClearDeathDone(cookie)),
                        }
                    }
                }
                self.wake_proc(host, me);
                CommandOutcome::Ok
            }
            _ => CommandOutcome::Failed,
        }
    }

    /// Fills a read buffer with available BR work; does not block.
    ///
    /// Returns the bytes produced. The device layer blocks on a wait queue when
    /// this returns empty and the file is blocking. `at_start` emits a leading
    /// `BR_NOOP` (or `BR_SPAWN_LOOPER` in its place).
    #[expect(
        clippy::unwrap_used,
        reason = "CG-021-no-panic-on-reachable-failure: invariant-guarded id-map lookup; \
                  existence is checked before access"
    )]
    pub fn read_pass(
        &mut self,
        host: &mut dyn Host,
        me: ProcId,
        tid: Tid,
        max: usize,
        at_start: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        if at_start {
            put32(&mut out, BR_NOOP);
        }
        if !self.procs.contains_key(&me) {
            return out;
        }
        let looper = self.thread(me, tid).looper != 0;
        let idle = self.thread(me, tid).is_idle();
        if idle && looper {
            let default = self.procs[&me].default_nice;
            host.set_nice(me, tid, default);
        }
        while out.len() + 80 <= max {
            let th = self.thread(me, tid);
            // Drain immediate work, and also deferred work when this thread is an
            // idle looper: a parked single-thread HAL must emit its coalesced
            // BR_TRANSACTION_COMPLETE and then take process work, rather than
            // staying parked with deferred todo blocking it (G35).
            let mine = if th.process_todo || idle {
                th.todo.pop_front()
            } else {
                None
            };
            if th.todo.is_empty() {
                th.process_todo = false;
            }
            let single = self.procs[&me].threads.len() <= 1;
            let work = match mine {
                Some(x) => x,
                None if idle && (looper || single) => {
                    match self.procs.get_mut(&me).unwrap().todo.pop_front() {
                        Some(x) => x,
                        None => break,
                    }
                }
                None => break,
            };
            let stop = self.emit(host, me, tid, work, &mut out);
            if stop {
                break;
            }
        }
        // Ask for another looper when none is free.
        let spawn = {
            let p = self.procs.get_mut(&me).unwrap();
            !p.todo.is_empty()
                && p.requested == 0
                && p.started < p.max_threads
                && out.len() + 4 <= max
                && looper
        };
        if spawn {
            let p = self.procs.get_mut(&me).unwrap();
            p.requested += 1;
            if at_start {
                out[..4].copy_from_slice(&BR_SPAWN_LOOPER.to_le_bytes());
            } else {
                put32(&mut out, BR_SPAWN_LOOPER);
            }
        }
        if !self.procs[&me].todo.is_empty() {
            self.wake_proc(host, me);
        }
        out
    }

    /// Whether a read would block (no work for this thread or the process).
    pub fn read_would_block(&mut self, me: ProcId, tid: Tid) -> bool {
        let Some(p) = self.procs.get(&me) else {
            // The instance was released (fd close / exit): a read returns EOF
            // rather than blocking, so a parked reader must wake.
            return false;
        };
        if p.threads.get(&tid).is_some_and(|t| t.need_return) {
            return false;
        }
        let th = p.threads.get(&tid);
        let mine = th.is_some_and(|t| t.process_todo);
        let idle = th.is_none_or(|t| t.is_idle());
        let looper = th.is_some_and(|t| t.looper != 0);
        let single = p.threads.len() <= 1;
        !(mine || (idle && (looper || single) && !p.todo.is_empty()))
    }

    /// Marks a thread parked (asleep in a read) or awake.
    ///
    /// A released instance (proc removed) has no thread state left to mark;
    /// the parked reader is already being woken to return EOF.
    pub fn set_parked(&mut self, me: ProcId, tid: Tid, parked: bool) {
        let Some(p) = self.procs.get_mut(&me) else {
            return;
        };
        let th = p.threads.entry(tid).or_default();
        th.parked = parked;
        let push_idle = parked && th.is_idle();
        if push_idle {
            // Avoid duplicate idle entries: a thread already listed stays listed
            // once. Duplicates let wake_proc consume a wake on a stale entry.
            if !p.idle.contains(&tid) {
                p.idle.push(tid);
            }
        } else {
            // An awake thread (or one with pending work/stack) is not an idle
            // looper; drop any stale entry so wake_proc only sees parked threads.
            p.idle.retain(|&x| x != tid);
        }
    }

    /// Takes the fd-closed flag, returning whether a read must return empty.
    ///
    /// A released instance (proc removed) must return EOF, so this reports
    /// `true` even though no thread state remains.
    pub fn take_need_return(&mut self, me: ProcId, tid: Tid) -> bool {
        let Some(p) = self.procs.get_mut(&me) else {
            return true;
        };
        let th = p.threads.entry(tid).or_default();
        core::mem::take(&mut th.need_return)
    }

    /// G42 stall diagnostic: dump every thread waiting on an outgoing sync
    /// transaction (its stack top is a call it made, `txn.from == (me,tid)`),
    /// together with the target node owner's thread states. A caller parked with
    /// no reply pending while the target is also parked reveals a circular wait
    /// or a lost reply wakeup. Read-only; gated by `xkernel.bindertrace=1`.
    pub fn dump_pending(&self) {
        for (&pid_proc, p) in &self.procs {
            for (&tid, th) in &p.threads {
                let Some(&top) = th.stack.last() else {
                    continue;
                };
                let Some(txn) = self.txns.get(&top) else {
                    continue;
                };
                // Only outgoing sync calls (this thread is the caller awaiting a
                // reply); incoming handled transactions have from != (me,tid).
                if txn.from != Some((pid_proc, tid)) {
                    continue;
                }
                let owner_pid = txn
                    .node
                    .and_then(|n| self.nodes.get(&n))
                    .map(|n| self.procs.get(&n.owner).map_or(0, |o| o.pid))
                    .unwrap_or(0);
                log::warn!(
                    "[bindertrace] WAIT caller pid={} tid={} looper={} parked={} ptodo={} todo={} \
                     stack={} -> txn={} code={:#x} node_owner_pid={} reply={}",
                    p.pid,
                    tid,
                    th.looper,
                    th.parked,
                    th.process_todo,
                    th.todo.len(),
                    th.stack.len(),
                    top,
                    txn.code,
                    owner_pid,
                    txn.reply,
                );
                if let Some(n) = txn.node.and_then(|n| self.nodes.get(&n))
                    && let Some(op) = self.procs.get(&n.owner)
                {
                    for (&otid, oth) in &op.threads {
                        let top_info = self.thread_top_info(oth);
                        log::warn!(
                            "[bindertrace]   target pid={} tid={} looper={} parked={} ptodo={} \
                             todo={} stack={} idle={}{}",
                            op.pid,
                            otid,
                            oth.looper,
                            oth.parked,
                            oth.process_todo,
                            oth.todo.len(),
                            oth.stack.len(),
                            oth.is_idle(),
                            top_info,
                        );
                    }
                    log::warn!(
                        "[bindertrace]   target pid={} proc_todo={} idle_list={:?} max_threads={} \
                         started={} requested={}",
                        op.pid,
                        op.todo.len(),
                        op.idle,
                        op.max_threads,
                        op.started,
                        op.requested,
                    );
                }
            }
        }
        // G53: a thread can hold an *incoming* transaction (stack top `from` is a
        // peer) yet be parked in `read_blocking` with no immediate work, waiting
        // for a nested event. The outgoing WAIT pass above skips it (from != me).
        // Dump the owning proc's looper census so a looper-exhaustion deadlock
        // (all loopers busy, proc work queued, no idle looper able to take it and
        // no BR_SPAWN_LOOPER emitted) is distinguishable from a userspace wait.
        for (&pid_proc, p) in &self.procs {
            let stuck_incoming = p.threads.iter().any(|(&tid, th)| {
                !th.process_todo
                    && th.todo.is_empty()
                    && th
                        .stack
                        .last()
                        .and_then(|&x| self.txns.get(&x))
                        .is_some_and(|txn| txn.from != Some((pid_proc, tid)))
            });
            if stuck_incoming {
                self.dump_proc_census(p, "HOLD-INCOMING");
            }
        }
    }

    /// G53 diagnostic: dump a process's looper census (max/started/requested
    /// threads, idle list, process todo) and every thread's binder state. Used to
    /// reveal a looper-exhaustion deadlock around a stuck incoming handler.
    fn dump_proc_census(&self, p: &BProc, label: &str) {
        log::warn!(
            "[bindertrace] {} pid={} max_threads={} started={} requested={} threads={} \
             idle_list={:?} proc_todo={}",
            label,
            p.pid,
            p.max_threads,
            p.started,
            p.requested,
            p.threads.len(),
            p.idle,
            p.todo.len(),
        );
        for (&tid, th) in &p.threads {
            let top_info = self.thread_top_info(th);
            log::warn!(
                "[bindertrace]   {} tid={} looper={} parked={} ptodo={} todo={} stack={} idle={}{}",
                label,
                tid,
                th.looper,
                th.parked,
                th.process_todo,
                th.todo.len(),
                th.stack.len(),
                th.is_idle(),
                top_info,
            );
        }
    }

    /// G42 diagnostic helper: describe a thread's top stack transaction (id,
    /// caller pid, code, reply flag) for the pending-transaction dump.
    fn thread_top_info(&self, th: &BThread) -> alloc::string::String {
        let Some(&top) = th.stack.last() else {
            return alloc::string::String::new();
        };
        let Some(t) = self.txns.get(&top) else {
            return alloc::string::String::new();
        };
        let from_pid = t
            .from
            .map(|(fp, _)| self.procs.get(&fp).map_or(0, |p| p.pid))
            .unwrap_or(0);
        alloc::format!(
            " top_txn={} from_pid={} code={:#x} reply={}",
            top,
            from_pid,
            t.code,
            t.reply
        )
    }

    /// Releases a thread that has left its process (`BINDER_THREAD_EXIT`).
    pub fn thread_exit(&mut self, host: &mut dyn Host, me: ProcId, tid: Tid) {
        if let Some(th) = self.procs.get_mut(&me).and_then(|p| p.threads.remove(&tid)) {
            self.release_thread(host, me, tid, th);
        }
    }

    /// Writes one work item; returns true when the read should end here.
    #[expect(
        clippy::too_many_lines,
        reason = "CG-024-lint-exceptions: cohesive Binder state-machine pass; splitting would \
                  obscure the protocol order"
    )]
    fn emit(
        &mut self,
        host: &mut dyn Host,
        me: ProcId,
        tid: Tid,
        work: Work,
        out: &mut Vec<u8>,
    ) -> bool {
        match work {
            Work::Complete => {
                put32(out, BR_TRANSACTION_COMPLETE);
            }
            Work::DeadReply => {
                put32(out, BR_DEAD_REPLY);
                return true;
            }
            Work::FailedReply => {
                put32(out, BR_FAILED_REPLY);
                return true;
            }
            Work::Node(n) => {
                let Some(node) = self.nodes.get_mut(&n) else {
                    return false;
                };
                node.queued = false;
                let strong = node.refs_strong > 0 || node.local_strong > 0;
                let weak = strong || node.refs > 0 || node.local_weak > 0;
                let (had_strong, had_weak, ptr, cookie) =
                    (node.has_strong, node.has_weak, node.ptr, node.cookie);
                if weak && !had_weak {
                    node.local_weak += 1;
                }
                if strong && !had_strong {
                    node.local_strong += 1;
                }
                (node.has_strong, node.has_weak) = (strong, weak);
                if !weak {
                    self.remove_node(n);
                }
                if weak && !had_weak {
                    put32(out, BR_INCREFS);
                    put64(out, ptr);
                    put64(out, cookie);
                }
                if strong && !had_strong {
                    put32(out, BR_ACQUIRE);
                    put64(out, ptr);
                    put64(out, cookie);
                }
                if !strong && had_strong {
                    put32(out, BR_RELEASE);
                    put64(out, ptr);
                    put64(out, cookie);
                }
                if !weak && had_weak {
                    put32(out, BR_DECREFS);
                    put64(out, ptr);
                    put64(out, cookie);
                }
            }
            Work::DeadBinder(cookie) => {
                put32(out, BR_DEAD_BINDER);
                put64(out, cookie);
                return true;
            }
            Work::ClearDeathDone(cookie) => {
                put32(out, BR_CLEAR_DEATH_NOTIFICATION_DONE);
                put64(out, cookie);
            }
            Work::Txn(id) | Work::Reply(id) => {
                let Some(x) = self.txns.get(&id) else {
                    return false;
                };
                let (ptr, cookie) = x
                    .node
                    .and_then(|n| self.nodes.get(&n))
                    .map_or((0, 0), |n| (n.ptr, n.cookie));
                let reply = x.reply;
                let sec = !reply && x.secctx != 0;
                put32(
                    out,
                    if reply {
                        BR_REPLY
                    } else if sec {
                        BR_TRANSACTION_SEC_CTX
                    } else {
                        BR_TRANSACTION
                    },
                );
                put64(out, if reply { 0 } else { ptr });
                put64(out, if reply { 0 } else { cookie });
                put32(out, x.code);
                put32(out, x.flags);
                put32(out, x.sender_pid);
                put32(out, x.sender_euid);
                put64(out, x.data_size);
                put64(out, x.offsets_size);
                put64(out, x.buffer);
                put64(out, x.buffer + align8(x.data_size));
                if sec {
                    put64(out, x.secctx);
                }
                let oneway = x.flags & TF_ONE_WAY != 0;
                if reply {
                    self.txns.remove(&id);
                    return true;
                }
                let (caller_nice, min) = (
                    x.caller_nice,
                    x.node
                        .and_then(|n| self.nodes.get(&n))
                        .map_or(0, |n| n.flags as u8 as i8 as i32),
                );
                let saved = host.nice(me, tid);
                if !oneway && caller_nice < min {
                    host.set_nice(me, tid, caller_nice);
                } else if !oneway || saved > min {
                    host.set_nice(me, tid, min);
                }
                if oneway {
                    self.txns.remove(&id);
                } else {
                    if let Some(x) = self.txns.get_mut(&id) {
                        x.saved_nice = saved;
                    }
                    self.thread(me, tid).stack.push(id);
                    if deliver_trace() {
                        let stack_len = self.thread(me, tid).stack.len();
                        let p = self.procs.get(&me).map_or(0, |p| p.pid);
                        let code = self.txns.get(&id).map_or(0, |t| t.code);
                        log::warn!(
                            "[binderdeliver] DELIVER txn={} pid={} tid={} code={:#x} stack={} \
                             (BR_TRANSACTION written to userspace; handler must BC_REPLY)",
                            id,
                            p,
                            tid,
                            code,
                            stack_len,
                        );
                    }
                }
                return true;
            }
        }
        false
    }
}

unittest::path_mod_test!(tests, "../ut-tests/core.rs");

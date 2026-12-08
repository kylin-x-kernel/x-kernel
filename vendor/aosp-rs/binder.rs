// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android Binder IPC driver scaffold (`/dev/binder`, `/dev/hwbinder`,
//! `/dev/vndbinder`), protocol version 8.
//!
//! # Status
//!
//! Analysis/scaffold only. This file is **not** a workspace member and is not
//! compiled into the kernel. It records the intended contract and wire ABI so
//! the real implementation can be built in a proper subsystem crate.
//!
//! **Update (T1/T2):** the production UAPI now lives in
//! `aosp/kbinder/src/uapi.rs` (workspace crate, feature `kfeat/aosp_binder`).
//! This file remains a staging/design reference; the wire constants and
//! structures below are superseded by the crate. Internal state skeletons
//! (BinderNode/BinderRef/BinderProc/BinderThread/BinderTransaction/BinderBuffer)
//! are kept here as design notes for T3+.
//!
//! # Reference
//!
//! Primary reference: [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/binder.rs` and `guest/binder*.c` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). zeroemu is a
//! host-side Linux personality; X-Kernel must reimplement the same ABI against
//! its own `memspace`, `kfd`, `kprocess`, `ktask`, `kvfs` and `kuaccess`.
//! The upstream Linux Rust Binder (`drivers/android`) is GPL-2.0-only and must
//! not be copied into a distributed Apache-2.0 image.
//!
//! # Target crate
//!
//! New `aosp/kbinder` (or `core/kbinder`). It owns Binder nodes, refs,
//! transactions, per-process buffer arenas and the looper protocol. It must
//! not become a catch-all for process/fd/MM ownership.
//!
//! # Contract highlights
//!
//! - `BINDER_WRITE_READ` drives the BC_/BR_ command loop per thread.
//! - Transactions carry `flat_binder_object` items: binder/handle/weak,
//!   fd/fd-array, and scatter-gather buffers.
//! - The context manager is per device instance; `servicemanager` registers it.
//! - Death notifications must fire when the owning process exits.
//! - Receive buffers live in a per-process mmap arena (one-copy semantics).
//! - Priority inheritance and looper wakeup couple to the scheduler.
//! - `binderfs` provides per-mount-namespace instances and `binder-control`.
//!
//! # Implementation TODO
//!
//! - [ ] Per-process mmap arena with one-copy buffer allocation and VMA lifetime.
//! - [ ] fd translation/installation into the target process (reuse SCM_RIGHTS path).
//! - [ ] Node/ref refcounting and death notification tied to process teardown.
//! - [ ] Looper protocol (`BC_ENTER_LOOPER`/`BR_SPAWN_LOOPER`) and thread pool wakeup.
//! - [ ] Priority inheritance hooks into `ktask`/`ksched`.
//! - [ ] `BINDER_FREEZE`, oneway spam detection, extended error, transaction reports.
//! - [ ] `binderfs` + `binder-control` dynamic instances.
//! - [ ] Port zeroemu `guest/binder*.c` raw-protocol tests as X-Kernel regressions.

// ---------------------------------------------------------------------------
// Wire ABI constants (Linux UAPI; values mirrored by zeroemu's Apache-2.0 driver)
// ---------------------------------------------------------------------------

/// `BINDER_WRITE_READ`: the main command-loop ioctl.
pub const BINDER_WRITE_READ: u64 = 0xc030_6201;
/// `BINDER_SET_MAX_THREADS`: bound the looper thread pool.
pub const BINDER_SET_MAX_THREADS: u64 = 0x4004_6205;
/// `BINDER_SET_CONTEXT_MGR`: register the context manager (legacy).
pub const BINDER_SET_CONTEXT_MGR: u64 = 0x4004_6207;
/// `BINDER_THREAD_EXIT`: tear down the calling thread's binder state.
pub const BINDER_THREAD_EXIT: u64 = 0x4004_6208;
/// `BINDER_VERSION`: negotiate the protocol version (8).
pub const BINDER_VERSION: u64 = 0xc004_6209;
/// `BINDER_GET_NODE_INFO_FOR_REF`: debug/ref introspection.
pub const BINDER_GET_NODE_INFO_FOR_REF: u64 = 0xc018_620c;
/// `BINDER_SET_CONTEXT_MGR_EXT`: register the context manager with flags.
pub const BINDER_SET_CONTEXT_MGR_EXT: u64 = 0x4018_620d;
/// `BINDER_FREEZE`: freeze/unfreeze a process's binder transactions.
pub const BINDER_FREEZE: u64 = 0x400c_620e;
/// `BINDER_ENABLE_ONEWAY_SPAM_DETECTION`: detect oneway spam.
pub const BINDER_ENABLE_ONEWAY_SPAM_DETECTION: u64 = 0x4004_6210;
/// `BINDER_GET_EXTENDED_ERROR`: retrieve extended transaction error info.
pub const BINDER_GET_EXTENDED_ERROR: u64 = 0xc00c_6211;

/// `BC_TRANSACTION`: send a transaction.
pub const BC_TRANSACTION: u32 = 0x4040_6300;
/// `BC_REPLY`: send a reply.
pub const BC_REPLY: u32 = 0x4040_6301;
/// `BC_FREE_BUFFER`: release a receive buffer.
pub const BC_FREE_BUFFER: u32 = 0x4008_6303;
/// `BC_INCREFS` / `BC_ACQUIRE` / `BC_RELEASE` / `BC_DECREFS`: refcount commands.
pub const BC_INCREFS: u32 = 0x4004_6304;
pub const BC_ACQUIRE: u32 = 0x4004_6305;
pub const BC_RELEASE: u32 = 0x4004_6306;
pub const BC_DECREFS: u32 = 0x4004_6307;
/// `BC_INCREFS_DONE` / `BC_ACQUIRE_DONE`: refcount acknowledgements.
pub const BC_INCREFS_DONE: u32 = 0x4010_6308;
pub const BC_ACQUIRE_DONE: u32 = 0x4010_6309;
/// `BC_REGISTER_LOOPER` / `BC_ENTER_LOOPER` / `BC_EXIT_LOOPER`: looper protocol.
pub const BC_REGISTER_LOOPER: u32 = 0x630b;
pub const BC_ENTER_LOOPER: u32 = 0x630c;
pub const BC_EXIT_LOOPER: u32 = 0x630d;
/// `BC_REQUEST_DEATH_NOTIFICATION` / `BC_CLEAR_DEATH_NOTIFICATION`.
pub const BC_REQUEST_DEATH_NOTIFICATION: u32 = 0x400c_630e;
pub const BC_CLEAR_DEATH_NOTIFICATION: u32 = 0x400c_630f;
/// `BC_DEAD_BINDER_DONE`: acknowledge a death notification.
pub const BC_DEAD_BINDER_DONE: u32 = 0x4008_6310;
/// `BC_TRANSACTION_SG` / `BC_REPLY_SG`: scatter-gather variants.
pub const BC_TRANSACTION_SG: u32 = 0x4048_6311;
pub const BC_REPLY_SG: u32 = 0x4048_6312;

/// `BR_TRANSACTION_SEC_CTX`: transaction with a SELinux security context.
pub const BR_TRANSACTION_SEC_CTX: u32 = 0x8048_7202;
/// `BR_TRANSACTION`: deliver a transaction.
pub const BR_TRANSACTION: u32 = 0x8040_7202;
/// `BR_REPLY`: deliver a reply.
pub const BR_REPLY: u32 = 0x8040_7203;
/// `BR_DEAD_REPLY`: the target died.
pub const BR_DEAD_REPLY: u32 = 0x7205;
/// `BR_TRANSACTION_COMPLETE`: the transaction was sent.
pub const BR_TRANSACTION_COMPLETE: u32 = 0x7206;
/// `BR_INCREFS` / `BR_ACQUIRE` / `BR_RELEASE` / `BR_DECREFS`: refcount notifications.
pub const BR_INCREFS: u32 = 0x8010_7207;
pub const BR_ACQUIRE: u32 = 0x8010_7208;
pub const BR_RELEASE: u32 = 0x8010_7209;
pub const BR_DECREFS: u32 = 0x8010_720a;
/// `BR_NOOP`: no operation.
pub const BR_NOOP: u32 = 0x720c;
/// `BR_SPAWN_LOOPER`: ask userspace to spawn another looper thread.
pub const BR_SPAWN_LOOPER: u32 = 0x720d;
/// `BR_DEAD_BINDER`: a node's owner died.
pub const BR_DEAD_BINDER: u32 = 0x8008_720f;
/// `BR_CLEAR_DEATH_NOTIFICATION_DONE`: death notification cleared.
pub const BR_CLEAR_DEATH_NOTIFICATION_DONE: u32 = 0x8008_7210;
/// `BR_FAILED_REPLY`: the reply failed.
pub const BR_FAILED_REPLY: u32 = 0x7211;

/// `B_PACK_CHARS('s','b','*','T')`: a local binder node.
pub const TYPE_BINDER: u32 = 0x7362_2a85;
/// `B_PACK_CHARS('w','b','*','T')`: a weak local binder node.
pub const TYPE_WEAK_BINDER: u32 = 0x7762_2a85;
/// `B_PACK_CHARS('s','h','*','T')`: a remote binder handle.
pub const TYPE_HANDLE: u32 = 0x7368_2a85;
/// `B_PACK_CHARS('w','h','*','T')`: a weak remote binder handle.
pub const TYPE_WEAK_HANDLE: u32 = 0x7768_2a85;
/// `B_PACK_CHARS('f','d','*','T')`: a file descriptor.
pub const TYPE_FD: u32 = 0x6664_2a85;
/// `B_PACK_CHARS('f','d','a','T')`: a file descriptor array.
pub const TYPE_FDA: u32 = 0x6664_6185;
/// `B_PACK_CHARS('p','t','r','T')`: a raw pointer (deprecated).
pub const TYPE_PTR: u32 = 0x7074_2a85;

/// `TF_ONE_WAY`: the transaction does not expect a reply.
pub const TF_ONE_WAY: u32 = 0x01;
/// `FLAT_BINDER_FLAG_TXN_SECURITY_CTX`: carry a SELinux security context.
pub const FLAT_BINDER_FLAG_TXN_SECURITY_CTX: u32 = 0x1000;
/// Upper bound on a process's receive mmap arena (4 MiB, as zeroemu/Linux).
pub const MAX_AREA: u64 = 4 << 20;

// ---------------------------------------------------------------------------
// Wire structures (Linux UAPI layout; 64-bit fields match binder_uintptr_t)
// ---------------------------------------------------------------------------

/// `struct binder_write_read`: the `BINDER_WRITE_READ` argument.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BinderWriteRead {
    pub write_size: u64,
    pub write_consumed: u64,
    pub write_buffer: u64,
    pub read_size: u64,
    pub read_consumed: u64,
    pub read_buffer: u64,
}

/// `struct binder_transaction_data`: one transaction/reply payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BinderTransactionData {
    pub target: u64,
    pub cookie: u64,
    pub code: u32,
    pub flags: u32,
    pub sender_pid: i32,
    pub sender_euid: u32,
    pub data_size: u64,
    pub offsets_size: u64,
    pub data_ptr: u64,
    pub offsets_ptr: u64,
}

/// `struct flat_binder_object`: an object embedded in a transaction buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FlatBinderObject {
    pub kind: u32,
    pub flags: u32,
    pub binder_or_handle: u64,
    pub cookie: u64,
}

// ---------------------------------------------------------------------------
// Internal state skeletons (to be replaced by real owned objects)
// ---------------------------------------------------------------------------

/// A local Binder node owned by a process. Production version holds strong/weak
/// refcounts, the owning process reference, and the list of remote refs.
pub struct BinderNode {
    pub id: u64,
    pub owner_proc: u64,
    pub cookie: u64,
    pub internal_strong: u32,
    pub internal_weak: u32,
    pub external_strong: u32,
    pub external_weak: u32,
}

/// A remote reference to a node held by another process.
pub struct BinderRef {
    pub node_id: u64,
    pub holder_proc: u64,
    pub handle: u32,
    pub strong: u32,
    pub weak: u32,
}

/// Per-process Binder state: context manager flag, threads, nodes, refs, arena.
pub struct BinderProc {
    pub id: u64,
    pub is_context_manager: bool,
    pub max_threads: u32,
    pub arena_base: u64,
    pub arena_size: u64,
}

/// Per-thread Binder state: looper registration, pending read/write queues.
pub struct BinderThread {
    pub id: u64,
    pub proc_id: u64,
    pub looper_flags: u32,
    pub is_looper: bool,
}

/// An in-flight transaction. Production version owns the buffer, the target
/// node/ref, the sender thread, and the completion/death-notification state.
pub struct BinderTransaction {
    pub id: u64,
    pub from_proc: u64,
    pub from_thread: u64,
    pub to_proc: u64,
    pub to_thread: u64,
    pub code: u32,
    pub flags: u32,
    pub data_size: u64,
    pub offsets_size: u64,
}

/// A receive buffer allocated from the target process's mmap arena.
pub struct BinderBuffer {
    pub proc_id: u64,
    pub user_addr: u64,
    pub size: u64,
    pub transaction_id: u64,
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Linux Binder UAPI: ioctl numbers, BC_/BR_ command codes, object types and
//! wire structures (protocol version 8).
//!
//! These values mirror `include/uapi/linux/android/binder.h`. The UAPI header
//! carries `GPL-2.0 WITH Linux-syscall-note`; ABI constants and structure
//! layouts are the interface contract, not copied implementation code.
//!
//! # Layout
//!
//! Wire structures use `#[repr(C)]` and 64-bit fields (`binder_uintptr_t` /
//! `binder_size_t` are `__u64` on the supported 64-bit architectures).
//! Compile-time assertions below pin size and alignment so a field reorder or
//! width change cannot silently break the ABI.
//!
//! # Not yet modeled
//!
//! `binder_transaction_data`'s `data` union (ptr vs scatter-gather buf) and
//! `flat_binder_object`'s binder/handle union are simplified to flat fields
//! here. The SG variants (`BC_TRANSACTION_SG` / `BC_REPLY_SG`) and the union
//! semantics must be modeled in spike task T6/T7 before real transactions.

use core::mem::{align_of, size_of};

use bytemuck::AnyBitPattern;
use posix_types::{UserRead, UserWrite};

/// `BINDER_WRITE_READ`: the main command-loop ioctl.
pub const BINDER_WRITE_READ: u32 = 0xc030_6201;
/// `BINDER_SET_MAX_THREADS`: bound the looper thread pool.
pub const BINDER_SET_MAX_THREADS: u32 = 0x4004_6205;
/// `BINDER_SET_CONTEXT_MGR`: register the context manager (legacy).
pub const BINDER_SET_CONTEXT_MGR: u32 = 0x4004_6207;
/// `BINDER_THREAD_EXIT`: tear down the calling thread's binder state.
pub const BINDER_THREAD_EXIT: u32 = 0x4004_6208;
/// `BINDER_VERSION`: negotiate the protocol version.
pub const BINDER_VERSION: u32 = 0xc004_6209;
/// `BINDER_GET_NODE_INFO_FOR_REF`: debug/ref introspection.
pub const BINDER_GET_NODE_INFO_FOR_REF: u32 = 0xc018_620c;
/// `BINDER_SET_CONTEXT_MGR_EXT`: register the context manager with flags.
pub const BINDER_SET_CONTEXT_MGR_EXT: u32 = 0x4018_620d;
/// `BINDER_FREEZE`: freeze/unfreeze a process's binder transactions.
pub const BINDER_FREEZE: u32 = 0x400c_620e;
/// `BINDER_ENABLE_ONEWAY_SPAM_DETECTION`: detect oneway spam.
pub const BINDER_ENABLE_ONEWAY_SPAM_DETECTION: u32 = 0x4004_6210;
/// `BINDER_GET_EXTENDED_ERROR`: retrieve extended transaction error info.
pub const BINDER_GET_EXTENDED_ERROR: u32 = 0xc00c_6211;

/// The protocol version this driver targets.
pub const BINDER_PROTOCOL_VERSION: u32 = 8;

/// `BC_TRANSACTION`: send a transaction.
pub const BC_TRANSACTION: u32 = 0x4040_6300;
/// `BC_REPLY`: send a reply.
pub const BC_REPLY: u32 = 0x4040_6301;
/// `BC_FREE_BUFFER`: release a receive buffer.
pub const BC_FREE_BUFFER: u32 = 0x4008_6303;
/// `BC_INCREFS`: increment a node's weak refcount.
pub const BC_INCREFS: u32 = 0x4004_6304;
/// `BC_ACQUIRE`: increment a node's strong refcount.
pub const BC_ACQUIRE: u32 = 0x4004_6305;
/// `BC_RELEASE`: decrement a node's strong refcount.
pub const BC_RELEASE: u32 = 0x4004_6306;
/// `BC_DECREFS`: decrement a node's weak refcount.
pub const BC_DECREFS: u32 = 0x4004_6307;
/// `BC_INCREFS_DONE`: acknowledge a weak refcount notification.
pub const BC_INCREFS_DONE: u32 = 0x4010_6308;
/// `BC_ACQUIRE_DONE`: acknowledge a strong refcount notification.
pub const BC_ACQUIRE_DONE: u32 = 0x4010_6309;
/// `BC_REGISTER_LOOPER`: register a looper thread.
pub const BC_REGISTER_LOOPER: u32 = 0x630b;
/// `BC_ENTER_LOOPER`: enter the looper loop.
pub const BC_ENTER_LOOPER: u32 = 0x630c;
/// `BC_EXIT_LOOPER`: exit the looper loop.
pub const BC_EXIT_LOOPER: u32 = 0x630d;
/// `BC_REQUEST_DEATH_NOTIFICATION`: request a death notification.
pub const BC_REQUEST_DEATH_NOTIFICATION: u32 = 0x400c_630e;
/// `BC_CLEAR_DEATH_NOTIFICATION`: clear a death notification.
pub const BC_CLEAR_DEATH_NOTIFICATION: u32 = 0x400c_630f;
/// `BC_DEAD_BINDER_DONE`: acknowledge a death notification.
pub const BC_DEAD_BINDER_DONE: u32 = 0x4008_6310;
/// `BC_TRANSACTION_SG`: send a scatter-gather transaction.
pub const BC_TRANSACTION_SG: u32 = 0x4048_6311;
/// `BC_REPLY_SG`: send a scatter-gather reply.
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
/// `BR_INCREFS`: a node's weak refcount increased.
pub const BR_INCREFS: u32 = 0x8010_7207;
/// `BR_ACQUIRE`: a node's strong refcount increased.
pub const BR_ACQUIRE: u32 = 0x8010_7208;
/// `BR_RELEASE`: a node's strong refcount decreased.
pub const BR_RELEASE: u32 = 0x8010_7209;
/// `BR_DECREFS`: a node's weak refcount decreased.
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
/// Upper bound on a process's receive mmap arena (4 MiB).
pub const MAX_AREA: u64 = 4 << 20;

/// `struct binder_write_read`: the `BINDER_WRITE_READ` argument.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct BinderWriteRead {
    /// Bytes available in the write buffer.
    pub write_size: u64,
    /// Bytes consumed from the write buffer (output).
    pub write_consumed: u64,
    /// User pointer to the write buffer.
    pub write_buffer: u64,
    /// Bytes available in the read buffer.
    pub read_size: u64,
    /// Bytes consumed from the read buffer (output).
    pub read_consumed: u64,
    /// User pointer to the read buffer.
    pub read_buffer: u64,
}

/// `struct binder_transaction_data`: one transaction/reply payload.
///
/// The `data` union is simplified to `data_ptr`/`offsets_ptr`; the
/// scatter-gather `buf` variant must be modeled before SG transactions.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct BinderTransactionData {
    /// Target handle (incoming) or node pointer (outgoing).
    pub target: u64,
    /// Cookie of the target node.
    pub cookie: u64,
    /// Transaction code.
    pub code: u32,
    /// Transaction flags (`TF_*`).
    pub flags: u32,
    /// Sender PID.
    pub sender_pid: i32,
    /// Sender effective UID.
    pub sender_euid: u32,
    /// Bytes in the data buffer.
    pub data_size: u64,
    /// Bytes in the offsets buffer.
    pub offsets_size: u64,
    /// User pointer to the data buffer.
    pub data_ptr: u64,
    /// User pointer to the offsets buffer.
    pub offsets_ptr: u64,
}

/// `struct flat_binder_object`: an object embedded in a transaction buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct FlatBinderObject {
    /// Object type (`TYPE_*`).
    pub kind: u32,
    /// Object flags.
    pub flags: u32,
    /// Local node pointer or remote handle, depending on `kind`.
    pub binder_or_handle: u64,
    /// Cookie of the local node.
    pub cookie: u64,
}

/// `BINDER_BUFFER_FLAG_HAS_PARENT`: the buffer is embedded in its parent.
pub const BINDER_BUFFER_FLAG_HAS_PARENT: u32 = 0x01;

/// `struct binder_transaction_data_sg`: a scatter-gather transaction/reply.
///
/// `transaction_data.data_ptr` points to an array of [`BinderBufferObject`]
/// (`transaction_data.data_size` bytes); `buffers_size` is the total payload
/// length assembled from those buffers.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct BinderTransactionDataSg {
    /// The ordinary transaction header (data union = SG object array).
    pub transaction_data: BinderTransactionData,
    /// Total assembled payload size in bytes.
    pub buffers_size: u64,
}

/// `struct binder_buffer_object`: one scatter-gather buffer descriptor (40B).
///
/// Linux layout: `binder_object_header.type` (u32) + `flags` (u32) + `buffer`
/// (u64) + `length` (u64) + `parent` (u64) + `parent_offset` (u64). `flags`
/// carries `BINDER_BUFFER_FLAG_HAS_PARENT`; there is no trailing flags word.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, AnyBitPattern, UserRead, UserWrite)]
pub struct BinderBufferObject {
    /// `binder_object_header.type` (always [`TYPE_PTR`] for SG buffers).
    pub hdr_type: u32,
    /// `BINDER_BUFFER_FLAG_*` (e.g. [`BINDER_BUFFER_FLAG_HAS_PARENT`]).
    pub flags: u32,
    /// User pointer to the buffer bytes (top-level buffers).
    pub buffer: u64,
    /// Buffer length in bytes.
    pub length: u64,
    /// Offset of the parent buffer object within the data buffer (0 = none).
    pub parent: u64,
    /// Offset within the parent buffer's payload.
    pub parent_offset: u64,
}

// Compile-time ABI layout pins. A field reorder or width change must update
// these deliberately, not silently break userspace.
const _: () = assert!(size_of::<BinderWriteRead>() == 48);
const _: () = assert!(align_of::<BinderWriteRead>() == 8);
const _: () = assert!(size_of::<BinderTransactionData>() == 64);
const _: () = assert!(align_of::<BinderTransactionData>() == 8);
const _: () = assert!(size_of::<FlatBinderObject>() == 24);
const _: () = assert!(align_of::<FlatBinderObject>() == 8);
const _: () = assert!(size_of::<BinderTransactionDataSg>() == 72);
const _: () = assert!(align_of::<BinderTransactionDataSg>() == 8);
const _: () = assert!(size_of::<BinderBufferObject>() == 40);
const _: () = assert!(align_of::<BinderBufferObject>() == 8);

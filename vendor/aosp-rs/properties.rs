// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android system properties scaffold: the shared `prop_area` (bionic's trie
//! format) in `/dev/__properties__`, plus the property service on
//! `/dev/socket/property_service`.
//!
//! # Status
//!
//! Analysis/scaffold only. Not a workspace member, not compiled.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/properties.rs` at
//! commit `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). zeroemu
//! serves properties the way init does: one shared area mapped read-only by
//! every process, and a socket service that updates it. Readers never take a
//! lock; new nodes are linked only after they are written, and value updates
//! go through the serial's dirty bit with a backup copy of the old value.
//!
//! # Target crate
//!
//! `process/kproperties` (or `core/kproperties`). Depends on `memfs`/`kvfs`
//! for the tmpfs-backed area, `kfd` for the socket, and `kfutex` for the
//! shared-memory wake protocol. It must not own process or VFS state.
//!
//! # Contract highlights
//!
//! - `prop_area` is a 1 MiB shared region: header + trie of `prop_bt` nodes +
//!   `prop_info` records. Mapped read-only by every process.
//! - `prop_info.serial` encodes a dirty bit and a length; readers retry on
//!   dirty, writers publish with a backup copy.
//! - Property names are dot-separated; the trie is keyed by name components.
//! - `PROP_VALUE_MAX` is 92 bytes; long values use `LONG_FLAG` and an error
//!   string directing callers to `__system_property_read_callback()`.
//! - The property service socket accepts `PROP_MSG_SET` and returns status
//!   codes (`PROP_SUCCESS`, `PROP_ERROR_READ_ONLY`, etc.).
//! - init normally owns the service; the kernel provides the area and the
//!   socket plumbing. zeroemu implements the service in-kernel for bring-up.
//!
//! # Implementation TODO
//!
//! - [ ] Allocate and map the shared `prop_area` (tmpfs/memfd backend).
//! - [ ] Trie insert/lookup with lock-free reader protocol.
//! - [ ] Serial dirty-bit publish with backup copy.
//! - [ ] Property service socket (`/dev/socket/property_service`) protocol.
//! - [ ] Read-only property enforcement (`ro.*`).
//! - [ ] Integration with init's property service and SELinux checks.
//! - [ ] `__system_property_area__` symbol/auxv exposure for bionic.

/// Size of the shared property area (1 MiB).
pub const AREA_SIZE: u64 = 1 << 20;
/// Offset of the first trie node after the header.
pub const HEADER: u64 = 128;
/// `PROP_AREA_MAGIC` ('PROP').
pub const MAGIC: u32 = 0x504f_5250;
/// `PROP_AREA_VERSION`.
pub const VERSION: u32 = 0xfc6e_d0ab;
/// Maximum property value length in bytes.
pub const PROP_VALUE_MAX: usize = 92;
/// `sizeof(prop_bt)`: namelen, prop, left, right, children.
pub const BT: u32 = 20;
/// `sizeof(prop_info)` without the name: serial + value.
pub const INFO: u32 = 4 + PROP_VALUE_MAX as u32;
/// `LONG_FLAG`: value is too long, read via callback.
pub const LONG_FLAG: u32 = 1 << 16;
/// Error string for long values.
pub const LONG_ERROR: &[u8] = b"Must use __system_property_read_callback() to read\0";

/// Property service status codes.
pub const PROP_SUCCESS: u32 = 0;
pub const PROP_ERROR_READ_ONLY: u32 = 0x0b;
pub const PROP_ERROR_INVALID_NAME: u32 = 0x10;
pub const PROP_ERROR_INVALID_VALUE: u32 = 0x14;

/// `prop_bt`: one trie node. Wire layout, 20 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PropBt {
    pub namelen: u32,
    pub prop: u32,
    pub left: u32,
    pub right: u32,
    pub children: u32,
}

/// `prop_info`: serial + value (name follows in the area). Wire layout.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PropInfo {
    pub serial: u32,
    pub value: [u8; PROP_VALUE_MAX],
}

/// The shared property area header. Production version maps this into every
/// process read-only and owns the trie root offset.
pub struct PropArea {
    pub magic: u32,
    pub version: u32,
    pub root_offset: u32,
    pub size: u64,
}

/// The property service endpoint. Production version owns the socket and the
/// write protocol; init may take it over once running.
pub struct PropertyService {
    pub socket_path: &'static str,
    pub area_base: u64,
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android system properties for X-Kernel (AOSP bring-up).
//!
//! This crate owns the bionic-compatible shared `prop_area` (a 1 MiB shmem
//! region holding a trie of `prop_bt` nodes and `prop_info` records), the
//! serial dirty-bit publication protocol, read-only (`ro.*`) enforcement, and
//! the property-service request protocol (v1/v2). It is the kernel side of
//! what Android's init normally serves on `/dev/__properties__` and
//! `/dev/socket/property_service`.
//!
//! # Ownership boundary
//!
//! `kproperties` owns the area format and the service protocol. It does not own
//! process, fd, VFS-mount or socket state: it consumes `memfs`/`kvfs` for the
//! backing file and exposes hooks ([`area::WakeHook`], [`service::handle_request`])
//! that the wiring layer connects to devfs nodes, the AF_UNIX transport
//! (knet), the shared-futex wake (kfutex) and init. See `WIRING.md`.
//!
//! # Modules
//!
//! - [`area`]: the `prop_area` byte format, trie insert/lookup, serial
//!   publication, `ro.*` enforcement, and the [`area::PropStore`] backings
//!   ([`area::MemStore`] for tests, [`area::FileStore`] for production).
//! - [`service`]: the v1/v2 request codec, build.prop line parsing, and the
//!   [`service::PropertyService`] init integration interface.
//! - [`wiring`]: the boot integration layer — publishes `/dev/__properties__`,
//!   installs the shared-futex [`WakeHook`], binds the property-service socket
//!   and registers a late-init callback. See `WIRING.md`.
//!
//! # Reference
//!
//! Clean-room no_std adaptation of [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/properties.rs` @ `752b8ca9e812dd38c002967b672125c1bdfa77f3`
//! (Apache-2.0); the wire format and protocol are bionic's.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_AOSP_PROPERTIES` → `kfeat/aosp_properties`.
//! Default off. Wiring steps are recorded in `WIRING.md`.

#![no_std]

extern crate alloc;

pub mod area;
#[cfg(all(feature = "aosp-selinux", not(unittest)))]
mod selinux_boot;
pub mod service;
pub mod wiring;

use alloc::sync::Arc;

pub use area::{
    AREA_SIZE, BT, FileStore, HEADER, INFO, LONG_ERROR, LONG_FLAG, MAGIC, MemStore, NoWake,
    PROP_ERROR_INVALID_NAME, PROP_ERROR_INVALID_VALUE, PROP_ERROR_READ_ONLY, PROP_SUCCESS,
    PROP_VALUE_MAX, PropArea, PropStore, VERSION, WakeHook,
};
use kcred::Cred;
use kvfs::VfsResult;
pub use service::{
    PROP_MSG_SETPROP, PROP_MSG_SETPROP2, PROP_MSG_SIZE, PropertyService, apply_prop_lines,
    handle_request, parse_prop_line,
};

/// Allocate a shmem-backed property area ready for mapping and service use.
///
/// Requires sleepable task context (VFS create/open/truncate). The caller wires
/// the returned area's [`FileStore::file`] into `/dev/__properties__` and binds
/// a [`PropertyService`] to the property-service socket.
pub fn new_file_area(cred: Arc<Cred>) -> VfsResult<PropArea<FileStore>> {
    PropArea::new_file(cred)
}

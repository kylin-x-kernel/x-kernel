// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android logd kernel-side socket service and log ring buffer.
//!
//! # Status
//!
//! The log ring buffer, `android_log_header_t`/`logger_entry` record format,
//! reader filters and the logd control surface (`clear`, `getLogSize`,
//! `getLogSizeUsed`, ...) are implemented and unit-tested. A socket service
//! binds `/dev/socket/logdw` (datagram), `logdr` (seqpacket) and `logd` (stream)
//! and serves them from kernel threads, with a kernel-side tap to the log.
//!
//! # Ownership boundary
//!
//! `klogd` owns the log ring buffer and the kernel-side socket service. It
//! consumes `knet` for Unix sockets, `kvfs` for the `/dev/socket` directory,
//! `ktask` for service threads, and `kprocess`/`kcred` for credentials. It does
//! not own socket transports or the VFS.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/logd.rs`
//! (Apache-2.0, commit `752b8ca9e812dd38c002967b672125c1bdfa77f3`).
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_AOSP_LOGD` → `kfeat/aosp_logd`. Default off.
//!
//! # Limitations
//!
//! The logdw receiver enables `SO_PASSCRED` and records the sender's real
//! pid/uid/gid. Coexistence with userspace logd is wired through knet pathname
//! takeover hooks: when the real logd binds an endpoint, [`service::stop`]
//! shuts the kernel stand-in down. `SO_PEERSEC` / SELinux label delivery and
//! per-buffer prune lists remain bring-up simplifications. See `WIRING.md`.

#![no_std]

extern crate alloc;

pub mod buffer;
pub mod entry;
pub mod service;
pub mod tap;

pub use buffer::{Filter, Logd, ReaderReply};
pub use entry::Entry;

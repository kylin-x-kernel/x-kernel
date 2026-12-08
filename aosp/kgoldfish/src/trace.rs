// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/qemu_trace` optional no-op stub.
//!
//! Tracing is optional for bring-up: the node accepts writes and discards them,
//! so a tracer that opens it does not fail. No trace data is recorded.
//!
//! # Execution context
//!
//! `open`/`write`/`ioctl` are entered from the syscall path (sleepable task
//! context). IRQ/softirq context must not reach them.

use kvfs::{DeviceFileOps, VfsFile, VfsResult};

/// The `/dev/qemu_trace` no-op device. One instance serves every open.
pub struct QemuTrace;

impl QemuTrace {
    /// Creates the no-op device.
    pub fn new() -> Self {
        Self
    }
}

impl Default for QemuTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceFileOps for QemuTrace {
    fn supports_write(&self) -> bool {
        true
    }

    fn write(&self, _file: &VfsFile, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        // Discard the trace record; report it as fully written.
        Ok(buf.len())
    }

    fn ioctl(
        &self,
        _file: &VfsFile,
        _cred: &kcred::Cred,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Ok(0)
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Where the hardware attaches.
//!
//! The card is a substrate: it exists, and serves the whole buffer half of the
//! ABI, whether or not an NPU was ever found. `kdevmanager`'s `rknpu` driver attaches an
//! [`NpuEngine`] from its probe once the silicon answers, and everything that
//! needs registers goes through it.
//!
//! That is what lets the ABI be exercised under QEMU, where no `rockchip,rk3588-rknpu`
//! node exists and the probe never runs.

use alloc::sync::Arc;

use kspin::{SpinNoPreempt, static_lock};

use crate::abi::RknpuSubmit;

/// One submission, as the card hands it to the hardware.
///
/// `tasks` is the buffer's kernel linear-map address, not a slice: the same
/// allocation is mapped writable by userspace, so a shared `&[u8]` would alias
/// those writes. The engine reads descriptors with unaligned volatile loads
/// while this call runs; the card keeps the allocation alive for the call.
pub struct SubmitRequest<'a> {
    /// The submission buffer's kernel linear-map address.
    pub tasks: *const u8,
    /// The submission buffer's length in bytes.
    pub tasks_len: usize,
    /// What the caller asked for.
    pub params: &'a RknpuSubmit,
}

/// What a completed submission reports back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubmitDone {
    /// Tasks the hardware accepted and finished.
    pub task_counter: u32,
    /// Time from committing the cores to completion, in nanoseconds.
    pub hw_elapse_time_ns: i64,
}

/// Why a submission did not complete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EngineError {
    /// The request cannot describe a job: a slice outside the buffer, a core
    /// mask the hardware does not have.
    Invalid,
    /// A core reported a status other than the one its slice expected.
    Status,
    /// The job did not finish inside its timeout.
    Timeout,
    /// The engine was wedged by an earlier failed job; nothing was programmed
    /// for this request.
    Wedged,
}

/// What the card needs from the NPU hardware.
pub trait NpuEngine: Send + Sync {
    /// The core identification register, `"FIRE"` on live RK3588 silicon.
    fn hw_version(&self) -> u32;

    /// Programs the cores for `req` and waits for them to finish.
    ///
    /// Returns the accepted task count and the hardware elapsed time. Blocks
    /// the caller for the life of the job, because that is what the ABI asks
    /// for: the runtime's `fence_fd` is accepted and ignored, and the request
    /// has no other way to learn that a job finished.
    ///
    /// Submissions are serialized by the engine; a second caller waits for the
    /// first job to finish or time out.
    fn submit(&self, req: SubmitRequest<'_>) -> Result<SubmitDone, EngineError>;
}

static_lock! {
    static ENGINE: SpinNoPreempt<Option<Arc<dyn NpuEngine>>> = SpinNoPreempt::new(None);
}

/// Attach the hardware. Replaces a previous engine only after it was detached;
/// a second NPU is not a configuration this port supports.
pub fn attach(engine: Arc<dyn NpuEngine>) {
    *ENGINE.lock() = Some(engine);
}

/// Detach the hardware, leaving the card serving buffers only.
pub fn detach() {
    *ENGINE.lock() = None;
}

/// The attached engine, if any.
///
/// Returns a cloned handle rather than lending the lock: submission waits on
/// hardware, and holding this lock across that wait would stop the probe path
/// from ever detaching.
pub fn engine() -> Option<Arc<dyn NpuEngine>> {
    ENGINE.lock().clone()
}

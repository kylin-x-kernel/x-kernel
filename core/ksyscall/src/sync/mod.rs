// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Synchronization and atomic operation syscalls.
//!
//! This module implements synchronization primitives and memory operations including:
//! - Memory barriers (membarrier, etc.)
//! - Atomic memory operations

mod futex;
mod membarrier;
mod rseq;

pub(crate) use futex::{FutexWaitRestartBlock, resume_futex_wait};

pub(crate) use self::{futex::*, membarrier::*, rseq::*};

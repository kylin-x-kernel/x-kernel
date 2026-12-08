// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! This module provides primitives for task management, including task
//! creation, scheduling, sleeping, termination, etc. The scheduler algorithm
//! is configurable by cargo features.
//!
//! # Cargo Features
//!
//! - `preempt`: Enable preemptive scheduling.
//! - `sched-fifo`: Use the FIFO cooperative scheduler. It also enables the
//! - `sched-rr`: Use the Round-robin preemptive scheduler. It also enables
//!   `preempt` features if it is enabled.
//! - `sched-cfs`: Use the Completely Fair Scheduler. It also enables the
//!   `preempt` features if it is enabled.

#![allow(
    clippy::expect_used,
    reason = "CG-021-no-panic-on-reachable-failure: case (b): legacy ktask has 11 diagnostic \
              sites, too many to judge individually in this migration; new code remains reviewed"
)]
#![cfg_attr(not(test), no_std)]
#![feature(arbitrary_self_types)]

#[cfg(all(feature = "smp", not(feature = "ipi")))]
compile_error!(
    "ktask's SMP run queues require the `ipi` feature so remote runnable tasks can wake a NOHZ CPU"
);

unittest::path_mod_test!(tests, "../ut-tests/task_lifecycle.rs");
#[cfg(unittest)]
unittest::path_mod_test!(tests_stop_machine, "../ut-tests/stop_machine.rs");

#[macro_use]
extern crate log;

extern crate alloc;

// Link the standalone core's test descriptors into the kernel harness.
#[cfg(unittest)]
extern crate ktimer_core;

#[cfg(all(unittest, feature = "smp"))]
unittest::path_mod_test!(tests_timer_routing, "../ut-tests/tests_timer_routing.rs");

#[cfg(unittest)]
unittest::path_mod_test!(tests_timer_irq, "../ut-tests/tests_timer_irq.rs");

#[macro_use]
mod api;
pub mod cpu_park;
pub mod diag;
pub mod g43_method;
pub mod g57ring;
pub mod libart_base;
mod lock_owner;
mod park;
mod pi;
pub mod psi;
mod run_queue;
#[cfg(feature = "snapshot")]
pub mod snapshot;
mod softirqd;
mod stop_machine;
pub mod syscall_hist;
pub mod syscall_site;
mod task;
mod task_api;
#[cfg(feature = "snapshot")]
mod task_registry;
pub mod tf_arm;
mod timer_api;
pub mod timer_suspend;
mod timers;
mod tracing_hooks;
mod wait_queue;

pub mod completion;
pub mod freezer;
pub mod future;

pub use self::{
    api::{sleep, sleep_until, yield_now, *},
    completion::wait_for_completion,
    lock_owner::{LockOwner, LockOwnerState, can_optimistic_spin},
    pi::TaskPiHost,
    psi::{StallPopulation, StallResource, register_stall_sink, sample_stalls, stall_guard},
    softirqd::init_current_cpu as init_softirqd_current_cpu,
    stop_machine::{CpuStopWork, stop_one_cpu, stop_one_cpu_nowait},
    timers::{CancelResult, Expiration, Timer, TimerControl, TimerHandler},
    tracing_hooks::register_sched_trace_hooks,
};

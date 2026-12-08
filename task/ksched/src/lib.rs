// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

#![cfg_attr(not(test), no_std)]

mod class;
mod classes;
mod clock;
mod config;
mod entity;
mod fair_tree;
mod owner;
mod pelt;
mod policy;
mod ready_list;
mod scheduler;
unittest::path_mod_test!(
    /// Kernel unit tests for Stop, Deadline, RT, Fair, and Idle arbitration.
    ///
    /// Deadline `set_attr` requires a valid `DlParams`. Stop and Idle reject
    /// `set_attr`.
    mod tests,
    "../ut-tests/scheduler.rs"
);

unittest::path_mod_test!(mod tests_fair_tree, "../ut-tests/fair_tree.rs");
unittest::path_mod_test!(mod tests_fair_balance, "../ut-tests/fair_balance.rs");

extern crate alloc;

pub use class::{Decision, EnqueueKind, LeaveReason, UpdateKind};
pub use clock::RqClock;
pub use config::{
    DEFAULT_RR_SLICE_NS, DEFAULT_RT_PERIOD_NS, DEFAULT_RT_RUNTIME_NS, DEFAULT_SLICE_NS,
    set_wake_protect_ns,
};
pub use entity::{KernelClass, SchedTask};
pub use owner::SharedOwner;
pub use pelt::PeltAvg;
pub use policy::{DlParams, Nice, RtPrio, SchedAttr, SchedClass, SchedError, SchedPolicy};
pub use scheduler::{FairBalanceStats, Scheduler};

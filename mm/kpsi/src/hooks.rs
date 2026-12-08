// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Wiring the accounting core to the kernel's stall producers and MM stack.
//!
//! `kpsi` cannot be a dependency of `ktask` (`kpsi -> ksync -> ktask` would be
//! a cycle), so the direction is reversed: [`install`] registers this crate's
//! forwarder as `ktask`'s stall sink, enables page-cache reclaim registration,
//! and starts the periodic sampling worker.
//!
//! # Why one worker
//!
//! Linux folds PSI averages from a 2s delayed work item and reclaims from
//! kswapd. Both need sleepable task context here: [`crate::account::update`]
//! takes mutexes and wakes poll waiters, and page-cache reclaim takes mapping
//! index mutexes. One kernel thread does both in sequence, so a sample always
//! sees the stalls billed up to its own instant.

use alloc::string::String;

use klazy::Once;
use ktime_types::TimeSpan;

use crate::{
    account::{self, Resource, SAMPLE_PERIOD_NS, StallKind},
    provider::MmReclaim,
    reclaim,
};

/// Guards the one-shot worker spawn against repeated [`install`] calls.
static WORKER: Once<()> = Once::new();

/// Connects PSI to the scheduler stall sampler and the memory-management stack.
///
/// Idempotent: the sink, the reclaim registration and the worker are each
/// installed once. Call from the PSI consumer's init (the procfs pressure
/// registration) in task context, before the workload to be observed.
///
/// A `psi=0` token on the kernel command line disables installation entirely
/// (Linux's `psi=` boot parameter); `psi=1` or absence leaves it enabled.
pub fn install() {
    if !psi_enabled_on_cmdline() {
        return;
    }
    ktask::register_stall_sink(forward_stall);
    pagecache::reclaim::enable();
    crate::direct_reclaim::install();
    WORKER.call_once(|| {
        ktask::spawn_with_name(sample_loop, String::from("kpsid"));
    });
}

/// Honors the `psi=` boot parameter: `psi=0` disables, anything else enables.
fn psi_enabled_on_cmdline() -> bool {
    let Some(cmdline) = khal::cmdline() else {
        return true;
    };
    for token in cmdline.split_ascii_whitespace() {
        if let Some(value) = token.strip_prefix("psi=") {
            return value != "0";
        }
    }
    true
}

/// Accumulates one stall delta pushed by the scheduler sampler.
///
/// Runs with IRQs masked and possibly under the sampler's spinlock, so it only
/// reaches [`account::record_stall`], a relaxed atomic add.
fn forward_stall(
    resource: ktask::StallResource,
    population: ktask::StallPopulation,
    duration_ns: u64,
) {
    let resource = match resource {
        ktask::StallResource::Memory => Resource::Memory,
        ktask::StallResource::Cpu => Resource::Cpu,
        ktask::StallResource::Io => Resource::Io,
    };
    let kind = match population {
        ktask::StallPopulation::Some => StallKind::Some,
        ktask::StallPopulation::Full => StallKind::Full,
    };
    account::record_stall(resource, kind, duration_ns);
}

/// Periodic sampling and reclaim pass; never returns.
///
/// Sleeps first so boot-time registration cost is not charged to the first
/// window, and so the allocator is ready before the first reclaim pass.
fn sample_loop() {
    let period = TimeSpan::from_nanos(SAMPLE_PERIOD_NS);
    loop {
        ktask::sleep(period);
        // Bill the scheduler's armed intervals before folding averages, so a
        // stall still in progress contributes to this window.
        ktask::sample_stalls();
        let now_ns = account::now_ns();
        account::update(now_ns);
        crate::memcg::update(now_ns);
        reclaim::check(&MmReclaim);
        // Byte-heap pressure is independent of page watermarks: reclaim VFS
        // dentry/inode metadata when the byte allocator runs low.
        crate::heap_reclaim::check();
        crate::heap_diag::snapshot();
    }
}

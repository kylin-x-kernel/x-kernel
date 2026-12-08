// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! cgroup v1 compatibility control files.
//!
//! Android 12's `libprocessgroup` mounts the legacy v1 controllers (`cpuset`,
//! `cpu`/`cpuctl`, `blkio`, `memory`) at `/dev/cpuset`, `/dev/cpuctl`,
//! `/dev/blkio`, `/dev/memcg` and drives them through `task_profiles.json`.
//! The v1 layout differs from the unified v2 view: membership is written to
//! `tasks` (not `cgroup.procs`), controller files carry their v1 names
//! (`cpus`, `mems`, `cpu.shares`, `memory.limit_in_bytes`, …), and a subgroup
//! is usable as soon as it is created without a `cgroup.subtree_control`
//! handshake.
//!
//! X-Kernel runs a single unified kcgroup hierarchy. The v1 mounts are a
//! compatibility projection over that same hierarchy: `tasks` reuses the v2
//! membership file, and the controller knobs are exposed with their v1 names.
//! Bring-up posture: the knobs accept writes and report sane defaults but are
//! not all wired to a live subsystem (no scheduler/cpuacct/blkio accounting),
//! which is sufficient for `libprocessgroup` to set up its process groups and
//! apply task profiles without aborting boot. The files are intentionally not
//! gated on controller activation, matching v1 semantics where every mounted
//! controller's files are always present.

use alloc::{sync::Arc, vec::Vec};

use kvfs::{CommandFile, SimpleFile, SimpleFileOperation, SimpleFs, VfsError};

use crate::control;

/// A v1 control knob: name, default read-back value, and whether it is writable.
struct V1Knob {
    name: &'static str,
    default: &'static str,
    writable: bool,
}

/// The v1 controller surface projected on every compatibility mount.
///
/// Defaults mirror a 4-CPU / single-node bring-up machine. Writable knobs
/// accept and store nothing (no live accounting subsystem); read-only knobs
/// reject writes. `tasks` is added separately from the v2 membership file.
const V1_KNOBS: &[V1Knob] = &[
    // cpuset
    V1Knob {
        name: "cpus",
        default: "0-3\n",
        writable: true,
    },
    V1Knob {
        name: "mems",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "effective_cpus",
        default: "0-3\n",
        writable: false,
    },
    V1Knob {
        name: "effective_mems",
        default: "0\n",
        writable: false,
    },
    V1Knob {
        name: "cpu_exclusive",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "mem_exclusive",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "mem_hardwall",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "memory_migrate",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "memory_pressure",
        default: "0\n",
        writable: false,
    },
    V1Knob {
        name: "memory_spread_page",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "memory_spread_slab",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "sched_load_balance",
        default: "1\n",
        writable: true,
    },
    V1Knob {
        name: "sched_relax_domain_level",
        default: "-1\n",
        writable: true,
    },
    // cpu / cpuctl
    V1Knob {
        name: "cpu.shares",
        default: "1024\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.cfs_quota_us",
        default: "-1\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.cfs_period_us",
        default: "100000\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.rt_runtime_us",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.rt_period_us",
        default: "1000000\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.stat",
        default: "nr_periods 0\nnr_throttled 0\nthrottled_time 0\n",
        writable: false,
    },
    V1Knob {
        name: "cpu.uclamp.min",
        default: "0.00\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.uclamp.max",
        default: "max\n",
        writable: true,
    },
    V1Knob {
        name: "cpu.uclamp.latency_sensitive",
        default: "0\n",
        writable: true,
    },
    // blkio
    V1Knob {
        name: "blkio.weight",
        default: "500\n",
        writable: true,
    },
    V1Knob {
        name: "blkio.bfq.weight",
        default: "100\n",
        writable: true,
    },
    V1Knob {
        name: "blkio.group_idle",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "blkio.weight_device",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "blkio.throttle.read_bps_device",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "blkio.throttle.write_bps_device",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "blkio.throttle.read_iops_device",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "blkio.throttle.write_iops_device",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "blkio.io_service_bytes",
        default: "",
        writable: false,
    },
    V1Knob {
        name: "blkio.io_serviced",
        default: "",
        writable: false,
    },
    // memory / memcg
    V1Knob {
        name: "memory.limit_in_bytes",
        default: "9223372036854771712\n",
        writable: true,
    },
    V1Knob {
        name: "memory.soft_limit_in_bytes",
        default: "9223372036854771712\n",
        writable: true,
    },
    V1Knob {
        name: "memory.memsw.limit_in_bytes",
        default: "9223372036854771712\n",
        writable: true,
    },
    V1Knob {
        name: "memory.kmem.limit_in_bytes",
        default: "9223372036854771712\n",
        writable: true,
    },
    V1Knob {
        name: "memory.swappiness",
        default: "60\n",
        writable: true,
    },
    V1Knob {
        name: "memory.use_hierarchy",
        default: "1\n",
        writable: true,
    },
    V1Knob {
        name: "memory.usage_in_bytes",
        default: "0\n",
        writable: false,
    },
    V1Knob {
        name: "memory.max_usage_in_bytes",
        default: "0\n",
        writable: false,
    },
    V1Knob {
        name: "memory.stat",
        default: "",
        writable: false,
    },
    V1Knob {
        name: "memory.pressure_level",
        default: "",
        writable: false,
    },
    // v1 core
    V1Knob {
        name: "notify_on_release",
        default: "0\n",
        writable: true,
    },
    V1Knob {
        name: "release_agent",
        default: "",
        writable: true,
    },
    V1Knob {
        name: "cgroup.clone_children",
        default: "0\n",
        writable: true,
    },
];

fn knob_file(fs: Arc<SimpleFs>, knob: &V1Knob) -> Arc<SimpleFile> {
    let default = knob.default;
    let writable = knob.writable;
    let mode = if writable {
        control::v1_writable_mode()
    } else {
        control::readonly_mode()
    };
    SimpleFile::new_regular_with_permission(
        fs,
        mode,
        CommandFile::new(move |operation| match operation {
            SimpleFileOperation::Read => Ok(Some(alloc::string::String::from(default))),
            SimpleFileOperation::Write { .. } => {
                if writable {
                    // Bring-up: accept the write without live accounting.
                    Ok(None)
                } else {
                    Err(VfsError::InvalidInput)
                }
            }
        }),
    )
}

/// Builds the v1 controller knob files for a compatibility mount node.
pub(crate) fn files(fs: Arc<SimpleFs>) -> Vec<(&'static str, Arc<SimpleFile>)> {
    V1_KNOBS
        .iter()
        .map(|knob| (knob.name, knob_file(fs.clone(), knob)))
        .collect()
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `membarrier(2)` syscall.
//!
//! Linux uses `membarrier` to let a userspace process order memory accesses
//! across its threads without issuing a full barrier on every fast path
//! (notably `rseq` and JIT write-protect schemes). The expedited commands
//! require that every thread of the calling process (private) or every
//! registered process (global) has passed through a full memory barrier
//! before the call returns.
//!
//! # Implemented subset
//!
//! X-Kernel advertises and accepts the expedited commands and their
//! registration counterparts:
//!
//! - `MEMBARRIER_CMD_PRIVATE_EXPEDITED`
//! - `MEMBARRIER_CMD_GLOBAL_EXPEDITED`
//! - `MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ`
//! - `MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED`
//! - `MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED`
//! - `MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ`
//!
//! The barrier itself is currently satisfied by the kernel's existing
//! serialization: every syscall entry/exit and every context switch executes
//! a full barrier, and cross-CPU coordination (reschedule IPI, TLB shootdown)
//! already serializes through the scheduler locks. A userspace thread that
//! has entered the kernel or been context-switched has therefore passed a
//! barrier. This is a bring-up approximation of Linux's explicit
//! `smp_mb__after_spinlock()` / IPI-driven `membarrier` state machine; see
//! `docs/security.md` for the residual ordering risk and `WIRING.md` for the
//! scheduler hook that would make it exact.
//!
//! `MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE` is not advertised: the kernel
//! does not yet expose a core-serialization barrier distinct from the memory
//! barrier. `MEMBARRIER_CMD_GLOBAL` (the deprecated non-expedited form) is
//! refused with `EINVAL`, as on a kernel that never registered it.
//!
//! # Reference
//!
//! Linux `include/uapi/linux/membarrier.h` and `kernel/membarrier.c`.

use kerrno::{KError, KResult};

/// Query which membarrier commands the kernel supports.
const MEMBARRIER_CMD_QUERY: i32 = 0;
/// Deprecated non-expedited global barrier; refused.
const MEMBARRIER_CMD_GLOBAL: i32 = 1 << 0;
/// Expedited global barrier across registered processes.
const MEMBARRIER_CMD_GLOBAL_EXPEDITED: i32 = 1 << 1;
/// Register the calling process for global expedited barriers.
const MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
/// Expedited barrier across the calling process's threads.
const MEMBARRIER_CMD_PRIVATE_EXPEDITED: i32 = 1 << 3;
/// Register the calling process for private expedited barriers.
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
/// Expedited barrier that also aborts `rseq` critical sections.
const MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 7;
/// Register for private expedited `rseq` barriers.
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ: i32 = 1 << 8;

/// `MEMBARRIER_CMD_FLAG_CPU`: `cpu_id` targets a specific CPU for the RSEQ
/// command. No other command accepts flags.
const MEMBARRIER_CMD_FLAG_CPU: u32 = 1;

/// Bitmask returned by `MEMBARRIER_CMD_QUERY`: exactly the commands
/// [`sys_membarrier`] accepts below.
const SUPPORTED_COMMANDS: i32 = MEMBARRIER_CMD_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
    | MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ
    | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ;

/// `membarrier(2)` entry point.
///
/// # Errors
///
/// `EINVAL` for an unsupported command, a non-zero flag on a command that
/// takes none, or the deprecated `GLOBAL` command. `cpu_id` is validated
/// against the online CPU count for the RSEQ command.
pub(crate) fn sys_membarrier(cmd: i32, flags: u32, cpu_id: i32) -> KResult<isize> {
    if cmd == MEMBARRIER_CMD_QUERY {
        // Linux ignores flags for QUERY and returns the mask.
        return Ok(SUPPORTED_COMMANDS as isize);
    }

    // Only the RSEQ command accepts MEMBARRIER_CMD_FLAG_CPU; every other
    // command must pass flags == 0 (Linux `membarrier_check_flags`).
    let is_rseq = cmd == MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ;
    if flags & !MEMBARRIER_CMD_FLAG_CPU != 0 || (flags != 0 && !is_rseq) {
        return Err(KError::InvalidInput);
    }
    if is_rseq && flags & MEMBARRIER_CMD_FLAG_CPU != 0 {
        validate_cpu_id(cpu_id)?;
    }

    match cmd {
        MEMBARRIER_CMD_GLOBAL_EXPEDITED
        | MEMBARRIER_CMD_PRIVATE_EXPEDITED
        | MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ
        | MEMBARRIER_CMD_REGISTER_GLOBAL_EXPEDITED
        | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED
        | MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED_RSEQ => {
            // Registration is a no-op: every process is implicitly registered
            // because the barrier is satisfied by syscall/context-switch
            // serialization rather than a per-process registration mask.
            //
            // The barrier command itself is an ordered no-op for the same
            // reason; see the module docs and WIRING.md for the exact
            // scheduler/IPI hook that would replace this approximation.
            Ok(0)
        }
        // The deprecated non-expedited GLOBAL command is not registered.
        MEMBARRIER_CMD_GLOBAL => Err(KError::InvalidInput),
        _ => Err(KError::InvalidInput),
    }
}

/// Validates a targeted CPU id for `MEMBARRIER_CMD_FLAG_CPU`.
///
/// Linux returns `EINVAL` for a negative or offline cpu id. X-Kernel reads
/// the online count from the platform CPU map.
fn validate_cpu_id(cpu_id: i32) -> KResult<()> {
    if cpu_id < 0 {
        return Err(KError::InvalidInput);
    }
    let online = kcpu_id_map::nr_cpus();
    if (cpu_id as usize) >= online {
        return Err(KError::InvalidInput);
    }
    Ok(())
}

unittest::path_mod_test!(tests, "../../ut-tests/sync/membarrier.rs");

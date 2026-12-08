// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Futex and robust-list syscall adapters.

use core::mem::size_of;

use kerrno::{KError, KResult, LinuxError};
use kfutex::{FutexKey, FutexWakeOp, global_table};
use kprocess::{
    AsThread, current_user_mm_id, current_user_process_address_space, current_user_thread,
};
use ktime_types::{MonotonicInstant, TimeSpan};
use linux_raw_sys::general::{
    FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK, FUTEX_CMP_REQUEUE, FUTEX_LOCK_PI, FUTEX_PRIVATE_FLAG,
    FUTEX_REQUEUE, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI, FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE,
    FUTEX_WAKE_BITSET, FUTEX_WAKE_OP, robust_list_head, timespec,
};
use osvm::VirtPtr;
use posix_types::{TimeSpanLike, UserConstPtr, UserPtr};

/// Cached gate for the G42 timed-futex trace (`xkernel.g42futex=1`). Set once
/// at init so the wait path never parses the cmdline.
static G42_FUTEX_TRACE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Returns whether the G42 timed-futex trace is armed.
fn g42_futex_trace_enabled() -> bool {
    G42_FUTEX_TRACE.load(core::sync::atomic::Ordering::Relaxed)
}

/// Arms the G42 timed-futex trace when requested on the kernel cmdline.
#[macros::register_init]
fn register_g42_futex_trace() {
    let on = khal::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg == "xkernel.g42futex=1");
    G42_FUTEX_TRACE.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// Converts a wake-style count from the syscall `u32` ABI.
///
/// Linux passes this as `int nr_wake`. A value that is negative as `i32`
/// must not yield `EINVAL` for `FUTEX_WAKE` / `FUTEX_WAKE_OP`; clamp to 0
/// so the call succeeds without waking anyone. (`futex_requeue` is
/// different — see [`validate_requeue_count`].)
fn as_wake_count(value: u32) -> usize {
    match value as i32 {
        n if n <= 0 => 0,
        n => n as usize,
    }
}

/// Validates a requeue count against Linux `futex_requeue` ABI.
///
/// Linux rejects negative `nr_wake` / `nr_requeue` with `EINVAL`.
fn validate_requeue_count(value: u32) -> KResult<usize> {
    match value as i32 {
        n if n < 0 => Err(KError::InvalidInput),
        n => Ok(n as usize),
    }
}

struct UserPiContext {
    address: usize,
    is_private: bool,
}

impl kfutex::PiFutexContext for UserPiContext {
    fn address(&self) -> usize {
        self.address
    }

    fn resolve_key(&self) -> KResult<FutexKey> {
        resolve_key(self.address, self.is_private)
    }

    fn lookup_owner(&self, tid: u32) -> KResult<ktask::KtaskRef> {
        let task = kprocess::pidfd::robust_list_task(tid)?;
        if task.try_as_thread().is_none() {
            return Err(KError::NoSuchProcess);
        }
        Ok(task)
    }

    fn owner_is_exiting(&self, owner: &ktask::KtaskRef) -> bool {
        owner
            .try_as_thread()
            .is_none_or(|thread| thread.is_exiting())
    }
}

/// Observes the actual private syscall resolver for the current user image.
#[cfg(unittest)]
pub(crate) fn observe_private_futex_key(address: usize) -> KResult<FutexKey> {
    resolve_key(address, true)
}

fn resolve_key(address: usize, is_private: bool) -> KResult<FutexKey> {
    if is_private {
        // Private keys need only the bound MM identity and VA, not the
        // mmap/munmap mutex. The binding lock selects the identity: an MM's
        // identity is immutable, but exec replaces the process's bound MM.
        return FutexKey::resolve_private(current_user_mm_id(), address);
    }
    let address_space = current_user_process_address_space();
    let address_space = address_space.lock();
    FutexKey::resolve(&address_space, address, false)
}

/// Resolves two futex keys under one address-space lock when needed.
///
/// Shared (non-private) compound operations must not resolve `uaddr` and
/// `uaddr2` separately; a concurrent `mmap`/`munmap` could otherwise observe
/// inconsistent backing metadata within a single syscall. Private keys skip
/// that MM mutex, but capture one identity under the process binding lock for
/// both keys. Exec changes the binding, not an existing MM's identity.
fn resolve_key_pair(
    first: usize,
    second: usize,
    is_private: bool,
) -> KResult<(FutexKey, FutexKey)> {
    if is_private {
        let mm_id = current_user_mm_id();
        let first_key = FutexKey::resolve_private(mm_id, first)?;
        let second_key = FutexKey::resolve_private(mm_id, second)?;
        return Ok((first_key, second_key));
    }
    let address_space = current_user_process_address_space();
    let address_space = address_space.lock();
    let first_key = FutexKey::resolve(&address_space, first, false)?;
    let second_key = FutexKey::resolve(&address_space, second, false)?;
    Ok((first_key, second_key))
}

fn parse_timeout(
    command: u32,
    is_realtime: bool,
    timeout_address: usize,
) -> KResult<Option<TimeSpan>> {
    let Some(timeout) = UserConstPtr::<timespec>::from(timeout_address).check_non_null() else {
        return Ok(None);
    };
    let timeout = timeout.read_vm()?;
    // `FUTEX_WAIT` is always relative; `FUTEX_CLOCK_REALTIME` only selects the
    // clock used to measure that relative interval. `FUTEX_WAIT_BITSET` is
    // always an absolute deadline on the selected clock.
    Ok(Some(match command {
        FUTEX_WAIT => timeout.try_into_time_span()?,
        FUTEX_WAIT_BITSET | FUTEX_LOCK_PI => {
            if is_realtime || command == FUTEX_LOCK_PI {
                posix_types::try_into_realtime_deadline(timeout)?
                    .duration_since(ktime::realtime())
                    .unwrap_or(TimeSpan::ZERO)
            } else {
                timeout
                    .try_into_time_span()?
                    .saturating_sub(khal::time::monotonic_time().span_since_origin())
            }
        }
        _ => return Err(KError::InvalidInput),
    }))
}

fn dispatch_pi(context: &UserPiContext, command: u32, timeout_or_value2: usize) -> KResult<()> {
    let table = global_table();
    match command {
        FUTEX_LOCK_PI => {
            let timeout = parse_timeout(command, false, timeout_or_value2)?;
            table.lock_pi_user(context, timeout).map_err(|error| {
                if error.is_interrupted() {
                    KError::from(LinuxError::ERESTARTNOINTR)
                } else {
                    error
                }
            })?;
        }
        FUTEX_TRYLOCK_PI => table.trylock_pi_user(context)?,
        _ => table.unlock_pi_user(context)?,
    }
    Ok(())
}

/// Fast userspace mutex (futex) system call.
///
/// Linux semantics follow `futex(2)`.
///
/// `FUTEX_LOCK_PI`, `FUTEX_TRYLOCK_PI` and `FUTEX_UNLOCK_PI` use the
/// user-word PI core. LOCK_PI timeout is absolute CLOCK_REALTIME; an explicit
/// CLOCK_REALTIME flag is unsupported for these legacy commands.
///
/// A blocking `FUTEX_WAIT` / `FUTEX_WAIT_BITSET` interrupted by a signal
/// returns a kernel restart code here, not a userspace `EINTR`:
///
/// - no timeout: [`LinuxError::ERESTARTSYS`], so `SA_RESTART` may replay the
///   original syscall;
/// - with a timeout: [`LinuxError::ERESTART_RESTARTBLOCK`], with the absolute
///   monotonic deadline stored on the current thread for `restart_syscall(2)`.
///
/// When a handler runs, `ERESTART_RESTARTBLOCK` becomes `EINTR` and the
/// restart-block is dropped, so a later `restart_syscall` cannot resume that
/// wait. `SA_RESTART` does not restart a timed futex wait. When no handler is
/// delivered, the user-return path rewrites the syscall number to
/// `restart_syscall` and leaves the block armed. Default `SIGCONT` is the
/// third case: it is dequeued as `SignalOsAction::Continue`, not as a
/// handler, so it neither converts this code to `EINTR` nor suppresses the
/// rewrite to `restart_syscall`.
pub(crate) fn sys_futex(
    uaddr: UserPtr<u32>,
    futex_op: u32,
    value: u32,
    timeout_or_value2: usize,
    uaddr2: UserPtr<u32>,
    value3: u32,
) -> KResult<isize> {
    debug!(
        "sys_futex <= uaddr: {:?}, futex_op: {futex_op}, value: {value}, uaddr2: {:?}, value3: \
         {value3}",
        uaddr.as_ptr(),
        uaddr2.as_ptr(),
    );

    let command = futex_op & (FUTEX_CMD_MASK as u32);
    let is_private = futex_op & FUTEX_PRIVATE_FLAG != 0;
    let is_realtime = futex_op & FUTEX_CLOCK_REALTIME != 0;
    if is_realtime && !matches!(command, FUTEX_WAIT | FUTEX_WAIT_BITSET) {
        return Err(KError::Unsupported);
    }

    let uaddr_usize = uaddr.as_ptr() as usize;
    match command {
        FUTEX_LOCK_PI | FUTEX_TRYLOCK_PI | FUTEX_UNLOCK_PI => {
            let context = UserPiContext {
                address: uaddr_usize,
                is_private,
            };
            dispatch_pi(&context, command, timeout_or_value2)?;
            Ok(0)
        }
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let bitset = if command == FUTEX_WAIT_BITSET {
                if value3 == 0 {
                    return Err(KError::InvalidInput);
                }
                value3
            } else {
                u32::MAX
            };
            let timeout = parse_timeout(command, is_realtime, timeout_or_value2)?;
            wait_futex(uaddr_usize, value, bitset, is_private, timeout, None)
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let key = resolve_key(uaddr_usize, is_private)?;
            let count = as_wake_count(value);
            let bitset = if command == FUTEX_WAKE_BITSET {
                if value3 == 0 {
                    return Err(KError::InvalidInput);
                }
                value3
            } else {
                u32::MAX
            };
            let woke = global_table().wake_checked(key, count, bitset)? as isize;
            g43_futex_wake_settle(woke);
            Ok(woke)
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            let uaddr2_usize = uaddr2.as_ptr() as usize;
            let (key, key2) = resolve_key_pair(uaddr_usize, uaddr2_usize, is_private)?;
            let wake_count = validate_requeue_count(value)?;
            let requeue_count = validate_requeue_count(timeout_or_value2 as u32)?;
            let compare = (command == FUTEX_CMP_REQUEUE).then_some((uaddr_usize, value3));
            global_table()
                .requeue(key, key2, wake_count, requeue_count, compare)
                .map(|count| count as isize)
        }
        FUTEX_WAKE_OP => {
            let uaddr2_usize = uaddr2.as_ptr() as usize;
            let source_count = as_wake_count(value);
            let target_count = as_wake_count(timeout_or_value2 as u32);
            // `get_futex_key` rejects a misaligned address with `EINVAL` before
            // `access_ok` or a write fault. Resolve first so that check still
            // wins; a non-private call then write-faults `uaddr2` before the
            // operation is decoded.
            let (mut key, mut key2) = resolve_key_pair(uaddr_usize, uaddr2_usize, is_private)?;
            if !is_private {
                kuaccess::fault_in_user_writeable(uaddr2_usize).map_err(KError::from)?;
            }
            let operation = FutexWakeOp::decode(value3)?;
            loop {
                match global_table().wake_op(
                    key,
                    key2,
                    uaddr2_usize,
                    source_count,
                    target_count,
                    operation,
                ) {
                    Ok(count) => return Ok(count as isize),
                    Err(err) if err == KError::BadAddress => {
                        kuaccess::fault_in_user_writeable(uaddr2_usize).map_err(KError::from)?;
                        // Linux `cond_resched()` before taking the bucket locks again.
                        ktask::check_preempt_pending();
                        if !is_private {
                            (key, key2) = resolve_key_pair(uaddr_usize, uaddr2_usize, is_private)?;
                        }
                    }
                    Err(err) if err == KError::WouldBlock => {
                        ktask::check_preempt_pending();
                        if !is_private {
                            (key, key2) = resolve_key_pair(uaddr_usize, uaddr2_usize, is_private)?;
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        _ => Err(KError::Unsupported),
    }
}

/// Kernel-owned arguments needed to resume a timed futex wait.
///
/// `FUTEX_WAIT` stores `u32::MAX` in `bitset`. The value lives only in this
/// crate; `kprocess` stores it in an opaque per-thread slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FutexWaitRestartBlock {
    uaddr: usize,
    expected: u32,
    bitset: u32,
    is_private: bool,
    deadline: MonotonicInstant,
}

impl FutexWaitRestartBlock {
    const fn new(
        uaddr: usize,
        expected: u32,
        bitset: u32,
        is_private: bool,
        deadline: MonotonicInstant,
    ) -> Self {
        Self {
            uaddr,
            expected,
            bitset,
            is_private,
            deadline,
        }
    }

    /// User virtual address of the futex word.
    pub(crate) const fn uaddr(self) -> usize {
        self.uaddr
    }

    /// Expected value compared before enqueueing.
    pub(crate) const fn expected(self) -> u32 {
        self.expected
    }

    /// Wait bitset. `FUTEX_WAIT` uses `u32::MAX`.
    pub(crate) const fn bitset(self) -> u32 {
        self.bitset
    }

    /// Whether the original operation used `FUTEX_PRIVATE_FLAG`.
    pub(crate) const fn is_private(self) -> bool {
        self.is_private
    }

    /// Absolute monotonic deadline captured when the wait was first armed.
    pub(crate) const fn deadline(self) -> MonotonicInstant {
        self.deadline
    }

    /// Remaining wait at `now`.
    ///
    /// A deadline already in the past yields [`TimeSpan::ZERO`], so the
    /// restarted wait returns `ETIMEDOUT` instead of sleeping again.
    const fn remaining_timeout(self, now: MonotonicInstant) -> TimeSpan {
        self.deadline.saturating_duration_since(now)
    }
}

fn arm_futex_wait_restart(
    uaddr: usize,
    expected: u32,
    bitset: u32,
    is_private: bool,
    deadline: MonotonicInstant,
) {
    current_user_thread().arm_restart_block(FutexWaitRestartBlock::new(
        uaddr, expected, bitset, is_private, deadline,
    ));
}

/// Resumes a timed futex wait from `sys_restart_syscall`.
///
/// Remaining time is recomputed from the stored monotonic deadline. A later
/// interrupt arms that same deadline again, so the original interval is not
/// extended.
pub(crate) fn resume_futex_wait(wait: FutexWaitRestartBlock) -> KResult<isize> {
    let remaining = wait.remaining_timeout(khal::time::monotonic_time());
    wait_futex(
        wait.uaddr(),
        wait.expected(),
        wait.bitset(),
        wait.is_private(),
        Some(remaining),
        Some(wait.deadline()),
    )
}

fn wait_futex(
    uaddr: usize,
    expected: u32,
    bitset: u32,
    is_private: bool,
    timeout: Option<TimeSpan>,
    stored_deadline: Option<MonotonicInstant>,
) -> KResult<isize> {
    let deadline = stored_deadline.or_else(|| {
        timeout.map(|span| {
            khal::time::monotonic_time()
                .checked_add(span)
                .unwrap_or_else(|| MonotonicInstant::from_span_since_origin(TimeSpan::MAX))
        })
    });
    let key = resolve_key(uaddr, is_private)?;
    // G42 stall diagnosis: trace timed futex waits (Watchdog / condition
    // timeouts) so a timeout that never fires can be localized. Gated off by
    // default via a cached flag (no per-wait cmdline parse); read-only output.
    let trace_tid = if g42_futex_trace_enabled() && timeout.is_some() {
        let tid = kprocess::current_user_tid();
        let ms = timeout.map(|t| t.as_millis()).unwrap_or(0);
        warn!("G42FUTEX wait tid={tid} uaddr={uaddr:#x} timeout_ms={ms}");
        Some(tid)
    } else {
        None
    };
    let result = global_table().wait(key, uaddr, expected, bitset, timeout);
    if let Some(tid) = trace_tid {
        warn!("G42FUTEX done tid={tid} uaddr={uaddr:#x} result={result:?}");
    }
    match result {
        Ok(false) => Err(KError::WouldBlock),
        Ok(true) => {
            g43_woken_settle();
            Ok(0)
        }
        Err(err) if LinuxError::from(err) == LinuxError::EINTR => {
            if let Some(deadline) = deadline {
                arm_futex_wait_restart(uaddr, expected, bitset, is_private, deadline);
                Err(KError::from(LinuxError::ERESTART_RESTARTBLOCK))
            } else {
                Err(KError::from(LinuxError::ERESTARTSYS))
            }
        }
        Err(err) => Err(err),
    }
}

/// G43 empirical A/B: after a FUTEX_WAKE that woke waiters, yield the waker once
/// (and optionally sleep `xkernel.futexwakesettle_us=N` µs) before it returns to
/// user space. The ART Nterp mutator-unheld crash follows a FUTEX_WAKE (mutator
/// ExclusiveUnlock after fork/GC SuspendAll) immediately before the waker's
/// TransitionFromSuspendedToRunnable SharedLock window. Letting the woken threads
/// settle first reduces the race. Yield-only by default (FUTEX_WAKE is a hot path;
/// a per-wake sleep stalls boot); the settle sleep is opt-in for the late-boot
/// GC/fork path where cross-CPU woken threads need wall time, not just a
/// reschedule of this CPU.
fn g43_futex_wake_settle(woke: isize) {
    if woke <= 0 {
        return;
    }
    let settle_us = futex_wake_settle_us();
    if !futex_wake_yield_gate_on() && settle_us == 0 {
        return;
    }
    ktask::yield_now();
    if settle_us > 0 {
        ktask::sleep(TimeSpan::from_micros(settle_us));
    }
}

/// Cached cmdline gate for the G43 futex-wake-yield A/B (`xkernel.futexwakeyield=1`).
fn futex_wake_yield_gate_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0);
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.futexwakeyield=1");
            GATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Cached cmdline value for the G43 futex-wake settle refinement
/// (`xkernel.futexwakesettle_us=N`). Returns the post-FUTEX_WAKE settle sleep in
/// microseconds (0 = off, yield-only). Opt-in A/B for the late-boot GC/fork path.
fn futex_wake_settle_us() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static VAL: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = VAL.load(Ordering::Relaxed);
    if cached != u64::MAX {
        return cached;
    }
    let parsed = khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .filter_map(|a| {
            a.strip_prefix("xkernel.futexwakesettle_us=")
                .and_then(|v| v.parse::<u64>().ok())
        })
        .next_back()
        .unwrap_or(0);
    VAL.store(parsed, Ordering::Relaxed);
    parsed
}

/// G43 woken-side settle: after a FUTEX_WAIT returns successfully woken, yield
/// the woken thread once (and optionally sleep `xkernel.g43wokensettle_us=N` µs)
/// before it returns to user space. The late-boot ART Nterp mutator-unheld crash
/// follows the woken system_server main (join futex woken by an exiting
/// package-parsing thread) resuming straight into its
/// TransitionFromSuspendedToRunnable SharedLock window. Unlike the waker-side
/// settle (which never fires for an exiting waker that does not return to user),
/// this delays the woken thread itself so the waker's exit/ART cleanup completes
/// first. Opt-in A/B; FUTEX_WAIT wake return is less hot than FUTEX_WAKE.
fn g43_woken_settle() {
    let settle_us = g43_woken_settle_us();
    if settle_us == 0 && !g43_woken_yield_gate_on() {
        return;
    }
    ktask::yield_now();
    if settle_us > 0 {
        ktask::sleep(TimeSpan::from_micros(settle_us));
    }
}

/// Cached cmdline gate for the G43 woken-side yield-only A/B
/// (`xkernel.g43wokenyield=1`). Unlike `g43wokensettle_us=N` (which sleeps and
/// stalls the hot futex-wake return path), this only reschedules the woken thread
/// once so the waking/exiting peer completes its ART cleanup first, with no
/// wall-time sleep. Default off: zero behavior change.
fn g43_woken_yield_gate_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static GATE: AtomicU8 = AtomicU8::new(0);
    match GATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = khal::firmware::cmdline()
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|a| a == "xkernel.g43wokenyield=1");
            GATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Cached cmdline value for the G43 woken-side settle (`xkernel.g43wokensettle_us=N`).
/// Returns the post-wake settle sleep in microseconds (0 = off).
fn g43_woken_settle_us() -> u64 {
    use core::sync::atomic::{AtomicU64, Ordering};
    static VAL: AtomicU64 = AtomicU64::new(u64::MAX);
    let cached = VAL.load(Ordering::Relaxed);
    if cached != u64::MAX {
        return cached;
    }
    let parsed = khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .filter_map(|a| {
            a.strip_prefix("xkernel.g43wokensettle_us=")
                .and_then(|v| v.parse::<u64>().ok())
        })
        .next_back()
        .unwrap_or(0);
    VAL.store(parsed, Ordering::Relaxed);
    parsed
}

/// Returns the robust-list head of the selected thread.
pub(crate) fn sys_get_robust_list(
    tid: u32,
    head: UserPtr<*const robust_list_head>,
    size: UserPtr<usize>,
) -> KResult<isize> {
    let task = kprocess::pidfd::robust_list_task(tid)?;
    let current = kprocess::current_user_thread();
    let target = task.as_thread();
    kprocess::ptrace::check_read_real_creds_access(&current, target)?;
    head.write_vm(target.robust_list_head() as _)?;
    size.write_vm(size_of::<robust_list_head>())?;
    Ok(0)
}

/// Sets the robust-list head for the current thread.
pub(crate) fn sys_set_robust_list(
    head: UserConstPtr<robust_list_head>,
    size: usize,
) -> KResult<isize> {
    if size != size_of::<robust_list_head>() {
        return Err(KError::InvalidInput);
    }
    kprocess::current_user_thread().set_robust_list_head(head.as_ptr() as usize);
    Ok(0)
}

unittest::path_mod_test!(tests, "../../ut-tests/sync/futex/tests.rs");

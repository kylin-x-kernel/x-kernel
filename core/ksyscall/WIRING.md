# core/ksyscall — integration wiring needed

This crate implements the syscall ABI surfaces for `rseq`, `membarrier` and
seccomp user-notification queries. The pieces below need cooperation from
crates outside this agent's edit scope (`kprocess`, `ktask`, `ksched`,
`ksignal`, `kfd`, `mm/memspace`). They are defined as interfaces here and must
be connected by the integration phase.

## 1. rseq critical-section abort (`sync/rseq.rs`)

Implemented: `sys_rseq` registration/unregistration, a global
`tid -> RseqState` registry, `registered_state(tid)` and `remove(tid)`.

Needed:
- **Abort hook.** On thread preempt, CPU migration, and signal delivery inside
  a critical section, the owner of those paths (`ktask`/`ksched`/`ksignal`)
  must call a new abort routine that:
  1. reads `registered_state(tid)`;
  2. if the thread is inside `rseq_cs` (user `rseq->rseq_cs` non-null), clears
     the user `rseq_cs` pointer (and sets `rseq->cpu_id` appropriately) so the
     userspace abort handler runs;
  3. respects `RSEQ_CS_FLAG_NO_RESTART_ON_*` and the abort signature.
  The user-memory write must go through `kuaccess`/`osvm` in task context.
- **cpu_id publication.** On registration and on migration, write
  `rseq->cpu_id` (and `node_id`) so userspace sees the current CPU.
- **Exit cleanup.** The thread-exit path (`kprocess`) must call `remove(tid)`
  so a reused tid never inherits a stale registration.
- **Preferred end state.** Move `RseqState` onto `kprocess::Thread` for O(1)
  abort and automatic lifetime cleanup; the global registry is a bring-up
  bridge because `Thread` is not editable from this crate.

Until the abort hook lands, a registered critical section is never aborted by
the kernel. This is safe for bring-up (userspace completes it) but does not yet
provide the full rseq guarantee.

## 2. membarrier exact barrier (`sync/membarrier.rs`)

Implemented: QUERY mask and the expedited/registration commands as ordered
no-ops, justified by syscall-entry/exit and context-switch serialization.

Needed for exactness:
- A scheduler/IPI hook (`ktask`/`ksched`/`kipi`) that, on
  `MEMBARRIER_CMD_PRIVATE_EXPEDITED`, forces every running thread of the
  calling process through a full barrier (Linux uses `smp_mb__after_spinlock()`
  plus an IPI-driven runqueue lock pass), and on `GLOBAL_EXPEDITED` does so for
  every registered process.
- `MEMBARRIER_CMD_PRIVATE_EXPEDITED_RSEQ` must additionally invoke the rseq
  abort hook above.
- `SYNC_CORE` requires a distinct core-serialization barrier (e.g.
  `sync_core` IPI); not advertised until available.

Residual risk until wired: the no-op approximation relies on the kernel's
existing barriers; a userspace fast path that never enters the kernel on some
CPU could observe a stale ordering. Documented in `docs/security.md`.

## 3. seccomp USER_NOTIF / TRACE execution (`task/seccomp.rs`)

Implemented: `SECCOMP_GET_NOTIF_SIZES` returns the real UAPI sizes
(`seccomp_notif` 80, `seccomp_notif_resp` 24, `seccomp_data` 64).
`GET_ACTION_AVAIL` still reports `USER_NOTIF`/`TRACE` as `ENOSYS`, and dispatch
fails closed with `ENOSYS` for those decisions.

Needed to execute `USER_NOTIF`:
- **Listener fd.** `SECCOMP_FILTER_FLAG_NEW_LISTENER` must return an anonymous
  inode fd backed by a notification queue, with ioctls
  `SECCOMP_IOCTL_NOTIF_RECV` / `NOTIF_SEND` / `NOTIF_ID_VALID` / `NOTIF_ADDFD`.
  The fd object can live in this crate (model on `kfd_objects::eventfd`), but
  associating the listener with a thread's filter chain requires a field on
  `kprocess::Thread.seccomp()` (not editable here).
- **Block/wake.** On a `Decision::UserNotif`, dispatch must enqueue a
  `seccomp_notif` (id, pid, `seccomp_data`) on the attached listener and block
  the calling thread until a `seccomp_notif_resp` arrives, then apply
  `val`/`error`/`SECCOMP_USER_NOTIF_FLAG_CONTINUE`. Blocking/resume needs
  `ktask` wait queues and `kprocess` thread state.
- **TRACE.** `SECCOMP_RET_TRACE` needs a ptrace tracer handoff (`ksignal`/
  ptrace); without a tracer Linux allows the syscall. Decide and document the
  no-tracer behavior before advertising it.

Until wired, fail-closed `ENOSYS` is intentional and safe; bionic/minijail
policies that only use `ALLOW`/`ERRNO`/`TRAP`/`KILL` already work.
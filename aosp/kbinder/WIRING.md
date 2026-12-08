# kbinder WIRING — provider integration spec

This file is the contract between the Binder core (`aosp/kbinder/src/core.rs`,
provider-agnostic, unit-tested) and the X-Kernel providers. The core talks to the
kernel only through the `Host` effect trait. Some effects are already wired to
real providers in `device.rs`; the rest need the hooks below. Signatures are
normative; invariants and error semantics must hold.

Lock order everywhere: **binder World → host side tables → address spaces →
fd tables** (and binder → wait-queue / poll). The World lock is a sleeping mutex
and must never be held in IRQ/softirq context. Blocking waits release World.

## 1. Host effects (already declared in `core::Host`)

```rust
pub trait Host {
    fn write_receive(&mut self, proc: ProcId, addr: u64, bytes: &[u8]) -> bool;
    fn lookup_fd(&mut self, proc: ProcId, fd: u32) -> Option<FileToken>;
    fn install_fd(&mut self, proc: ProcId, file: FileToken) -> Option<u32>;
    fn close_fd(&mut self, proc: ProcId, fd: u32);
    fn is_alive(&self, proc: ProcId) -> bool;
    fn wake_thread(&mut self, proc: ProcId, tid: Tid);
    fn wake_proc(&mut self, proc: ProcId);
    fn poll_bump(&mut self, proc: ProcId);
    fn nice(&self, proc: ProcId, tid: Tid) -> i32;
    fn set_nice(&mut self, proc: ProcId, tid: Tid, nice: i32);
}
```

### 1.1 write_receive — REAL (wired)
`device.rs` resolves `ProcId → Arc<Process>` (captured at open), then
`Process::address_space()?.lock().write(VirtAddr::from(addr), bytes)`.
- Invariants: target address space alive; `addr..addr+len` mapped writable in the
  target's page table (the binder arena VMA, see §2.1). `MmSpace::write`
  bounds-checks via `contains_range` + `pgtbl.query`.
- Errors: returns `false` on `ESRCH` (no address space) or `EFAULT` (unmapped).
  Never panics. Called with World held; takes the target mm lock (order ok).

### 1.2 lookup_fd / install_fd / close_fd — REAL (landed)
Implemented in `process/kprocess/src/process_files.rs` (kfd is lower-level than
kprocess, so the process-level helpers live in kprocess to avoid a dependency
cycle). They resolve the target leader via `lookup::task(pid)` → `as_thread()` →
`files()` (mirroring `pidfd_getfd`), then use `TaskFiles::get_file/add_file/
close_file`:

```rust
pub fn lookup_fd_in_process(target: &Arc<Process>, fd: i32) -> KResult<Arc<VfsFile>>;
pub fn install_fd_in_process(target: &Arc<Process>, file: Arc<VfsFile>, cloexec: bool) -> KResult<i32>;
pub fn close_fd_in_process(target: &Arc<Process>, fd: i32) -> KResult<()>;
```
- Invariants: target live + leader identity matches (else `ESRCH`); fd-table lock
  taken inside `TaskFiles` after the binder lock; installation reuses SCM_RIGHTS
  ownership (new descriptor, same `Arc<VfsFile>`); the core rolls back every
  installed fd on a later failure via `close_fd_in_process`.
- `device.rs` `KernelHost` maps the core's opaque `FileToken` to `Arc<VfsFile>` in
  a side table and calls these helpers. `TYPE_FD` translation is now real.
- `TYPE_FDA` (fd arrays) and scatter-gather remain deferred (core fails them).

### 1.3 wake_thread / wake_proc — REAL (wired, ktask WaitQueue)
`device.rs` keeps `ProcId → (Tid → Arc<WaitQueue>)`; `wake_thread` calls
`WaitQueue::notify_one(false)`. `wake_proc` selection is done by the core
(`World::wake_proc` picks one idle looper and calls `wake_thread`).
- Context: called with World held; `notify_one(false)` does not yield (no
  resched under lock). IRQ/softirq must not call these (World is sleepable).
- Blocking read (`device::read_blocking`) parks via `World::set_parked`, releases
  World, and `WaitQueue::wait_until_killable(|| !World::read_would_block(..))`.
  The wait is **killable** (K1): a pending fatal signal (`SIGKILL`/`exit_group`)
  ends it and the read returns `EINTR`.
  - Signal-zap wake chain: `wait_until_killable` parks through
    `future::block_on_interruptible`, so the task registers its interrupt waker.
    The signal path (`ksignal` → `ktask::signal_task` → `task.interrupt()`) wakes
    that registration; the wait then observes `current_fatal_signal_pending()`
    and returns `true`. A non-fatal interrupt is consumed and the wait resumes
    (killable, not interruptible, semantics). A plain `Blocked` park would NOT be
    woken by the zap path — that was the original hang.
- **Per-fd close wake (K1)**: `DeviceFileOps::flush` (forwarded by the kvfs
  char-device adapter, called by `VfsFile::close_file` on **every** close) runs
  `World::flush` for this fd's instance: `need_return` + wake parked readers.
  This fires even while another thread holds the file parked in ioctl (so
  `release` is deferred), matching Linux `binder_flush`. Each open has its own
  `ProcId`, so closing one fd does not disturb another fd's instance.
- **Exit / last-close teardown (K1)**: `release_proc` (exit hook + device
  `release`) calls `World::flush` before `World::release`. After the instance is
  removed, `read_would_block` reports "not blocked", `take_need_return` reports
  EOF, and `set_parked` is a safe no-op, so a reader racing the teardown returns
  rather than panicking or parking forever.

### 1.4 poll_bump — REAL (wired, kpoll PollSet)
`device.rs` keeps a `PollSet` per process; `poll_bump` calls `PollSet::wake()`.
`DeviceFileOps::poll`/`register_poll` report `IoEvents::IN` when
`!World::read_would_block`.

### 1.5 nice / set_nice — REAL (EEVDF fair PI via ktask/kprocess)
`KernelHost::nice` reads the target thread's **real** scheduler nice
(`kprocess::task_by_tid(tid).try_as_thread().nice()`), so a caller's
`setpriority` is observed when its priority is lent to a handler.
`KernelHost::set_nice` applies the lent nice to the real scheduler:
`thread.set_nice(NiceValue)` (the value `getpriority` reports) plus
`ktask::set_task_prio(task, nice.fair_scheduler_priority())` (the EEVDF fair
weight). The core computes the target nice in `emit` and restores `saved_nice`
on reply; both now take effect in the scheduler, not a side table.
- EEVDF semantics: a sync call runs at the caller's nice when higher (lower
  value), bounded by the node's min priority; one-way calls leave the node's
  mark. The boost is a fair-class nice change, inherently below the RT ceiling.
- A side table is kept only as a fallback for a TID that is no longer live.
- RT-class donation (RT handler inheriting an RT caller) still uses the
  `krtmutex` PI graph; binder sync-call nice PI is the fair-class path (K2).

## 2. Provider hooks outside the Host trait

### 2.1 Arena VMA lifecycle — NEEDED (posix/mm + memspace; route to core-ABI)
The one-copy receive arena is a user VMA mapped read-only to the process but
written by the kernel via `MmSpace::write`. `World::set_area` records
`(start,size)`; the device must create the VMA on `mmap` of the binder fd.
Required hooks (posix/mm is not owned by the binder agent):

```rust
// Create a read-only-to-user, kernel-writable anonymous VMA backed by pages the
// binder driver allocates. Returns the user VA. size <= MAX_AREA (4 MiB).
pub fn binder_arena_mmap(proc: &Arc<Process>, size: usize) -> KResult<VirtAddr>;
// Destroy on exit/munmap; free backing pages exactly once.
pub fn binder_arena_unmap(proc: &Arc<Process>, start: VirtAddr, size: usize);
```
- fork: Linux binder arena is NOT inherited across fork (the child must mmap its
  own). The VMA must be marked don't-copy / wipe-on-fork. Confirm against
  `memspace` fork semantics (`copy_mappings_from`) and add a VMA flag if absent.
- exit: pages freed after the exit hook runs (hook fails waiters first).
- The kernel writes via physical address (`MmSpace::write` uses `p2v(paddr)`),
  so user PTE may be read-only; the VMA must still be present and accounted.

**RESOLVED (second-wave integration):** option (a) landed.
`kvfs::MmapMapper` now exposes `start()`/`length()` and
`map_binder_arena()` (default `Unsupported`). `filemap::FileMapper` implements
`map_binder_arena` by building a shared-anonymous runtime at the resolved
`start` and recording VMA overrides (user read-only, `VmInheritance::DontCopy`,
populate); `filemap::mmap_file` applies the overrides and returns a
`FileMmapOutcome { vma, runtime, populate }`, and `posix/mm::sys_mmap` installs
the VMA with `populate`. `BinderDevice::mmap` calls
`posix_mm::binder_arena_validate(len)`, `mapper.map_binder_arena()`, then
`World::set_area(proc, start, len)` and records the arena on the `ProcHandle`.
`release_proc` (exit hook / device release) calls `posix_mm::binder_arena_unmap`
exactly once after the exit hook. The device never installs a VMA itself, so
there is no double mapping and no recursive mapping-owner lock.
`posix/mm::binder_arena_mmap[_at]` remain as direct-install variants for
tests/kernel-internal callers (the syscall path must not call them).

### 2.2 Process exit hook — REAL (landed in kprocess)
`process/kprocess/src/exit_hook.rs`:
```rust
pub fn register_exit_hook(pid: Pid, hook: ExitHook) -> u64;
pub fn unregister_exit_hook(pid: Pid, handle: u64) -> bool;
pub fn notify_process_exit(pid: Pid);   // exactly once, before mm/files retire
```
Wired into `finalize_process_exit_with_publication`. The binder device registers
`release_proc(id)` at open and unregisters at release. Callbacks run without the
registry lock held and must not be called under a lock they take (World).

### 2.3 Bulk user copy — OPTIMIZATION (kuaccess)
`device::read_user_bytes`/`write_user_bytes` are byte-wise for the spike. Replace
with a bulk `kuaccess`/`UserPtr` slice copy (CG-006 ABI contract) for performance.

## 3. Guest raw-protocol test checklist (T11 — route to harness/uapps)

Port zeroemu `guest/binder*.c` (Apache-2.0) to a X-Kernel guest test
(`uapps/binder-raw-test` or Starry harness). The core state machine already
covers these at unit level (`ut-tests/core.rs`); the guest suite validates the
user-copy/ioctl/blocking wiring end to end. Expected assertions:

- binder.c: open `/dev/binder`; `BINDER_VERSION`==8; `SET_CONTEXT_MGR`;
  `BR_TRANSACTION` carries code/sender_pid/sizes; data "ping" copied; child binder
  arrives as `TYPE_HANDLE`; `TYPE_FD` translated and writable ("via binder fd");
  one-way "async"/"again"; pipe receives fd write; `BR_REPLY`+complete+`BR_ACQUIRE`
  order; sync `BR_TRANSACTION_COMPLETE` with reply in same read; death cookie 0xdead.
- binder_refs.c: owner hears `BR_INCREFS`/`BR_ACQUIRE`; no `BR_RELEASE` while buffer
  held; death releases (`BR_RELEASE`→`BR_DECREFS`); dead handle→`BR_DEAD_REPLY`;
  close wakes parked read; weak handle uncallable; weak owner no `BR_ACQUIRE` after
  `BR_RELEASE`; bad object offset fails; self-call→`BR_FAILED_REPLY`; death/DONE
  ordering; obituary alone in its read.
- binder_nested.c: manager handles A(code 1); no nested `BR_TRANSACTION` to a
  mid-transaction thread; each caller gets its own reply (4/8 bytes).
- binder_unwind.c: server register complete; callback to calling thread; death
  unwinds with own reply then `BR_DEAD_REPLY`; stack clean after; chain callback to
  head; chain unwinds to reply; PI inherits higher not lower priority.

## 4. Status summary

| Effect | Status |
|---|---|
| write_receive | REAL (MmSpace::write via captured Process) |
| wake_thread/wake_proc | REAL (ktask WaitQueue) |
| poll_bump | REAL (kpoll PollSet) |
| exit hook | REAL (kprocess exit_hook.rs) |
| context-manager | REAL node (core::set_context_manager) + exit release |
| lookup_fd/install_fd/close_fd | REAL (kprocess::process_files; TYPE_FD wired) |
| arena VMA create/fork/exit | REAL (MmapMapper::map_binder_arena + FileMapper overrides; device.mmap set_area; release_proc unmap) §2.1 |
| priority inheritance | REAL §1.5 (real scheduler nice + EEVDF fair weight; K2) |
| blocking read killable + close/exit wake | REAL §1.3 (wait_until_killable + flush; K1) |
| bulk user copy | OPTIMIZATION §2.3 |
| guest raw-protocol tests | NEEDED §3 (harness/uapps) |
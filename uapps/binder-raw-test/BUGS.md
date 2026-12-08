# binder-raw-test — BUGS / kernel issues log

## Status

**RESOLVED (2026-12-01).** All four suites pass in guest (TCG aarch64,
debian-openrc rootfs, non-interactive autostart): `ALL BINDER RAW TESTS PASSED`,
65 `ok` / 0 `FAIL` (basic 12, refs 21, nested 4, unwind 28). Serial:
`target/android-logs/serial-20261201-041634.log`. K1 and K2 below were confirmed
kernel bugs and have been fixed by the parent's Binder/ktask agents:

- **K1 fix**: signal-zap wakes killable waits (`block_on_interruptible` +
  `task.interrupt`); per-fd close forwards `DeviceFileOps::flush` →
  `World::flush` to wake that fd's parked readers. `binder_refs` now passes
  close-wakes and exits cleanly.
- **K2 fix**: Binder priority inheritance boosts the handler to the caller's
  higher priority. `binder_unwind` higher-priority check now passes.

The historical triage is kept below for reference.

## How to triage a failure

1. Run the failing suite alone in the guest; note the first `FAIL` line.
2. Map the assertion to the protocol behavior (see docs/design.md suite table).
3. Decide test bug vs kernel bug:
   - The port is faithful to zeroemu `guest/binder*.c` @ `752b8ca9`; if Linux
     and zeroemu agree on the behavior, a failure is a kernel gap.
   - If X-Kernel intentionally diverges (documented in aosp/kbinder docs),
     adjust the test and record the rationale here.
4. Record kernel bugs below with suite, assertion, expected/actual, and the
   suspected crate (aosp/kbinder core vs device vs kprocess/kfd/mm provider).

## Behaviors to watch (likely gap areas, not confirmed bugs)

| Suite | Assertion | Provider / core area |
|---|---|---|
| basic | sync `BR_TRANSACTION_COMPLETE` comes with reply in one read | core `transact` defer Complete |
| basic | `TYPE_FD` translated and writable in receiver | kprocess::process_files + device KernelHost |
| basic | one-way per-node serialization (second call after free) | core async_busy/async_todo |
| basic | death notification cookie on child exit | kprocess exit_hook + core release |
| refs | close wakes parked reader thread | device release + ktask WaitQueue |
| refs | weak handle cannot become strong | core inc_ref/handle_for strong gating |
| refs | wild offset / self-call → BR_FAILED_REPLY | core object translation / self-call guard |
| refs | obituary before clear DONE; obituary alone in read | core death queue ordering |
| nested | no BR_TRANSACTION to mid-transaction thread | core read_pass idle/stack gating |
| unwind | dead target ends at its own stack level | core send_dead_reply / stack unwind |
| unwind | chain callback reaches head thread | core from_parent chain walk |
| unwind | PI inherits higher not lower | ksched PI hook (WIRING §1.5, may be partial) |

## Confirmed bugs

### K1 — binder blocking read is not woken on fd close, and not killed on exit_group (guest hang)

- **Suite / assertion**: `binder_refs` — `close wakes a thread in a binder read`
  (FAIL), and the suite then **hangs on exit** (runner never advances to
  `binder_nested`; QEMU run hit the 600 s timeout).
- **Guest evidence** (`target/android-logs/serial-20261201-031044.log`):
  `binder_basic` 12/12 ok; `binder_refs` 19/20 ok, the close-wakes check FAILs,
  the suite prints `SOME CHECKS FAILED` but the process never exits (no
  `--- binder_refs failures:` line, no `=== binder_nested ===`).
- **Test mechanism** (`binder_refs.c` ~L240-258): spawn a reader thread that
  parks in a blocking `BINDER_WRITE_READ` read on a second binder fd `other`;
  main sleeps 100 ms, `close(other)`, then futex-waits ≤5 s for the reader to
  set `tid=0`. The reader never wakes → `tid` stays 1 → FAIL. Afterwards
  `exit_group(1)` from the main thread does not reap the parked reader → hang.
- **Expected (zeroemu / Linux)**: closing a binder fd wakes threads parked in
  its read; a fatal signal / `exit_group` kills a thread blocked in
  `BINDER_WRITE_READ` (Linux uses a freezable/killable wait on the thread wait
  queue, and `binder_release` wakes the proc wait queue).
- **Suspected area**: `aosp/kbinder/src/device.rs` `read_blocking` /
  `World::set_parked` + `ktask` WaitQueue — the parked read is neither woken by
  device release/fd close nor interruptible by signal/exit. Cross-check
  `ktask::WaitQueue::wait_until` killability and the device `release` hook.
- **Not a test bug**: the port is faithful to zeroemu `guest/binder_refs.c`;
  the same sequence passes there. The hang is a kernel liveness gap.
- **Update (post first fix, still FAIL)**: after `read_blocking` switched to
  `wait_until_killable` + `release_proc` wake, the guest run
  (`serial-20261201-034827.log`) still FAILs close-wakes and hangs on exit.
  Refined triage:
  1. `wait_until_killable` only rechecks `current_fatal_signal_pending` after a
     wake; if the `exit_group`/SIGKILL zap path does not notify the parked
     task's wait-queue listener, the reader never rechecks and stays parked.
  2. Binder context appears keyed per **process**: the test opens `mgr` and
     `other` in one process; `close(other)` with `mgr` still open does not call
     `release_proc`, and the parked ioctl holds a file ref so VFS release is
     deferred. Linux uses a per-open-file `binder_proc`, so `close(other)`
     releases and wakes its own readers. Need per-fd close wake (set
     `need_return` + wake that fd's parked readers) or per-fd context.
- **Workaround for validation**: run the remaining suites with
  `SUITES="binder_basic binder_nested binder_unwind"` (runner honors `SUITES`)
  so the refs hang does not block nested/unwind.
- **Kernel fix (landed, pending guest rerun)**: two root causes fixed.
  (1) Signal-zap wake: `wait_until_killable` now parks via
  `future::block_on_interruptible` so the task's interrupt waker is registered;
  `ksignal` → `ktask::signal_task` → `task.interrupt()` wakes it, and the wait
  returns EINTR on `current_fatal_signal_pending()`. The earlier `Blocked` park
  was never woken by the zap path (the hang). (2) Per-fd close: new
  `DeviceFileOps::flush` (forwarded by the kvfs char-device adapter, called on
  every `close()`) runs `World::flush` for that fd's instance, waking parked
  readers even while the ioctl holds the file ref (release deferred). Each open
  has its own ProcId, so close(other) is independent of mgr. `release_proc` also
  flushes before release; post-release helpers return EOF safely. Parent verified
  clippy/dylint green and kbinder/ktask/kprocess/ksignal unit tests 485/485.
  Guest agent: rerun `binder_refs` (close-wakes + clean exit) and `binder_unwind`.

### K2 — Binder priority inheritance does not boost the handler to the caller's higher priority

- **Suite / assertion**: `binder_unwind` — `a handler takes on a higher priority
  from its caller` (FAIL). The companion `but not a lower one` passes.
- **Guest evidence** (`target/android-logs/serial-20261201-032222.log`):
  `binder_unwind` 27/28 ok; only the higher-priority inheritance check FAILs.
- **Test mechanism** (`binder_unwind.c` ~L277-283): caller
  `setpriority(PRIO_PROCESS, 0, -5)` then a sync call whose handler reports its
  own nice; the handler must run at the caller's higher priority (nice -5).
  With caller nice +5 the handler must NOT be lowered (stays 0) — that passes.
- **Expected (zeroemu / Linux)**: a sync Binder transaction lends the caller's
  priority to the handler when higher (Linux `binder_transaction` priority
  inheritance / `binder_set_nice`), restored on reply.
- **Suspected area**: `aosp/kbinder` core `caller_nice`/`saved_nice` +
  `task/ksched` PI hook (kbinder WIRING §1.5 flagged as possibly partial).
  The core computes the target nice but the scheduler boost is not applied.
- **Not a test bug**: faithful to zeroemu `guest/binder_unwind.c`; the
  lower-priority direction already passes, so the test wiring is correct.
- **Kernel fix (landed, pending guest rerun)**: `KernelHost::nice` now reads the
  caller's real scheduler nice (so `setpriority(-5)` is observed), and
  `KernelHost::set_nice` applies the lent nice to the real scheduler
  (`thread.set_nice` + `ktask::set_task_prio` EEVDF fair weight), restored on
  reply. Previously both lived in a side table the scheduler never saw. Parent
  verified clippy/dylint green. Guest agent: rerun `binder_unwind` to confirm the
  higher-priority inheritance check.

## Test-side notes

- `binder_raw.h` `struct txn` uses flat `buffer`/`offsets` fields (matches the
  current simplified kbinder UAPI). If kbinder later models the SG `data` union,
  re-verify offsets 48/56 still carry buffer/offsets for non-SG transactions.
- Arena is mapped `PROT_READ` `MAP_PRIVATE` 128 KiB; kbinder arena max is 4 MiB
  and requires populate. If `MmSpace::write` returns EFAULT, check populate.
# kbinder — Design

## Purpose and scope

`kbinder` is the Android Binder IPC driver for X-Kernel. It provides
`/dev/binder`, `/dev/hwbinder` and `/dev/vndbinder` (protocol version 8) so
AOSP userspace (`servicemanager`, `zygote`, `system_server`, apps) can run.

**Current scope (spike T4–T10):** the crate owns the Linux Binder UAPI and a
provider-agnostic core state machine (`core.rs`): processes, threads, nodes,
references, transactions, the BC_/BR_ command loop, the refcount protocol, death
notifications and the looper protocol. The device adapter (`device.rs`) wires the
core to X-Kernel: `open`/`release`, `BINDER_VERSION`, context-manager-as-node,
`BINDER_SET_MAX_THREADS`, `BINDER_THREAD_EXIT`, `BINDER_GET_NODE_INFO_FOR_REF`,
`BINDER_WRITE_READ` (write-command consumption + blocking BR read), and
poll/epoll. Cross-process effects go through the `core::Host` trait.

## Ownership boundary

`kbinder` owns Binder nodes, refs, transactions, buffer-arena bookkeeping and the
looper protocol. It does not own process/fd/MM state; it consumes validated
provider boundaries:

| Provider | Boundary consumed | Status |
|---|---|---|
| `kprocess` | identity, `exit_hook` registry, `Process::address_space` | exit hook landed |
| `memspace` | `MmSpace::write` for the receive arena | write + VMA lifecycle wired (mapper) |
| `kfd` | cross-process fd lookup/install | wired (kprocess::process_files) |
| `posix-mm` | `binder_arena_validate`/`binder_arena_unmap` | wired |
| `ktask` | `WaitQueue` wake/block (killable read) | wired |
| `kpoll` | `PollSet` readiness | wired |
| `ktask`/`kprocess` | priority inheritance (real nice + EEVDF weight) | wired (WIRING §1.5) |
| `kvfs`/`devfs` | `DeviceFileOps`, private data, device nodes | wired |
| `ksync` | registered static `Mutex` (World, host tables) | wired |

## Architecture

```text
src/
├── lib.rs      crate root, re-exports
├── uapi.rs     wire ABI: ioctl/BC/BR constants + repr(C) structs + layout pins
├── core.rs     provider-agnostic state machine behind the Host trait (T4/T6–T10)
└── device.rs   DeviceFileOps adapter + KernelHost (real provider wiring)
```

The core is unit-tested with a recording mock host (`ut-tests/core.rs`). The
device layer is the only place that touches kernel providers; `WIRING.md`
specifies the effects still needing provider hooks.

## Execution context

The core is pure logic over `alloc` collections. The device runs in task context
(ioctl/open/release/poll/mmap). The World lock is a sleeping mutex and must never
be held in IRQ/softirq context. Blocking reads release World while waiting on a
per-thread `WaitQueue`.

## Concurrency model and lock order

**binder World → host side tables → address spaces → fd tables** (and binder →
wait-queue / poll). `device.rs` locks `WORLD` then `HOST`; `KernelHost` effects
take mm/wait/poll locks underneath. Nothing may hold an address-space or fd-table
lock and then take World. `release` runs from the exit hook and the device release
hook (task context, no fd/mm lock held). `WaitQueue::notify_one(false)` avoids
yielding under the lock. Per-thread work queues serialize one reader/writer per
thread; a sync call's `BR_TRANSACTION_COMPLETE` is deferred to ride with its reply.
Idleness (`BThread::is_idle`) is `stack` empty and no *immediate* work: deferred work
(`todo` non-empty with `process_todo` false) does not make a looper busy, so a parked
single-thread HAL still lands in `p.idle`, is woken by `wake_proc` for process work, and
drains its deferred complete in `read_pass`. Treating deferred work as busy stranded the
parked reader (`idle=0`, `read_would_block` true) — the G35 lost wakeup.

`wake_proc` also closes a looper-exhaustion stall (G53): when process work is pending
but no idle looper can take it (every looper is busy holding an incoming transaction and
a non-looper main thread is ineligible), a busy parked looper would never re-enter
`read_pass`, so `BR_SPAWN_LOOPER` would never be emitted and the process todo would
starve. After the idle scan, if work remains and the proc can still start loopers
(`requested == 0`, `started < max_threads`), `wake_proc` wakes one busy parked looper;
its `read_pass` does not take the process work (it is not idle) but emits
`BR_SPAWN_LOOPER`, so userspace starts a fresh looper to drain the todo. This unblocks
the apexd / surfaceflinger service-init pattern where the sole looper holds an incoming
call (e.g. `ISurfaceComposer` code 0x1, apexd code 0x7) and waits for a process-targeted
callback that needs a new looper. Regression:
`core::tests::busy_sole_looper_spawns_for_process_work`.

A target thread's binder `stack` entry is pushed **only** by `emit` (`Work::Txn`)
*after* the `BR_TRANSACTION` bytes are written to that thread's userspace read
buffer; the synchronous-call `stack.push` in `transact` is the *caller's* outgoing
stack, not the target's. Therefore `stack >= 1` on a target thread always means the
transaction was already delivered to userspace and is being handled there — a
thread parked in `read_blocking` with `stack == 1` and no immediate work is waiting
for a nested event while userspace processes the incoming call, not waiting for the
kernel to deliver it. `read_would_block` correctly returns true for such a thread
(`is_idle` is false because the stack is non-empty). The G43 delivery trace
(`xkernel.binderdeliver=1`, `device::set_binderdeliver`) logs `DELIVER` on each
`BR_TRANSACTION` emit, `TARGET_REPLY` when the handler sends `BC_REPLY`, and
`REPLY_DELIVER` when the reply reaches the caller, so a userspace handler stall
(`DELIVER` logged, no `TARGET_REPLY`) is distinguishable from a kernel delivery or
wake loss (no `DELIVER`). `started` counts only `BC_REGISTER_LOOPER`; the main
looper's `BC_ENTER_LOOPER` sets `LOOPER_ENTERED` without incrementing `started`
(Linux semantics), so `started == 0` with entered loopers is normal.

## State machines (implemented in core.rs)

- Transaction: created → sent (`BR_TRANSACTION_COMPLETE`) → delivered
  (`BR_TRANSACTION`) → replied (`BR_REPLY`) or dead (`BR_DEAD_REPLY`); failed
  translation/copy → `BR_FAILED_REPLY` with fd rollback.
- Node/ref: internal/external strong/weak counts; `BR_INCREFS`/`BR_ACQUIRE` on
  first appearance, `BR_RELEASE`/`BR_DECREFS` on last release; buffer-held counts
  released by `BC_FREE_BUFFER`.
- Death notification: requested → owner exits → `BR_DEAD_BINDER` →
  `BC_DEAD_BINDER_DONE` → `BR_CLEAR_DEATH_NOTIFICATION_DONE`.
- Looper: registered → entered → exited; `BR_SPAWN_LOOPER` when no idle looper.
- One-way: one async call per node at a time; `BC_FREE_BUFFER` starts the next.

## Design decisions

1. **Clean-room from UAPI + zeroemu (Apache-2.0).** Upstream Linux Rust Binder is
   GPL-2.0-only; not copied. Behavior mirrors zeroemu `src/kernel/binder.rs`.
2. **Provider-agnostic core + Host trait.** Makes the state machine unit-testable
   and keeps provider integration explicit (`WIRING.md`).
3. **Context manager as a node.** `core::set_context_manager` creates the ptr-0
   node, pre-referenced, released on process exit (T9), replacing the T3 PID slot.
4. **Feature-gated.** `KFEAT_AOSP_BINDER` → `kfeat/aosp_binder` → `dep:kbinder`.
5. **No catch-all.** Binder consumes provider boundaries.

## Resource lifecycle

Nodes/refs/transactions are id-keyed in the World; process exit (`release`) fails
waiters, fires death notifications exactly once, and drops held counts. Receive
buffers are freed by `BC_FREE_BUFFER` or teardown. The arena VMA is created by
the syscall mmap path via `MmapMapper::map_binder_arena` (user read-only,
`DontCopy`, populated); `release_proc` unmaps it exactly once after the exit
hook (WIRING §2.1).

## Known limitations

- `TYPE_FD` translation is wired via `kprocess::{lookup,install,close}_fd_in_process`.
  `TYPE_FDA` (fd arrays) is translated: `parent` is an index into the offsets
  array resolving to a parent SG buffer; each of the `num_fds` sender descriptors
  in that buffer's payload (at `parent_offset`) is installed into the receiver and
  the new fd number patched back into the parent's receive-arena region (Linux
  `binder_translate_fd_array`). This is the path gralloc `importBuffer` uses to
  return buffer handles (bufferFd + hostHandleRefCountFd) to the caller.
- Scatter-gather (`TYPE_PTR`, `BC_TRANSACTION_SG`/`BC_REPLY_SG`) is translated:
  every SG buffer (top-level and parent-embedded) gets its own 8-byte-aligned
  receive-arena region; a parent-embedded child's arena address is written into
  the parent region at `parent_offset` (Linux `binder_fixup_parent` embeds a
  pointer, not the child bytes). Mixed `TYPE_BINDER`/`TYPE_HANDLE` objects in the
  offsets array are translated by the ordinary object loop.
- Arena VMA creation/fork/exit is wired through `MmapMapper::map_binder_arena`
  and `release_proc` unmap (WIRING §2.1).
- Priority inheritance applies the lent nice to the real scheduler
  (`thread.set_nice` + `ktask::set_task_prio` EEVDF fair weight), restored on
  reply; the caller's real nice is read via `kprocess::task_by_tid` (WIRING §1.5).
  RT-class donation uses the `krtmutex` PI graph, not this fair-class path.
- Blocking reads are killable (`WaitQueue::wait_until_killable`): a fatal signal
  returns EINTR; fd close / exit wakes parked readers via `World::flush` (K1).
- User copy is byte-wise (spike); bulk kuaccess copy is an optimization.
- No binderfs; static misc nodes. No SELinux enforcement (unlabeled context).
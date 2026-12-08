# kgoldfish — Design

## Purpose and scope

`kgoldfish` provides the Android emulator goldfish / ranchu character-device
stubs needed to bring an emulator userspace up to adb-shell on X-Kernel:

- `/dev/goldfish_pipe` (+ `android_pipe` / `qemu_pipe` symlinks)
- `/dev/goldfish_sync`
- `/dev/ion` (legacy ION shim onto the dma-heap allocator)
- `/dev/qemu_trace` (optional no-op)

The pipe and sync nodes are *stubs*: they let `ueventd` create the nodes and
init/HAL code open them, but there is no host qemud / fence backend yet, so their
transport ioctls answer `ENODEV`. ION is a functional shim. Graphics
(goldfish gralloc / HWC) is deferred to the Cuttlefish `guest_swiftshader` path.

## Ownership boundary

These are X-Kernel Android bring-up shims, not portable hardware drivers. They
consume host contracts — `kvfs` (device nodes, private data), `dmabuf` (heap
allocation and dma-buf descriptors), `kprocess`/`kcred` (calling credential and
descriptor table). Per `docs/ai/driver-subsystem-boundaries.md`, crates under
`drivers/` must stay OS-neutral and must not depend on host crates, so these
host-side shims live in `aosp/` alongside `kashmem` and `kbinder`. devfs owns the
node projection (`fs/filesystems/devfs/src/nodes/goldfish.rs`); this crate owns
the device-op state. See `WIRING.md` for the placement rationale.

## Architecture

```text
devfs nodes/goldfish.rs      node projection + symlinks (host)
        │
        ▼
kgoldfish
├── pipe.rs    GoldfishPipe   open OK; ioctl/read/write -> ENODEV (stub)
├── pipe_v2.rs goldfish pipe v2 protocol: framing + status map + HostChannel
├── sync.rs    GoldfishSync   open OK; fence ioctls -> ENODEV
├── ion.rs     IonDevice      ALLOC/FREE/MAP/SHARE/IMPORT -> dmabuf heap
├── trace.rs   QemuTrace      write no-op
├── handle.rs  HandleTable<T> pure per-open handle bookkeeping
└── uapi.rs    ioctl numbers + wire structs (compile-time size pins)
```

## Goldfish pipe v2 protocol layering

`pipe_v2.rs` owns the *protocol logic* of the emulator's goldfish pipe v2 device
(the transport the ranchu graphics HALs use to reach the host gfxstream renderer
over the "opengles" pipe). It is split from the transport so the framing is pure
and unit-tested:

- **Framing** (`encode_header`, `encode_rw_params`): writes the per-pipe shared
  command buffer (`struct goldfish_pipe_command`: cmd/id/status + a 336-entry
  scatter-gather ptr/size set). The status field is pre-set to `INVAL` so an
  unwritten host status surfaces as an error. The buffer count is bounded by the
  negotiated `rw_params_max_count`; over-cap is an error, not a silent truncation.
- **Status map** (`status_to_result`): non-negative status is a byte count; the
  negative host words (`INVAL`/`AGAIN`/`NOMEM`/`IO`) map to errno.
- **Transport trait** (`HostChannel::submit`): publishes the command into the
  shared page, rings the host via `reg::CMD`, and returns the host status. The
  MMIO mapping, shared command/signalled pages, user-page pinning, per-open pipe
  lifecycle and IRQ are the implementor's responsibility (parent-wired device
  enumeration; see `WIRING.md` §9).

Constants mirror Linux `drivers/platform/goldfish/goldfish_pipe_qemu.h`. Until a
`HostChannel` is registered the `/dev/goldfish_pipe` node remains the `ENODEV`
stub in `pipe.rs`; the protocol module is the foundation the v2 device builds on.

## ION handle semantics

Each open of `/dev/ion` gets its own `HandleTable<SharedDmaBuf>` stored as the
open file's private data. `ALLOC` allocates from the `system` dma-heap and stores
the buffer under a fresh non-zero handle; `MAP`/`SHARE` export a handle as a
dma-buf descriptor installed in the calling process; `IMPORT` imports a dma-buf
descriptor as a handle; `FREE` releases a handle. A handle is only valid on the
descriptor that allocated it, matching ION. The heap mask and flags are accepted
but ignored: this kernel has one system heap.

## Execution context

`open`/`ioctl`/`read`/`write` are entered from the syscall path (sleepable task
context). ION `ALLOC` may sleep in the DMA allocator; `MAP`/`IMPORT` touch the
calling process's descriptor table. IRQ/softirq context must not reach them.

## Concurrency

The ION handle table is guarded by a `ksync::Mutex` inside the per-open state;
the lock is held only for the table mutation, never across a user-memory copy or
a descriptor-table operation. The pipe/sync/trace stubs are stateless.

## Goldfish pipe v2 host transport (`pipe_transport`)

`src/pipe_transport.rs` implements the transport half of the v2 protocol
(`pipe_v2` owns the pure framing):

- `PipeRegsAccess` seams 32-bit register access; `MmioRegs` is the production
  volatile window over a mapped base, and a mock drives the unit tests.
- `MmioHostChannel<R>` implements `pipe_v2::HostChannel`: it allocates and
  publishes the device-level shared pages (open-command params + signalled-pipe
  buffer), handshakes `VERSION`, owns a per-pipe command page, and
  `run_command_encoded` encodes the command, publishes its buffer address into
  the **device-global** `command_buffer_ptr`, rings `reg::CMD` and polls the
  shared status word to completion. The encode + `command_buffer_ptr` publish +
  `CMD` ring run **under the pipes lock** (G55): the host reads
  `command_buffer_ptr` synchronously on the `CMD` VM exit, so the pair must be
  atomic against other pipes' submissions — dropping the lock before the ring
  let a concurrent pipe clobber `command_buffer_ptr`, making the host run the
  wrong buffer on this pipe (a clobbered `WakeOnRead` never reached the host and
  a blocking read slept forever, the hwcomposer display-init deadlock). The lock
  is released only before `poll_status` (bounded spin + sleep), so a slow host
  never blocks other pipes' submission. A `STATUS_PENDING` sentinel distinguishes
  a host-written success status of 0 from "not yet completed".
- `GoldfishPipeDevice<R>` (`DeviceFileOps`) drives the per-open lifecycle:
  `PIPE_CMD_OPEN` on open, the first write carries the service name the host
  connects on, read/write scatter-gather, `PIPE_CMD_CLOSE` on release, poll
  flags mapped to `IoEvents`. The scatter-gather uses the **kernel buffer's**
  direct-map physical addresses (`kaddr_layout::v2p` per page); the VFS
  read/write path already copies user↔kernel, so no user-page pinning is needed.
- A global registry (`register_pipe_device` / `pipe_device`) lets the `pipe`
  devfs node delegate to the live transport; `register_mmio_pipe_device(base)`
  is the one-call entry for the integration glue after it `ioremap`s the ranchu
  register window.

Enumeration (ranchu goldfish-pipe MMIO base/IRQ discovery), the register
`ioremap` and the completion IRQ remain parent-owned integration glue
(`WIRING.md` §9); until they call `register_mmio_pipe_device` the node answers
`ENODEV`.

## Known limitations

- Goldfish pipe v2 transport is implemented and unit-tested, but the ranchu
  device enumeration / register mapping / IRQ glue is not yet wired, so the
  node still answers `ENODEV` at runtime (see `WIRING.md` §9).
- No host fence backend: `goldfish_sync` returns `ENODEV`; real swsync needs a
  public `io/drmdevice` sync_file constructor (follow-up).
- ION ignores heap mask/flags (single system heap); no custom ioctls.
- `qemu_trace` discards records; no tracing.
- Device minors are fixed for the stub; Linux assigns some dynamically.
## Goldfish-pipe poll/epoll wake (G47, G49)

`GoldfishPipeDevice` exposes a device-wide `PollSet` (`poll_set`);
`register_poll` registers the epoll/poll waker against it via
`PollContext::register`. Without `register_poll` the trait default is a no-op,
so `epoll_ctl(ADD)` on the opengles pipe registered no waker and
surfaceflinger's `epoll_wait` slept forever even once the host had data (G47,
§67).

Readiness is **edge-driven from the cached host signalled events**, not a
synchronous host `Poll` round-trip (G49, §63.5). Each `CommandPage` carries a
`signalled: AtomicU32` cache of host wake flags (`wake::READ/WRITE/CLOSED`). An
always-on `pipepoll` kernel thread (spawned once at `register_mmio_pipe_device`)
every 2 ms calls `MmioHostChannel::drain_signalled`, which reads `GET_SIGNALLED`
(claiming/clearing the device pending count), accumulates each `(id, flags)`
entry into that pipe's cache, and wakes `poll_set` **only when a real host signal
arrived** and a waiter is registered. `poll` maps the cached flags to
`IoEvents` (READ→IN, WRITE→OUT, CLOSED→HUP). A freshly opened pipe is seeded
writable (`wake::WRITE`) so the service-name connect and `epoll(EPOLLOUT)`
bootstrap proceed; `read`/`write` clear the corresponding cached bit when the
host returns `AGAIN` (clear-on-drain), so readiness drops until the host signals
again. **OUT is fully edge-driven (G51, §63.8):** `write` clears `wake::WRITE`
after a *successful* write too, not only on `AGAIN`. The opengles pipe is always
writable, so leaving OUT latched after a successful write made a level-triggered
`epoll(EPOLLIN|EPOLLOUT)` return ready forever — RenderEngine woke on the
permanently-ready OUT, read `EAGAIN` (no host data), and re-armed epoll in a
~100 k/s userspace busy-loop (the residual intermittent ~52 s freeze). OUT is
re-set only by a fresh host WRITE signal; forward progress is preserved because
`poll_io` runs the host write command directly before waiting on readiness, and
RenderEngine wakes for responses on EPOLLIN and writes via direct blocking
writes. `WakeOnWrite` is not armed (an armed wake on the always-ready pipe makes
the host re-signal immediately, re-creating the loop).

The earlier G47 design woke `poll_set` unconditionally every 2 ms and `poll`
issued a synchronous host `Poll`. The ranchu opengles pipe answers `Poll`
always-ready, so a level-triggered `epoll` re-checked on every wake spun
surfaceflinger's render thread (and burned host renderer CPU), starving the
scheduler — a ~52 s guest freeze with qemu pinned at ~510% CPU, masked by any
diagnostic logging (Heisenbug). The cached edge-driven readiness plus
signal-only wake removes that busy-loop. This mirrors the virtio-blk `blkpoll`
safety net; an IRQ-driven drain (ranchu IRQ 18 + `WakeOnRead`/`WakeOnWrite`) is
the Linux-faithful optimization left as follow-up (IRQ registration is
`kdriver`/`arch` glue outside this crate).

**Arming cooldown (G61, §77).** G52 arms `WakeOnRead`/`WakeOnWrite` on `AGAIN`
for forward progress (a blocking reader that sleeps without arming would never
be woken). The ranchu host signals readiness once per arming and the arming
persists host-side until it fires, so re-arming on *every* `AGAIN` retry is
redundant: on the always-ready opengles pipe a redundant re-arm makes the host
re-publish a signal immediately, which `pipepoll` drains into a fresh 0→1
cached-bit transition and wakes the reader to retry `AGAIN` and re-arm again — a
continuous re-arm/re-signal cycle that saturates the shared swiftshader renderer
under high host load (the load-sensitive residual graphics freeze).
`MmioHostChannel::arm_wake(id, cmd)` therefore rate-limits arming per pipe via
`CommandPage.last_arm_ns` and `PIPE_ARM_COOLDOWN_NS` (20 ms): a genuine host
signal still wakes the reader promptly, and the 1 s `PIPE_IO_POLL_US` timeout
safety net re-issues the command and re-arms after the cooldown if a signal is
lost, preserving forward progress while bounding the redundant re-arm rate.

# rknpu-drm — Design

## Purpose

The RK3588 NPU has a closed userspace runtime. `librknnrt.so` does not discover
an NPU through sysfs or a class attribute; it opens `/dev/dri/cardN`, checks the
driver name, and drives the device through DRM-shaped ioctls. This crate is that
presentation: the DRM core subset the runtime probes, the six Rockchip request
codes, and the buffers behind them.

The userspace-visible claim is that `librknnrt.so` runs **unmodified**. The
kernel presents the node the runtime looks for, so nothing between the model and
the hardware is ours.

## Split from the hardware

The ABI surface and the RK3588 live in separate places:

- this crate is the host presentation layer. It owns [`abi`](crate::abi), the
  card that serves it, and the dmabuf-backed buffer objects. It implements
  `DeviceFileOps` and depends on the VFS, so it lives in `io/` next to
  `dmabuf` and `drmdevice` rather than under `drivers/`, whose crates stay
  OS-neutral;
- `kdevmanager`'s `rknpu` driver owns the hardware — probe, PMU1 power domains, the
  job engine and its interrupt lines — and attaches an engine here.

With no engine attached, the card still serves the whole buffer half of the ABI.
That is what makes the ABI exercisable under QEMU, where the NPU does not exist:
every request except submission works, and submission returns `ENODEV` rather
than accepting a job it cannot see finish.

## Card state

Handles name buffers in a `u32` and are **per open file**. A shared table would
let one client's guess name another client's buffer, which is why the vendor
driver isolates them too. The card itself is stateless: it is a shared endpoint,
and per-open state travels with the file that owns it.

`mmap` offsets are a lookup key, not an address: the card resolves the offset to
a buffer and hands `map_physical` that buffer's absolute physical range. One
page per handle keeps the encoding survivable through musl's page-granular
`mmap` check.

## Synchronization

- The per-open `HandleTable` is guarded by a `SpinNoPreempt`: it is touched
  only from that file's ioctl/mmap paths in task context, never from an IRQ
  handler, so disabling preemption is enough and disabling interrupts is not
  needed.
- The global engine slot is also a `SpinNoPreempt`; `attach`/`detach` run in
  probe/remove and `engine()` clones the `Arc` so the lock is never held across
  a submission.
- The global `QUARANTINE: SpinNoPreempt<Vec<Object>>` holds buffers from a
  failed submission that may still be DMA-visible to an unreset core. It is
  never drained; only the next boot/rebind clears it.
- The hardware engine serializes submissions with a sleepable `Mutex<()>`.
  Two callers cannot interleave the per-core expected-status handshake or the
  MMIO programming; the second waits for the first job to finish or time out.
  After a timeout or status mismatch the engine is marked wedged and refuses
  further jobs, because this port has no CRU reset provider. A wedged core can
  still DMA through the task descriptors and their register-command stream, so
  the card takes a snapshot of every object in the file under the same
  handle-table lock that resolves the task buffer, and holds it across the
  blocking submission. A concurrent `MEM_DESTROY` can remove an object from
  the table but cannot drop the snapshot's reference. On `Status`/`Timeout` the
  held snapshot is quarantined before returning EIO; it is never freed while
  the core may still read it. The cost is a deliberate leak until the next
  boot/rebind. A wedged-engine rejection is a distinct `EngineError::Wedged`
  and does not quarantine anything, because no buffer was programmed.
- DMA allocation and export release must run outside the handle-table lock:
  the allocator and `kdma` release need IRQ-enabled, sleepable task context.
  `MEM_CREATE` allocates before taking the lock, and `MEM_DESTROY` takes the
  object out under the lock and drops it after the guard is released.

## Buffers

Buffers are allocated through `dmabuf`'s heap exporter, so they are cacheable
and explicitly synchronised. The heap's `bus_addr()` is the one address a device
may use; it is physical today because there is no IOMMU in this configuration.
`PRIME_FD_TO_HANDLE` accepts any exporter's buffer through `dmabuf::lookup`; the
task descriptors are read through the kernel mapping of a `MEM_CREATE` buffer,
which is the only handle that carries a `HeapBuffer`. The card refuses
`RKNPU_MEM_NON_CONTIGUOUS` and `RKNPU_MEM_IOMMU` instead of serving them from a
slower path, because the runtime would act on an answer that is not true.

The task descriptors are read straight out of a dma-buf, cleaned before the
cores are armed. A stale descriptor is a job that runs against the previous
iteration's registers — a wrong answer, not a slow one. Only a `MEM_CREATE`
buffer can carry them: it is the handle that keeps the concrete `HeapBuffer`
whose kernel mapping the card reads. A `PRIME` import is device-only; using it
as `task_obj_addr` is refused rather than read through an address this crate
cannot vouch for. The engine reads the descriptors through `HeapBuffer::as_ptr()`
with unaligned loads; it never forms a `&[u8]` over memory userspace can write.

Release follows the same ownership: `MEM_DESTROY` removes the object from the
table and drops it after the lock, and closing the file drops the table and
whatever handles remain. A successful submit is not a release path: the buffer
stays with the caller until it destroys it or closes. During a submission the
card holds a snapshot of the file's objects, so a concurrent destroy cannot
free a command buffer the core may still read. A failed submit with a status
mismatch or timeout quarantines that snapshot instead of dropping it.

## Execution contexts

- `MEM_CREATE` allocation and `MEM_DESTROY` release need task context with
  interrupts enabled; they must not run under a spinlock.
- `SUBMIT` blocks for the life of the job. It may sleep (the engine yields while
  polling) and must be called from a process thread, not from IRQ context.
- `PRIME_HANDLE_TO_FD` / `PRIME_FD_TO_HANDLE` need the current process thread
  (`current_cred`/`current_files`) and may sleep while allocating a descriptor
  or a handle-table entry.

## Non-responsibilities

No hardware programming, no DRM KMS objects, no `/proc/dri` tree: the vendor
runtime only needs the card node, its version ioctls, and the buffer path. The
NPU is deliberately not a display class device.

# kgoldfish — Security and Reliability

## Current state

Bring-up stubs plus a functional ION shim. The pipe/sync/trace nodes perform no
privileged operation and hold no shared mutable state. ION allocates DMA buffers
and installs dma-buf descriptors in the calling process; its handle table is
per-open and mutex-guarded.

## Trust boundaries

- ioctl arguments are user pointers read/written through `posix_types::UserPtr`
  (`read_vm`/`write_vm`); a bad address maps to `EFAULT`, never a kernel fault.
- ION `IMPORT` resolves a user-supplied fd through the calling process's own
  descriptor table and only accepts a real dma-buf (`dmabuf::lookup`); it cannot
  import an arbitrary kernel object.
- ION handles are scoped to the open file description; one process cannot name
  another's handle through this descriptor.

## Unsafe inventory

None. All user-memory access goes through the checked `UserPtr` helpers; DMA
allocation is delegated to `dmabuf::heap`, which owns its own unsafe boundary.

## Memory-safety invariants

- Wire structs are `#[repr(C)]` with compile-time size pins; a layout drift is a
  different ioctl command, not a misaligned read.
- A `SharedDmaBuf` is an `Arc`; the handle table and any exported descriptor each
  hold a reference, so the backing is freed exactly once when the last goes.
- Handle `0` is never issued, so "unset" is distinguishable from a live handle.

## Thread-safety conditions

The ION handle table mutex is held only across the table mutation. User-memory
copies and descriptor-table installs happen outside the lock, so no lock is held
across a potentially sleeping operation. The stubs are stateless and `Sync`.

## Threat analysis

| Threat | Mitigation |
|---|---|
| Malformed ioctl argument pointer | `UserPtr` checked access -> `EFAULT` |
| Import of a non-dma-buf fd | `dmabuf::lookup` returns `None` -> `EINVAL` |
| Handle guessing across processes | handles scoped per open file description |
| Unbounded ION allocation | each `ALLOC` is a bounded dma-heap request; caller-driven |
| Zero-length / overflow allocation | `heap::alloc` rejects zero / unpageable lengths |

## Failure handling

All fallible paths return `Result`; no `unwrap`/`expect`/`todo`/`panic` on
reachable input. Unsupported ioctls return `ENOTTY`; absent backends return
`ENODEV`; bad handles/fds return `EINVAL`.

## Known limitations

- No host pipe/fence backend (stub `ENODEV`); see design.md.
- ION custom ioctls and heap selection are not implemented.

## Audit checklist

- [ ] ioctl numbers / struct sizes match the Linux UAPI (compile-time pins).
- [ ] every user pointer uses checked `UserPtr` access.
- [ ] ION handle table lock not held across user copy / fd install.
- [ ] no reachable `unwrap`/`expect`/`panic`.
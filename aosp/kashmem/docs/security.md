# kashmem — Security and Reliability

## Current state

The ioctl surface and per-open region state are implemented; the memfd backing
is created on demand. There is no `unsafe`. User pointers are read/written only
through `posix_types::UserPtr`, which validates the user address range.

## Trust boundaries

| Boundary | Direction | Trust |
|---|---|---|
| ashmem ioctl arguments | userspace → kernel | **Untrusted.** Name bytes, size, prot mask and output pointers are validated at the ioctl boundary. |
| Region name | userspace → kernel | Untrusted bytes; treated as opaque UTF-8-lossy text, truncated to `NAME_LEN - 1`. |
| memfd backing | kernel internal | Trusted; kernel-held, not installed in any process fd table. |
| Binder fd passing | kernel internal | The receiver shares the sender's open file description; no new privilege is granted by the shim itself. |

## Unsafe inventory

None. All user-memory access goes through `UserPtr::read_vm`/`write_vm`.

## Memory-safety invariants

- A region's state is guarded by a `ksync::Mutex`; the backing `Arc<VfsFile>`
  keeps the memfd pages alive for the region's lifetime.
- Name/size are fixed once the backing exists, preventing a mapped region from
  being resized or renamed under a mapper.
- The protection mask only narrows; a caller cannot gain protection bits.

## Thread-safety conditions

`AshmemDevice` is a zero-sized `Send + Sync` singleton. Per-open regions are
independent; each is guarded by its own mutex. No lock is held across VFS
creation in `ensure_backing` beyond the region mutex (which is sleepable).

## Threat analysis

| Threat | Impact | Mitigation |
|---|---|---|
| Overlong / non-NUL-terminated name | Out-of-bounds read | Fixed `[u8; NAME_LEN]` user read; truncate at first NUL or `NAME_LEN - 1`. |
| Adding protection bits | Privilege escalation via executable mapping | `set_prot_mask` rejects bits outside the current mask. |
| Resizing a mapped region | Use-after-free / inconsistent mapping | `set_size`/`set_name` refused once backing exists. |
| Bad user output pointer | Kernel write to arbitrary address | `UserPtr::write_vm` validates the range; failure returns `EFAULT`. |
| Zero-size backing | Empty mapping confusion | `ensure_backing` rejects size 0. |

## Failure handling

Errors propagate via `?` as `VfsError` (== `KError`). No reachable panic; no
`todo!`/`unimplemented!`. Unknown ioctls return `ENOTTY`; invalid state
transitions return `EINVAL`; bad user pointers return `EFAULT`.

## Known limitations

- `mmap` maps the memfd backing through `MmapMapper::map_backing_file` and
  narrows current/max protection to the region's `prot_mask`; `mprotect`
  cannot exceed the resulting VMA `max_flags`.
- `PIN`/`UNPIN` are no-ops; no range tracking or purge.

## Audit checklist

- [ ] All user pointers accessed via `UserPtr`.
- [ ] Name truncated to `NAME_LEN - 1`; no over-read.
- [ ] Protection mask only narrows.
- [ ] Name/size fixed once backing exists.
- [ ] No `unsafe`, no reachable panic, errors via `?`.
- [ ] Backing kept alive by `Arc<VfsFile>` for region lifetime.
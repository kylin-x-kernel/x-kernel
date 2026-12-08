# kashmem — Design

## Purpose and scope

`kashmem` is the Android ashmem shared-memory shim (`/dev/ashmem`) for X-Kernel.
libcutils opens `/dev/ashmem`, names and sizes a region with ioctls, then maps
it; the descriptor travels over Binder so every receiver shares the same pages.

**Current scope:** the full ioctl surface and per-open region state with a memfd
backing. Mapping the region through the ashmem descriptor itself is not yet
wired (see "Mapping limitation" and `WIRING.md`).

## Ownership boundary

`kashmem` owns the per-open region state and the ioctl surface. It consumes:

| Provider | Boundary consumed |
|---|---|
| `memfs::shmem` | `create_memfd_file` for the backing object |
| `kvfs` | device node, `DeviceFileOps`, per-open private data, `VfsFile::truncate` |
| `kprocess` / `kcred` | calling credential for backing creation |

It does not own process, fd or address-space state.

## Architecture

```text
src/
├── lib.rs      crate root, re-exports
├── uapi.rs     ioctl numbers, NAME_LEN, PROT_ALL, misc major/minor
├── region.rs   AshmemRegion: per-open state + memfd backing
└── device.rs   AshmemDevice: DeviceFileOps adapter
```

devfs (`fs/filesystems/devfs/src/nodes/ashmem.rs`, feature `aosp-ashmem`)
publishes `/dev/ashmem` (misc major 10, minor 61) with one `AshmemDevice`.

## Per-open region and Binder sharing

`open` stores a fresh `AshmemRegion` as the open file's private data. The region
holds name, size, protection mask and the memfd backing. Because Binder passes
the descriptor (the same open file description), the receiver's ioctls and
mappings reach the same region and the same backing pages. `ASHMEM_GET_FILE_ID`
reports a stable per-region id from a global counter.

## Ioctl semantics (mirrors Linux / zeroemu)

- `SET_NAME` / `SET_SIZE`: refused once the backing exists ("fixed once mapped").
- `GET_NAME`: reports the name, or `dev/ashmem` when unnamed.
- `SET_SIZE`: the argument is the size itself, not a user pointer.
- `SET_PROT_MASK`: bits may only be removed; adding bits returns `EINVAL`.
- `PIN` / `UNPIN`: accepted no-ops; nothing is ever purged.
- `GET_PIN_STATUS`: reports `ASHMEM_IS_PINNED` (1).
- `PURGE_ALL_CACHES`: no-op success.
- `GET_FILE_ID`: writes the stable region id.
- unknown ioctl: `ENOTTY`.

## Execution context

`open`/`ioctl`/`mmap` run in sleepable task context (syscall path). `ioctl`
reads/writes user pointers via `posix_types::UserPtr`. `ensure_backing` creates
and truncates a memfd and requires IRQs/preemption enabled, no spinlocks held.
IRQ/softirq context must not reach these paths.

## Concurrency

Each region's state sits behind a `ksync::Mutex`. The device adapter is a
zero-sized singleton; all per-open state is in the region. Lock scope is one
region at a time; no cross-region or cross-subsystem lock is held.

## Mapping

Linux ashmem maps the backing file through the ashmem descriptor (`ashmem_mmap`
swaps `vma->vm_file` to the backing). X-Kernel expresses this through
`MmapMapper::map_backing_file(file, max_prot_bits)`: `filemap::FileMapper`
builds the runtime against the supplied memfd, swaps the VMA metadata
inode/path to it, and intersects current/max protection with the Linux
`PROT_*` mask. `AshmemDevice::mmap` creates the backing (fixing name/size) and
calls the hook with `region.backing()` and `region.prot_mask()`; the syscall
layer installs the VMA.

## Known limitations

- Protection-mask enforcement narrows flags at map time; `mprotect` cannot
  exceed the VMA `max_flags` derived from the mask.
- `PIN`/`UNPIN` do not track ranges; nothing is purged (matches zeroemu).
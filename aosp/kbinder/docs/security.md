# kbinder — Security and Reliability

## Current state

T4–T10. The UAPI module is pure data. `core.rs` is a provider-agnostic state
machine (no kernel resources, unit-tested with a mock host). `device.rs` wires it
to X-Kernel through the `Host` trait: real cross-process arena write
(`MmSpace::write`), `WaitQueue` wake/block, `PollSet` readiness, and the
`kprocess` exit hook. The ioctl boundary validates command sizes, transaction
offsets (alignment, ordering, bounds) and object types before use; failed
translation/copy rolls back installed descriptors and fails the transaction with
`BR_FAILED_REPLY`. There is no `unsafe` in `kbinder`; user copy uses the validated
`UserPtr`/`MmSpace` APIs. Unsupported ioctls return `EINVAL`.

## Lock order and context

**binder World → host tables → address spaces → fd tables** (and binder →
wait/poll). World is a sleeping mutex, never held in IRQ/softirq context; blocking
reads release it. The exit hook runs callbacks without the registry lock held and
never under a lock the callback takes. See `design.md` and `WIRING.md`.

## Trust boundaries

| Boundary | Direction | Trust |
|---|---|---|
| Binder ioctl / `BINDER_WRITE_READ` buffers | userspace → kernel | **Untrusted.** All command streams, transaction payloads, offsets and object arrays must be validated at the syscall boundary before use. |
| `flat_binder_object` items | userspace → kernel | **Untrusted.** Type, flags, handle/pointer and cookie must be range-checked; fd objects must reference fds the sender owns. |
| mmap arena | kernel ↔ userspace | Shared pages; kernel must not trust userspace-modified buffer contents after publication. |
| Death notification / process exit | kernel internal | Trusted invariant: exactly-once delivery, no use-after-free of node/ref. |

## Unsafe inventory

None in `kbinder`. User-memory access goes through `posix_types::UserPtr`
(`read_vm`/`write_vm`, trap-backed) and `memspace::MmSpace::write`/`read`
(bounds-checked `process_area_data`). The `kprocess` exit-hook registry uses only
safe `Arc`/`Mutex`. Any future unsafe (arena page mapping, bulk copy) must carry
`SAFETY:` justifications per CG-016/CG-019 and stay inside the provider crates.

## Memory-safety invariants

- Wire structure size/alignment are pinned by `const _: () = assert!(...)`.
  A layout change must update the pins deliberately.
- Future: node/ref/transaction/buffer lifetimes are `Arc`-owned; `Weak`
  back-references prevent cycles; process teardown releases exactly once.
- Future: the one-copy arena must not expose kernel pages beyond the mapped
  window, and must zero buffers before publication.

## Thread-safety conditions

UAPI constants/structs are `Copy`/`Send`/`Sync` data. Future driver state will
sit behind a World mutex with lock order binder → address spaces → fd tables;
blocking waits release the mutex. IRQ context must not acquire the World mutex.

## Threat analysis (planned, not yet mitigated)

| Threat | Impact | Planned mitigation |
|---|---|---|
| Context-manager PID placeholder not released on exit | Stale context manager blocks future registration | T8/T9: bind a node/process reference, release on teardown. |
| Malformed transaction offsets / object arrays | Out-of-bounds read/write, kernel memory disclosure | Validate offsets_size, data_size, object count and alignment at ioctl boundary; reject before copy. |
| Forged fd object | Privilege escalation via fd the sender does not own | Verify fd ownership in sender's fd table before translation/installation. |
| Refcount races / use-after-free on process exit | Kernel UAF, double-free | Arc/Weak ownership, exactly-once teardown, generation revalidation. |
| Death notification lost or duplicated | Userspace hang or UAF | Tie to process exit hook; ordered delivery with BC_DEAD_BINDER_DONE. |
| Self-call / nested transaction deadlock | Hang | Reject self-call (BR_FAILED_REPLY); do not deliver nested BR_TRANSACTION to a mid-transaction thread. |
| Arena overflow / sub-page tail exposure | Info leak | Page-round allocations, zero before publication, bound mmap window. |
| Priority inheritance abuse | RT starvation | Cap inherited priority; integrate with ksched RT throttling. |

## Failure handling

No runtime failure paths exist yet. Future ioctl errors must return Linux
errno (`EINVAL`, `EFAULT`, `EPERM`, `ESRCH`, etc.) via `?` propagation, never
panic on reachable failure (CG-021).

## Known limitations

- Skeleton: no input validation logic is implemented because no input path exists.
- SG union not modeled; malformed SG payloads cannot yet be tested.
- No SELinux enforcement; security-context checks are deferred to `kselinux`.
- No binderfs isolation between mount namespaces yet.

## Audit checklist

- [ ] Wire layout pins match Linux UAPI for the target protocol version.
- [ ] Every future `unsafe` block has a `SAFETY:` justification.
- [ ] ioctl boundary validates all untrusted sizes/offsets/counts before copy.
- [ ] fd translation verifies sender ownership.
- [ ] Process exit releases refs and fires death notifications exactly once.
- [ ] Lock order audited against memspace/kfd/kprocess; no IRQ-context World lock.
- [ ] No panic on reachable failure; errors propagate via `?`.
- [ ] Buffers zeroed before publication; arena window bounded.
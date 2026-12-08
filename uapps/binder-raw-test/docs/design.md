# binder-raw-test — Design

## Positioning and Scope

Guest-side raw-protocol regression for the Android Binder driver (spike task
T11). It exercises the userspace-visible Binder ABI end to end — `open`,
`mmap` arena, `BINDER_VERSION`, `BINDER_SET_CONTEXT_MGR`, `BINDER_WRITE_READ`
command loop, object/fd translation, refcount notifications, death
notifications, nested-transaction suppression, chain unwind, and priority
inheritance — by speaking the wire protocol directly through freestanding
arm64 syscalls. It does not use libbinder or any kernel-internal shortcut.

Ported from zeroemu `guest/binder.c`, `binder_refs.c`, `binder_nested.c`,
`binder_unwind.c` (Apache-2.0, commit
`752b8ca9e812dd38c002967b672125c1bdfa77f3`). The protocol constants and wire
structures in `binder_raw.h` mirror `aosp/kbinder/src/uapi.rs` byte for byte.

## Suites

| Binary | Source | Coverage |
|---|---|---|
| `binder_basic` | `binder_basic.c` | protocol 8, context manager, BR_TRANSACTION code/sender_pid/sizes, data copy, TYPE_HANDLE translation, TYPE_FD passing (writable), one-way serialization, BR_REPLY/COMPLETE/ACQUIRE order, death notification |
| `binder_refs` | `binder_refs.c` | BR_INCREFS/ACQUIRE/RELEASE/DECREFS, buffer-held references, death releases, dead handle, close wakes parked read, weak handle cannot become strong, wild offset/self-call FAILED_REPLY, obituary/DONE ordering |
| `binder_nested` | `binder_nested.c` | no BR_TRANSACTION to a mid-transaction thread; each caller gets its own reply |
| `binder_unwind` | `binder_unwind.c` | transaction stack unwinds in order, dead target ends at its own level, chain callback reaches head, PI inherits higher not lower |

## Flow and Execution Context

Each suite is one freestanding translation unit (`-nostdlib -ffreestanding`),
linked alone into a static `ET_EXEC` AArch64 binary with `_start → cstart →
cmain`. `binder_raw.h` provides the `svc #0` syscall layer, `memset`/`memcpy`,
the Binder UAPI, `open_binder` (maps a 128 KiB `PROT_READ` `MAP_PRIVATE` arena),
`bw` (`BINDER_WRITE_READ`), and the `check`/`failures` pass-fail counter.

Suites spawn children with `clone(SIGCHLD)` (flags 17) and synchronize with
pipes, `wait4`, and `nanosleep`; `binder_refs` also spawns a `CLONE_THREAD`
reader for the close-wakeup test. Every assertion prints `ok`/`FAIL` and the
process exits with its failure count.

## Build and Run

```sh
make uapps UAPPS=binder-raw-test
# In the guest:
/usr/local/bin/binder-raw-test      # runs all four suites, sums failures
# Or individually:
/usr/local/bin/binder_basic
```

The manifest uses the platform-provided `CROSS_COMPILE`, links statically with
`-nostdlib -ffreestanding -fno-pie -no-pie`, and adds no Cargo dependencies.
There is no autostart: a successful installation is not a successful execution.
The runner exits 0 and prints `ALL BINDER RAW TESTS PASSED` only when every
suite reports zero failures.

## Resource Release

Children exit through `exit_group`; the manager closes passed fds and frees
receive buffers with `BC_FREE_BUFFER`. The unwind suite kills its server
children with `SIGKILL` and reaps them. No global hooks or fixed guest
filenames are used beyond `/dev/binder`.

## Known Limitations

- Runtime execution requires a guest with the Binder driver enabled
  (`KFEAT_AOSP_BINDER`) and the arena mmap path wired; see `WIRING.md`.
- The suites assume Linux binder semantics (deferred sync COMPLETE, one-way
  per-node serialization, obituary ordering). Divergences are reported as
  failures and must be triaged in `BUGS.md` before changing the kernel.
- Scatter-gather (`BC_TRANSACTION_SG`) and `BR_TRANSACTION_SEC_CTX` (SELinux)
  are not exercised here; they are tracked separately in the spike plan.
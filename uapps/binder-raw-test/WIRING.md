# binder-raw-test — WIRING / run instructions (for parent)

## What this is

T11 guest raw-protocol regression. Four freestanding arm64 binaries ported from
zeroemu `guest/binder*.c` (Apache-2.0 @ `752b8ca9`). They speak the Binder UAPI
directly; no libbinder, no kernel changes.

## Prerequisites in the kernel (already landed per INTEGRATION.md)

- `KFEAT_AOSP_BINDER=y` → `/dev/binder`, `/dev/hwbinder`, `/dev/vndbinder`.
- Binder core state machine (`aosp/kbinder/src/core.rs`) + device adapter.
- kfd cross-process fd install (`kprocess::process_files`) for `TYPE_FD`.
- Arena mmap via `MmapMapper::map_binder_arena` (user `PROT_READ`, `DontCopy`,
  populate) so `MmSpace::write` can fill receive buffers.

If any of these is missing the suites fail or hang; triage via `BUGS.md`.

## Build / inject / run (parent executes; this agent did not run make)

```sh
# Build + inject into an existing rootfs image:
make uapps UAPPS=binder-raw-test

# Boot a guest with KFEAT_AOSP_BINDER=y and the image, then in the guest:
/usr/local/bin/binder-raw-test          # all four suites, summed failure count
# Individual suites:
/usr/local/bin/binder_basic             # exits failure count
/usr/local/bin/binder_refs
/usr/local/bin/binder_nested
/usr/local/bin/binder_unwind
```

Alternative injection for a unit-test ramdisk (no full rootfs):

```sh
make ramdisk_img RAMDISK_EXTRA="/path/binder_basic:/usr/local/bin/binder_basic"
```

Expected success: each suite prints `all checks passed` and exits 0; the runner
prints `ALL BINDER RAW TESTS PASSED` and exits 0.

## Guest runtime validation (sixth wave, parent-side run)

Run non-interactively under QEMU TCG (x86_64 host, aarch64 guest):

```sh
make rootfs                      # debian-openrc aarch64 (has /bin/bash, profile.d)
make uapps UAPPS=binder-raw-test # installs 4 suites + runner + autostart
# Force init.sh to fall through to the login shell (sources /etc/profile.d):
debugfs -w -R 'rm /usr/sbin/init' disk.img
make build                       # NORMAL (non-unittest) bundle
scripts/android/run-guest-binder-tests.sh --timeout 420
```

The autostart hook runs the runner and `exit 0`s the login shell → PID 1 exit →
kernel shutdown → QEMU exit. Serial is captured to `target/android-logs/`.
The runner honors `SUITES="..."` to select suites (used to skip the refs hang).

Results (2026-12-01, kernel @ K1/K2 fixed): **ALL BINDER RAW TESTS PASSED**
(65 ok / 0 FAIL; serial `target/android-logs/serial-20261201-041634.log`).

| Suite | Result | Notes |
|---|---|---|
| binder_basic | **12/12 pass** | protocol 8, ctx mgr, txn data/pid/sizes, TYPE_HANDLE, TYPE_FD cross-process writable, one-way serialization, REPLY/COMPLETE/ACQUIRE order, death cookie |
| binder_refs | **21/21 pass** | K1 FIXED: close wakes parked reader + clean exit (signal-zap wake + per-fd flush) |
| binder_nested | **4/4 pass** | no nested BR_TRANSACTION to mid-transaction thread; each caller gets its own reply |
| binder_unwind | **28/28 pass** | K2 FIXED: higher-priority inheritance applied; stack unwind / chain / dead-target all pass |

Historical K1/K2 triage is in `BUGS.md` (marked RESOLVED). No kernel crate was
modified by this validation; fixes were made by the parent's Binder/ktask agents.

## Compile-only validation done by this agent

All four suites compile clean with:

```sh
aarch64-linux-musl-gcc -static -nostdlib -ffreestanding -fno-pie -no-pie \
  -O2 -std=c11 -Wall -Wextra -Werror -o out/<suite> <suite>.c
```

Result: static `ET_EXEC` AArch64, no `INTERP`, `_start` present. **Guest
execution was not run** (make build/run forbidden for this agent); runtime
pass/fail is pending parent validation.

## Starry harness registration (external repo — submission kit ready)

Concrete submission kit lives in [`harness/`](harness/):
- `harness/case.toml` — `[[cases]]` + `[[cases.inject]]` block (prebuilt guest case).
- `harness/README.md` — build → stage artifacts → register → run → submission checklist.

Register under the Android/Binder suite; the guest path is green (65/65, K1/K2
fixed). CI persistence (periodic QEMU guest regression + Jenkins stage) is
documented in `docs/android/ci.md` via
`scripts/android/ci-guest-binder-regression.sh`.

## Files

- `binder_raw.h` — syscall layer + UAPI + helpers (mirrors kbinder/uapi.rs).
- `binder_basic.c`, `binder_refs.c`, `binder_nested.c`, `binder_unwind.c`.
- `run-binder-raw-tests.sh` — installed as `/usr/local/bin/binder-raw-test`.
- `uapp.toml` — prepare builds 4 binaries; install 4 + runner; no autostart.
- `docs/design.md`, `docs/security.md`, `BUGS.md`.
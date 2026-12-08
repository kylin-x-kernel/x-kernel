# binder-raw-test — Starry Test Harness registration

The harness lives in an external repo (`git@gitee.com:openkylin/starry-test-harness.git`).
This directory holds the **case artifact + registration snippet** to submit there.
The kernel-side guest suites are `uapps/binder-raw-test/{binder_basic,binder_refs,binder_nested,binder_unwind}.c`.

## 1. Build the guest binaries

```sh
# In the X-Kernel tree (aarch64 config with KFEAT_AOSP_BINDER=y):
make uapps UAPPS=binder-raw-test
# Artifacts: uapps/binder-raw-test/out/{binder_basic,binder_refs,binder_nested,binder_unwind}
#            + run-binder-raw-tests.sh (the runner)
```

The suites are static `ET_EXEC` AArch64, no `INTERP`, freestanding (`-nostdlib`).
They speak the Binder UAPI directly; no libbinger/libc dependency.

## 2. Stage artifacts into the harness

```sh
HARNESS=/path/to/starry-test-harness
CASE="$HARNESS/tests/cases/binder-raw-test/aarch64/bin"
mkdir -p "$CASE"
cp uapps/binder-raw-test/out/binder_basic   "$CASE/"
cp uapps/binder-raw-test/out/binder_refs    "$CASE/"
cp uapps/binder-raw-test/out/binder_nested  "$CASE/"
cp uapps/binder-raw-test/out/binder_unwind  "$CASE/"
cp uapps/binder-raw-test/run-binder-raw-tests.sh "$CASE/binder-raw-test"
chmod +x "$CASE"/*
```

Only `aarch64` is provided today (the suites use arm64 `svc #0`). For other
arches, port `binder_raw.h` syscall layer first; do not register them yet.

## 3. Register the case

Append the `[[cases]]` + `[[cases.inject]]` block from [`case.toml`](case.toml)
to the target suite (e.g. `tests/ci/suite.toml`, or a dedicated `tests/android/suite.toml`).
The inject `src` is relative to the harness root and uses `${ARCH}`.

## 4. Run

```sh
cd "$HARNESS"
XKERNEL_REMOTE=/path/to/x-kernel ARCH=aarch64 CASES=binder-raw-test make ci-test run
```

Success: the runner prints `ALL BINDER RAW TESTS PASSED` and exits 0.
Failure: per-suite `FAIL` lines + nonzero exit; harness keeps `logs/<suite>/<ts>/cases/binder-raw-test.log`.

## 5. Kernel prerequisites

The case is only green when the kernel Binder path is complete (see
`../WIRING.md`): `/dev/binder` nodes, core state machine, kfd cross-process fd
install, arena mmap (`MmapMapper::map_binder_arena`), killable read + per-fd
flush wake (K1), and EEVDF PI boost (K2). Triage via `../BUGS.md`.

## 6. Submission checklist

- [ ] Binaries staged under `tests/cases/binder-raw-test/aarch64/bin/`
- [ ] `[[cases]]` block added to suite.toml
- [ ] `CASES=binder-raw-test make ci-test run` green on aarch64
- [ ] PR to starry-test-harness references the X-Kernel commit that made it green
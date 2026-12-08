# aosp-rs — Android ABI adaptation staging

Reference: [zeroemu](https://github.com/zeroemu/zeroemu) (Apache-2.0),
commit `752b8ca9e812dd38c002967b672125c1bdfa77f3` (2026-11-28, v0.5.1).

## Status

**Scaffold / analysis only.** This directory is not a Cargo workspace member,
is not compiled into the kernel, and is not wired into any subsystem. The `.rs`
files are first-party module scaffolds that record the intended Android ABI
contract, wire constants, and implementation TODOs. `GAPS.md` is the gap
analysis ("需要补多少东西（以 zeroemu 为参照）").

No zeroemu code has been copied or imported yet. When code is actually adapted
or imported, record provenance in `vendor/sources.toml`, retain zeroemu's
NOTICE/attribution, and move production code into proper subsystem crates.

## Why under `vendor/`

Placed here per request as a staging/reference area. Note that `vendor/README.md`
normally describes byte-for-byte upstream imports; `aosp-rs` is currently an
exception: a first-party scaffold referencing an Apache-2.0 upstream, not a
vendored archive. There is no `sources.toml` entry because no archive has been
imported. Do not grow a catch-all kernel crate here.

## Contents

| File | Purpose | Eventual crate |
|---|---|---|
| `binder.rs` | Binder IPC driver scaffold (protocol 8, BC/BR, wire ABI); UAPI superseded by `aosp/kbinder/src/uapi.rs` | `aosp/kbinder` (created) |
| `selinux.rs` | SELinux personality scaffold (permissive first) | `security/kselinux` |
| `policy.rs` | SELinux CIL policy parsing scaffold | `security/kselinux` (policy submodule) |
| `properties.rs` | Android property area + service scaffold | `process/kproperties` |
| `pressure.rs` | PSI + reclaim scaffold for lmkd | `mm/kpsi` |
| `GAPS.md` | Gap analysis and effort estimate vs zeroemu | — |
| `BINDER-SPIKE.md` | P0 Binder spike plan: crate layout, integration points, test cases, tasks | `aosp/kbinder` |
| `CUTTLEFISH-TESTBED.md` | Cuttlefish-on-QEMU testbed setup and kernel-swap procedure | — |

## License

Apache-2.0. Scaffolds are KylinSoft. Adapted zeroemu code must retain its
Apache-2.0 NOTICE and attribution. The upstream Linux Rust Binder
(`drivers/android`) is GPL-2.0-only and must **not** be copied into a
distributed Apache-2.0 image; use it only as a behavioral reference.

## Next steps

See `GAPS.md` §9 for the full roadmap. Concrete preparation docs:

- `CUTTLEFISH-TESTBED.md` — set up the Cuttlefish-on-QEMU testbed, run the
  official kernel baseline, then swap in X-Kernel and record the first failure.
- `BINDER-SPIKE.md` — the P0 Binder spike: proposed `aosp/kbinder` crate,
  X-Kernel integration points, ported zeroemu raw-protocol test cases,
  task breakdown T1–T14, and acceptance criteria.

In short: read zeroemu's binder/selinux/properties/pressure and its
INTERNALS/KNOWN-GAPS docs; set up the testbed; do the Binder spike; keep
SELinux permissive until M2/M3.
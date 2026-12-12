# kdevice — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs` (module surface), `src/state.rs`
(lifecycle vocabulary), `src/object.rs` (DeviceObject, field 1: name),
and the tests in `ut-tests/` (mounted via crate-internal
`cfg(unittest)` path_mod_test). Trust surface: this crate
holds no I/O, no firmware input parsing, no locks, no FFI — its surface
is pure data vocabulary. The name field is a moved-in String; no
allocation occurs at read time (borrow only).

## Current posture

- **No unsafe code, no FFI, no inline assembly, no allocator calls,
  no cross-thread state**: `DeviceState` is a `#[repr(u8)]` Copy enum
  whose codecs (`as_u8`/`from_u8`/`as_str`) are total, const, and
  panic-free — `from_u8` returns `Option`, so a corrupted atomic word
  degrades to the caller's safe fallback rather than an invalid enum.
- Module surface is compile-checked: `#![no_std]`,
  `#![deny(missing_docs)]`, workspace lint inheritance.
- Dependency edges: none beyond core. The crate cannot reach a lock,
  an allocator, or firmware input today; the surface rule in
  `docs/design.md` keeps it so unless a member ruling says otherwise.

## Forward obligations (when members land)

Stated now so audits grow with the crate, not after it:

1. **Object members bring shared mutability.** `DeviceObject` and the
   handle-shaped fields (parent handle, weak back-reference) will
   introduce `Arc`/`Weak` and interior-mutability primitives; each
   unsafe block or lock-guarded field then needs a SAFETY contract in
   this file (pointer source, pin lifetime, lock timing — the shape
   already used in kbus and the deferred-probe queues).
2. **The numeric-id retirement keeps the ABA story honest.** While
   legacy ids still key the old registries, any kdevice-side cache of
   an id must go through the generation/tag protection that the
   mechanism layer provides; the handle-shaped identity model itself
   makes recycling structurally impossible for new code.
3. **Membership changes are security-relevant.** A newly admitted
   member changes this crate's trust surface; the member ruling and
   this document must land in the same change (design.md's member
   list updates with it).

No surface exists that today contradicts these obligations; this
document must be updated in the same change that adds any of them.

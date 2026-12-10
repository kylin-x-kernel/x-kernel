# kdriver — Security and Reliability Analysis

## Scope

The whole crate. At head this is `src/lib.rs` alone — a `no_std`
registration crate carrying the model contract in its module header
and no executable code.

## Current posture

The crate has **no unsafe blocks, no FFI, no inline assembly, no
locks, no I/O, and no untrusted-input paths**, because it has no
implementation surface yet. The module header is compile-checked
(`#![no_std]`, `#![deny(missing_docs)]`) and the workspace lint
inheritance (`[lints] workspace = true`) applies the same clippy and
rustc gates as every member. There is nothing to audit beyond that.

## Forward obligations (when the model lands)

These are the properties any future DriverObject code must carry into
this file, stated now so the audit grows with the crate:

1. **Generation tag is a security boundary, not an optimisation.** The
   planned register/unregister generation exists precisely so a stale
   driver id cannot bind against a recycled object (ABA). Its
   implementation must fail closed (a mismatched generation is
   rejection, never a bypass) and its overflow behaviour must be
   specified; that section will be mandatory here.
2. **Erased call seam.** Type-erased driver callbacks are the crate's
   expected future unsafe surface. Each will need a SAFETY contract
   covering the erased-type invariant, the lifetime of captured
   context, and the panic/unwind boundary — the same shape recorded
   for kbus's roster pins.
3. **Matcher table.** Match results drive bind; a matcher bug is a
   wrong-driver attachment, a reliability and potentially security
   issue. Table inputs (of/pci id strings) originate from firmware
   and must be validated before match, per the trust model already
   recorded for kdevmanager.

None of these surfaces exists yet; this document records the posture
and the obligations, and must be updated in the same change that adds
any of them.

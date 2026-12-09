---
id: CG-051-unit-test-context-placement
level: SHOULD
paths: ["**/ut-tests/**/*.rs", "**/tests/**/*.rs"]
checks:
  - backend: ai
triggers:
  - "#\\[def_test"
  - "#\\[test\\]"
  - "with_read"
  - "IrqSave"
  - "current_cpu"
---

# CG-051-unit-test-context-placement: Run each unit test in the context it needs

- **Rule**: A unit test SHOULD run in the context that matches the behaviour it
  verifies. Guest tests (`#[def_test]` under `ut-tests/`, executed inside the
  kernel under QEMU) are reserved for behaviour that needs live kernel context:
  real IRQ or preemption state, an actual RCU grace period, per-CPU or `current`
  state, the kernel allocator's failure behaviour, or linker-section and boot
  integration. A test that only drives pure logic over synthetic inputs and
  touches no kernel API SHOULD live as a host `#[test]` under `tests/`.
- **Scope**: Decide from the test body's actual kernel couplings (imports and
  calls), not from the crate's overall kind. A host-only crate may still carry a
  guest test when that specific test needs kernel context, and a kernel crate may
  host-migrate its pure-logic cases.
- **Why**: The two contexts have different toolchains and different blind spots.
  Guest runs are slow, cannot be driven by `cargo-mutants`, and cannot use loom
  or miri; host cannot construct kernel state, so a kernel-needing case placed on
  host never exercises the real path. A mismatch either wastes CI time (pure
  logic run in guest) or silently loses detection (a kernel-coupled behaviour
  tested only where it cannot run).
- **How to check**:
  1. Enumerate the test's kernel couplings: IRQ mask/unmask, `krcu::with_read` or
     `drain_callbacks`, `current_cpu`/per-CPU access, `ktask::spawn`, real
     allocation failure, or a boot/linker-section dependency.
  2. No coupling → host `tests/`; any coupling → guest `ut-tests/`.
  3. Borderline (reads per-CPU/`current`, or only needs a shimmable
     `NoPreemptIrqSave` guard) → prefer host, unless the grace/IRQ behaviour
     itself is what is under test.
- **Exceptions**: Redundancy between the two contexts is judged on the union of
  their detection, never on one side alone: a case that looks redundant within
  guest may be a sole killer of a host blind spot (host suites never call
  `read()` or `get_owned()`, which only guest exercises).
- **Migration (guest ↔ host)**: When relocating a test between contexts, the
  move MUST keep the bare-Cargo build green (`make check_host_tests`) and MUST
  NOT drop a mutation kill or coverage line that only the original copy
  provided — the union rule above still governs, so removing the old copy is
  only valid once the surviving context covers its detection.
- **Counter-example**:

```rust,ignore
// util/backtrace/ut-tests/dwarf_unittest.rs — marked as a guest #[def_test]
use alloc::{format, string::String};
use core::fmt;
use unittest::def_test;

#[def_test]
fn test_unwinder_stops_at_buffer_capacity() {
    let frame = plain_function_frame(); // synthetic DwarfReader, no kernel API
    // … renders strings and asserts
}
```

The inputs are synthetic `Frame`/`DwarfReader` and the only imports are `alloc`
and `core::fmt`; there is no IRQ, RCU, per-CPU or allocator coupling, so this
pure-logic case belongs in host `tests/`.

- **Example**:

```rust,ignore
// util/kxarray/ut-tests/insert.rs — a guest #[def_test] with real coupling
#[def_test]
fn rejected_replacement_preserves_input_and_existing_association() {
    let array = XArray::<KBox<usize>>::new();
    // …
    let result = {
        let _irq = kspin::IrqSave::new(); // IRQ masking changes preflight admission
        unsafe { array.set_with_flags(0, offered, AllocFlags::NOWAIT) }
    };
    // … asserts the original value survives via read
}
```

This asserts that IRQ-masked preflight rejects replacement before publication;
it needs live interrupt context that host cannot construct, so it stays guest.

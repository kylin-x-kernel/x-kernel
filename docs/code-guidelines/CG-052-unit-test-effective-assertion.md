---
id: CG-052-unit-test-effective-assertion
level: MUST
paths: ["**/*.rs"]
checks:
  - backend: ai
triggers:
  - "#\\[def_test"
  - "#\\[test\\]"
---

# CG-052-unit-test-effective-assertion: A test must assert the contract it claims

- **Rule**: A unit test MUST assert the behaviour it claims to verify. Each test
  needs at least one statement whose outcome depends on the system under test
  producing the correct result — a value/state/count/error comparison, a
  `?`-propagated `Result`, an `is_ok()`/`is_err()` check on the returned outcome,
  or a positive assertion that an operation fails. Passing because the code
  merely ran without panicking, or because a compile-time bound held, is not
  detection.
- **Scope**: `#[def_test]` (guest) and `#[test]` (host) test bodies and their
  helper functions.
- **Why**: AI-generated suites routinely construct, call and drop without
  checking, giving false confidence. Coverage measures breadth (was the line
  executed); the assertion is the depth (can the test fail on a wrong result). A
  test that cannot fail on a wrong outcome adds CI cost and dilutes failure
  localisation while detecting nothing — the bloat the UT standard targets.
- **How to check**:
  1. Read the test name and identify the contract it claims.
  2. Confirm a runtime check on the system-under-test result, not merely that it
     did not crash — assert the specific observable and include a diagnostic
     message (`assert_eq!(got, want, "context")`).
  3. Reject construct → call → drop bodies whose only signal is that nothing
     panicked.
  4. Pin the invariant, not an incidental constant: a hard-coded snapshot that
     changes under unrelated edits (for example an enum variant count) rots the
     test unless that exact value IS the contract (a wire or ABI layout).
- **Exceptions**: A test whose only contract is a type-level property (`Send`,
  `Sync`, `repr` layout) MAY assert it at compile time, but only when no runtime
  behaviour is reachable to check; if the test also constructs and uses the
  value, it MUST assert the effect. A negative test may assert a failure
  condition; prefer an explicit error-kind / `is_err()` assertion over
  `#[def_test(should_panic)]`, whose `no_std` support is incomplete.
- **Counter-example**:

```rust,ignore
// util/kxarray/tests/host/storage.rs — asserts "no panic", not the contract
fn empty_removal_storage_can_be_retained_by_its_future_owner() {
    fn require_send_sync<T: Send + Sync>() {}
    require_send_sync::<Owner>();
    let removal = unsafe { array.prepare_remove(AllocFlags::NOWAIT) }.unwrap();
    thread::spawn(move || drop(Owner { _removal: removal })).join().unwrap();
}
```

The only runtime signal is that `prepare_remove` returned `Ok` and the thread did
not panic; nothing asserts the retained-storage behaviour the name describes, so
the test passes for any non-panicking run. Because it also constructs and uses
the value, the type-contract exception does not apply — it must assert the effect.

- **Example**:

```rust,ignore
// mm/alloc-engine/tests/buddy_stress.rs — asserts the exact post-condition
assert_eq!(addr, target, "{context}: allocate_pages_at moved the block");
```

This pins the specific observable — the returned address equals the requested
target — and names the failure, so a regression cannot slip through as a mere
"the call returned".

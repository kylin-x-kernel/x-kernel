---
id: CG-053-kernel-test-isolation
level: MUST
paths: ["**/ut-tests/**/*.rs"]
checks:
  - backend: ai
triggers:
  - "#\\[def_test"
  - "\\.store\\("
  - "fetch_add"
---

# CG-053-kernel-test-isolation: Isolate guest tests that touch shared state

- **Rule**: A `#[def_test]` that mutates state shared beyond itself — a
  module-level `static`/`static mut`, a global registry or hook slot, or an
  exclusive kernel resource (IRQ line, timer, pid, per-CPU slot) — MUST either
  be marked `#[def_test(serial)]` (so it runs alone before the parallel workers)
  or confine the mutation to a scoped fixture that restores the state on drop.
  A bare concurrent `#[def_test]` MUST NOT depend on or write such shared state.
- **Scope**: `#[def_test]` bodies under `ut-tests/`. This is the CG form of the
  repo's [git-and-testing.md → Unit Test Determinism And
  Isolation](../ai/skills/code-guidelines/git-and-testing.md) guidance, made
  enforceable at review.
- **Why**: the runner (`entry/src/main.rs`) partitions `serial`/`user` tests to
  run first, then runs the rest concurrently on a worker pool of
  `min(n, max(1, nr_cpus * 4))` tasks. Two parallel tests sharing a counter do
  `store(0)` + `load()` on the same static and race, so the result depends on
  scheduling — non-deterministic pass/fail that rots CI and contaminates other
  tests.
- **How to check**:
  1. Does the test write a module-level `static`, a global registry/hook, or take
     an exclusive resource (a specific IRQ number, timer, pid, per-CPU slot)?
  2. If yes → make it `serial`, OR wrap the shared mutation in an RAII guard
     that installs and restores on drop, OR allocate a test-owned, conflict-free
     resource instead of a hard-coded shared one.
  3. Prefer a scoped RAII fixture over `serial` when only a small global is
     touched — it keeps the suite parallel and CI fast; reserve `serial` for
     whole-runtime isolation.
  4. The test MUST NOT leave a global hook, waiter, queue, IRQ mapping or pending
     bit installed after it finishes.
- **Exceptions**: A test that only *reads* shared immutable state, or uses a
  test-owned/thread-local fixture, needs no serial. Deterministic, self-contained
  logic (no global write) should stay parallel.
- **Counter-example** (real violation — bare concurrent tests share a module static):

```rust,ignore
// mm/page_table/ut-tests/table64.rs
static ALL_CPU_FLUSHES: AtomicUsize = AtomicUsize::new(0);

#[def_test]
fn deferred_kernel_invalidation_performs_and_retries_the_shootdown() {
    ALL_CPU_FLUSHES.store(0, Ordering::Relaxed);
    // … other CPUs' provider does ALL_CPU_FLUSHES.fetch_add(1, …)
    assert_eq!(ALL_CPU_FLUSHES.load(Ordering::Relaxed), /* expected */);
}
```

`store(0)` then `load()` on a module `static`, running on the parallel worker
pool alongside another test that touches the same counter, makes the assertion
depend on interleaving — it needs `serial` or a scoped guard.

- **Example** (correct — serial + RAII scope that restores the global hook):

```rust,ignore
// arch/kirq/ut-tests/bottom_half_deferred.rs
#[def_test(serial)]
fn scoped_executor_restores_registered_hook_after_clear() {
    let _outer = super::ScopedDeferredExecutor::clear();
    assert!(register_deferred_executor(DeferredExecutorHooks { on_hardirq_exit: Some(first_hook) }));
    {
        let _inner = super::ScopedDeferredExecutor::clear();
        assert!(register_deferred_executor(DeferredExecutorHooks { on_hardirq_exit: Some(second_hook) }));
        clear_deferred_executor();
    }
}
```

The hook slot is a global visible to other CPUs' IRQ tails, so the test is
`serial` and installs/restores it through `ScopedDeferredExecutor` guards.

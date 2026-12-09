---
id: CG-054-unit-test-determinism
level: MUST
paths: ["**/ut-tests/**/*.rs", "**/tests/**/*.rs"]
checks:
  - backend: ai
triggers:
  - "#\\[def_test"
  - "#\\[test\\]"
  - "ktask::sleep"
  - "monotonic_time"
  - "nr_cpus"
---

# CG-054-unit-test-determinism: Unit tests must not depend on time or ordering

- **Rule**: A unit test MUST NOT decide pass/fail from real time, scheduler or
  host speed, boot ordering, or execution order. Forbidden: wall-clock thresholds
  ("finish within N ms"), median/min/max timing, real `sleep`/busy-wait, fixed
  retry or yield counts ("N yields is enough"), reliance on `nr_cpus` or a
  specific CPU id, and dependence on a global initialized by an earlier test.
  Drive the observable state with a deterministic action and assert the result.
- **Scope**: `#[def_test]` (guest) and `#[test]` (host) bodies. This is the CG
  form of the repo's [git-and-testing.md → Unit Test Determinism And
  Isolation](../ai/skills/code-guidelines/git-and-testing.md) guidance.
- **Why**: guest tests run on a concurrent worker pool and CI load varies; a
  test gated on elapsed time, a real sleep, or a fixed retry count passes or
  fails by scheduling, not logic — flaky, non-reproducible, and a source of
  phantom regressions.
- **How to check**:
  1. Scan for `ktask::sleep`/busy-loop/`monotonic_time`/`Instant::now`, fixed
     `for _ in 0..N { yield }` retries, `nr_cpus`/CPU-id assumptions, or reliance
     on prior-test state.
  2. Replace waiting with an explicit deterministic driver — `run_one_work()`,
     `run_pending_softirqs()`, `dispatch_actions()`, `complete()`, a provider
     hook — that forces the state, then assert it.
  3. For time logic, inject a virtual/fake clock and assert computed values; never
     assert on elapsed wall time.
  4. Allocate test-owned, conflict-free resources; do not assume a CPU count or
     boot order.
  5. Throughput, latency, fairness and stress belong to integration/perf/soak
     harnesses, not unit tests.
- **Exceptions**: A genuinely needed bounded liveness wait MAY stay, but only
  with a generous margin, `#[def_test(serial)]`, and a comment naming the
  invariant; prefer an injected clock or deterministic driver over any real-time
  dependence.
- **Counter-example** (real — bare test sleeps on wall-clock):

```rust,ignore
// fs/filesystems/kext4/ut-tests/journal/tests.rs
#[def_test]
fn active_journal_defers_age_checkpoint_until_space_pressure() {
    let cutoff = ktask::monotonic_time();
    ktask::sleep(ktime_types::TimeSpan::from_millis(1));
    commit_test_allocation(&mut fs);
    // behaviour gated on a real 1 ms sleep + monotonic clock
}
```

The real `sleep` and `monotonic_time` make the outcome depend on scheduling and
timer granularity — flaky under the parallel pool.

- **Example** (correct — deterministic driver instead of waiting):

```rust,ignore
// task/kworkng/ut-tests/services_unittest.rs
unsafe { queue.queue_work(work.as_ref(), Some(cpu)) }.unwrap();
softirq::run_pending_softirqs();   // force progress, no sleep
work.flush().unwrap();
assert_eq!(calls.load(Ordering::Relaxed), 1);
```

`run_pending_softirqs()` drives the work to completion synchronously, so the
assertion reflects logic, not timing.

# Unit Test Authoring

Use this topic when adding, moving, deduplicating, or reviewing X-Kernel unit
tests in either context: host `#[test]` (Cargo, on the build agent) or guest
`#[def_test]` (`ut-tests/`, run inside the kernel under QEMU via `make unittest`).
It is the "how to think / how to check" layer; the enforceable clauses live in
`docs/code-guidelines/CG-051..055`.

## Two contexts
- **host** — standard `cargo test`; native, fast; supports `cargo-mutants`,
  loom, miri. No kernel state is constructible here.
- **guest** — `#[def_test]`, registered in the `.unittest` linker section, run in
  the kernel. Flags: `serial` (runs alone first), `user` (own user task).
  Unmarked tests run concurrently on an `nr_cpus * 4` worker pool.

## Choosing the context — CG-051
Needs live kernel context (real IRQ/preempt/RCU grace/per-CPU/`current`, real
allocator failure, linker/boot integration) → **guest `ut-tests/`**. Pure logic
over synthetic inputs with no kernel API → **host `tests/`**. Borderline (per-CPU/
`current` reads, shimmable `NoPreempt`) → prefer host unless the grace/IRQ
behaviour is itself the subject.

## Writing a good test — CG-052 / CG-053 / CG-054
- **Assert the contract** (CG-052): at least one runtime check on the result —
  a value/state/count/error comparison, `?`, or `is_err()`/`is_ok()` — not just
  "ran without panicking". Assert the specific observable, with a message.
- **Isolate shared state** (CG-053): a guest test that writes a module `static`,
  a global registry/hook, or takes an exclusive resource must be `serial` or use
  an RAII guard that restores on drop; never leave global state installed.
- **Be deterministic** (CG-054): no real `sleep`/wall-clock, fixed retry/yield
  counts, `nr_cpus`/CPU-id or boot-order dependence; drive progress with
  deterministic actions (`run_one_work()`, `run_pending_softirqs()`, provider
  hooks) and inject clocks for time logic.
- **Name and organise**: name the behaviour contract; extend an existing case
  rather than adding a near-duplicate with overlapping axes.

## Cross-harness coordination — CG-055
- Coverage is the **union of source lines** across host and guest (dedupe; never
  double-count).
- Redundancy and deletion are judged on the **union of kills ∪ coverage across
  BOTH contexts** — never one side alone. Sole killers and sole-coverage lines
  are protected.
- Moving a test between contexts (CG-051 Migration): keep the bare-Cargo build
  green and never drop a kill/coverage line unique to the moved copy.
- Removing or merging cases requires **union "not-decreasing" evidence from the
  UT governance tooling** — see that tooling's own documentation for how to
  produce it. Where that evidence is not yet available, **do not delete**; keep
  the case.
- Current availability: the **host** mutation matrix is runnable (host cargo-mutant
  runner + `cargo-llvm-cov`), so host-internal redundancy can be trimmed once the
  dual-constraint (kills ∪ coverage) is shown not to regress. **Guest-internal and
  cross-environment deletions stay gated** until the guest mutation tool lands on
  main — produce evidence and confirm before removing anything.

## Review checklist
- [ ] right context for the behaviour (CG-051)
- [ ] asserts the contract, not just no-panic (CG-052)
- [ ] shared-state → serial or RAII, restored on drop (CG-053)
- [ ] no real time / CPU-count / ordering dependence (CG-054)
- [ ] any deletion/merge backed by host+guest union evidence, else keep (CG-055)
- [ ] no new near-duplicate; extend the existing case where the axis overlaps

## See also
- `docs/code-guidelines/CG-051..055` — the enforceable rules
- `git-and-testing.md` — commit structure and regression-test expectations
- the `test-harness` skill — the separate user-space syscall regression harness

---
id: CG-055-cross-harness-test-dedup
level: MUST
paths: ["**/ut-tests/**/*.rs", "**/tests/**/*.rs"]
checks:
  - backend: ai
triggers:
  - "#\\[def_test"
  - "#\\[test\\]"
---

# CG-055-cross-harness-test-dedup: Dedup and deletion judged on the host+guest union

- **Rule**: Any change that removes, merges, or "simplifies" a unit test MUST
  show that the **union of host and guest detection does not regress**: every
  mutation kill and every covered source line the removed test uniquely provided
  must remain covered across both contexts. Redundancy is judged only on the
  cross-harness union, never on one side alone.
- **Scope**: test removal / merge / simplification diffs across `ut-tests/` and
  `tests/`.
- **Why**: The two harnesses have complementary blind spots. A test that is
  subsumed within its own context can be the sole killer of a mutant the other
  context cannot reach, so single-side minimisation silently deletes real
  detection. Confirmed on mainline: `kxarray` host never calls `read()` /
  `get_owned()`; the guest case that looks redundant inside guest is a sole
  killer of a host blind spot.
- **How to check**:
  1. Classify each removed test: is it the sole killer of any mutant, or the sole
     coverer of any line, in the host+guest union? If yes → it MUST NOT be
     removed.
  2. Confirm the surviving union of kills ∪ coverage is not smaller than before
     (or the coverage delta is explicitly documented and accepted).
  3. Attach the before/after union evidence (guest mutation matrix + host mutation
     run + merge, produced with the UT governance tooling; see that tooling's
     docs) to the change. No evidence → the deletion is not valid.
  4. A mutant that neither context kills may be an **equivalent mutant** (for
     example `x / 1`, or an over-allocation that does not change behaviour) —
     classify before treating it as a gap; do not add a test to chase a
     provable-equivalent mutant.
- **Exceptions**: None for removal. Simplifying an assertion (rather than
  deleting a case) follows CG-052 and must still kill the same mutants.
- **Counter-example** (single-side pruning loses detection):

```rust,ignore
// deleting the kxarray guest invalid_flags_* case because "guest already has a
// superset case" — the guest case is subsumed WITHIN guest, but it is a sole
// killer of a host blind spot; guest-only subsumption must not authorize deletion.
```

- **Example** (correct): a dual-constraint minimal set is proposed only after the
  host+guest union shows `kills ∪` and `coverage ∪` unchanged, sole killers are
  kept, and the before/after evidence is attached to the change.

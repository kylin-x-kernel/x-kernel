# klist published-chain models — Security and Reliability Analysis

## Scope

The whole package: `Cargo.toml`, `publication.rs` and this documentation. Nothing
here is shipped — `publish = false`, the package sits in its own `[workspace]`, and
no kernel crate depends on it. It contains no `unsafe`, no FFI, no `asm` and no
`static mut`.

It does read one file: the drift guard opens
`vendor/intrusive-collections/src/rcu_linked_list.rs` with `std::fs::read_to_string`
and asserts the orderings the models assume. That input is a deterministic in-repo
source file resolved from `env!("CARGO_MANIFEST_DIR")`, not external or
attacker-controlled data; the worst a wrong path can do is fail the test with the
path printed. No firmware structure and no user memory is read.

Its trust surface is evidential rather than executable. These models are part of the
safety argument for a production operation set, so a wrong or stale model is a defect
in the argument, not in any binary.

## Trust model

```text
production edges (vendor rcu_linked_list.rs, via klist::Published)
   |
   | restated as identity-integer slots with the same orderings
   v
loom::model closures  (exhaustive interleaving exploration)
   |
   v
positive models must pass; negative controls must panic
```

## Unsafe surface

None. The package has no `unsafe` block of its own; Loom supplies its atomic and
thread types, and the models only load and store identity integers.

## What the models prove

1. A release publish paired with an acquire reach never exposes a node whose payload
   was written after the exposure store.
2. A detach that writes only its own edge leaves an in-flight reader able to finish
   the walk.
3. A survivor reached through a detach's splice carries its payload.
4. Two successive detaches never make the head step back to a node the chain already
   detached (the failure a stale-splice writer would produce).

## What they do NOT prove

- **Nothing about reclamation.** Storage is retained by `loom::sync::Arc` until every
  thread joins, so no model can say whether a grace period ended, whether a reader
  outlived its protection window, or whether a `klist::Protection` was honestly
  minted. Those are the lifecycle layer's obligations and are tested there.
- **Only part of the production code, and only textually.** The models restate the
  edges with integers; they never call `RcuLink`, because Loom needs its own atomics.
  The drift guard closes part of that gap — it reads the production source and fails if
  `reach`, `publish_next` or `detach_next` no longer use the orderings the models
  assume, or if `detach_next` grows a second store — but it is a textual check, so a
  redesign that keeps those tokens while changing their meaning still needs review.
  That is why the mapping in `docs/design.md` names the production boundary per model,
  and why a change to the published operation set must update this package in the same
  review.
- **No hardware behaviour.** Loom models the C11 memory model on one machine, so it
  covers interleavings, not cache effects, and says nothing about NMI, interrupt
  nesting or CPU migration.

## Failure modes

| Failure | Effect | Containment |
| --- | --- | --- |
| A model drifts from production (an edge renamed or reordered) | The suite passes while proving nothing | `production_edges_still_use_the_modelled_ordering` fails on a renamed function, a weakened ordering or a second store in `detach_next`; the mapping table in `docs/design.md` covers what text cannot |
| A negative control stops panicking | Its property is no longer detected | Each control is `should_panic`, so a silent control fails the run |
| Exploration truncated by an environment limit | A counterexample is missed | The run command fixes no `LOOM_*` limit; `Cargo.lock` pins `loom = 0.7.2` |
| Kernel rustflags leak in | The host-only build inherits `cfg(unittest)` and fails to compile | The run command clears `RUSTFLAGS`; `scripts/ci/run_host_tests.sh` builds this manifest on its own |
| A model passes for the wrong reason | A false green that looks like evidence | Every model carries a control that must panic; a property with no reachable failure is deleted rather than kept as decoration (the repeated-detach model was rewritten once its first version proved unfalsifiable) |

## Residual and follow-ups

- The models cover four properties. A new published operation — a bidirectional walk,
  an insert at a known middle position, a batch detach — needs its own model and its
  own negative control, recorded in the mapping table.
- The threaded host suite `tests/published_contract.rs` complements these models with
  real storage, real destructors and exact reclamation accounting. Neither replaces
  the other: the models cover interleavings threads cannot force, the host suite
  covers object lifetime the models abstract away.

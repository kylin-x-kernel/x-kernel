# klist published-chain models — Design

## Purpose

This is a host-only test package (`publish = false`, its own `[workspace]`, so it
never joins the kernel dependency graph) whose single job is to prove the memory
order of `klist`'s published chain: the release/acquire pair behind
`RcuLink::publish_next` and `RcuLink::reach`, and the detach rule that a severed
node's own forward edge survives. Host-thread tests cannot prove either — on x86 a
weakened store still passes, and one machine explores only the interleavings the
scheduler happened to pick. Loom explores every interleaving of the atomic
operations in a model, which is why these live here rather than in
`tests/published_contract.rs`.

Audience: whoever changes the published operation set, in this crate or in the
vendored list base, and needs to know what the change must still hold.

## Background

The production operation set is `RcuLink` in
`vendor/intrusive-collections/src/rcu_linked_list.rs`, surfaced through
`klist::Published`. Its rules are `include/linux/rculist.h`'s: exposure writes are
release stores, reads are acquire loads, and a detach rewrites the predecessor slot
only. Those are ordering claims, and ordering claims need a model checker rather
than a lucky schedule.

## Design

```text
tests/models/
  Cargo.toml      standalone package; dev-dependency loom = "=0.7.2"; one test target
  publication.rs  the models: one function per property, plus its negative controls
  README.md       run command only
  docs/           this file and docs/security.md
```

Modelling choices, each of which is load-bearing:

| choice | why |
| --- | --- |
| slot contents are identity integers (0 empty, 1 = A, 2 = B) | no raw pointers under the model, so a mis-ordered edge shows up as a wrong identity rather than a wild dereference |
| payload initialization is a `Relaxed` store | a negative control can expose a stale payload without creating an undefined Rust data race, which is what makes the weakening tests meaningful |
| `loom::sync::Arc` retains all simulated storage until join | the models cover ordering and the detach rule only; they say nothing about reclamation timing |
| every initializing write happens on the writer thread | a reader asserting on data its own thread wrote would pass trivially; the point is cross-thread visibility |

## Model-to-production mapping

| Model | Implementation boundary | Forbidden result |
| --- | --- | --- |
| First publication | `RcuLink::publish_next` exposure store vs `RcuLink::reach` load | A reached node whose payload initialization is not visible |
| Detach writes its own edge only | `RcuLink::detach_next`: successor read, then a store to this edge only | A reader standing on the detached node finding its forward edge cleared |
| Spliced survivor payload | `detach_next`'s store, then a reader's load of that edge | Reaching the spliced survivor without its payload |
| Repeated detach | two successive `detach_next` calls, reader sampling the head twice | The head stepping back to a node the chain already detached |

## Testing

Positive models keep the production `Release`/`Acquire` pair. Every model has at least
one `should_panic` control that must find a counterexample: weakening one store or load,
adding the forbidden write to a detached node, or splicing the previously detached
node's address instead of the current successor. A passing run therefore includes having
*falsified* each claim at least once — a model with no possible failure is not evidence,
which is why the head-stepping-back control exists rather than a walk that could only
ever be monotone. Inventory: four model functions, one positive test each, and five
controls (the splice model carries two, one per weakened end of its ordering chain).

A tenth test is not a model but a **drift guard**: `production_edges_still_use_the_modelled_ordering`
reads `vendor/intrusive-collections/src/rcu_linked_list.rs` and asserts that `reach`
still loads `Acquire`, that `publish_next` still stores the exposure edge `Release`
(and clears the new node's own edge first), and that `detach_next` writes exactly one
edge. It exists because the models restate production rather than call it, so a
weakened ordering in production would otherwise leave every model green. It is a
textual check: it catches a weakened or reordered edge, not a redesign. Verified by
negative control — changing `reach` to `Relaxed` fails it with the matching message.

Nine model tests plus the drift guard: ten.

## Dependencies

`loom = "=0.7.2"`, dev-dependency only, pinned exactly. No kernel crate is reachable
from this package: the models restate the production edges with integers rather than
linking the production code, which is why a change to `RcuLink` must be mirrored here
by hand. The drift guard above reads the production source by relative path
(`env!("CARGO_MANIFEST_DIR")` plus four levels up), so this package must stay at
`util/klist/tests/models/` for that test to find it.

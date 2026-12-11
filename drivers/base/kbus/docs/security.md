# kbus — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs`, `src/instance.rs` (facade wiring,
controller role), `src/proto.rs` (protocol traits), plus the host-lane
suite in `tests/`. kbus holds no I/O, no firmware input, no syscalls.
Since the rosters moved onto the `klist` base, kbus's trust surface is
consumer-contract wiring; the memory-safety surface lives in the base.

## Trust Model

```text
caller threads (bus subsystems, later mechanisms)
   |
   | inputs: Arc<dyn BusDevice|BusDriver> handles, &Arc keys
   v
BusInstance (facade)
   +-- devices / drivers: KList rosters  →  util/klist (base)
   |     the base owns the lock, the nodes, and ALL unsafe code
   |     (audit: util/klist/docs/security.md)
   +-- controller: one SpinNoPreempt<Option<Weak<dyn BusDevice>>> (safe API)
   v
yielded handles (Arc clones; caller-owned lifetime)
```

Callers are trusted to obey the documented contracts (detach callbacks
do not re-register; walk-while-removing consumers adopt the
restart-or-collect shape; controller attachment attests relations kbus
cannot verify). Breaking those contracts degrades callers, not memory
safety.

## Unsafe surface (complete audit list)

**None in this crate.** The klist-base migration removed every `unsafe`
construct from kbus: the walk pin, the node adapters, and the roster
`Send/Sync` proofs are now the base's — enumerated with their
preconditions at `util/klist/docs/security.md`. kbus keeps behavioural
pins instead: the refcount-sequence probes of suite group 7 (anchor
pin + late death through the facade), the `Send + Sync` compile pin of
group 8, and the detach-timing spec of group 9 (the callback observes
an already-clean roster and a live handle — the migrated
node-retired/handle-alive shape pinned as behaviour).

## Concurrency invariants

- No allocation, log call, or callback runs inside a roster lock —
  now a base construction (no base method executes consumer code
  under the lock), restated for facade readers.
- Unlink-before-notify ordering is the detach contract (Linux
  `device_del` shape); walkers pin the cursor node, so a node unlinked
  under a walker cannot be freed until the walk releases it.
- Roster `count` is lock-guarded bookkeeping in the base; the suite
  pins `count == walk.count` after every operation sequence.

## Resource limits

Lists are bounded by system reality (tens of entries per bus instance).
Unregistration scans are O(n) pointer compares — documented, not
audited as DoS surface; no untrusted input reaches kbus APIs.

## Residual risks

- Re-entering roster operations from `on_bus_detach` no longer races a
  held lock (the base runs callbacks with nothing held), but the
  contract still forbids re-registering from inside the detach hook —
  an unregister→register→unregister cascade is unbounded by
  construction, so the prohibition stays contractual, matching the
  documented shape.
- The stop-on-current-removal walk truncation can silently shorten
  walk-while-removing consumers that skip the restart-or-collect
  design ruling; mitigated by the contract text on the `BusInstance`
  facade (pointing at the base's `KWalk` docs).

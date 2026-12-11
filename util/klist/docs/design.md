# klist — Design

## Purpose

`klist` is x-kernel's system-wide intrusive-list base: one crate, two
shapes. Shape ① (the private `link` module, re-exported at the root)
carries the embedded-link vocabulary; shape ② (`KList`) is the owning
roster that lists `Arc` handles and iterates them under the Linux klist
walk protocol. By the 12-10 ruling this crate is the repository's
designated SINGLE holder of the intrusive-list backend: everything that
lists things should speak `klist` so the backend name disappears from
consumer sources and manifests. That exclusivity is the migration TARGET,
not the current graph: pre-ruling direct holders remain in the tree until
batches 1-3 retire them (see Migration), and check-deps rule 4 — the
machine enforcement — is pending.

The intended audience is developers building handle-keyed rosters (bus
inventories first, core-service lists later) or auditing the one place
where the repository's intrusive-list SAFETY lives.

## Background

Linux's `struct klist` (include/linux/klist.h:18) pairs a spinlock-guarded
list (k_lock:19, k_list:20) with refcounted nodes (`struct klist_node`,
klist.h:37) walked by the `klist_iter_init`/`klist_next` protocol, whose
step pins the cursor node via `kref_get` (lib/klist.c:394). The driver
core uses it as a "the table holds the node" listing (the `knode_bus`
shape).

This crate keeps that SHAPE and adapts three points to Rust, each
recorded in the source headers (PRINCIPLES P11/P2):

1. the walk STOPS when its current node is concurrently unlinked, where
   Linux re-anchors and continues (lib/klist.c:396) — stopping is what a
   safe port can promise without a dead-node relink machinery;
2. `insert` is idempotent on the handle (Linux trusts the caller);
3. there are no get/put callbacks (klist.h:21-22): the `Arc` strong
   count IS the modern `n_ref`, so the refcount-guarding hooks are
   structural here; detach notifications stay consumer contracts
   (ruling 12-10-A).

The accepted bus-roster probes in
`drivers/base/kbus/tests/kbus_inventory.rs` are the behavioural mother
copy of the suite in `tests/klist_contract.rs`.

## Design

### Shape ① — the `link` module (zero logic)

Re-exports the backend types the first two migration batches import —
`LinkedList`, `LinkedListLink`, `LinkedListAtomicLink`, `Adapter`,
`LinkOps`, `DefaultLinkOps`, `container_of`, `intrusive_adapter` — and
states the node discipline (build outside the lock; validate under the
same lock that removes; the three-part SAFETY note). It contains no
logic of its own.

Name note: the 12-10 design ticket said to re-export the adapter macro
under a renamed klist alias. That is
mechanically impossible: the macro's internal arms recurse by bare name
(upstream `adapter.rs`), which resolves at the CALLER's scope, so a
rename breaks every expansion. The macro keeps its own name and only the
backend CRATE PATH root is unified behind klist — which is what the
dependency rule blacklists.

### Shape ② — `KList<T, G>` (all of the logic)

```text
KList<T: ?Sized + Send + Sync, G: BaseGuard = NoPreempt>
  +-- inner: SpinLock<G, Roster<T>>
        +-- Roster { list: LinkedList<NodeAdapter<T>>, count: usize }
        +-- KNode<T> { value: Arc<T>, link: LinkedListLink }   (private)
```

Public surface (root re-exports): the `KList` type with `new`, `insert`,
`remove`, `find`, `walk`, `count` and its `Default` impl, and the
`KWalk` iterator type implementing `Iterator<Item = Arc<T>>`.

Protocol properties, each pinned by a group in `tests/klist_contract.rs`:

- **handle identity** — a listing IS the allocation; `insert` never
  double-lists, `remove` matches pointer equality, twins by name are two
  listings (groups 2, 4);
- **build outside the lock** — the node is allocated and initialized
  before `inner.lock()`; the critical section only links or unlinks
  (`insert`, `remove` bodies);
- **record before death** — `remove` unlinks first, then hands the
  handle to the caller; a consumer's detach notification therefore runs
  on an entry already off the roster, outside the lock (group 3;
  PRINCIPLES P13);
- **anchor pin + late death** — `KWalk::next` re-reads `is_linked` and
  re-anchors `cursor_from_ptr` under the lock, pins the new cursor node
  by its `Arc`, and releases the old anchor outside the lock; an
  unlinked node dies only when roster and walk have both let go while
  yielded handles keep the value alive (group 5);
- **find-by-predicate** — `find` runs the scan on the walk protocol:
  the predicate is evaluated OUTSIDE the lock on value-level clones,
  the scan stops at the first link-order hit, and the returned handle
  is that pinned clone (never an index to re-lookup); a concurrent
  remove can still take the value right after, the same openness every
  walk step has (group 10);
- **count coherence** — `count` shares the list's critical section
  (group 6);
- **thread shape** — `KList` is `Send + Sync` by the roster proof;
  `KWalk` is thread-local by construction (it owns an `Arc<KNode>`
  anchor). Group 7 pins the former.

The guard axis: `G` selects the kspin guard (`NoPreempt` default;
`NoPreemptIrqSave` for interrupt-reachable rosters). On the host lane
every guard aliases `NoOp` (task/kspin/src/guard/types.rs:195-199), so
no host test can distinguish guards; the axis is instead pinned by the
compile-time coercion `_guard_reaches_the_lock` in `src/list.rs`, whose
kernel-lane build fails if `G` stops threading into the lock. The 12-10 follow-up ruling keeps the lock concrete: no
`ListLock` abstraction axis is opened — a sleeping-lock roster would be
a different type, not this one with another parameter.

## Dependencies (Cargo ground truth)

- `intrusive-collections.workspace = true` — the backend. The workspace
  root declares it in `[workspace.dependencies]`; this crate is the
  designated sole member-level holder (12-10 ruling): the first consumer,
  kbus, already runs on this base and declares no backend dependency of
  its own, while the remaining pre-migration holders (drvcore, kirq, and
  the batch-2/3 crates) still declare it directly until their batches
  retire those uses;
- `kspin.workspace = true` — `SpinLock`, `BaseGuard`, `NoPreempt`,
  `NoPreemptIrqSave`;
- no features; `#![no_std]` with `extern crate alloc`;
- the test suite is host-lane (`tests/`), using `std`.

## Invariants (state model)

There is no state enum; the list invariants are: (1) `count` equals the
number of linked nodes at every lock release; (2) every node's `link` is
either unlinked-and-owned-by-exactly-one-`Arc`-temp or linked-in-this-
list; (3) a node is reachable outside the lock only through an `Arc`
clone (roster, or walk anchor). Transitions: `insert` (temp → linked,
count+1), `remove` (linked → temp, count-1, then dropped outside the
lock), `KWalk::next` (anchor swap; the released temp dies outside the
lock).

## Files

```text
Cargo.toml                    backend + kspin (the designated sole holder,
                              see Dependencies)
src/lib.rs                    head notes, root re-export list
src/link.rs                   shape ① re-exports + discipline template
src/list.rs                   shape ② roster (pin, KList, KWalk)
tests/klist_contract.rs       ten host-lane contract groups
docs/design.md / docs/security.md
```

## Migration and open ledgers

Batch plan: batch 1 (landed) migrated the bus rosters — kbus now depends
on this crate instead of the backend (`drivers/base/kbus/src/instance.rs`
is a pure facade); batch 2 migrates `drvcore` deferred + `kirq` to shape
①; batch 3 covers the core domain crate by crate. The check-deps
rule 4 (backend-root bans for every other crate, with a ratcheting
exemption list) is a scripted-knife TODO — this crate ships no build-
file enforcement itself. `KList::is_empty` is deliberately unshipped
(P4: no consumer in batches 1-2).

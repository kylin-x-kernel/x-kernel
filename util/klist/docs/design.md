# klist — Design

## Purpose

`klist` is x-kernel's system-wide intrusive-list base: one crate, one
link vocabulary, two operation sets. The guarded set covers the two
shapes the crate started with — shape ① (the private `link` module,
re-exported at the root) carries the embedded-link vocabulary, shape ②
(`KList`) is the owning roster that lists `Arc` handles and iterates them
under the Linux klist walk protocol. The published set (`published.rs`,
over the base dependency's `RcuLink`) is a chain a reader walks without
any lock while a writer, under its own exclusion, appends and detaches. By the 12-10 ruling this crate is the repository's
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

Re-exports the backend types the guarded migration batches import —
`LinkedList`, `LinkedListLink`, `LinkedListAtomicLink`, `Adapter`,
`LinkOps`, `DefaultLinkOps`, `container_of`, `intrusive_adapter` — and
states the node discipline (build outside the lock; validate under the
same lock that removes; the three-part SAFETY note). It contains no
logic of its own.

The same module also re-exports the published chain's base types
(`RcuLink`, `RcuLinked`, `RcuIter`, `RcuDrain`), because this crate is the
sole holder of that dependency: a consumer of the published set names
`klist` and nothing else, exactly as a consumer of the guarded set does.
What it deliberately does NOT re-export is any container link-ops for the
published edge — there are none to export (see the published-set section).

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

### The published set — `published.rs` over the base's `RcuLink`

```text
RcuLink<N> (vendor/intrusive-collections/src/rcu_linked_list.rs)
  +-- next: AtomicPtr<N>                publish = Release store, reach = Acquire load
  +-- detach_next()                     writes THIS edge only; the detached edge survives
  +-- RcuLinked::rcu_link               the node's own field: node-to-edge recovery
published.rs (this crate)
  +-- Published::first / walk_with      bounded by a caller-certified Protection<'p>
  +-- Published::publish_node / detach  writer-exclusion obligations stated once
  +-- unsafe Published::drain_with    teardown: liveness window + caller ownership
  +-- Unlinked<'p, N>                   read tied to the token + address handoff,
                                        no write to the edge
```

Division of labour, and why it is cut this way (PRINCIPLES P11 anchor:
`include/linux/rculist.h` is a second operation set over the ONE
`struct list_head` of `include/linux/list.h` — `rculist.h:10-11`):

| need | owner |
| --- | --- |
| ordered edges, the detach discipline, cursor stepping | the vendored list base (local patch P1, see `vendor/README.md`) |
| the claim "nothing reached here is freed for `'p`" | `Protection`, minted by the lifecycle layer |
| "a detached node's edge is not mine to rewrite" | `Unlinked`, the detach's return type |
| reclamation timing (grace period, refcount, immediate) | the consumer, above this crate |

Three properties forced the mechanism into the dependency rather than
beside it, and none of them is fixable from a consumer: the existing
atomic links publish with `Relaxed`, their `release_link` overwrites the
edge with an unlinked marker, and their containers keep a plain
`Option<LinkPtr>` head that a lock-free reader cannot reach. Because the
new link is one atomic word, it is `Send + Sync` by construction and the
crate needs no concurrency proof of its own.

Deliberate omissions: no membership marker, no reverse traversal (reverse
reach belongs to the guarded set, which needs exclusion; mixing the two on
one chain is exactly what `rculist.h:34-43` forbids), and no reclamation
vocabulary.

The first omission is the reason this edge implements **no** `LinkOps`. The
base dependency's collections take a `LinkOps` whose contract is "if this
succeeds then the intrusive collection will have exclusive access to the
link" (`link_ops.rs:17-28`); that already-linked check is what stops safe
code from inserting one object twice. An implementation that always reported
success would let safe code build a self-cycle through `SinglyLinkedList`
and then drop the same counted owner repeatedly during `clear` — a
use-after-free reachable from safe code. A published edge cannot honour that
contract: it has no room for an unlinked marker, because an edge is either
null or a live successor and clearing a detached node's edge is precisely the
write the detach discipline forbids, and its `release_link` would therefore
have to be a no-op. So the published edge is not a collection link type at
all — a link field with its own operation set, which the base's containers
cannot accept. Duplicate insertion on a published chain is prevented by
ownership instead: a publisher hands over the only handle to the node, and
this crate re-exports no container link-ops for it.

## Dependencies (Cargo ground truth)

- `intrusive-collections.workspace = true` — the backend, now a locally
  maintained vendor import (`vendor/intrusive-collections`, resolved
  through `[patch.crates-io]`; provenance and patch policy in
  `vendor/README.md`). The workspace root declares it in
  `[workspace.dependencies]`; this crate is the designated sole
  member-level holder (12-10 ruling): the first consumer, kbus, already
  runs on this base and declares no backend dependency of its own, while
  the remaining pre-migration holders (drvcore, kirq, and the batch-2/3
  crates) still declare it directly until their batches retire those
  uses. The published operation set is a local patch inside that import,
  which is what lets the repository keep ONE link field type instead of
  gaining a second one beside the backend's;
- `kspin.workspace = true` — `SpinLock`, `BaseGuard`, `NoPreempt`,
  `NoPreemptIrqSave`;
- no features; `#![no_std]` with `extern crate alloc`;
- the test suite is host-lane (`tests/`), using `std`.

## Invariants (state model)

The published chain has four invariants, each stated where it must be
upheld: (P-1) every exposure store is `Release` and every reach load is
`Acquire`, fixed inside the base operation; (P-2) a detach writes the
predecessor slot and never the detached node's own edge, structural in
the base and reflected by `Unlinked` granting no write; (P-3) reached
storage stays readable for the window, which is the caller's `# Safety`
obligation at the `Protection` mint; (P-4) one publisher per chain at a
time, the consumer's exclusion obligation on both mutating calls. There
is no state enum on this side either; a chain is a head slot whose
reach is either a live node or the end.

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
src/published.rs              the published set facade (Protection, Published, Unlinked)
tests/klist_contract.rs       ten host-lane contract groups
tests/published_contract.rs   five published-set contract groups
tests/models/                 Loom models for the published chain (standalone host workspace,
                              its own docs/design.md and docs/security.md)
docs/design.md / docs/security.md
```

## Migration and open ledgers

Batch plan: batch 1 (landed) migrated the bus rosters — kbus now depends
on this crate instead of the backend (`drivers/base/kbus/src/instance.rs`
is a pure facade); batch 2 migrates `drvcore` deferred + `kirq` to shape
①; batch 3 covers the core domain crate by crate. The check-deps
rule 4 (backend-root bans for every other crate, with a ratcheting
exemption list) is a scripted-knife TODO — this crate ships no build-
file enforcement itself.

Ledger: the published set exists for the RCU list work and is unused by
any consumer at this commit; the first consumer is the `krcu-list`
migration that follows it, and that migration is where the deferred-
reclamation vocabulary (callback, grace period) gets attached to
`Unlinked`'s handoff address. `KList::is_empty` is deliberately unshipped
(P4: no consumer in batches 1-2).

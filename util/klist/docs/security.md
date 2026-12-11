# klist — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs` (facade), `src/link.rs` (backend
re-exports and discipline text), `src/list.rs` (guarded roster, anchor
protocol), `src/published.rs` (the published operation set's facade), plus
the host-lane suites `tests/klist_contract.rs` and
`tests/published_contract.rs` and the Loom models in `tests/models/`.
The published mechanism itself lives in the vendored list base
(`vendor/intrusive-collections/src/rcu_linked_list.rs`, documented there
and in `vendor/README.md`); this crate wraps it and never reimplements an
edge operation. klist reads no I/O,
no firmware input, no user memory, and issues no syscalls; its entire
trust surface is concurrency and unsafe Rust.

## Trust model

```text
consumer threads (bus rosters, later core services)
   |
   | inputs: Arc<T> handles (T: Send + Sync), &Arc keys
   v
KList  (one SpinLock<G, Roster<T>>, G chosen by the consumer)
   +-- safe boundary: all roster access serialised by the roster lock
   +-- unsafe core: ONE pin function + the walk's cursor re-anchoring
   v
yielded handles (Arc<T> clones; caller-owned lifetime)
```

The published chain has a different trust shape, because the reader takes
no lock and the base owns no reclamation policy:

```text
writer task (holds ITS OWN exclusion, e.g. a spinlock)
   |
   | inputs: a fully initialized node, its sole ownership handle
   v
Published::publish_node  -->  Release store into one slot
Published::detach        -->  predecessor slot only; returns Unlinked
   |
   | reader task (holds a lifecycle-layer guarantee: RCU scope, an
   | untaken lock, or a chain that is never detached)
   v
Protection::new  (unsafe vouch)  -->  walk / first  -->  &N borrows for 'p
   v
Unlinked: reads the node, hands its address back, cannot write its edge
```

Callers are trusted for three separate things, and each has its own
`# Safety` clause: writer exclusion over the chain (no two publishers on
one slot), the protection window (`Protection` is a vouch, not a
guarantee), and the node's initialisation before publication. Breaking
any of them degrades the caller's memory safety, not this crate's types.

Callers are trusted to obey the documented contracts: they never reach
inside the roster except through the methods here; shape ① users supply
their own external lock (the module docs state raw intrusions are not
internally synchronised). Breaking those contracts degrades the caller,
not this crate's memory safety. `T` is bounded `Send + Sync` precisely so
anything a walk can hand out is shareable across the threads the roster
may be moved between.

## Unsafe surface (complete audit list)

Every `unsafe` boundary in the crate, per file (SD-005/006):

1. **`list.rs :: pin` (`unsafe fn pin`)** — two unsafe operations in two
   separate blocks: `Arc::increment_strong_count(node)` then
   `Arc::from_raw(node)`, on `*const KNode<T>`. The function's
   `# Safety` section lists the required preconditions (SD-007), and the
   two call sites in `KWalk::next` each carry a SAFETY comment showing
   the preconditions hold:
   - *pointer source*: the address is a live member of the list whose
     ownership handle is exactly `Arc<KNode<T>>` (the adapter's pointer
     ops), so rebuilding that form is symmetric;
   - *pin lifetime*: the count is incremented before the owning `Arc` is
     handed out, so the node cannot die while an owner exists; owners
     are dropped outside the lock;
   - *lock timing*: called while the roster lock is held, never racing a
     concurrent unlink of the same node.
2. **`list.rs :: KWalk::next` — `cursor_from_ptr`** — one unsafe block
   calling `LinkedList::cursor_from_ptr(Arc::as_ptr(cur))`. Precondition
   (stated at the site): `cur.link.is_linked()` was just read UNDER THE
   SAME LOCK that performs removals, so `cur` is a live member of this
   list — exactly the backend's precondition.
3. **`list.rs :: unsafe impl Send for Roster<T>` /
   `unsafe impl Sync for Roster<T>`** (`T: ?Sized + Send + Sync`,
   SD-009) — rationale as commented above the impls: the only way to
   reach a roster is through its `SpinLock`; Cell-based links are
   therefore never touched by two threads at once, and everything
   reachable out of a node (`Arc<T>`, `T: Send + Sync`) is
   send-shareable. The compile-time pin is group 7 of the host suite.
4. **Shape ① (`link.rs`)** contains no `unsafe` of its own; it
   re-exports the backend types and states the node-discipline rules
   (build outside the lock, validate under the removing lock, three-part
   SAFETY note) that shape-① consumers apply to THEIR unsafe adapter
   code.

Every `unsafe` block in `published.rs` is a forwarding call to the base
dependency plus the one place this crate turns an address into a borrow; the
dependency's own boundaries (`RcuLink::publish_next`, `RcuLink::detach_next`,
`RcuLink::walk`, `RcuIter::new`) are listed in `vendor/README.md`, and this
crate adds no pointer arithmetic of its own.

5. **`published.rs :: Protection::new` (`unsafe const fn`)** — no
   operations of its own; the unsafety is the whole point. Its `# Safety`
   states the window contract (every node reached stays allocated and
   readable for `'p`) and states plainly that the value grants no
   protection, only records a promise kept elsewhere.
6. **`published.rs :: Published::first` and `Published::walk_with`** —
   one block each, both cursor construction: `RcuIter::new(self.reach())`
   and `RcuLink::walk()`. The operation type is "turn an `Acquire`-loaded
   address into a cursor that yields borrows for `'w`"; the precondition is
   the caller's `Protection` for that same `'w` (`first` takes it as
   `_window` and `walk_with` forwards the cursor's lifetime to it), so the
   witness is what the borrow rests on, not the reference.
7. **`published.rs :: Published::publish_node` (`unsafe fn`)** — one
   block calling the base's `RcuLink::publish_next` (the `Release`
   exposure store). Preconditions at the site: the caller holds the chain's
   writer exclusion, and the node is initialised, owned solely by the
   caller, and published in no chain.
8. **`published.rs :: Published::detach` (`unsafe fn`)** — one block
   calling the base's `detach_next`, which reads the successor and rewrites
   only this edge; the returned address is wrapped so an empty edge becomes
   `None`. Same writer-exclusion precondition as item 7.
9. **`published.rs :: Unlinked::value`** — the single dereference in this
   module: `NonNull::as_ref` on the address the detach returned. Its borrow
   is tied to the **token**, not to the window: `into_raw(self)` consumes
   the token, so moving it while a read is live is a compile error rather
   than a use-after-free reachable from safe code (pinned by a
   `compile_fail` example on the type). The window `'p` still bounds the
   address that `as_ptr`/`into_raw` hand out, and those two contain no
   unsafe on purpose — a reclamation layer needs the allocation's own
   provenance, not a narrowed borrow.
10. **`published.rs :: Published::drain_with` (`unsafe fn`)** — one block
    calling the base's `RcuLink::drain`. It is unsafe for two reasons and the
    window covers only the first: a `&mut` edge proves exclusivity over that
    one slot while the drain walks *through* the nodes beyond it (liveness,
    certified by the window), and it hands every node's address to the caller
    to free (ownership, which no window can certify). Both are stated in its
    `# Safety` as caller obligations.

There is no `asm`, no FFI, no `static mut`, and no externally influenced
size/index arithmetic in the crate.

## Threats and responses

1. **Stale-cursor dereference (ABA on a recycled node)** — asset: heap
   integrity; trigger: concurrent `remove` while a walk holds a captured
   pointer; impact: use-after-free. Response: MITIGATE — the walk never
   carries a bare pointer across lock windows (the anchor is an owned
   `Arc<KNode<T>>` pin); the re-anchor read happens under the removing
   lock; a removed CURRENT node ends the walk (documented stop contract,
   group 5).
2. **Node aliasing / double listing** — trigger: re-inserting the same
   allocation; impact: count divergence, double free ordering.
   Response: AVOID — nodes are created inside `insert` and never handed
   out; idempotence is pinned by group 2.
3. **Cross-thread data race on links** — trigger: moving or sharing
   rosters; impact: torn links, UB. Response: MITIGATE — lock-only
   reachability (item 3 above), `KWalk` kept thread-local by shape (it
   owns an anchor), group 7 pins the Send/Sync proof.
4. **Weakened exclusion via guard choice** —
   `G: BaseGuard` admits guards that provide no mutual exclusion (the
   `NoOp` family, or an uniprocessor configuration where spinning buys
   nothing); trigger: a consumer instantiating a shared roster with such
   a guard; impact: the race in item 3 returns. Response: ACCEPT,
   documented — guard selection is the consumer's contract at its design
   review; the default is `NoPreempt`; the lock type is deliberately
   concrete (12-10 ruling: no lock-abstraction axis), and the
   `_guard_reaches_the_lock` coercion in `src/list.rs` guarantees the
   consumer's choice actually reaches the lock on the kernel lane.
5. **count/list divergence** — trigger: an operation forgetting one
   side; impact: wrong liveness answers upstream. Response: MITIGATE —
   both changes share one critical section in `insert`/`remove`; group 6
   asserts coherence through churn.
6. **Leaked listings stalling teardown** — trigger: consumer never
   calls `remove`; impact: the pinned value outlives its expected
   lifetime (memory, not UB). Response: TRANSFER — record-before-death
   (PRINCIPLES P13) is the consumer's teardown gate; klist provides the
   `count` probe and coherent walk so consumers can assert drain.

7. **Published read of storage freed mid-walk** — asset: heap integrity;
   trigger: a walk whose `Protection` window outlives the actual
   protection (a grace period that ended, a lock released, a node freed
   without deferral); impact: use-after-free that no type can catch,
   because the window is a caller vouch. Response: MITIGATE + TRANSFER —
   the unsafe minting site is the single place the claim is written, its
   doc states what it does not provide, and the lifecycle layer above
   (an RCU crate) is the only sanctioned minter for deferred-reclamation
   chains. Ordering itself is pinned by the Loom models, which find the
   counterexample when either end is weakened.
8. **Detach clearing a forward edge a reader is walking** — trigger:
   implementing detach as `list_del` (poisoning both directions); impact:
   a reader dereferences a poisoned address. Response: AVOID — no
   operation in the base or in this facade writes a published node's own
   edge, so the rule is structural; `Unlinked` exposes reads and the
   handoff address only. Pinned by the base's own detach test, by
   published group 2, and by a Loom negative control that adds the
   forbidden write and must panic.
9. **Two writers on one published chain** — trigger: a consumer detaching
   without its own exclusion; impact: a lost edge, i.e. a leaked node and
   a chain that silently skips it. Response: TRANSFER — writer exclusion
   is named in both unsafe contracts; the base deliberately keeps no
   membership marker (see design.md's published-set section: an edge has
   only null or a live successor, and no `LinkOps` implementation exists for
   it), so ownership of the node handle is the duplicate-insert check and
   the chain's exclusion is the consumer's. This is also what keeps the
   dependency's safe containers from accepting a published edge: no
   `LinkOps`, no collection, so no self-cycle reachable from safe code.

## Test evidence map

Group 1 listing, group 2 (threat 2), group 3 (record-before-death),
group 4 (identity), group 5 (threat 1, full refcount sequence),
group 6 (threat 5), group 7 (threat 3), groups 8-9 (instantiation axes
with their honest host-lane scope; the guard-threading axis is carried
by the compile-time coercion, which fails the KERNEL build if broken),
group 10 (`find`: first-hit-wins scan returning the pinned handle — its
predicate-runs-outside-the-lock property is structural, the scan IS the
walk). `make host-tests` runs all ten; a kernel-lane UT mirror arrives
with the first kernel consumer.

Published-chain evidence, `tests/published_contract.rs`: group 1
publish/walk order and the empty head; group 2 (threat 8) the detached
node keeps its forward edge and the chain spliced once; group 3 every node
detached exactly once, in order, with the published addresses handed back;
group 4 exclusive `drain_with` accounting and the abandoned-drain shape that
leaves the remainder reachable; group 5 a detach against a lock-free walk —
the head edge sits outside the writer's mutex and the reader takes no lock —
with strictly increasing observations, a reader handshake so interleavings
are actually sampled, and destructor accounting that proves exact reclamation.
The counting comes from `Drop for Item`, not from the reclaim loop, so leaking
one node fails the group.

Ordering itself is not observable in host threads on x86, so `tests/models/`
carries ten tests: four models each with the production `Release`/`Acquire`
pair, five `should_panic` controls (the splice model has two, one per weakened
end of its ordering chain) that add the forbidden detach write or reuse a stale
successor, and one textual drift guard that reads `rcu_linked_list.rs` and fails
if an exposure store, a reach load, or the single-write rule of `detach_next`
changes shape. Both are documented in that package's own `docs/`.

## Residual and follow-ups

- The first consumer (kbus) rides the host lane, so kernel-lane runtime
  coverage of klist arrives when a kernel-linked consumer lands; until
  then the crate is exercised on the host lane and compiled (incl. the
  coercion) for the kernel targets.
- Check-deps rule 4 (backend-root machine enforcement) is a separate
  scripted-knife task; its absence is tracked in the reorg ledger, not
  silently assumed.
- The published chain has no kernel-lane runtime coverage yet: it arrives
  with the first kernel consumer built on it. Until then it is covered by
  host threads, Loom models and the base dependency's own suite.
- Real IRQ-masking semantics are kspin's own attestation surface; this
  crate only guarantees its critical sections allocate nothing, keeping
  whatever promise the chosen guard carries.

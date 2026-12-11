# klist — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs` (facade), `src/link.rs` (shape ①
re-exports and discipline text), `src/list.rs` (roster, anchor protocol),
plus the host-lane suite `tests/klist_contract.rs`. klist reads no I/O,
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

## Residual and follow-ups

- The first consumer (kbus) rides the host lane, so kernel-lane runtime
  coverage of klist arrives when a kernel-linked consumer lands; until
  then the crate is exercised on the host lane and compiled (incl. the
  coercion) for the kernel targets.
- Check-deps rule 4 (backend-root machine enforcement) is a separate
  scripted-knife task; its absence is tracked in the reorg ledger, not
  silently assumed.
- Real IRQ-masking semantics are kspin's own attestation surface; this
  crate only guarantees its critical sections allocate nothing, keeping
  whatever promise the chosen guard carries.

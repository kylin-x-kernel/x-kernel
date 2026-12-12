# Safety Boundaries

## Index tier boundary

The tree shape and every traversal that dereferences a slot pointer live in
`kradix`, whose own audit is `util/kradix/docs/security.md`: slot publication
order, the descent, budgeted growth, empty-level pruning and the mark scans. What
stays here is what only this crate can decide — the value/internal entry encoding
and the `align >= 4` owner contract it implies (`src/node.rs`), node allocation
(`PreparedNodes` over `Allocator`), the free-mark rule (`expected_free_bits`,
`refresh_spine`), and the reclamation of detached levels (`Node::retire`, which
embeds this crate's `krcu` callback in the node's own allocation). The two tiers
share one address per node: this crate's `Node` is
`#[repr(C)] { radix: kradix::Node, callback }` with a compile-time assertion that
the header sits at offset 0. That is the only layout fact the mechanism depends
on, and it is what lets a `kradix` node pointer come back here for retirement.

The `Send`/`Sync` implementations for `PreparedRemove<P>` in `src/prepared.rs`
cover empty, unsubmitted storage only: it owns no payload or borrowed tree
pointer, exposes no shared mutation, and transfers no admission permission.
Construction and consumption require `EntryOwner`; the storage type itself
does not, allowing a future payload to retain its own removal record without
recursive trait obligations. `Retirement<P>` remains private, with owner-bound
operations. `PendingRetirement<P>` remains task-local after withdrawal.

`prepare_remove` allocates only an empty `PreparedRemove<P>` record and checks
allocation flags. Its unsafe boundary requires valid allocation/cancellation
context, not RCU readiness. `remove_prepared` requires ordinary removal's
execution and permanent-service obligations and rechecks preflight immediately
before mutation. An old successful preparation cannot authorize removal with
IRQs disabled. Writer exclusion spans occupied-path inspection and withdrawal;
`Retirement::submit_with_nodes` submits uniquely detached storage only after
unlocking, using the stack array rather than already-submitted nodes to iterate.
An admission error or absent key drops only unused storage, outside the lock.
No borrowed payload or path lives in preparation. Kernel tests cover changed
context rejection, absence, real callback drain and retained external ownership;
host tests cover failed preparation and cancellation without any RCU provider.

The unsafe `XArray::withdraw_prepared` entrance in `src/lib.rs` intentionally
does not run sleepable-context preflight while the caller's short lock is held.
The caller must preflight in watched task context first, prepare all fallible
resources and serialize any identity checks. Only temporary IRQ/preemption
exclusion may intervene through the transaction. Withdrawal transfers the raw
payload and uniquely detached nodes into `PendingRetirement` in `src/prepared.rs`;
no borrowed value or callback is exposed. Its unsafe `retire` consumes those
rights after caller locks are released and preflight context is restored, with
the permanent service/CPU contract still satisfied. No scheduler or RCU
bookkeeping lock, RCU scope, explicit context transition or arbitrary caller
callback may intervene. Abandoning the pending record leaks protected storage;
its ordinary Drop cannot reclaim a payload or node still visible to readers.
The record's raw pointers prevent Send/Sync and its single-use ownership prevents
double submission. Compile-fail examples check task transfer and repeated use.
Kernel fixtures withdraw two indexes under one IRQ-safe outer lock and submit
after release; an SMP reader retains both old borrows through submission and
observes one shared payload destructor only after exit and callback drain.

`src/prepared.rs` stores only private unpublished nodes and a fixed key.
`prepare_insert` requires valid allocation context and permissions, validates
flags, and releases partial capacity on failure. `insert_prepared` requires
the same owner-release and task/initialized-boot obligations as insertion,
without a sleeping allocation requirement. It checks conflicts and publishes
under writer exclusion; it never retains a stale tree path from preparation.
The complete-shape capacity bound is documented in design.md. Spare nodes are
released outside the lock, and no callback is submitted for unpublished nodes.
The token cannot be cloned or reused after commitment. Preparing it does not
grant IRQ/NMI access or RCU participation. Host tests inject each allocation
failure and count cleanup, change root shape before commit, and verify zero
allocations during success/conflict with exact returned-payload identity.

`get_next_owned_locked` reuses the same writer exclusion as withdrawal and
Arc acquisition. Its recursive successor walk is bounded by `MAX_HEIGHT`; it
inspects live slot pointers and does not iterate the numeric key space or add
shared bookkeeping. The top level is partial, so the implementation counts
represented slots instead of computing an end bound, and `usize::MAX` is a
valid final candidate. The retained Arc is installed before unlocking and no
payload owner is dropped under the lock. A null root or out-of-coverage start
stops safely; an empty slot is skipped and the search continues. Total work
depends on visited nodes/slots, while recursion depth is bounded by the radix
height. The operation must run in initialized task/control
context, not IRQ/NMI/serving-softirq, a BH-disabled task or an active RCU read
scope. It does not allocate or wait on a sleeping lock, but guard release can
run the normal preemption checkpoint; callers must not recursively acquire the
Array writer lock. Entries may be inserted or removed between calls, so a
caller cannot treat successive results as a global snapshot. The retained
identity does not authorize hardware control or replace later retirement checks.

`src/lib.rs::get_owned_locked` protects raw traversal and Arc acquisition with
the same writer lock used by all detach operations. The shared array borrow
excludes destruction, and the stored owner stays live until the extra strong
reference is established. No raw borrow escapes. Its caller must not be an
IRQ/NMI/serving-softirq handler or reenter a held writer lock. Local lock
primitives must be initialized; an RCU service/current reader is not required.
The returned owner has the usual caller-side destruction-context obligations.
Host tests check absence, boundary keys, identity/counts, allocation-free lookup,
root-growth competition and retention past array destruction without a forged
RCU scope. They do not establish early kernel startup or interrupt-context safety.

Allocation permissions are caller obligations, not runtime context detection.
Default updates require sleepable, reclaim-safe task context with IRQs and
preemption enabled, outside non-sleepable RCU scopes and locks needed by reclaim.
Explicit NOWAIT prevents sleeping reclaim only for private node/record storage;
it does not legalize updates from IRQ/NMI or bypass replacement/removal preflight.
Unknown bits are rejected before tree access. No owner from the standard Box
allocator is accepted by the sealed KBox carrier implementation.

Failure fixtures inject NoMemory before reservation success at successive points
in a growing path, with and without an existing root. They verify root stability,
absence of the new key, returned-owner identity and unlocked allocation. Kernel
fixtures cover missing-key set failure and retirement failure for set/remove,
preserving the old association and strong counts. Conflict and missing-removal
checks do not consume allocation attempts. Invalid flags cover all public update
families, including occupied and unused slots of an already allocated leaf.
Host failure tests cover every reservation in both empty-root and anchored
full-width growth. A thread-local counting System allocator checks that all
successful reservations are deallocated before the failing operation returns,
while the array still exists. Miri additionally checks partial-node cleanup;
these fixtures do not simulate reclaim,
global OOM or the kernel RCU preflight. Nested payload and Arc allocation failures
remain outside this migration. Concurrent-writer progress is not rolled back by
another operation's reservation failure.

- Index arithmetic handles all usize values without shifting by the word width.
  Node heights are initialized privately and decrease during descent.
- Every published slot retains exactly one owning reference. Readers use only
  immutable heights and acquire-loaded slots, never an exclusive node reference.
- The sealed KBox/Arc conversions preserve pointer provenance. Borrowed payload
  references are not used to reconstruct Arc allocation headers; independent
  Arc acquisition uses the original stored pointer and increments first.
- The owning carrier parameter is invariant: shared insertion cannot shorten a
  carrier lifetime and smuggle a temporary reference into a longer-lived array.
- Safe borrowed lookup requires a genuine kernel RCU scope and a live array.
  The scope cannot be forged or transferred by safe consumer code.
- Internal raw traversal requires a read scope, writer exclusion or proof that
  destructive mutation is absent. Container lifetime alone does not protect
  nodes withdrawn from the published tree.
- Writer-serialized occupancy counts track nonnull slots; readers never consume
  them. Empty-node withdrawal clears parent links before callback submission.
  Detached nodes cannot be reused and remain raw until their grace periods end.
  Node callbacks free one allocation only, never recursively destroy its slots.
- Unsafe insertion certifies caller context and the full destructor chain.
  Send/Sync alone is not evidence of callback-safe destruction. Sleeping Drop,
  unwinding and NMI destruction are unsupported. Independent external Arc owners
  remain responsible for their eventual release context.
- Node and retirement-record allocation is fallible and occurs before publication
  or withdrawal, outside the writer lock. Failure returns NoMemory; insertion
  conflicts return AlreadyExists, and insert/set return the unchanged offered owner.
  A partially prepared path owns only unpublished nodes and drops them on error.
  Prepared-node capacity is recomputed
  under the same lock that protects publication; insufficient capacity is an
  internal invariant failure, not a recoverable allocation error.
- Exclusive Drop has no overlapping array borrows and traverses an acyclic graph
  with bounded depth. The array neither synchronizes business shutdown nor waits
  for external Arc users. Detached callbacks retain their own records and payload
  owners, not the array; they can safely finish after array destruction.
- Set and removal require static ownership. A displaced KBox remains raw until its GP ends;
  never reconstruct an exclusive KBox while readers may hold shared references.
  Callback recovery uses the actual node-field offset and allocation provenance.
  Unused preparation releases only an empty record. Rejected post-commit
  submission releases the record but intentionally leaks the protected raw
  owner before reporting a fatal invariant violation, never reclaiming early.

Kernel unit fixtures cover full-width sparse growth, conflicts, alignment-one
and zero-sized payloads, Arc retention and exact destruction counts. Kernel
integration fixtures in `crates/kernel-tests/ut-tests/` exercise competing tasks after
boot initializes RCU. Their task/IRQ dependencies are not container dependencies.
Host storage tests compare boundary keys
against a reference map and exercise ownership under Miri; public API doctests
reject scope escape and container destruction while borrowed. See
`../tests/README.md` for commands and coverage boundaries. These tests do not
prove all weak-memory or NMI interleavings. Replacement fixtures check held V1/V2
borrows across publication of V3, exact release counts, independent Arc retention
and preflight rejection with IRQs masked. Ordinary UT does not cover operations
before RCU service startup. Host/Miri fixtures check raw-owner cancellation and
GP-eligible callback recovery without
claiming to validate the GP engine. Removal fixtures check missing keys, key
reuse, full-width paths, preflight rejection and exact KBox/Arc release. Kernel
integration fixtures retain a real old-value scope across removal and reinsertion,
and check that competing removers withdraw one owner. Pruning fixtures check empty roots
and retained siblings. Exhaustive mutation interleavings are not covered.

Kernel integration fixtures enter read scopes from actual timer hardirq and
serving-softirq callback delivery, checking watching and context before entry.
Timer teardown synchronizes delivery before dropping captures. Softirq records
retain their own container share through callback completion. These fixtures do
not prove early exception-entry safety or real NMI delivery.
Controlled NMI fixtures additionally read with the actual writer lock held at
stable tree states. Nested scopes must leave reader bookkeeping and watching
unchanged; the fixture measures zero successful allocation bytes on that CPU.
The helper is unittest-only; no
arbitrary callbacks execute under the production writer lock. Additional
controlled NMI fixtures interrupt partial child publication through a private
new root and an already reachable empty leaf; they check old values and absence
until payload publication. These fixed software windows do not establish
hardware NMI or exhaustive weak-memory safety.
An SMP fixture retains an old-value scope across actual reader migration and
confirms destination execution, original-node enrollment and post-exit cleanup.
A prepared-writer fixture also migrates a writer after preflight and retirement
preparation, before locked reinspection and mutation. It checks the resumed CPU,
association and exact release. This does not force migration specifically
between publication and callback submission or cover every scheduling interleaving.

## Misaligned owner pointers collide with the tag bits

An owner pointer with a nonzero low tag bit is silently reinterpreted:
bit 0 set reads as a value word (`load_value` decodes garbage, owner
reads return `None`), and bits 0..1 = `10` reads as the reservation
sentinel (`is_reserved` answers true for a live owner). A slot address
in the `align 2..3` band (e.g. a zero-sized `align 2` type's dangling
pointer `...10`) is exactly this ambiguity: it is NOT distinguishable
from a reservation. Enforcement is RUNTIME at the owner-adoption
entries (`insert`, `insert_prepared`, `set` and their allocator
funnels): an address with tag bits set is refused with
`KError::InvalidInput` and the owner returned intact, in every build
profile; the debug asserts deeper inside stay as unreachable-path
pins. Zero-sized owners therefore need `align >= 4`; real allocations
always qualify.

## Quiescent fixture removal

`src/lib.rs::take_quiescent_fixture` exists only under `cfg(unittest)`. Its
unsafe caller must exclude same-key borrowed readers and writers, and provide
allocator-capable task context. The writer lock retains traversed nodes, but
cannot by itself exclude old RCU payload borrows. No node is pruned, so unrelated
readers remain safe. `Arc::from_raw` consumes exactly the removed slot's owner;
independently retained Arcs may survive. Production callers must use normal
RCU withdrawal and retirement instead.

## Allocation and marks (T3 tier)

- `alloc_range` hands out an index only when the leaf slot pointer is null
  (or the path to it is buildable); the value window keeps its full
  `BITS_PER_XA_VALUE` span — the reservation sentinel lives in the
  internal tag (slot bits 0..1 = `10`, Linux `xa_mk_internal`), so no
  legitimate value, including the top one, can alias a reservation.
- A placeholder is not a zero value: the reserved entry is the internal
  encoding (hidden from `load_value`/`remove_value`, visible only to
  `is_reserved`), while a stored value of numeric zero is the legal tag
  `xa_mk_value(0) = 1` and reads back as `Some(0)`. The two never
  cross-recognize — Linux keeps the same two mechanisms apart (its v7.2
  moved `XA_ZERO_ENTRY` onto the value top encoding; this crate keeps
  the internal form precisely so the collision class cannot arise).
- Free-mark pruning trusts the `marks` bits maintained under the writer
  lock. A stale bit could hide or fake an empty slot; the test-tier
  auditor re-derives every node's bits from slot occupancy on every write,
  so a maintenance bug fails the operation that introduced it, not a
  future allocation.
- User marks are advisory placement facts for consumers (kida marks
  chunk slots), never an existence claim: the slot pointer remains the
  authority, and marks survive only while the slot is occupied.

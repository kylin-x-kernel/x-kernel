# Sparse Ownership Index

`XArray<P>` owns one KBox or Arc per usize key. The sealed carrier trait only
describes raw ownership conversion; it does not certify destructor context.
Unsafe insertion admits a value whose entire release chain has been audited
for nonblocking RCU callback execution. The implemented operations are creation,
insert-if-absent, set (insert or replace), scoped borrowing, explicit Arc
acquisition, removal and exclusive Drop.

`XArray<Arc<T>>::get_owned_locked` provides control-plane ownership acquisition
without an RCU scope. It traverses the same tree under writer exclusion and
increments the stored Arc before unlocking. It allocates nothing and exposes
neither borrowed entries nor a callback/guard. It supports initialized early
lock contexts without a running RCU service. IRQ/NMI/serving-softirq callers
must retain the scoped read path: they cannot wait on an interrupted writer's
preemption-only lock. Guard release may run the normal scheduling checkpoint.

`get_next_owned_locked` is the sparse inclusive successor operation for
`XArray<Arc<T>>`. It takes the writer lock, walks only the current downward
path and scans each reached node's slot pointers from the start slot to the
valid slot limit. Empty slots are skipped by testing their pointers; there is
no occupancy bitmap and no numeric key loop. A null root or a start outside
the root's key coverage yields no result. Empty slots are skipped and scanning
continues. The partial top level uses the number
of representable slots rather than subtree-end arithmetic, so `usize::MAX` is a
valid inclusive start and terminal key. The returned index and retained Arc
refer to the same entry observed under writer exclusion. The owner is acquired
before unlocking and can outlive the lookup; calls are weakly consistent with
respect to later insertions/removals, and callers advance by `checked_add(1)`.
No payload Drop, allocation, callback or RCU wait occurs under the lock.
The acquisition path requires initialized CPU-local synchronization but not a
running RCU service. It is task/control-only: IRQ, NMI, serving-softirq,
BH-disabled tasks and active RCU readers use other access paths. Guard release
may run the normal preemption checkpoint; this is not a no-schedule primitive.

Nodes contain 64 atomic slots, an immutable height, writer-serialized occupancy
accounting and an embedded retirement callback. Height one stores raw
payload owners; higher nodes store child-node owners. Slot pointers are
bare: no payload wrappers and no owning parent links; the low two bits
of a slot value form the entry tag tier (owner / value / internal —
see the owner-alignment contract below), which is a tag, not a wrapper.
The root is null or a node. Maximum
height is ceil(usize bits / 6), including a partial top digit.

RCU readers acquire-load a downward path under a kernel-issued RCU scope. They never
take the writer lock, allocate or automatically increment a reference count.
Borrowing is bounded by both scope and container. Payload contents require their
own synchronization. Detached nodes remain valid through the reader's grace
period; root growth preserves the previous root as
a descendant. Overlapping reads may miss a newly inserted key, but growth never
removes an existing association.

Writers serialize with one preemption-disabling spinlock. Task-context or early-boot writers
and locked ownership queries take this lock; IRQ/NMI readers use the atomic topology and
RCU, so writer serialization need not mask ordinary interrupts.
Inspection counts missing nodes;
preparation allocates outside the lock, then repeats inspection. Spare private
nodes are released after unlocking. Published nodes are accessed only by shared
reference; slots are atomically initialized before publication. No payload Drop,
allocation, RCU wait or notification occurs under the writer lock.

Set on an occupied key first performs the RCU task/readiness preflight and
allocates a retirement record outside writer exclusion. It then reinspects the
key under the lock. One atomic exchange publishes the new owner without an
intermediate absence. The displaced owner stays raw in the record until its
post-grace-period callback reconstructs and releases it. Submission happens
after unlocking and does not wait for readers; the record may already be freed
when submission returns. Callback storage and payloads do not borrow the array.
Set requires static ownership because deferred destruction may outlive it.

Set on a missing key uses the normal insertion path without RCU readiness.
If another writer occupies the key while nodes are being prepared, reinspection
requires retirement preflight before replacing it. Preflight rejection returns
the input and preserves the association. Rejection after an admitted exchange
violates the permanent-service/context contract: the record is released but
its raw payload is deliberately retained, then a fatal assertion diagnoses the
invariant failure. Cancellation never reconstructs a retired payload owner.

Final Drop has exclusive access and walks downward, reconstructing each stored
owner exactly once. External Arc owners may outlive the array. No reclamation
service is needed for insertion, root growth or this exclusive teardown.
The allocator must support nonblocking deallocation; a future allocator change
must preserve that contract or introduce a suitable release API before use.

Removal preflights RCU even for an absent key. For an occupied key it prepares
the same independent retirement record outside exclusion, reinspects the key,
then swaps its slot to null under the writer lock. It reports whether that call
withdrew an association, not an old owner. A competing removal may make the
reinspection return false; unused preparation then drops outside the lock.
Submission and payload lifetime rules are the same as replacement. A later
insertion at the same key cannot be affected by the detached old callback.

Removal keeps a bounded root-to-leaf path under the writer lock. Empty nodes
are unlinked bottom-up using occupancy counts, with no full-slot scans. The last
entry clears the root. Nonempty single-child roots are retained, so path height
remains bounded by key width without introducing root-compaction races.
Each detached node submits its embedded callback after unlocking. Callback
submission uses pointers saved on the stack, never links in an already submitted
node. Each callback frees only its node allocation, without following slots or
borrowing the array. Node deallocation, like payload release, must not block.

## Fallible Preparation and Execution Context

`prepared.rs` owns the public, non-Clone `PreparedInsert` capacity token.
`prepare_insert` allocates private nodes for a fixed key without inspecting or
reserving the array. `insert_prepared` consumes it, checks absence under the
writer lock, and publishes without allocation. Conflicts return the payload
unchanged and cancel preparation. Both paths free spare private nodes only
after unlocking. The token is independent of array identity and contains no
borrowed live path. Ordinary insert keeps its existing demand-sized preparation.

Prepared insertion deliberately reserves `2 * MAX_HEIGHT` nodes. An empty tree
needs H; uncovered-key growth needs H-R + H-1; a missing descent needs at most
R-1. All are bounded by this capacity for any valid subsequent root shape.
This trades transient storage for an allocation-free commit; it is not a
performance improvement claim. Cancelling unused preparation needs no GP.
It does not reserve keys, prevent conflicts, or provide a multi-array transaction.
Commit can deallocate spare nodes and run a preemption checkpoint on unlocking.

`PreparedRemove<P>` owns one unpublished retirement record, without selecting
an entry or reserving RCU admission. `prepare_remove` allocates it under explicit
permissions; cancellation requires neither current-reader storage nor a GP.
Empty records are Send + Sync and may be retained with their future payload
until removal. They hold no payload and grant no submission permission;
owner bounds apply to construction/consumption rather than the storage type.
`remove_prepared` rechecks admission before locking, withdraws the current entry
without allocation, then submits payload/node retirements after unlocking using
the same helper as ordinary removal. An absent entry cancels the unused record.
This is not compare-and-remove: caller serialization must protect expected
identity across multi-index operations. Paired retirement also requires proving
that both commits retain valid submission context; two preparation objects alone
do not prove that. No new RCU admission token or multi-index transaction is added.

`withdraw_prepared` is the advanced split-phase entrance for a caller that
must withdraw several associations under its own short lock. The caller runs
RCU preflight before that lock, prepares every record, and serializes identity
validation and withdrawal. Each withdrawal returns a task-local
`PendingRetirement<P>` without submitting callbacks. After releasing its locks,
the caller consumes every pending record with `retire`; normal `remove_prepared`
uses the same path internally and retains its independent preflight check.
The split does not authorize IRQ/NMI callers or provide a transferable readiness
permit. Temporary exclusion must restore the admitted task context before
submission, without intervening arbitrary callbacks or explicit context changes.

Pending records contain the raw displaced owner, bounded detached-node pointers
and the unused callback record. They expose no payload reference. Forgetting or
dropping one retains the protected owner/nodes rather than reclaiming them before
a grace period; Drop releases only unused callback storage. This leak-on-abandon
rule is a safety fallback, not a supported successful cleanup path. The type is
must-use, non-Clone and non-Send; callers must retire records even after a later
transaction error. The container does not decide multi-index publication order,
hardware shutdown or service admission. Those remain the consumer's obligations.

Nodes, detached retirement records and unique payload carriers use KBox; Arc
carriers retain their existing ownership behavior. KBox raw conversion preserves
the original pointer and allocator pairing. A displaced owner remains raw until
its grace period ends; converting it back before then would invalidate readers.
There is no new fallible operation after publication or withdrawal.

`insert` now returns `Result<(), (KError, P)>`: AlreadyExists distinguishes a
conflict from NoMemory. `set` and `remove` also report NoMemory before mutation.
Private allocations prepared before failure are dropped outside writer exclusion;
insert/set return the exact offered owner rather than dropping or cloning it.
The failing operation publishes nothing, but does not roll back independent
concurrent writers. A valid-flag duplicate insert and missing-key removal do not
allocate. Missing removal retains the existing RCU preflight requirement.

Default update methods use KERNEL permissions: sleepable, reclaim-safe task
context, enabled IRQs/preemption, no non-sleepable RCU scope, and no held locks
needed by reclaim, IO or filesystem entry. `insert_with_flags`, `set_with_flags`
and `remove_with_flags` allow explicit permissions. They reject unknown flag bits
before inspecting the tree, including no-op operations. NOWAIT allows initialized
early-boot insertion/root growth without sleeping reclaim, but is neither NOFAIL
nor an IRQ/NMI access permission, reserve guarantee or latency bound. Replacement
and removal still require RCU-admitted watched task context outside read scopes.
NOIO and NOFS still allow sleeping. Flags do not govern payload creation, nested
allocations or destruction. Readers and publication/withdrawal remain allocation-free.

The private allocator interface is statically dispatched and returns KBox owners;
production uses AllocFlags directly. Tests substitute per-call reservation failure,
not a global allocator or a copied mutation algorithm. The host KBox backend lets
storage/Miri tests retain their isolation from kernel task and interrupt providers.

## Test Ownership

Basic kernel fixtures remain in `ut-tests/`. Task concurrency, interrupt access
and migration fixtures belong to the separate `crates/kernel-tests/` crate. The normal
boot sequence starts RCU before registered tests; XArray adds no boot fixture.
The unittest entry selects both crates through `kfeat/kernel-tests`; its optional
integration dependency receives SMP coverage through weak feature forwarding.
Ordinary system configurations select neither crate merely for tests. Runtime
contains neither XArray assertions nor an XArray dependency.

The kernel runner builds libraries with `cfg(unittest)`, so these dependencies
cannot be supplied as Cargo dev-dependencies. Keeping them in the integration
crate avoids container-to-consumer dependency cycles when kirq uses XArray.
Concretely this prevents `kirq -> kxarray -> kirq`, also through `ktask`.
This is a dependency-cycle exception, not the default kernel test layout;
ordinary UT, host tests and doctests stay in the owning crate.
The test crate resolves its kernel dependencies on kernel targets, but is not a
default system dependency. The container exposes three observation helpers
only under `cfg(unittest)`; they are not part of its production API.

## Quiescent kernel fixtures

The unittest-only `take_quiescent_fixture` removes an Arc slot without pruning
radix nodes. Synthetic KIRQ tests use it only after excluding same-key borrowed
readers and writers. Empty paths remain reusable and are destroyed with the
container; unrelated-key readers retain their traversed nodes. This hook is
absent from production and does not replace RCU withdrawal tests.

## Owner pointer alignment: the `align >= 4` contract (evolution)

Slot pointers carry a two-bit tag: bit 0 marks value entries
(`xa_mk_value` shape), bit 1 marks internal entries (the reservation
sentinel, Linux `xa_mk_internal` shape), and an owner pointer must
clear BOTH. Real allocations always do; **zero-sized owners therefore
require `align >= 4`** — `align 1` dangles may be odd (the value-tier
pins reject those at the `into_raw` boundary in debug builds), and
`align 2` dangles may be `...10`, which the internal tag would claim.
History, for the record: the value tier (bit-0 tag) first introduced
`align >= 2`; the tier that moved the reservation sentinel from the
value-top encoding (`~0UL`, v7.2's `XA_ZERO_ENTRY`) into the internal
bit-1 encoding — restoring the full 63-bit value window so a fully
occupied 63-bit word stays storable — is what tightened the contract
to `align >= 4`. Both the Linux internal-tag shape and the full value
window now hold simultaneously, which the `~0UL` form cannot do.

## The adoption-guard rule (all entry points, one check)

Every owner-adoption entry (`insert`, `insert_with_flags`,
`insert_prepared`, `set`, `set_with_flags`, and any future entry that
transfers a `P` into a slot) runs the SAME runtime tag-bit validation
before adoption — preparation or preflight status is never a check
exemption. When an entry point is added, the review checklist walks the
entry list against this guard and against the refusal test table (the
`insert_prepared` gap of round 7 existed exactly because the guard was
bolted onto two entries instead of all of them).

## The reader-scope rule for safe traversals

Standing rule (born from an audited soundness gap, not theory): **every
safe API that traverses the tree takes an explicit reader scope**
(`&ReadScope`) or the writer lock; raw descents without either exist
only inside `unsafe` internal primitives whose callers document which
protection they hold. A shared `&self` borrow keeps the array's own
fields alive but NOT RCU-retired nodes — a concurrent remove/prune can
free a mid-walk node under an unguarded read, so a safe convenience
method that "just reads atoms" is a use-after-free exposure. `read`,
`get_owned`, `find_marked`, `find_empty`, `load_value`, `is_reserved`
all obey it; new entry points must too, review included.

## Public capability groups

The container exposes four coherent groups; each lists its intended
consumer and the calling direction (consumer rules to the container's
unsafe contracts, never the reverse):

- **owner map** (`insert(+_prepared/_with_flags)`, `set`, `remove(+_prepared)`,
  `withdraw_prepared`, `read`, `get_owned(+_locked)`, `get_next_owned_locked`):
  the `EntryOwner`-typed storage the crate exists for; current consumers:
  kirq (irq descriptor trees).
- **value channel** (`store_value`, `load_value`, `replace_value`,
  `remove_value`): plain 63-bit numbers in leaf slots (Linux
  `xa_mk_value` tier); consumer: kida chunk words.
- **user marks** (`set_mark`, `clear_mark`, `get_mark`, `find_marked`):
  one advisory mark per index with parent aggregation; lifecycle rules in
  the next section; consumer: kida (chunk-has-free-bits bookkeeping).
- **allocation** (`reserve`, `is_reserved`, `alloc_range`, `find_empty`):
  free-slot search and the reservation sentinel (Linux `__xa_alloc` /
  `XA_ZERO_ENTRY` tier); consumers: kida via `find_empty`, and any future
  raced allocator that needs reserve-then-fill.

Every group rides the same descent cursor; there is no second tree walk
implementation to keep in sync (the auditor is deliberately independent).

## Mark lifecycle across erasure, pruning and growth

Three Linux-shaped rules, added after round-5 review of this stack:

1. **Marks are entry-bound for readers.** `get_mark` answers false for an
   empty slot even when its bit survived erasure (Linux `xa_get_mark`
   consults the entry first); a freshly stored entry NEVER inherits a
   stale bit — the store path clears it (`xas_init_marks` on store).
2. **Pruning collapses marks upward.** When shrink detaches a child, the
   child's user bits survive as the parent slot's bit (`xas_collapse`
   form), so the marked walk can still stop at the hole. Consequence for
   consumers: `find_marked` may return the START OF A SUBTREE whose exact
   marked slot no longer exists — a marked position is "ground worth
   inspecting", not a promise of an entry at that index.
3. **A broken spine does not abort the marked scan.** When `from`'s own
   descent hits a hole, the walk resumes at the breaking ancestor's later
   siblings (`xas_find_marked`'s advance), so marks in higher subtrees
   stay findable; the free walk needs no such resume — the hole itself is
   its answer.

The auditor's user-mark check is ONE-WAY by the same token: every live
child with bits must have its parent bit set, while a parent bit on a
null child is a legal collapse survivor, not drift.

## Index tier (`kradix`) and how this crate drives it

All single-key tree navigation runs through `kradix::Cursor`, the index mechanism
tier this crate was split to expose: the crate's counterpart of Linux
`struct xa_state` and the `xas_*` machine (`lib/xarray.c`). The correspondence:

| kxarray call | kradix item | Linux prototype | role |
|---|---|---|---|
| `Cursor::walk` | `kradix::Cursor::walk` | `xas_load` + `xas_descend` | recorded descent, stop states |
| `Stop::{NoRoot, TooShort, Gap, Leaf}` | `kradix::Stop` | `xas_load` stop cases (`XAS_BOUNDS` shapes) | what an operation may assume |
| `growth_budget` | `kradix::Cursor::growth_budget` | `xas_create` pre-allocation decision | nodes a publish needs |
| `grow(&mut supply, &mut init_inner, &mut on_child)` | `kradix::Cursor::grow` | `xas_create` + `xas_alloc` | root wrap + path fill |
| `store` / `remove` | `kradix::Cursor::store` / `remove` | `xas_store` (entry / NULL) | the only leaf-slot writes |
| `prune_after_remove(USER_MARK)` | `kradix::Cursor::prune_after_remove` | `xas_shrink` + `xas_collapse` | empty-level detach, root clear, hole bits |
| `refresh_spine` (`src/lib.rs`) over `Cursor::spine` | `kradix::Node::empty_slot_mask` + `child_mask` | free-mark maintenance inside `xas_store` | metadata after any slot change |
| `set_marked` / `clear_marked` / `is_marked` | same, with `USER_MARK` | `xas_set_mark` / `xas_clear_mark` / `xa_get_mark` | user-mark bit + spine re-aggregation |
| `find_allocatable(…, FREE_MARK)` | `kradix::Cursor::find_allocatable` | `__xa_alloc`'s `xas_find_marked(XA_FREE_MARK)` | first allocatable index |
| `find_marked(…, USER_MARK)` | `kradix::Cursor::find_marked` | `xas_find_marked` | first marked index |

The split is a layering rule, not a packaging preference. `kradix` owns the
arithmetic and the shape (`kradix::Node`: fanout, height, occupancy, two mark
words) and nothing that says what a slot pointer *means*; this crate owns the
value/internal entry encoding (`src/node.rs`), the allocation of nodes
(`PreparedNodes` over the `Allocator` trait), the retirement of detached levels
(`Node::retire`, which embeds a `krcu` callback in the node's own allocation),
and the free-mark rule itself (`expected_free_bits`, `refresh_spine`). Growth
therefore arrives at the mechanism as three arguments — a node supplier, a
wrapper-mark initializer, and a per-attachment hook — rather than as a lifecycle
type parameter, which is the coupling this repository rejects for policy.

Layout is the one place the two tiers touch directly: this crate's `Node` is
`#[repr(C)] { radix: kradix::Node, callback: CallbackNode }` with a compile-time
assertion that the header sits at offset 0, so one address serves the descent
(read through the header) and the reclamation hook (read through the enclosing
type). The mechanism never names the enclosing type.

What is structural: the ONLY leaf-slot writers are the cursor's
`store`/`remove`, and `refresh_spine` is the only metadata maintenance entry.
Calling them in sequence at each write tail is a convention the write methods
follow today — a future writer method could forget the refresh — and that
residual convention is exactly what the full-tree auditor polices (every write
tail audits the whole tree, so a missing refresh turns red at its introduction,
the way the fixture path once did). Also structural: the root pointer is
published after the leaf write, preserving the insert order readers rely on.
The sparse owner search and the whole-tree auditor/destroy walks deliberately
stay outside the cursor: the auditor must not share the traversal it audits, and
the search becomes a cursor find operation when its tier lands.

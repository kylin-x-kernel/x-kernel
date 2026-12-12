# kradix — Design

## Purpose

`kradix` is the repository's radix-index mechanism tier: the arithmetic that
turns a `usize` key into a path through a tree of fixed-fanout nodes, the node
shape that stores that path, and the traversals a container needs over it —
descent, budgeted growth, empty-level pruning, and scans that follow mark bits
instead of counting keys.

It exists so that a container of this shape (`kxarray` today, an index-tier
consumer tomorrow) does not each re-implement the same security-critical
arithmetic. The crate is deliberately incapable of saying what a stored pointer
means, where memory comes from, or when a detached node may be freed: those are
decisions that belong one tier up, and keeping them out is what makes one
implementation serve both an immediate-release container and a grace-period one.

## Background

The layering decision this crate implements is recorded in the repository's
driver-reorg principles (P3: one name per concept, held by one base; P11:
Linux-shaped mechanism tiers) and in the RCU layering design for the index tier,
which set two constraints that shape every choice below:

1. **No lifecycle vocabulary in the index tier.** The link-tier ruling for the
   same question was that a mechanism base must not import the vocabulary of the
   subsystem above it (see `util/klist`'s standing as a backend holder with no
   subsystem names). An index tier that embedded a reclamation hook could not be
   paired with a container that frees immediately.
2. **No lifecycle policy expressed as a generic parameter.** A
   `Radix<Policy>`-shaped type parameter is the coupling this repository already
   criticizes in its owning-index signature; policy arrives through composition
   and through arguments at the point of use, not through the type.

Linux anchors, used because the shape is Linux's: `struct radix_tree_node` and
`struct xa_node` (slots, height, tag/mark words), `struct xa_state` with the
`xas_*` machine in `lib/xarray.c` (one recorded descent and the operations that
follow from its stop), and `xas_expand`/`xas_alloc`/`xas_shrink`/`xas_collapse`
(growth, pruning, and the hole bits a marked walk still finds).

## Design

### Node shape — `src/node.rs`

| Item | Role | Why here |
|---|---|---|
| `RADIX_BITS`, `FANOUT`, `MAX_HEIGHT` | the level geometry | pure arithmetic; `FANOUT == 64` is what lets one `u64` mark word be exactly one bit per slot, asserted in `tests/arithmetic.rs` |
| `Node::slot_index_at` / `slot_index` / `slot` / `slots` | key→slot addressing | the single place a key becomes an offset, so no two traversals can disagree |
| `covers`, `height_for` | level/coverage relation | decides where a descent stops and what a growth costs |
| `insert_slot` / `remove_slot` / `is_empty` / `occupied` | occupancy | the bookkeeping a prune reads; `Release`/`AcqRel` because readers are lock-free |
| `mask` / `set_mask` | two mark words per node | the words are node shape; their meaning is not |
| `empty_slot_mask` / `child_mask` | structural aggregation | inputs a container uses to compute its own bits |

`child_mask` takes an `is_node` predicate rather than assuming that a non-null
slot addresses a node. That single parameter is what keeps the entry encoding on
the container side: a container whose slots can hold tagged values says so, and
the mechanism never dereferences a pointer it was told is not a node. The skip
is not cosmetic — it keeps an encoding bug from becoming a wild read during a
metadata refresh.

`set_height` requires `&mut self`, which is the type-level statement that only
an unpublished node may change level: a reader computes its shift from the
height it read.

### Cursor tier — `src/cursor.rs`

One `Cursor` is one recorded descent. The tier boundary is expressed by what its
methods take:

| Operation | Container input | Why it is an input |
|---|---|---|
| `walk`, `leaf_slot`, `spine`, `stop`, `growth_budget` | none | reads the index only |
| `grow` | `supply` (yield an unpublished node at a height), `on_inner` (set a new wrapper's mark words), `on_child` (per-attachment notification) | allocation, mark semantics and test instrumentation are all container concerns. The growth counts the nodes it draws and asserts that count equals `growth_budget`, so a supplier yielding the wrong number cannot pass quietly |
| `store` | the entry pointer plus the mark field whose stale bit must not brand it | entry encoding and mark meaning |
| `remove`, `prune_after_remove` | the mark field whose bits survive erasure | which bits survive is a policy question; Linux `xas_collapse` answers it per tag |
| `find_allocatable`, `find_marked`, `set_marked`, `clear_marked`, `is_marked` | the `Mark` field | the scans and aggregations are mechanism; naming the field is policy |

`refresh` — deciding what a level's bits should be — is absent by design. The
cursor hands over `spine()` plus the structural masks and the container computes
its own words; `kxarray` does that in one function (`refresh_spine`) whose only
non-audited caller set is the write tails.

`grow` re-records the spine after building the path, so a caller that grew and
then refreshed touches every surviving level exactly once.

### Two stop shapes that are easy to get wrong, pinned by tests

- **The root level is partial.** `MAX_HEIGHT` levels of 6 bits address 66 bits,
  so on a 64-bit key space the root uses only `1 << (usize::BITS -
  (MAX_HEIGHT - 1) * RADIX_BITS)` slots. Every scan clamps its slot count to
  that; `tests/arithmetic.rs` asserts the highest key lands on the last usable
  root slot rather than on `FANOUT - 1`.
- **A hole bit is not an entry.** `prune_after_remove` leaves the erased child's
  bits on the parent slot (so a marked walk still finds that ground), while
  `is_marked` reads the mark entry-bound: an empty slot answers false. Linux
  `xa_get_mark` behaves the same way, and `tests/cursor.rs` pins both halves.

### Embedding contract

A container embeds `Node` as the FIRST field of a `#[repr(C)]` node type and
pins it with a compile-time assertion
(`const _: () = assert!(offset_of!(Node, radix) == 0);`). One address then
serves two types: `kradix` reads the header during a lock-free descent, while
the container reaches its own fields (an owner handle, a reclamation hook)
through the same pointer. `util/kradix/tests/cursor.rs` uses the same contract
with a two-field fixture, so the arrangement is exercised rather than assumed.

## Dependencies (Cargo ground truth)

```text
kradix: no dependencies
```

Not even `kalloc-types`: nodes are handed to the mechanism by the container, and
how they were allocated is not this crate's business. That is the difference
between this tier and the lifecycle tier above it, and it is why `kradix` links
into any container regardless of how that container reclaims.

## Invariants (state model)

1. A published node's `height` never changes.
2. Child height is exactly parent height minus one along a live edge.
3. `occupied` counts non-null slots; it is updated in the same writer-serialized
   transaction as the slot itself, so `is_empty` is trustworthy to a lock-free
   reader only after that transaction's `Release` store.
4. Mark words are written only under the container's writer exclusion; readers
   observe them with `Acquire`.
5. A slot that addresses a node and a slot that addresses a payload are
   indistinguishable to the mechanism; the container's `is_node` predicate is the
   only authority, and it must be correct at every inner level.
6. The container's node type begins with this header.

## Files

```text
src/lib.rs        tier statement, Linux anchor table, what is excluded
src/node.rs       node shape, arithmetic, mark words, structural aggregation
src/cursor.rs     descent, growth budget, grow, leaf write, prune, marked scans
tests/arithmetic.rs  key→slot arithmetic and the partial-root boundary
tests/cursor.rs      cursor contract over a minimal container fixture, including
                     the independent-descent contrast and the budget arithmetic
docs/design.md / docs/security.md
```

## Test lane

Both suites run on the host lane only, and that follows from the design rather
than substituting for a kernel-lane run: this tier allocates nothing, touches no
per-CPU or task state, calls no service, and carries no `cfg(unittest)` mount, so
there is no execution environment in which a second copy of these cases could
answer differently. What a container adds around the mechanism — its allocator,
its entry encoding, its reclamation timing — is precisely the part that needs the
kernel lane, and it is tested there by the container that owns it.

## Ledgers

- `kxarray` still owns two whole-tree walks that must stay outside this tier:
  its destruction walk and its metadata auditor. The auditor in particular must
  not share the traversal it audits.
- The sparse owner search (`kxarray`'s `next_in_node`) is a level walk with
  payload-encoding rules in it; it becomes a cursor find operation when the
  allocation tier needs a second consumer.
- Two mark words is what today's containers need (`kida`'s chunk freedom, one
  user mark). A third field is a node-shape change, not a container change.

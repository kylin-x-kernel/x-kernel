# kradix — Security and Reliability Analysis

## Scope

The whole crate: `src/lib.rs` (tier statement), `src/node.rs` (node shape,
arithmetic, mark words), `src/cursor.rs` (descent, growth, pruning, marked
scans), plus the host-lane suites `tests/arithmetic.rs` and `tests/cursor.rs`.

`kradix` has no dependencies, reads no I/O, no firmware input and no user memory,
and issues no syscalls. Its entire trust surface is unsafe Rust around a
concurrently-read tree. Consumers (`kxarray` today) add their own surface on top;
this document covers only what this tier is responsible for.

## Trust model

```text
container (kxarray, later index-tier consumers)
   |
   | inputs: &AtomicPtr<Node> root slot, a supply closure, an is_node predicate,
   |         a Mark field selector, the entry pointer to store
   v
kradix
   +-- safe: arithmetic (height_for, slot_index_at, covers), height()/mask()/
   |         is_empty()/slots() reads, set_mask publication, set_height before
   |         publication
   +-- unsafe core: the traversals and slot writes that dereference a raw slot
   |         pointer, plus the two aggregations that read a child's mark word
   |
   | outputs: raw node addresses (grown path, detached levels, slot cells)
   v
container decides: what a slot addresses, where nodes come from, when a detached
node may be freed
```

The single assumption this tier cannot verify, and which the container must
guarantee, is stated as the **embedding contract**: every non-null slot value the
mechanism is told addresses a node points at a container allocation whose first
`#[repr(C)]` field is a `kradix::Node`. `kxarray` pins it with a compile-time
assertion; this crate cannot, because it never sees the enclosing type.

Everything unsafe below rests on one further premise, supplied by the container's
own protocol rather than by this crate: **protection**. Some operation must keep
reached nodes alive for the whole lifetime of a cursor — the container's writer
exclusion, an RCU read scope, or exclusive quiescent ownership. `kradix` cannot
establish protection, cannot detect its absence, and therefore states it as a
`# Safety` precondition on every entry that dereferences.

## Unsafe surface (complete audit list)

| # | Item | Precondition | What breaks it | What guards it |
|---|---|---|---|---|
| 1 | `Node::insert_slot` | writer exclusion (or exclusive ownership), empty slot, pointer stays valid while reachable | a `Relaxed` publish or a double insert: a reader reaches uninitialized storage, or two owners for one slot | `debug_assert` on the empty slot; the `Release` store is a row of the ordering table |
| 2 | `Node::remove_slot` | writer exclusion, occupied slot | decrementing `occupied` below zero, or returning a null entry the caller then frees | `debug_assert` on non-null swap; occupancy read by `pruning_hands_back_only_the_emptied_levels` |
| 3 | `Node::empty_slot_mask` | writer exclusion or exclusive ownership | a stale occupancy view feeding a mark refresh | single-threaded contract in `a_fresh_node_holds_nothing_and_claims_no_marks` |
| 4 | `Node::child_mask` | writer exclusion (or a protecting read scope) over every child, and `is_node` true only for slots that address a live header | dereferencing a payload as a node: wild read, or a bogus mark bit | `child_mask_follows_only_the_slots_the_predicate_certifies`: two live children are attached and one is named as not-a-node, so a `child_mask` that degraded to a null test, or a predicate that certified everything, changes the returned bits instead of passing |
| 5 | `Cursor::walk` | protection retains every traversed node for `'a` | a prune concurrent with the descent frees a node mid-walk | height-immutability invariant plus the consumer's grace-period tier; `published_keys_agree_between_the_cursor_and_a_hand_walk` |
| 6 | `Cursor::grow` | writer exclusion; `supply` yields an unpublished node at the requested height; the walk predates no concurrent writer | a budget mismatch strands a level, or a supplier handing back the wrong node corrupts the published edge | each draw is checked for non-null storage and for the height that was requested, before it is dereferenced or published; the drawn count is then asserted against `growth_budget`, and `the_first_publish_builds_a_path_and_lands_on_a_leaf` asserts the same equality from the caller's side. That a yielded node is genuinely unpublished cannot be checked here and stays a stated precondition |
| 7 | `Cursor::store` | cursor ends `Leaf`, slot empty | writing over an entry silently drops one owner | `a_surviving_occupant_keeps_its_slot_unavailable` |
| 8 | `Cursor::remove` | cursor ends `Leaf`, slot occupied | returning null for a caller to free | same suite, withdrawal paths |
| 9 | `Cursor::prune_after_remove` | writer exclusion, cursor ends `Leaf`, called after `remove` | detaching a level that still holds an entry (lost subtree), failing to clear an emptied root, or dropping the carried mark bits | `pruning_hands_back_only_the_emptied_levels` counts detached levels and checks the root; `pruning_carries_a_mark_the_parent_never_aggregated` observes the carry write itself |
| 10 | `Cursor::find_allocatable` | protection over traversed nodes; mark words maintained by the container | a stale free bit answers an occupied index | `find_allocatable_skips_a_full_subtree` |
| 11 | `Cursor::find_marked` | protection; aggregated bits | a missing aggregate makes a marked branch invisible | `find_marked_uses_the_aggregate_bits` |
| 12 | `Cursor::set_marked` / `clear_marked` / `is_marked` (and private `apply_bit`) | writer exclusion for the two writers; protection for the read; cursor ends `Leaf` | an aggregate left behind after a leaf change desynchronizes parent and child | `mark_bits_aggregate_up_but_an_empty_slot_reads_unmarked`, `pruning_carries_a_mark_the_parent_never_aggregated` |
| 13 | `Cursor::seed_spine` (private) | caller protection over every recorded frame | the same as 10/11 | reached only through 10/11 |

Safe-but-soundness-relevant: `set_height` is `&mut self`, which is what makes a
published height unwriteable without the container's own `unsafe`; `mask`/
`set_mask` are safe because the writer exclusion is the container's invariant.
`Send`/`Sync` on `Node` is derived from its fields (atomics only) rather than
asserted, so a future non-atomic field would fail to compile instead of silently
sharing mutable state.

## Threats and responses

| ID | Threat | Response |
|---|---|---|
| T-01 | A reader reaches a node whose initialization it has not seen | every slot publish is a `Release` store, and every link and mark-word read a lock-free path performs is `Acquire` against a paired `Release` write; each of those sites is a row of the ordering table, so weakening any one fails the suite even though no sequential test can observe an ordering |
| T-02 | A prune frees a level a reader is standing on | `prune_after_remove` returns detached nodes to the container instead of reclaiming them; the lifecycle tier decides the moment. This crate cannot free anything |
| T-03 | The height of a published node changes under a reader | `set_height` needs `&mut`; published heights are immutable by contract, and `walk` debug-asserts the one-level-per-descent relation |
| T-04 | A payload pointer is dereferenced as a node | `child_mask` refuses any slot the container's predicate rejects; a container with an entry encoding must supply a correct one |
| T-05 | A container corrupts the index by writing its own header fields | the fields are private; the only writers are this crate's operations plus `set_mask`, which is documented as the container's publication channel |
| T-06 | The root slot is published before its path is built | `grow` returns the root for the caller to publish *after* the leaf write; `Tree::publish` in the suite follows that order and the round-trip tests would strand a key otherwise |
| F-01 | Failure mode: `supply` returns a node the container still owns | the mechanism takes the address and never reclaims it; the container's ledger (see the suite's `owned`/payload vecs) is the only owner, so the failure mode is a leak or a double free above this tier, never a wild pointer inside it |
| F-02 | Failure mode: mark words written without writer exclusion | aggregation results desynchronize; detectable only by a container-level auditor, which is why `kxarray` audits the whole tree independently |

## Test evidence map

| Claim | Executable evidence |
|---|---|
| Key→slot arithmetic, level boundaries, partial root | `tests/arithmetic.rs`: `height_grows_only_when_a_key_widens`, `slot_index_is_the_level_bits_of_the_key`, `coverage_matches_the_level` (6 cases, 2 of them `should_panic` controls on an out-of-range level) |
| A fresh node claims nothing | `a_fresh_node_holds_nothing_and_claims_no_marks` |
| Stop states `NoRoot` / `TooShort` / `Gap` / `Leaf` | `an_empty_tree_stops_without_a_root`, `a_descent_reports_no_root_too_short_and_gap` |
| Growth consumes exactly its budget and ends at a leaf | `the_first_publish_builds_a_path_and_lands_on_a_leaf` (asserts `made == needed` on every publish) |
| Cursor agrees with an independent descent, slot for slot, across built branches, gaps and past-coverage keys | `cursor_and_hand_walk_land_on_the_same_slot`, `published_keys_agree_between_the_cursor_and_a_hand_walk` |
| The spine records one frame per level and heights drop exactly one per frame | `spine_frames_drop_exactly_one_level_each` |
| Each stop shape costs a known number of nodes; an occupied leaf is the collision signal | `each_stop_shape_costs_a_known_number_of_nodes` |
| Pruning detaches only emptied levels, and the root clears | `pruning_hands_back_only_the_emptied_levels` |
| Occupancy and neighbour integrity across a withdrawal | `a_surviving_occupant_keeps_its_slot_unavailable` |
| Mark aggregation upward; an empty slot reads unmarked while its hole ground stays findable | `mark_bits_aggregate_up_but_an_empty_slot_reads_unmarked` |
| Erasure carries a child's mark onto the parent slot even when the parent never aggregated it | `pruning_carries_a_mark_the_parent_never_aggregated` |
| `child_mask` consults and obeys the container's per-slot predicate | `child_mask_follows_only_the_slots_the_predicate_certifies` |
| Marked scans use the aggregates, not a numeric sweep | `find_allocatable_skips_a_full_subtree`, `find_marked_uses_the_aggregate_bits` |
| One mark word is one bit per slot; the words are independent | `one_mark_word_covers_the_whole_fanout` |
| `Release`/`Acquire` discipline at every documented site: slot publish, slot removal, both mark accessors, the descent's root and link loads, growth, the prune's root clear, both scans' link loads, and the spine seeding | `every_documented_ordering_is_the_one_in_the_source` (a ten-row table slicing `src/node.rs` and `src/cursor.rs` per function; eight negative controls (weakened mark store/load, weakened scan link load, removed carry write, removed null-slot test, wrong supply height, wrong supply count, dropped predicate filter) confirm the rows go red when a precondition or ordering weakens) |
| Embedding contract usable in practice | every case in `tests/cursor.rs` runs through the `#[repr(C)]` fixture with its compile-time offset assertion |

Twenty-two cases (6 arithmetic, 16 cursor), all on the host lane: `cargo test -p kradix`, and
`make host-tests` runs the same two targets as part of the blocking lane.

## Residual and follow-ups

- **No independent memory-order model in this crate yet.** The ordering claims are
  guarded by a textual check plus sequential contracts; the interleavings that
  could expose a weak load are proven where consumers race — `kxarray`'s host
  suite and Loom models (`util/kxarray/tests/models/`) for publication order,
  `util/klist/tests/models/` for the published-link shape. A model package for
  this tier's own root-handoff and prune-vs-walk race is the first addition if a
  second container with different protection arrives.
- **The `is_node` predicate's own correctness is the container's.** That the
  mechanism consults and obeys it is tested here. What no test in this crate can
  check is whether a given container's predicate classifies its own slots
  correctly: a container that certifies a payload as a node turns a metadata
  refresh into a wild read. `kxarray` asserts the complementary invariant
  (tagged entries live only at leaf level) in its whole-tree auditor, which is
  deliberately a separate walk.
- **Two mark words, fixed.** Widening to Linux's `XA_NR_MARKS` is a node-shape
  change; nothing above this tier should be rewritten to grow it.
- **Single-threaded suite.** This crate's suite owns its tree exclusively. The
  concurrent contract is exercised in the containers, which is also where a
  protection violation would be visible; no `kradix` test can produce one.

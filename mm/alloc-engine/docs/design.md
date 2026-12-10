# alloc-engine: page allocation and slab object caches

## Test Layout

Private allocator guest cases live in `ut-tests/` and are mounted with
`unittest::path_mod_test!`, retaining allocator feature gates. Host integration
tests remain in `tests/`; run `cargo test -p alloc-engine --features full
--tests`. The guest runner does not replace these host stress tests.

The buddy and TLSF byte-allocator guest fixtures keep their original
`Vec<u8>` backing instead of converting it into a boxed slice. After registering
the region, they never resize or otherwise relocate the buffer. The backing
owner is declared before the allocator so allocator teardown precedes buffer
release. This removes an unnecessary owner conversion, not the initial Vec
allocation, and introduces no dependency on higher-level allocation types.

## Purpose and boundaries

`BuddyAllocator` owns free-space bookkeeping for caller-supplied writable memory.
`BuddyPageAllocator` exposes it through `PageAllocator`. `SlabHeap` manages
explicitly supplied slab blocks and never instantiates a buddy or another page
allocator. The optional `BuddyByteAllocator` and TLSF adapter retain their own
region-based algorithms. `ByteAllocator` describes object allocation independently
of `BaseAllocator`; only region-based heaps implement the latter.

The caller owns memory discovery, virtual mappings, backing-storage lifetime,
synchronization and permission to reuse a page. PCP policy belongs to `kalloc`.
TLB invalidation, page pinning and VMA/object lifetimes belong to higher MM layers.

## State and representation

Each `Region` owns per-order `intrusive_collections::LinkedList<FreeNodeAdapter>`
lists and a `FreeHeadBitmap`. List elements are `UnsafeRef<FreeNode>` handles that
own no storage; the free chunk itself holds the node. A set bit identifies an
initialized free-block **head**, whose header carries its order and intrusive
link. Allocated pages and interior pages of a free block have clear bits. Header contents alone never establish membership.
Allocated backing may contain another allocator's metadata or arbitrary payload;
its outer buddy head bit remains clear throughout that ownership interval.

Up to four machine words of bits are stored inline. Larger regions reserve a
page-rounded prefix for one bit per registered page, before publishing any free
blocks. There is no recursive heap allocation. With 4 KiB pages, a 1 GiB region
reserves 32 KiB. `total_pages`, free/used counts and byte statistics exclude this
prefix. Region-overlap checks include it; allocations cannot return it.

## Operations and complexity

- Allocation removes a free block, clears its head bit and returns unused halves
  through `push_free`. Each newly free half gets initialized links before its bit
  is published.
- Deallocation computes the buddy address at each order. `Region::is_free` checks
  range, alignment and the bitmap before reading the header's order.
  `remove_free` directly unlinks a matching buddy and clears its bit. At most
  `MAX_ORDER` buddy probes are needed, regardless of the free-list lengths.
- Fixed-address allocation checks aligned ancestors through the same membership
  check and uses `split_towards` to return each unselected half exactly once.
- Requests whose alignment exceeds their rounded allocation size retain the
  existing list search. Region selection is bounded by `MAX_REGIONS`.

## Concurrency and lifecycle

The implementation does not sleep, perform I/O or require a current task. It
can initialize during early boot without a working heap, provided the supplied
memory is already mapped. IRQ-context use depends on the caller's IRQ-safe
serialization; concurrent or reentrant access to one instance is not permitted.

All changes require exclusive allocator access. `kalloc` supplies its existing
allocator lock; this implementation introduces neither a new lock nor a new
cross-CPU ownership protocol. Intrusive nodes stay at their free chunk addresses
until removal, and no reference to a node escapes an allocator operation.

A returned allocation may overwrite the old header after its bit has been
cleared. `reset` and dropping the allocator discard bookkeeping; they do not
release backing storage. Retiring a `Region` clears only its list headers
(`Region::drop` calls `fast_clear` on each list); it never writes into caller
memory, so a region can be retired after its pages have been handed back. The owner must first retire every allocation and then
reclaim the original region, including its reserved bitmap prefix.

## Verification

Unit tests cover sequential, reverse and fixed-random frees, preservation of
live page contents, recovery of maximal coalesced blocks, inline and reserved
bitmaps, overlapping registration, non-power-of-two region edges, alignment,
fixed-address splitting and reset. Timing and scaling measurements belong in
external benchmarks, not timing assertions in unit tests.

## Slab page ownership and representation

`SlabHeap::new()` starts with no backing. A caller obtains a complete aligned
block from its page allocator, then registers it with `add_slab(size_class,
base, bytes)`. The class defines a fixed 1/2/4-page geometry through
`SizeClass::slab_pages(4096)`. Registration checks size, full-block alignment and
address overflow before writing anything. Backing must be mapped, writable,
exclusive and disjoint; the caller retains its storage and mapping lifetime.

Each block carries a `SlabHeader` before the first class-aligned object. It
records class, capacity, borrowed count and a per-slab object freelist. Two
`intrusive-collections` link fields support separate memberships: a per-class
non-full list for available objects and a heap-wide empty list for reclamation.
Empty slabs belong to both lists; full slabs need no list. Masking a returned
object's address by its class's block size recovers its header without searching
pages or allocating a side table.
No shared `PageMeta` layout or physical buddy metadata is changed by this step.

Slab transitions are:

- registration: initialized empty backing enters non-full and empty lists;
- allocation: borrow a slot, remove empty membership if necessary, and retain
  non-full membership only while more slots remain;
- return: decrement the borrowed count, restore non-full membership after a full
  slab gains a free slot, and add empty membership after the last slot returns;
- detachment: `take_empty_slab()` removes both memberships and returns the exact
  original virtual range as `memaddr::VirtAddrRange`. Only then may the caller
  reuse or release backing; the range describes the block without owning it.

Header freelist/count fields use `Cell` under exclusive heap access so that
shared intrusive-list references never require casting to mutable references.
CPU-cached objects remain borrowed from the central slab. A logical free to a
CPU cache does not decrement `in_use`; a subsequent drain does. Therefore empty
slab detachment cannot invalidate objects still retained by a CPU cache.

Allocation, return, empty detachment and capacity statistics are O(1), excluding
new-slab object initialization. All changes use the caller's exclusive heap
access. The implementation allocates no bookkeeping and works before a Rust
heap exists. Drop uses `fast_clear` to discard non-owning list handles without
walking or modifying backing; callers must retire objects and reclaim backing
explicitly.

`SlabByteAllocator` adapts this object interface to `ByteAllocator`, exposing
`add_slab` and `take_empty_slab` for its caller. Layouts beyond 2048-byte size or
alignment are rejected here and handled by the outer page-allocation path.
`total_bytes` measures usable object capacity, `used_bytes` includes borrowed CPU
cache objects, and `backing_bytes` includes headers and padding.

Host allocator tests and benchmarks use an explicit system-page supply adapter
in `tests/support/slab.rs`. This makes page acquisition/release part of their
measured path instead of benchmarking a private arena buddy. The focused
`slab_pages` host suite covers all classes, full/non-full/empty transitions,
retained object ownership, payload preservation and registration failure.
Guest cases additionally exercise the real CPU object-cache borrowing contract.

This is a foundation toward SLUB-style slab lifecycle management. Per-node
lists, CPU-local current slabs, pressure-driven cache draining, variable-order
fallback and descriptor storage in resident physical metadata remain outside
this change.

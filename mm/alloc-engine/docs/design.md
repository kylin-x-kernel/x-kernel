# alloc-engine: page allocation and slab object caches

## Test Layout

Byte-allocator and slab guest cases live in `ut-tests/` and are mounted with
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

Each `Region` records physical bounds, a writable virtual mapping, free-page
counts and per-order intrusive lists. It stores no metadata-table reference. Physical byte
addresses drive alignment, splitting, buddy XOR and fixed-address allocation.
Only conversion to/from a `FreeNode` pointer uses the region's virtual mapping.
The mapping need not share the physical range's buddy-block alignment.

List elements are non-owning `UnsafeRef<FreeNode>` handles. The free block holds
its order and intrusive link. `Region::is_free` directly queries the head page's
`PageMeta::is_buddy_free_head()` before reading that node's order. Allocated
pages and interior pages of a free block have clear head flags. Node payload
alone never establishes membership.

There is no private bitmap, alternate head-storage backend or metadata callback
provider. `add_region` requires the boot-published global table, validates every
physical base page's coverage and unreferenced/clear state, and then publishes free
nodes.
All registered pages are allocatable; PageMeta backing is reserved separately
before inventory handoff. Every query uses the global `page_meta::lookup` API.

`BuddyPageAllocator` preserves the existing caller-facing linear-map address
interface. It checks that a registration is a contiguous direct mapping,
converts API inputs to PA, and converts allocation results back to VA.
`new()` only constructs empty inventory; registration requires global metadata
to be published first. No allocator or region selects or retains another table.

## Operations and complexity

- Allocation removes a free block, clears its head flag and returns unused
  halves through `push_free`; nodes are initialized and linked before marking.
- Deallocation computes physical buddies. A matching PageMeta head flag and
  node order permit direct unlinking; at most one probe per order is needed.
- Fixed-address allocation checks physical aligned ancestors and returns each
  unselected half once through `split_towards`.
- Requests with alignment larger than block size retain the per-order list
  search. Region selection remains bounded by `MAX_REGIONS`.
- Registration and retirement scan resident metadata. Neither adds a payload
  scan or free-list scan to ordinary coalescing.

## Concurrency and lifecycle

The algorithm allocates no bookkeeping, sleeps nowhere and requires no current
task. Its caller serializes operations, using the existing allocator lock for
shared kernel inventory. The unsafe registration boundary carries exclusive
physical ownership and the validity/lifetime of the writable mapping. Metadata
coverage does not prove backing ownership or mapping correctness.

The boot-published directory and its backing remain resident for the kernel
lifetime, independently of allocator construction or teardown. Reset/drop clears
remaining head flags and uses `fast_clear` to forget list roots, without reading
or writing free-page contents. It does not release backing. Raw allocations
must retire before their backing or mapping is destroyed.

## Validation

Host stress covers small/large and non-power-of-two regions, allocation/free
permutations, fixed addresses, multiple regions and reset/re-registration.
Host test binaries each publish one process-global PageMeta table and reserve
disjoint synthetic physical ranges. They check full capacity, head/interior
state, mixed-order coalescing, forged foreign payload isolation,
rejection before mutation and teardown after payload poisoning. A mapping with
one-page virtual displacement verifies that physical block alignment controls
the algorithm. Pure buddy cases live in `tests/buddy_alloc.rs`; guest tests
exercise the real global buddy and page-cache adapter without nested inventories.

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

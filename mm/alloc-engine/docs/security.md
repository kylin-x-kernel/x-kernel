# alloc-engine: buddy and slab safety and reliability

## Trust boundary

This allocator is an internal kernel mechanism. Callers must provide exclusively
owned, writable, page-aligned memory with a stable mapping, and keep it alive
until allocations and allocator bookkeeping are retired. The legacy integer
address APIs do not establish these ownership or mapping facts themselves.
Higher layers also ensure that stale translations or pinned users cannot access
pages returned for reuse. These external obligations remain unchanged.

## Unsafe operations and invariants

`add_region` checks alignment, minimum page size, address-range overflow and
region overlap before initializing a reserved bitmap prefix. Bitmap word access
uses indices derived from usable pages; storage is sized for all registered
pages and is never returned by allocation.

`push_free` initializes a `FreeNode` in an exclusively owned free chunk and links
it before setting its head bit. `is_free` rejects an unset bit before reading a
candidate header. `remove_free` only receives nodes from the matching list or a
successful bitmap-and-order check. List removal and bit clearing complete before
storage is returned or merged. `UnsafeRef` owns no storage and has no `Drop`, so
list operations can never free or move a chunk; page alignment and the minimum
page-size check satisfy the node layout requirements.

`Region::drop` calls `fast_clear` on every list instead of letting
`LinkedList::drop` walk them. A clearing drop stores an unlink marker into each
node, and those nodes live in caller memory that may already be reused or
re-registered by another allocator instance; the marker would then sit in a
block that a live bitmap still certifies, and a later removal would follow it as
a node pointer. Retiring a region therefore touches only the allocator's own
list headers. This crate also calls no allocating API of `intrusive-collections`
(its workspace `alloc` feature is unused here), keeping the allocator free of
recursive heap allocation.

All these transitions require `&mut` allocator access. Kernel callers serialize
shared instances using their existing allocator locks. The bitmap is not an
independent atomic cache and must never be updated outside this protocol.

## Threats and risk status

| ID | Risk | Concrete control | Status |
| --- | --- | --- | --- |
| A-01 | Live page bytes are interpreted as links | `Region::is_free` checks the out-of-band head bitmap before accessing `FreeNode`; live-payload permutation tests exercise this boundary | Mitigated within the caller ownership contract |
| A-02 | Bitmap pages are allocated or registered again | Allocation starts after the reserved prefix; overlap checks start at `region_start`; reserved-prefix test checks both paths | Mitigated |
| A-03 | A node is removed from the wrong order/list | Order is read only after bitmap validation; all removal paths use `remove_free` or `pop_free`; coalescing and fixed-address tests verify recoverable capacity | Mitigated |
| A-04 | Coalescing time grows with fragmented free-list length | At most one indexed membership check and direct unlink per order; no free-list traversal in `deallocate_pages` | Mitigated |
| A-05 | Double free, wrong allocation size, premature reuse or invalid backing pointer | Caller ownership, matching allocation/free sizes and higher-layer reuse completion are required; debug assertions detect some internal violations | External dependency; not fully detected by this API |
| A-07 | Retiring a region writes unlink markers into memory another allocator already owns | `Region::drop` calls `fast_clear`, which drops list headers only and performs no node stores | Mitigated |
| A-06 | Concurrent list/bitmap updates diverge | Exclusive allocator access and `kalloc` locking serialize the full operation | External synchronization required |

## Failure and resource handling

| Failure mode | Cause and effect | Handling |
| --- | --- | --- |
| Registration rejected | Misalignment, invalid range or overlap prevents adding capacity | `add_region` returns `InvalidInput` or `MemoryOverlap` (or `NoMemory` when all `MAX_REGIONS` slots are used) before initializing metadata |
| Allocation exhausted | No suitable block remains; a higher-layer request cannot proceed | Allocation returns `NoMemory`; the caller selects retry or OOM policy |
| Ownership or bookkeeping corrupted | Double free or an external overwrite can corrupt lists and allow overlapping allocations | Debug assertions and permutation/forged-header tests detect regressions; there is no recovery from arbitrary kernel memory corruption |

Invalid registration and overlaps return `AllocError` before writing new bitmap
storage. Allocation exhaustion returns `NoMemory`; no partial allocation is
published. Metadata reservation reduces allocatable capacity and may alter the
largest available block. Freeing does not scrub old payload: initialization and
confidentiality before reuse remain the caller's responsibility.

Backing memory is not freed by `reset` or Drop. Test fixtures explicitly retire
the nested allocator before releasing backing allocations with their original
layouts. Audits must check every new split/removal path for synchronized head-bit,
list and free-page-count updates, and every metadata access for region bounds.

## Privacy and external interfaces

Freed chunks may contain prior kernel or user payload. The allocator writes only
its free headers and private bitmap; it neither logs payload nor guarantees
zero-filled allocations. Callers must initialize pages before exposing them to
another protection domain. There is no direct user-pointer, device, DMA, firmware
parser or syscall interface here; trusted callers translate those inputs into
owned, mapped memory and validated allocation requests.

## Caller-supplied slab backing

The slab heap owns object/slab bookkeeping without owning a page allocator.
`SlabHeap::add_slab` is the unsafe admission boundary: complete block alignment,
class geometry and overflow are checked before writes; mapped exclusive backing,
disjointness and lifetime remain caller obligations. The header occupies a
reserved aligned prefix which is never returned as an object.

Non-full and empty memberships use separate
`intrusive-collections::LinkedListAtomicLink` fields in stable page-resident
headers. Header counters and freelist heads use `Cell`
under exclusive heap access; list-held shared references are never cast to
mutable references. An object freelist link is read only while its
slot is free and written only after exclusive ownership returns. No metadata
allocation or whole-list scan occurs on object allocation, return or detachment.

`deallocate` requires a live pointer and its actual class, returned exactly once.
The class recovers the fully aligned backing block; wrong provenance, layout,
concurrent access or duplicate returns can corrupt a header. Debug assertions
are diagnostics, not validation of untrusted pointers. The `ByteAllocator`
adapter preserves its existing caller-owned pointer/layout contract.

`in_use` counts every object lent outside the central slab, including CPU-cache
objects. An empty slab is eligible for detachment only after all such ownership
has returned. `take_empty_slab` removes both list memberships before returning
the complete block as `VirtAddrRange`; after that no operation accesses the
detached memory. The range itself is only an address description.
Only the caller may release it, using exactly the original page block.

All mutation requires exclusive heap access. Shared access only observes
statistics; the library introduces no lock or independent atomic state protocol.
The heap may move because every linked descriptor remains in its backing block.
Drop touches no backing and does not reclaim memory. Destroying backing while
objects or a heap membership remain live violates admission's lifetime contract.

Tests cover invalid-size rejection before writes, every class's alignment and
backing return, full-to-non-full transitions, preservation of borrowed payloads,
and CPU-cached objects preventing premature detachment. Pressure reclaim and CPU
offline draining remain unsupported; memory retained by bounded CPU caches is
therefore intentionally not reported as an empty slab.

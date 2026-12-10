# alloc-engine: buddy and slab safety and reliability

## Trust boundary

`BuddyAllocator` manages exclusively owned physical inventory with caller-supplied
writable mappings and resident PageMeta. Registration is unsafe: the caller
establishes physical ownership, a one-to-one contiguous mapping and backing
lifetime. Metadata identity comes only from the immutable boot-published global table,
which remains resident through every allocator's lifetime.
`BuddyPageAllocator` converts the kernel's linear-map interface at its boundary;
physical addresses determine region bounds, order alignment and buddy pairing.

## Unsafe operations and invariants

Registration validates geometry, physical and mapped overlap, complete resident
coverage, unreferenced state and clear head flags before writing nodes or flags.
No bitmap prefix is reserved. The global table's coverage remains stable,
so an admitted physical page's descriptor lookup cannot legitimately fail.

A set PageMeta flag certifies a linked free **head**, not every free page and
not a particular order. `is_free` checks bounds and that flag before reading the
mapped node's order. Caller payload, including a nested allocator's real node,
cannot certify membership for the destination page. Separate inventories must
own disjoint physical ranges; nesting over another buddy's registered physical
pages would alias the same global head flags and is outside the contract.

`push_free` initializes and links before marking. `remove_free` and `pop_free`
unlink and clear membership before reuse. Existing exclusive allocator access
serializes flag/list changes; PageMeta's Relaxed packed-byte accesses rely on
that ownership phase, including exclusion of reference-geometry writers.

Reset/drop scans only the global resident metadata to clear remaining heads, then forgets list roots with `fast_clear`. It neither follows free-node
payload nor stores unlink markers into retired pages. Boot publication guarantees metadata backing remains valid permanently;
allocator reset/drop neither owns nor releases that storage.

## Threats and risk status

| ID | Risk | Concrete control | Status |
| --- | --- | --- | --- |
| A-01 | Live payload is interpreted as a free node | Direct PageMeta head check precedes the mapped order read; payload and foreign-header tests | Mitigated within caller ownership |
| A-02 | Metadata storage enters inventory | PageMeta marks its backing permanent; full registration validation rejects it | Mitigated |
| A-03 | Wrong-order unlink | Node order is checked only after head validation; split/coalescing tests conserve capacity | Mitigated |
| A-04 | Merge time depends on list length | One descriptor check and direct unlink per order | Mitigated |
| A-05 | Double free, wrong size or premature reuse | Caller ownership and matching release remain required | Not fully detected |
| A-06 | Flag and list updates diverge | Exclusive allocator access serializes the complete operation | External synchronization required |
| A-07 | Teardown accesses reused payload | Metadata-only cleanup and list `fast_clear`; poisoned-payload reset/drop tests | Mitigated |
| A-08 | Inventories overlap or metadata dies early | One permanent global table; exclusive disjoint physical registration; foreign-header tests | Physical backing ownership remains a caller contract |

## Failure and resource handling

Invalid geometry, overlap, missing metadata, permanent/referenced descriptors or
occupied head flags reject the entire registration before any mutation. The
linear-map adapter reports `NotInitialized` when no table is available. Exhaustion
returns `NoMemory`; failed allocations do not publish partial results.

The allocator neither scrubs released pages nor releases backing on reset/drop.
Callers retire outstanding allocations and metadata users before storage reuse.
Host and guest tests retain payload preservation, overlap and exact-capacity
checks, with separate mappings to expose accidental VA-based arithmetic. Pure buddy
cases run on the host; guest page-cache checks use the global locked inventory
and return all borrowed pages. No production metadata override is added for tests.

## Privacy and external interfaces

The allocator writes free-node headers and selected PageMeta flags. It does not
log payload or guarantee zeroed allocations. Higher layers initialize memory
before exposing it to another protection domain. No direct user-pointer, device,
firmware parser or syscall boundary is introduced.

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

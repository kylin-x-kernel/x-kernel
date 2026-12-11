# kida — Design

## Purpose

`kida` is x-kernel's recycling small-id allocator: the counterpart of
Linux IDA (`ida_alloc_range()` / `ida_free()` in lib/idr.c), built on
`kxarray` the same way Linux builds it on xarray. It hands out the
lowest free id in a bounded domain and returns ids to the pool, giving
consumers the "re-inserted device, same name" stability a monotonic
counter cannot (bus ordinals, minor ranges, port ids).

Audience: driver-core integration (device numbering), subsystems with
bounded id windows, and auditors checking the Linux-shape claims below.

## Background

The flat predecessor (one contiguous bitmap, sealed in git history
before this shape) traded structure for speed of landing; the ruling
against it was exactly the one this crate implements: Linux is immune
because it is xarray-shaped — align the foundation first. `kxarray`
grew value leaves, marks and allocation semantics for that (the
kida-base tiers), and this crate is the rider.

## Design

1. **Chunk layout, piecewise against Linux.** The pool is one
   `XArray<Arc<IdaBitmap>>` indexed by chunk number; each chunk covers
   `IDA_CHUNK_SIZE = 128` bytes = 1024 ids (`IDA_BITMAP_BITS`,
   include/linux/idr.h). A chunk whose ids below 63 are the only
   occupied ones is stored as a **plain-value leaf** (the `mk_value`
   word — one slot, zero side allocation: Linux `ida_alloc_range`'s
   fast path). Crossing bit 63 upgrades the leaf to an `IdaBitmap`
   entry with `bitmap[0]` copied from the word (Linux's
   `bitmap->bitmap[0] = tmp`). Freeing a chunk to emptiness erases it:
   value leaves via `remove_value`, bitmap entries via `remove` (the
   Arc retires through RCU — Linux `kfree` + `xas_store(NULL)`).

2. **The two-family search.** A chunk is reachable for allocation
   through either mark channel, each with its own invariant:
   - **free bits** (kxarray-maintained, structural): the chunk's slot
     is free iff no entry occupies it — never-built ground or an
     erased hole;
   - **user mark** (this crate's bookkeeping): an occupied chunk is
     marked iff its entry still has a free bit (`alloc` clears on
     full, `free` sets before shrinking/erasing).
   `alloc_range` scans `min(find_empty, find_marked)` — no word
   walking. One consume-side rule inherited from the marked walk: a
   marked hit may name the START of a subtree (a collapse hole after
   chunk pruning) rather than the exact chunk — every candidate is
   re-verified against the chunk's actual entry before use, and a
   defensively-wrong candidate advances the scan. The full-63-bit value
   window is what keeps this honest:
   the reservation sentinel sits in the internal encoding (bits 0..1
   = `10`), so a completely-full word `2^63-1` is a storable value,
   not a `XA_ZERO_ENTRY` collision (v7.2's `~0UL` form forces Linux
   ida to read raw `xas_load`; this shape avoids that whole class).

3. **Domain is policy, structure is the safety.** Every request clips
   to `[0, domain)`; allocation NEVER builds state at or above it, so
   far ranges answer `None` without touching the tree. `DEFAULT_DOMAIN
   = 2^16` covers the major pool (12 bits) and ordinary minor windows;
   `dev_t`'s minor space spans the LOW 2^20 ids (MINORBITS, measured in
   include/linux/kdev_t.h), a different window by explicit
   `with_domain`; global object numbers are another domain again. The
   old "the domain is the safety premise" framing retired with the
   flat form: sparsity and marks carry the safety now; the domain
   carries intent.

4. **Threading: `&mut self` IS the lock.** No lock lives here (the
   klist-crate layering decision, inherited): exclusivity comes from
   the mutable borrow, which also satisfies kxarray's writer-context
   contracts. Bitmap words are atomics so a shared-reader story needs
   no layout change; none exists today.

5. **No reserve/alloc two-step.** Linux reserves (`XA_ZERO_ENTRY`) to
   race other allocation streams; under `&mut self` there is no second
   stream. The primitives stay in kxarray for whoever needs the raced
   form.

## Divergences from Linux

| Linux | kida | why |
|---|---|---|
| irqsave xas lock around multi-step ops | `&mut self` borrow | single-owner pools; same decision as klist |
| `XA_ZERO_ENTRY = ~0UL` (value-top encoding) | internal encoding `2UL` (bits 0..1 = `10`) | keeps the value window at full 63 bits; Linux's ida only escapes the collision via raw `xas_load` |
| `ida_pre_get` preload pool | absent | no consumers yet; counters can be added without layout change |
| `ida_free` WARN on unknown id | debug assert + release ignore | same contract as the flat form's accepted surface |

## Testing

Kernel UT lane (the host chain is kernel-target-only through krcu;
standing ruling): 11 pins — the flat form's seven ported (dense,
lowest-reuse, window discipline, mixed traffic, constructors, domain
bounds, form-crossing reuse) plus the three-form state machine (value
fast path, upgrade, erase-then-reuse) and the root-cause pin (a far
request builds ONE chunk; the gap stays unbuilt holes, later low
requests find them). Mounted from `kxarray-kernel-tests` (kida has no
kernel consumer to link its own crate into the test image).

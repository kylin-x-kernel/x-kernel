# kida — Security

## Trust boundaries

- **Callers own the free decision.** `free(id)` while any bearer of
  `id` is still reachable is an ABA: a new allocation hands a live
  number to a second owner. The pool cannot detect the last external
  reference (no weak proof exists at this layer) — callers free only
  when the bearer is provably dead, mirroring Linux's device-release
  (not unregister) timing.
- **`&mut self` is the synchronization promise.** A caller
  implementing sharing via unsafe interior mutability voids every
  ordering argument here: chunk upgrades, bit updates and the mark
  bookkeeping are written under that exclusivity.

## Abuse resistance

- **Far-range self-DoS is structurally refused.** Requests at or above
  the domain answer `None` before touching the tree; a far request
  inside the domain builds ONE chunk (128 bytes of bitmap, not a
  domain-sized word array). The root-cause pin asserts exactly this.
- **Double-free and out-of-domain free** are contract bugs: debug
  builds assert, release builds ignore without corrupting counters.

## Memory-order notes

- Chunk entries are `Arc<IdaBitmap>` owned by the tree; erasure
  retires through kxarray's RCU path, so words stay coherent for any
  reader shape the tree supports (atomics, Acquire/Release pairs on
  every word touch).
- The full 63-bit value window means no legitimate bitmap word can
  alias the reservation sentinel (internal encoding, bits 0..1 =
  `10`): `remove_value`/`load_value` cannot see or evict a reserved
  slot, and owner reads skip all tagged entries.

## Failure modes

- Allocation returns `None` on: invalid window, out-of-domain window,
  domain exhaustion, and allocator failure during chunk growth
  (KERNEL flags; NOWAIT-style contexts would be a surface change,
  ruled unnecessary for `&mut` pools).
- Erasure of a completely empty bitmap chunk is best-effort under RCU
  admission: a failed `remove` leaves an EMPTY bitmap chunk in the
  tree — correct behavior, one chunk of memory returned late.

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Recycling small-id allocator — the x-kernel counterpart of Linux IDA
//! (`ida_alloc_range()` / `ida_free()` in lib/idr.c), riding `kxarray`
//! exactly the way Linux rides xarray.
//!
//! # Structure (piecewise against Linux, lib/idr.c + include/linux/idr.h)
//!
//! - the pool is one xarray (`ida->xa`), indexed by CHUNK number;
//! - each chunk covers `IDA_BITMAP_BITS = 1024` ids (`IDA_CHUNK_SIZE =
//!   128` bytes of bitmap);
//! - a chunk whose high ids are untouched is stored as a PLAIN-VALUE
//!   leaf: the 63-bit word (`BITS_PER_XA_VALUE` / kxarray's
//!   `VALUE_BITS`) — the allocation fast path, one slot, no side
//!   allocation (Linux: `xa_mk_value` in `ida_alloc_range`);
//! - crossing bit 63 upgrades the leaf to an `IdaBitmap` entry (Linux
//!   `struct ida_bitmap`, kmalloc'd; here an `Arc<IdaBitmap>` owned by
//!   the tree);
//! - freeing to a completely empty chunk erases it (Linux `xas_store(
//!   NULL)` after `kfree`), returning the memory through RCU retirement.
//!
//! # Which ids find reuse: the mark invariant
//!
//! Linux prunes the search with `XA_FREE_MARK`, maintained partly by
//! `xas_store` plumbing and partly by ida code. Here the pruning splits
//! into the two mark channels kxarray provides, each with an explicit
//! invariant:
//!
//! - **free bits** (kxarray's own, structural): a chunk slot is free
//!   iff NO entry occupies it — never-built ground or a hole erased
//!   after running empty. `find_empty` walks it; nothing in this crate
//!   maintains it.
//! - **user mark** (this crate's bookkeeping): an OCCUPIED chunk is
//!   marked iff its entry (value word or bitmap) still has a free bit.
//!   `alloc` clears it when the entry fills; `free` sets it when a bit
//!   returns (before the erase when the chunk empties — the mark
//!   survives the entry, and the now-empty slot is also free-bit-true,
//!   so either walk finds it).
//!
//! `alloc_range` therefore scans the MINIMUM of `find_empty` and
//! `find_marked` instead of walking chunks, and every yieldable chunk
//! is reachable through one of the two. The invariants are pinned by
//! the contract suite, including the erased-hole reuse pin.
//!
//! # Domain, and why the bound is policy not safety
//!
//! `dev_t` (measured, include/linux/kdev_t.h): `MINORBITS = 20` — the
//! minor spans the LOW 2^20 ids, the major the HIGH 12 bits.
//! [`DEFAULT_DOMAIN`] (2^16) covers the major pool and ordinary
//! per-driver minor windows; it is NOT a "covers dev_t" claim — the
//! full minor space is a different window (`with_domain` up to it),
//! and global object numbers are another domain again. The window
//! clamps every request; allocation NEVER builds chunks beyond it, so
//! `alloc_range(0xFFFFFFF0, u32::MAX)` answers `None` without touching
//! the tree (the same immunity Linux's sparse form has by structure,
//! here as a checked bound; the self-DoS argument from the flat form
//! carries over verbatim).
//!
//! # Threading and execution context
//!
//! The type carries no lock: `&mut self` everywhere IS the
//! synchronization contract (the flat form's decision, kept) — the
//! borrow itself supplies the writer exclusion kxarray's write entries
//! require. Bitmap words are atomics so a future shared-reader story
//! needs no layout change; today no code reads without `&mut` (P4's
//! unregister path will own the pool too).
//!
//! Exclusion is NOT context: [`Ida::alloc`], [`Ida::alloc_range`] and
//! [`Ida::free`] can allocate (chunk nodes, bitmaps, retirement
//! records) and therefore carry kxarray's KERNEL-flag caller contract
//! as their own documented precondition — call only from sleepable,
//! reclaim-safe task context with local IRQ/per-CPU primitives
//! initialized, outside RCU read scopes and scheduler/RCU/reclaim
//! bookkeeping locks (never from IRQ/NMI/softirq). The read-only
//! queries ([`Ida::is_used`], [`Ida::lowest_free`], [`Ida::chunk_form`])
//! allocate nothing; they take the array's internal writer lock only for
//! the duration of a bitmap-owner lookup, which is safe from any context
//! that may hold that lock's rules (ordinary task context; NOT while a
//! caller-provided outer kxarray guard of the same array is held).
//!
//! Linux reserves-then-allocates (`XA_ZERO_ENTRY` + `__xa_alloc`) to
//! race other allocation streams; with `&mut self` there is no second
//! stream, so the two-step collapses (kxarray keeps the primitives
//! exposed for whoever needs the raced form).
//!
//! # The one dangerous operation
//!
//! `free(id)` for an id still in use. That is an ABA: a new owner
//! takes a live number. This pool cannot detect the last external
//! reference — callers must free only when the id's bearer is provably
//! dead (Linux returns ids from the device-release path, never from
//! unregister, for exactly this reason). Double-free of a known-free
//! id is a contract bug: debug builds assert, release builds ignore.
//!
//! # Usage
//!
//! ```no_run
//! use kida::Ida;
//! let mut pool = Ida::new();
//! assert_eq!(pool.alloc(), Some(0));
//! assert_eq!(pool.alloc(), Some(1));
//! pool.free(0);
//! assert_eq!(pool.alloc(), Some(0), "reuse beats growth");
//! ```

#![no_std]
#![deny(missing_docs)]

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use kalloc_types::AllocFlags;
use kxarray::XArray;

/// Bytes per chunk: `IDA_CHUNK_SIZE` (include/linux/idr.h, measured).
const CHUNK_BYTES: usize = 128;
/// 64-bit words per chunk (`IDA_BITMAP_LONGS`).
const CHUNK_WORDS: usize = CHUNK_BYTES / 8;
/// Ids per chunk: `IDA_BITMAP_BITS` = 1024.
const CHUNK_BITS: u32 = (CHUNK_BYTES * 8) as u32;
/// Bits a plain-value leaf can hold (`BITS_PER_XA_VALUE`): kxarray
/// stores values in `usize::BITS - 1` bits and refuses the rest.
const SMALL_BITS: u32 = 63;
/// Mask of the small-form bits.
const SMALL_MASK: u64 = (1u64 << SMALL_BITS) - 1;

/// One 1024-bit chunk — the counterpart of Linux `struct ida_bitmap`.
/// Words are atomics for a single-writer/multi-reader truth (see the
/// threading note: today the `&mut` borrow is the writer proof).
pub struct IdaBitmap {
    words: [AtomicU64; CHUNK_WORDS],
}

impl IdaBitmap {
    fn new() -> Self {
        Self {
            words: [const { AtomicU64::new(0) }; CHUNK_WORDS],
        }
    }

    /// Upgrade form: bits below [`SMALL_BITS`] arrive from a value leaf
    /// (Linux: `bitmap->bitmap[0] = tmp` in `ida_alloc_range`).
    fn from_small(word: u64) -> Self {
        let bitmap = Self::new();
        bitmap.words[0].store(word, Ordering::Relaxed);
        bitmap
    }

    fn test(&self, bit: u32) -> bool {
        let (word, offset) = ((bit / 64) as usize, bit % 64);
        self.words[word].load(Ordering::Relaxed) >> offset & 1 != 0
    }

    fn set(&self, bit: u32) {
        let (word, offset) = ((bit / 64) as usize, bit % 64);
        self.words[word].fetch_or(1 << offset, Ordering::AcqRel);
    }

    fn clear(&self, bit: u32) {
        let (word, offset) = ((bit / 64) as usize, bit % 64);
        self.words[word].fetch_and(!(1 << offset), Ordering::AcqRel);
    }

    /// First zero bit at or after `from`, or `None` when the tail is
    /// full (`find_next_zero_bit` over `IDA_BITMAP_BITS`).
    fn find_zero(&self, from: u32) -> Option<u32> {
        let mut bit = from;
        while bit < CHUNK_BITS {
            let word = (bit / 64) as usize;
            let offset = bit % 64;
            let value = self.words[word].load(Ordering::Acquire);
            // Ignore bits below `offset` when starting mid-word.
            let mask = u64::MAX << offset;
            if !value & mask != 0 {
                return Some(word as u32 * 64 + (!value & mask).trailing_zeros());
            }
            bit = (word as u32 + 1) * 64;
        }
        None
    }

    fn is_full(&self) -> bool {
        self.words
            .iter()
            .all(|w| w.load(Ordering::Acquire) == u64::MAX)
    }

    fn is_empty(&self) -> bool {
        self.words.iter().all(|w| w.load(Ordering::Acquire) == 0)
    }
}

/// One candidate-chunk attempt's outcome.
enum Take {
    /// An id was taken (already counted by the caller).
    Got(u32),
    /// Nothing for the WINDOW in this chunk; try the next one.
    Miss,
    /// The window is exhausted or allocation failed; give up.
    Fail,
}

/// Default id domain: 2^16, covering the major pool (`2^12` majors) and
/// ordinary per-driver minor windows. Does NOT cover the full 2^20
/// minor space (that window is an explicit `with_domain` request) and
/// is not a "covers dev_t" claim (see module docs for the bit layout).
pub const DEFAULT_DOMAIN: u32 = 65_536;

/// A recycling id pool over `0..domain`, stored as Linux-shaped
/// bitmap chunks on a `kxarray` (module docs carry the piecewise
/// counterpart table and the mark invariant).
pub struct Ida {
    /// CHUNK NUMBER -> value leaf (bits below 63) | `IdaBitmap` | hole.
    items: XArray<Arc<IdaBitmap>>,
    /// Exclusive upper bound of the allocatable domain.
    domain: u32,
    /// Allocated-id counter (`ida` has no equivalent count; kept for
    /// the flat form's accepted `in_use()` surface).
    in_use: usize,
}

impl Default for Ida {
    fn default() -> Self {
        Self::new()
    }
}

impl Ida {
    /// An empty pool over the default domain ([`DEFAULT_DOMAIN`]).
    pub const fn new() -> Self {
        Self::with_domain(DEFAULT_DOMAIN)
    }

    /// An empty pool over exactly `[0, domain)`. Allocation never
    /// builds state at or above the domain: a wholly-out-of-domain
    /// request answers `None` without touching the tree.
    pub const fn with_domain(domain: u32) -> Self {
        Self {
            items: XArray::new(),
            domain,
            in_use: 0,
        }
    }

    /// Allocate the lowest free id (`ida_alloc()`).
    ///
    /// Context: sleepable, reclaim-safe task context (module docs) —
    /// chunk growth may sleep.
    pub fn alloc(&mut self) -> Option<u32> {
        self.alloc_range(0, u32::MAX)
    }

    /// Allocate the lowest free id within `[min, max]`
    /// (`ida_alloc_range()`). `None` when the window is invalid,
    /// wholly outside the domain, or fully occupied. Growth (a never-built
    /// chunk) happens only where the scan reaches it; a request whose
    /// answer cannot exist inside the domain allocates nothing.
    ///
    /// Context: sleepable, reclaim-safe task context (module docs) —
    /// chunk growth may sleep.
    pub fn alloc_range(&mut self, min: u32, max: u32) -> Option<u32> {
        if min > max || self.domain == 0 {
            return None;
        }
        let hi = max.min(self.domain - 1);
        if min > hi {
            return None;
        }
        let hi_chunk = hi / CHUNK_BITS;
        let mut from = min;
        loop {
            let chunk_of_from = from / CHUNK_BITS;
            // Two candidate families (module docs): an entry with free
            // bits (user mark) or an empty slot (structural free bits).
            let (marked, empty) = krcu::with_read(|scope| {
                (
                    self.items
                        .find_marked(scope, chunk_of_from as usize, hi_chunk as usize),
                    self.items
                        .find_empty(scope, chunk_of_from as usize, hi_chunk as usize),
                )
            });
            let chunk = match (marked.map(|c| c as u32), empty.map(|c| c as u32)) {
                (Some(m), Some(e)) => m.min(e),
                (Some(m), None) => m,
                (None, Some(e)) => e,
                (None, None) => return None,
            };
            let bit_start = if chunk == chunk_of_from {
                from % CHUNK_BITS
            } else {
                0
            };
            let outcome = if let Some(word) =
                krcu::with_read(|scope| self.items.load_value(scope, chunk as usize))
            {
                self.take_from_value(chunk, word as u64, bit_start, hi)
            } else if let Some(bitmap) = self.items.get_owned_locked(chunk as usize) {
                self.take_from_bitmap(chunk, &bitmap, bit_start, hi)
            } else {
                self.take_from_hole(chunk, bit_start, hi)
            };
            match outcome {
                Take::Got(id) => {
                    self.in_use += 1;
                    return Some(id);
                }
                // Window miss on this chunk: the next one is the candidate.
                Take::Miss => from = (chunk + 1) * CHUNK_BITS,
                Take::Fail => return None,
            }
        }
    }

    /// Take a bit from a value-form chunk, upgrading to a bitmap when the
    /// window starts at/above the small span (Linux copies the word into
    /// `bitmap[0]` first).
    fn take_from_value(&mut self, chunk: u32, word: u64, bit_start: u32, hi: u32) -> Take {
        let base = chunk * CHUNK_BITS;
        if bit_start < SMALL_BITS {
            let free = !word & SMALL_MASK & (u64::MAX << bit_start);
            if free != 0 {
                let bit = free.trailing_zeros();
                if base + bit > hi {
                    return Take::Fail;
                }
                // SAFETY: the `&mut` borrow is the writer exclusion; the
                // slot holds a value (just read).
                let replaced = unsafe {
                    self.items
                        .replace_value(chunk as usize, (word | 1 << bit) as usize)
                };
                debug_assert!(replaced.is_some(), "value leaf vanished under &mut self");
                return Take::Got(base + bit);
            }
        }
        let bitmap = Arc::new(IdaBitmap::from_small(word));
        let Some(bit) = bitmap.find_zero(bit_start.max(SMALL_BITS)) else {
            // No free bit in the WINDOW tail: the mark stays (free bits may
            // live below the window); only a proven-full entry may clear.
            return Take::Miss;
        };
        if base + bit > hi {
            return Take::Fail;
        }
        bitmap.set(bit);
        let full = bitmap.is_full();
        // SAFETY: `set`'s KERNEL contract has two halves. Writer exclusion
        // for the swap: supplied by this pool's `&mut self` borrow. Task
        // context (sleepable, reclaim-safe, initialized IRQ/per-CPU,
        // outside RCU scopes and bookkeeping locks): supplied by the CALLER
        // through the documented execution-context precondition on the
        // public alloc/alloc_range/free entries (module docs, "Threading
        // and execution context") — `&mut self` alone does not establish
        // it. Payload side: `IdaBitmap` is plain atomic words with a
        // trivial drop (nonblocking, non-unwinding release chain), and the
        // displaced value leaf retires nothing (kxarray's set-swap branch).
        // Allocation inside the replacement can fail; the offered bitmap
        // returns with the error.
        if unsafe { self.items.set(chunk as usize, bitmap) }.is_err() {
            return Take::Fail;
        }
        if full {
            // SAFETY: writer exclusion as above.
            unsafe { self.items.clear_mark(chunk as usize) };
        }
        Take::Got(base + bit)
    }

    /// Take a bit from a bitmap-form chunk.
    fn take_from_bitmap(
        &mut self,
        chunk: u32,
        bitmap: &IdaBitmap,
        bit_start: u32,
        hi: u32,
    ) -> Take {
        let base = chunk * CHUNK_BITS;
        let Some(bit) = bitmap.find_zero(bit_start) else {
            // Window-miss, not necessarily full: keep the mark and advance;
            // clear only on proven fullness.
            if bitmap.find_zero(0).is_none() {
                // SAFETY: writer exclusion (`&mut self`).
                unsafe { self.items.clear_mark(chunk as usize) };
            }
            return Take::Miss;
        };
        if base + bit > hi {
            return Take::Fail;
        }
        bitmap.set(bit);
        if bitmap.is_full() {
            // SAFETY: writer exclusion.
            unsafe { self.items.clear_mark(chunk as usize) };
        }
        Take::Got(base + bit)
    }

    /// Take from an entry-less chunk (erased hole or never-built ground):
    /// every bit is free, so `bit_start` itself is the answer.
    fn take_from_hole(&mut self, chunk: u32, bit_start: u32, hi: u32) -> Take {
        let base = chunk * CHUNK_BITS;
        if base + bit_start > hi {
            return Take::Fail;
        }
        if bit_start < SMALL_BITS {
            // SAFETY: `store_value`'s KERNEL contract: writer exclusion
            // from this pool's `&mut self` borrow; sleepable reclaim-safe
            // task context from the CALLER via the documented precondition
            // on the public allocating entries (module docs, "Threading and
            // execution context"). The slot was proven empty by this same
            // iteration's candidate read, and the payload is a plain 63-bit
            // word (no owner, no release chain).
            let stored = unsafe {
                self.items.store_value(
                    chunk as usize,
                    (1u64 << bit_start) as usize,
                    AllocFlags::KERNEL,
                )
            };
            if stored.is_err() {
                return Take::Fail; // node growth could not allocate
            }
        } else {
            let bitmap = Arc::new(IdaBitmap::new());
            bitmap.set(bit_start);
            // SAFETY: `insert`'s KERNEL contract: writer exclusion from
            // `&mut self`; sleepable reclaim-safe task context with
            // initialized primitives, outside RCU scopes, from the CALLER
            // via the documented precondition on the public allocating
            // entries (module docs). `Arc<IdaBitmap>` has the nonblocking,
            // non-unwinding release chain insert requires (atomic words,
            // trivial drop); the slot was proven empty by this iteration's
            // candidate read.
            let stored = unsafe { self.items.insert(chunk as usize, Arc::clone(&bitmap)) };
            if stored.is_err() {
                return Take::Fail;
            }
        }
        // The chunk still yields ids (one of 1024 taken): carry the user
        // mark (set_mark needs the now-occupied slot).
        // SAFETY: writer exclusion.
        unsafe { self.items.set_mark(chunk as usize) };
        Take::Got(base + bit_start)
    }

    /// Return an id to the pool (see module docs: only after its
    /// bearer is provably dead). Ignored in release builds when the id
    /// was not in use; asserted in debug builds.
    ///
    /// Context: task context per the module docs — erasing an emptied
    /// bitmap chunk retires it through RCU.
    pub fn free(&mut self, id: u32) {
        if id >= self.domain {
            debug_assert!(false, "kida: free of out-of-domain id {id}");
            return;
        }
        let chunk = (id / CHUNK_BITS) as usize;
        let bit = id % CHUNK_BITS;
        if let Some(word) = krcu::with_read(|scope| self.items.load_value(scope, chunk)) {
            let word = word as u64;
            let used = bit < SMALL_BITS && word >> bit & 1 != 0;
            debug_assert!(used, "kida: free of an unused id {id}");
            if !used {
                return;
            }
            let left = word & !(1 << bit);
            // Mark first (set_mark needs the occupied slot), then
            // shrink or erase: the surviving mark makes the hole
            // findable by the marked walk as well as the free walk.
            // SAFETY: writer exclusion.
            unsafe { self.items.set_mark(chunk) };
            if left == 0 {
                // SAFETY: `&mut self` writer exclusion.
                unsafe { self.items.remove_value(chunk) };
            } else {
                // SAFETY: writer exclusion; the slot holds a value.
                unsafe { self.items.replace_value(chunk, left as usize) };
            }
            self.in_use -= 1;
            return;
        }
        if let Some(bitmap) = self.items.get_owned_locked(chunk) {
            let used = bitmap.test(bit);
            debug_assert!(used, "kida: free of an unused id {id}");
            if !used {
                return;
            }
            bitmap.clear(bit);
            // SAFETY: writer exclusion.
            unsafe { self.items.set_mark(chunk) };
            if bitmap.is_empty() {
                // Whole chunk empty: erase and return the memory
                // (Linux `kfree` + `xas_store(NULL)`; here the Arc
                // retires through RCU). Erase is best effort: if RCU
                // admission fails the EMPTY chunk simply stays in the
                // tree — still marked, still correct (its zero bits
                // are found by the normal scan), one entry of memory
                // not yet returned.
                // SAFETY: writer context from `&mut self`.
                let _ = unsafe { self.items.remove(chunk) };
            }
            self.in_use -= 1;
            return;
        }
        debug_assert!(false, "kida: free of an unused (hole) id {id}");
    }

    /// Whether `id` is currently allocated. Diagnostics and tests.
    pub fn is_used(&self, id: u32) -> bool {
        if id >= self.domain {
            return false;
        }
        let chunk = (id / CHUNK_BITS) as usize;
        let bit = id % CHUNK_BITS;
        if let Some(word) = krcu::with_read(|scope| self.items.load_value(scope, chunk)) {
            return bit < SMALL_BITS && (word as u64) >> bit & 1 != 0;
        }
        self.items
            .get_owned_locked(chunk)
            .is_some_and(|bitmap| bitmap.test(bit))
    }

    /// Count of currently allocated ids.
    pub fn in_use(&self) -> usize {
        self.in_use
    }

    /// Lowest free id within the domain — what `alloc` hands out next
    /// while the domain is not exhausted (diagnostics and tests).
    pub fn lowest_free(&self) -> u32 {
        if self.domain == 0 {
            // Empty domain: no free id exists; `domain` itself is the
            // documented "nothing below is free" sentinel value.
            return 0;
        }
        let hi_chunk = (self.domain - 1) / CHUNK_BITS;
        let (marked, empty) = krcu::with_read(|scope| {
            (
                self.items.find_marked(scope, 0, hi_chunk as usize),
                self.items.find_empty(scope, 0, hi_chunk as usize),
            )
        });
        let mut best = self.domain;
        if let Some(chunk) = empty.map(|c| c as u32) {
            best = best.min(chunk * CHUNK_BITS);
        }
        if let Some(chunk) = marked.map(|c| c as u32) {
            if let Some(word) =
                krcu::with_read(|scope| self.items.load_value(scope, chunk as usize))
            {
                let free = !(word as u64) & SMALL_MASK;
                if free != 0 {
                    best = best.min(chunk * CHUNK_BITS + free.trailing_zeros());
                }
                // A marked value leaf always has bits 63.. free too.
                best = best.min(chunk * CHUNK_BITS + SMALL_BITS);
            } else if let Some(bitmap) = self.items.get_owned_locked(chunk as usize) {
                if let Some(bit) = bitmap.find_zero(0) {
                    best = best.min(chunk * CHUNK_BITS + bit);
                }
            } else {
                // A marked hole: all free from its base.
                best = best.min(chunk * CHUNK_BITS);
            }
        }
        best
    }

    /// Which storage form the chunk of `id` currently has. Diagnostics
    /// and contract pins (the three-form state machine must be
    /// observable, not inferred from allocation order).
    pub fn chunk_form(&self, id: u32) -> ChunkForm {
        let chunk = (id / CHUNK_BITS) as usize;
        if krcu::with_read(|scope| self.items.load_value(scope, chunk)).is_some() {
            return ChunkForm::Small;
        }
        if self.items.get_owned_locked(chunk).is_some() {
            return ChunkForm::Bitmap;
        }
        ChunkForm::Hole
    }
}

/// Storage form of one chunk (see [`Ida::chunk_form`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkForm {
    /// Plain-value leaf (the 63-bit fast-path word).
    Small,
    /// Full 1024-bit `IdaBitmap` entry.
    Bitmap,
    /// No entry: never built, or erased after running empty.
    Hole,
}

// Test lane note: kida has no kernel consumer yet, so ITS crate is
// not linked into the kernel test image (the kbus rule). The contract
// suite therefore mounts from `kxarray-kernel-tests` (util/kxarray/
// crates/kernel-tests), file living at util/kida/ut-tests/ — the same
// host-lane impossibility as kxarray (kernel-target krcu chain) and the
// same solution: the kernel UT lane carries the tests.

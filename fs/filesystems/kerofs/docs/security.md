# kerofs — Security and Reliability

## Trust boundaries

| Boundary | Direction | Trust |
|---|---|---|
| On-disk EROFS metadata (superblock, inodes, dirents, compression index, xattrs) | image → kernel | **Untrusted.** Every length, offset, count and index is validated before use. |
| GPT / LP `super` / zip structures | image → kernel | **Untrusted.** Signatures, entry sizes, extent indexes and CRC-32 are checked. |
| Compressed payloads (LZ4 / DEFLATE) | image → kernel | **Untrusted.** Decoders bound output and validate match offsets/lengths. |
| Block device I/O | kernel → device | Trusted transport; failures map to `ErofsError::Device` → `EIO`. |
| VFS callers (lookup/readdir/read) | kernel internal | Credentials/permission enforced by KVFS before reaching the adapter. |

## Attack surface

- `Erofs::open` / `inode` / `read_range` / `readdir` / `xattrs`: malformed image
  bytes (truncated structures, out-of-range offsets, bad counts).
- `compress::decompress_into` / `inflate::inflate`: hostile compressed streams
  (overlapping matches, bad offsets, truncated input, over-subscribed Huffman).
- `image::{gpt_partitions, super_partitions, zip_entries, zip_open}`: malformed
  partition tables / zip central directories, CRC mismatches.

## Unsafe inventory

**None.** The crate is written entirely in safe Rust. Device access uses
`fs_block::SeekableDisk`'s safe API; no raw pointers, FFI, or `MaybeUninit`.

## Memory-safety invariants

- All slice indexing in decoders is bounds-checked (`.get(..)` / `le16/32/64`
  return `ErofsResult`); no reachable `unwrap`/`expect`/`panic` in production code.
- LZ4/DEFLATE match copies validate `offset <= produced` and clamp length to the
  requested output before copying; overlapping copies repeat byte-by-byte.
- Extent maps are sorted and non-overlapping; `ExtentDevice::read_exact_at`
  rejects gaps and out-of-range requests.
- Allocation sizes derive from validated on-disk fields; `read_vec` bounds-checks
  against the device length before allocating.

## Thread-safety

`Erofs` is immutable + `Sync` (no interior mutability). `BlockErofsDevice`
serializes its movable cursor with a `ksync::Mutex`; the lock is never held
across unrelated blocking operations and is not acquired in IRQ context.

## Threat analysis

| Threat | Impact | Mitigation |
|---|---|---|
| Truncated / corrupt inode or dirent | OOB read, panic | Bounds-checked decode → `InvalidData`/`OutOfRange`. |
| Malicious compression index (bad pblk/offset) | OOB device read, wrong data | Extent start monotonicity + device bounds checks; pblk narrowed checked. |
| LZ4/DEFLATE bomb / bad match | OOM, OOB copy | Output clamped to requested extent length; offset validated; alloc via validated size. |
| Zip CRC mismatch / forged entry | Tampered payload accepted | CRC-32 verified over the full entry before returning the device. |
| LP extent index out of range | Wrong partition mapping | `extents.get(first..first+num)` checked; unknown target → `Unsupported`. |
| Over-subscribed Huffman code | Invalid decode | Canonical code construction rejects `c >> len != 0`. |

## Failure handling

All fallible paths return `Result` and propagate with `?`. Core errors map to
errno in `vfs::into_vfs_err`: `BadMagic`/`InvalidData`/`OutOfRange` → `EINVAL`-class
(`InvalidData`), `Unsupported` → `EOPNOTSUPP`, `Device` → `EIO`, `NoMemory` →
`ENOMEM`. Mutation attempts return `EROFS`. No partial publication on error.

## Known limitations / residual risk

- No page-cache integration yet: repeated reads re-decompress; a hostile image
  could cause repeated CPU work (bounded per read by extent size).
- `statfs` free counts are zero; not a security issue but informs userspace.
- Special-file `rdev` decoding assumes Linux `new_decode_dev`; a mismatch would
  surface as a wrong device node, not memory unsafety.
- Image helpers parse but do not mount; mounting policy (verity, AVB) is outside
  this crate and belongs to `fs_boot` / Android bring-up.

## Audit checklist

- [ ] Every decoder indexes via `.get`/checked `le*`; no production `unwrap`.
- [ ] LZ4/DEFLATE validate offset and clamp length before copy.
- [ ] Extent/zip/LP indexes bounds-checked; CRC verified.
- [ ] No `unsafe`; device I/O confined to sleepable task context.
- [ ] Mutation hooks return `EROFS`; superblock mounted read-only.
- [ ] Errors propagate via `?`; no panic on reachable failure.
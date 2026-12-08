# kerofs — Design

## Purpose and scope

`kerofs` provides a **read-only EROFS** filesystem for X-Kernel plus the
**Android image-chain parsing** helpers needed to reach EROFS partitions inside
Android `system.img` / `super` images and APEX archives. EROFS is the filesystem
of modern Android system partitions and APEX payloads.

Supported today:

- EROFS superblock parsing (compact and extended inodes).
- Flat-plain and flat-inline file reads.
- LZ4-compressed file reads with both **full** and **compact** compression
  indexes (Linux `fs/erofs/zmap.c` semantics).
- Directory parsing and lookup, symlink following.
- Extended-attribute decoding (inline, shared, long-prefix), including
  `security.selinux` labels.
- Image chain: GPT → `super` (LP metadata) → logical partitions; APEX zip
  (stored and deflated entries, CRC-32 verified).
- A KVFS adapter registering the `erofs` filesystem type.

Not implemented (documented limitations): write/mutation (returns `EROFS`),
fragments, inline/interlaced pclusters, compression algorithms other than LZ4,
16 KiB-page compact indexes with large lclusters, page-cache `read_folio`
integration (reads go through `FileOperations::read`), and `fs_boot` mounting
(see `WIRING.md`).

## Architecture

```text
src/
├── lib.rs        crate root, module wiring, `erofs` filesystem registration
├── error.rs      ErofsError / ErofsResult (coarse, Copy, no heap message)
├── dev.rs        ErofsDevice trait, Device alias, le16/le32/le64, MemDevice,
│                 ExtentDevice (extent-mapped / zero-fill windows)
├── super.rs      Erofs core: superblock, inode(), read_range(), readdir(),
│                 lookup(), xattrs(), compressed index + read path
├── inode.rs      ErofsInode decode (compact 32B / extended 64B), layout consts
├── dir.rs        dirent block parsing, EROFS_FT_* types
├── compress.rs   LZ4 block decompressor (bounds-checked)
├── inflate.rs    DEFLATE (RFC 1951) decoder for compressed APEX entries
├── image.rs      GPT / LP super / logical partitions / zip / CRC32 / APEX helper
└── vfs.rs        KVFS adapter: fill_super, super ops, ErofsNode inode/file/dir/
                  symlink ops, block-device ErofsDevice wrapper
```

Every image layer is an [`ErofsDevice`] (`Send + Sync`, read-only, random
access). The EROFS core never knows whether it sits on a raw block device, a
GPT window, an LP extent map, or a decompressed APEX payload. This mirrors the
reference design in zeroemu `src/image/mod.rs` (Apache-2.0).

## Execution context

- The core (`Erofs`) is immutable after `open` and holds a `Sync` device, so it
  needs **no lock** and is safe to share across tasks.
- `BlockErofsDevice` wraps `fs_block::SeekableDisk`, which owns a movable read
  cursor; reads are serialized by a `ksync::Mutex`. All device I/O runs in
  **sleepable task context** (mount, lookup, readdir, read). IRQ/softirq context
  must not reach these paths.
- Allocation uses `KBox::new_nowait` at mount (nascent superblock) and ordinary
  `alloc` for decode buffers; failures propagate as `ErofsError::NoMemory` /
  `VfsError::NoMemory`.

## State machines / critical flows

- **Mount**: `get_tree_bdev` → `fill_super` → wrap block device → `Erofs::open`
  (parse superblock at 1024) → `initialize_with_private` → root inode/dentry.
- **Lookup**: read directory data → `parse_dir` → match name → `inode(nid)` →
  build child `VfsInode` → `dentry.instantiate_or_alias`.
- **Readdir**: read directory data → `parse_dir` → emit `(name, nid, type, off)`
  through `DirContext::accept`; child inodes are instantiated lazily by lookup,
  so readdir does no per-entry inode I/O.
- **Compressed read**: decode index → extents → for each extent intersecting the
  request, read the pcluster, LZ4-decompress to the extent's logical length,
  copy the requested slice. Zero-padding right-aligns compressed data.

## Concurrency model

No filesystem-wide mutable state. The only lock is the per-mount block cursor.
Inode wrappers (`ErofsNode`) hold `Arc<ErofsFilesystem>` + a decoded `ErofsInode`
(by value); they perform I/O on demand through the shared core. There is no
resident inode cache owned by this crate — KVFS owns inode lifecycle.

## Design decisions

1. **Read-only by construction.** Every mutation hook returns
   `VfsError::ReadOnlyFilesystem`; the superblock is mounted `RDONLY`.
2. **Clean-room from UAPI + Apache-2.0 reference.** Format logic follows Linux
   `fs/erofs` behavior and zeroemu (Apache-2.0, commit 752b8ca9); no GPL code is
   copied.
3. **Bounds-checked decoders.** LZ4, DEFLATE, and all index/struct decoders
   validate lengths and offsets before access; corrupt images report
   `ErofsError::InvalidData`/`OutOfRange`, never panic.
4. **No unsafe.** The crate uses only safe Rust; device I/O goes through
   `SeekableDisk`'s safe API.
5. **Layered devices.** Image parsing produces `ErofsDevice`s, keeping the
   filesystem core decoupled from partition layout.

## Resource lifecycle

`ErofsFilesystem` is held by the superblock private slot (`KBox<Arc<…>>`).
Inode wrappers are `Arc`-owned by KVFS; dropping them releases no device
resources (the core is shared). `put_super`/`evict_inode` use KVFS defaults
(truncate the address space); there is no journal or dirty state to flush.

## Known limitations

- Reads bypass the page cache (`FileOperations::read`); mmap of EROFS files is
  not yet wired through `AddressSpaceOperations::read_folio`.
- Special-file `rdev` is decoded with the Linux `new_decode_dev` layout; verify
  against real images during bring-up.
- Compact index with `lclusterbits > 12` and 2-byte entries is rejected.
- `statfs` reports `blocks` from device length and zero free counts (read-only).
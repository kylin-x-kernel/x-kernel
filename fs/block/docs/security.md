# fs_block — Security and Reliability

## Trust boundaries

- `LoopBacking` is provided by a higher layer (e.g. kerofs image parsing). The
  adapter treats backing bytes as untrusted image data: it never interprets
  them, only copies them into bio buffers. Bounds are enforced by the adapter
  (reads past `len` zero-fill) and by the backing's own `read_at` contract.
- `SeekableDisk` trusts the `BlockDevice` it wraps; block-core geometry and
  capacity are validated at publication.

## Unsafe inventory

None. The adapter uses only safe Rust. `BioMemory` unsafe contracts are owned
by the block core, not by this crate.

## Memory-safety invariants

- `ExtentLoop` holds an `Arc<dyn LoopBacking>`; the backing outlives every bio.
- Bio vectors are filled before `end_io`; no reference escapes the completion.
- Capacity is `len.div_ceil(512)`; reads beyond the backing length zero-fill
  rather than exposing stale kernel memory.

## Thread-safety

`LoopBacking: Send + Sync`. `submit_bio` takes no locks and never sleeps; it is
safe in block completion context. `add_extent_loop` takes the block registry
lock (sleepable) and allocates; it must run in task context.

## Failure handling

- Empty backing → `InvalidInput` before publication.
- Backing read failure → `DriverError::Io` completion.
- Write → `DriverError::ReadOnly`; flush → success (read-only media).
- Name/minor conflict → `AlreadyExists`; no partial publication.

## Known limitations

- Minor numbers are not recycled (see design.md).
- No integrity verification of backing bytes; the filesystem (EROFS) validates
  its own on-disk structures.
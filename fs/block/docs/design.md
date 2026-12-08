# fs_block — Design

## Purpose

Filesystem-facing block-device helpers. The block core (`drivers/contracts/block`)
owns `Gendisk`/`BlockDevice` identity, publication and `dev_t` lookup; this crate
only holds adapters that do not belong to the block core.

## Components

- `SeekableDisk` — byte cursor over a `BlockDevice` (read/write buffering,
  flush, position). Used by filesystem implementations (e.g. kerofs) to read
  image bytes without dealing with block geometry.
- `loopdev` — read-only extent-mapped loop adapter (dm-linear equivalent).
  `LoopBacking` is a byte-granular read-only backing trait; `ExtentLoop`
  implements `BlockDeviceOperations` + `BioOperations` over it (512-byte
  sectors, zero-fill past the backing length, writes rejected, flush no-op).
  `add_extent_loop(name, backing)` publishes a `Gendisk` under major 259 with a
  dynamically allocated minor and returns the canonical `Arc<BlockDevice>`.
  devfs projects `/dev/<name>` through the block inventory subscriber, so
  `get_tree_bdev` can resolve it as a mount source.
- `gpt` — GPT partition scanning and Linux-style `by-name` partition identity.
  `parse_gpt` reads the GUID partition table of a whole disk; `scan_disk`
  publishes each partition as a `PartitionDevice` named
  `<disk><index>` (`vda1`, `vda2`, …) over the parent's byte window and registers
  its `PARTNAME` in a partition registry. The partition forwards read/write/flush
  to the parent disk with a per-logical-block bounce (any block size/alignment)
  and inherits the parent's read-only policy — read-only is a mount property, not
  a device property, so a writable parent yields a writable partition (Linux
  semantics). `init_scanner` subscribes to the block
  inventory and scans each real whole disk once (mapped devices under major 259
  are skipped, which also prevents recursion into the partitions it creates).
  Each partition emits a `SUBSYSTEM=block, DEVTYPE=partition, PARTNAME=<name>`
  uevent via `kdevice_uevent::publish_block_uevent`. devfs subscribes to the
  registry to project `/dev/block/<name>` nodes and
  `/dev/block/by-name/<PARTNAME>` symlinks; sysfs exposes the same `PARTNAME`
  through the block `uevent` attribute.

## GPT partition scanning and by-name identity

Android first-stage init resolves fstab entries through
`/dev/block/by-name/<PARTNAME>` (`super`, `metadata`, `vendor`, `boot`,
`vbmeta`, …). The block core only creates whole-disk views, so a partition is
published as a `PartitionDevice` over the parent disk's
`[first_lba*512, (last_lba+1)*512)` window rather than as a block-core partition
object. The partition device uses major 259; init resolves the `by-name` path
and opens the node, so the major number is transparent to it.

`PartitionDevice::submit_bio` reads a write bio's source **immutably**
(`BioVec::bytes`): a synchronous write bio carries a shared `Memory::Write`
borrow, which `bytes_mut` rejects with `InvalidInput`. The write path copies the
source into the parent's bounce buffer via `write_at`; the read path uses
`bytes_mut` and zero-fills past the partition window (`read_into`). Using
`bytes_mut` for writes would abort every writable-partition journal commit
(ext4 `Device(InvalidInput)` → journal abort → remount-ro).

The partition registry (`PARTITIONS`, keyed by device number) is the persistent
source of truth for `by-name`. devfs builds the symlinks from it, so the links
exist at coldboot before userspace `ueventd` starts; the netlink uevent and the
sysfs `uevent` attribute carry the same `PARTNAME` for a userspace replay.

Lock order: the registry lock is a leaf. `scan_disk` inserts under the registry
lock, releases it, then notifies subscribers; subscriber callbacks snapshot the
block inventory and registry before taking the devfs projection lock, so no
inventory lock is held under the projection lock. `init_scanner` collects the
disks to scan without holding `SCANNED` across scan I/O, so the re-entrant
inventory callback fired by `add_disk` cannot deadlock on `SCANNED`.

## Ownership boundary

`fs_block` does not own disk identity or the block registry; it calls
`block::Gendisk::alloc` / `block::add_disk`. It does not depend on any filesystem
crate (kerofs depends on it, not vice versa), so the loop adapter is generic over
`LoopBacking` rather than tied to `ErofsDevice`.

## Execution context

`add_extent_loop` runs in sleepable task context (allocation + registry lock).
`submit_bio` may run in the block completion context; it only reads through the
`LoopBacking` trait and never allocates or takes sleeping locks. Backing
implementations must be `Send + Sync` and safe in that context.

## PSI I/O stall sampling

`SeekableDisk::read` / `write` / `flush` are the filesystem-facing synchronous
submit→completion waits (raw block I/O outside the page cache). Each takes
`ktask::stall_guard(ktask::StallResource::Io)` for the duration of the transfer,
so PSI bills the whole wait once. The guard:

- is inert when no PSI sink is registered (`KFEAT_PSI=n`): one `Acquire` load;
- is RAII and `!Send`/`!Sync`, so an early `?` return cannot leak the mark;
- is idempotent under nesting (`flush` inside `read`/`write`, or a page-cache
  folio wait already holding an Io mark), so the population is not double-counted.

These methods require sleepable task context (they already do for the blocking
device call); the guard must not be taken from IRQ/softirq or with preemption
disabled. `loopdev::ExtentLoop::submit_bio` is a synchronous backing read with no
completion wait, so it takes no stall mark.

## Known limitations

- Read-only: writes return `ReadOnly`, flush is a no-op.
- Major 259 minors are allocated monotonically and never reused; long-running
  systems that create/destroy many extent loops would exhaust the minor space.
  `del_gendisk` removes the registry entry but does not recycle the minor.
- No remap/resize: the backing length is fixed at publication.
- GPT partition devices are read-only extent loops under major 259, not
  block-core partition views sharing the parent major. `by-name` resolution and
  open/read work transparently, but a caller that inspects `st_dev` to recover
  the parent disk will see the extent major instead of the parent major.
- The `by-name` index keys on `PARTNAME` alone; two disks with the same GPT
  partition name publish two devices but the symlink resolves to the last one
  registered. Android disks use distinct names, so bring-up is unaffected.

## Guest smoke test

After building the x86_64 kernel with the AOSP features and booting the emulator
system image (GPT: `vbmeta` + `super`) plus a `metadata` GPT disk
(`scripts/android/emulator-run.sh`):

```sh
# Kernel creates the links at coldboot; init no longer fails at
# "realpath failed: /dev/block/by-name/super".
ls -l /dev/block/by-name/        # super -> ../vda2, metadata -> ../vdd1, ...
realpath /dev/block/by-name/super   # /dev/block/vda2
# super partition content starts with the LP metadata geometry magic:
dd if=/dev/block/by-name/super bs=512 count=1 2>/dev/null | hexdump -C | head
```

The unit tests (`ut-tests/gpt.rs`) cover GPT parsing, partition publication, the
`by-name` registry index, partition-window reads and rescan idempotence.
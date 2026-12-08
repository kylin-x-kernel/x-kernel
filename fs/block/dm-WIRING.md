# Device-mapper (G4) — integration wiring

The dm core (`fs/block/src/dm/`) is compiled unconditionally in `fs_block`.
Remaining wiring belongs to devfs / kfeat / boot (parent-owned).

## What landed

- `dm::DmTable` / `dm::MappedDevice`: read-only mapped block device over a table
  of targets (`linear`, `zero`, `verity`), published via `dm::add_dm_device`
  (major 259, minor ≥ 4096) and indexed by name (`dm_lookup` / `dm_remove`).
- `dm::linear::{LinearTarget, ZeroTarget}`: dm-linear over a `LoopBacking` byte
  device; dm-zero.
- `dm::verity::VerityTarget`: dm-verity hash-tree verification (SHA-256, salted,
  multi-level). `VerityParams.verify=false` (bring-up `veritymode=disabled`)
  reads data without verifying but keeps the real structure.
- `dm::table::{parse_table, build_table}`: Linux dm table-string parser.
- `dm::vbmeta::parse_vbmeta`: AVB header + hashtree/hash descriptors.
- `dm::control::DmControl`: `/dev/mapper/control` `DeviceFileOps` implementing
  `DM_VERSION/DEV_CREATE/TABLE_LOAD/DEV_SUSPEND/DEV_REMOVE/DEV_STATUS/
  TABLE_STATUS/LIST_VERSIONS`. Resume publishes the loaded table.
- `dm::backing::{BlockBacking, resolve_device_ref}`: block→byte adapter; resolves
  `major:minor` and dm-name references.
- `fs/boot/android.rs`: `map_super_dm_linear`, `mount_super_dm(disk, fstype)`,
  `mount_gpt_partition(disk, part, target, fstype)`, `vbmeta_info`.

## devfs wiring — LANDED

1. `/dev/mapper/control`: `devfs/src/nodes/dm.rs` registers misc 10:236 with
   `DmControl::new(resolve, false)`. The resolver handles `/dev/block/mapper/<name>`
   (dm registry), `/dev/block/by-name/<part>` (GPT registry), `/dev/block/<name>`
   and `/dev/<name>` (block inventory), falling back to `resolve_device_ref`
   for `major:minor` / dm-name.
2. `/dev/mapper/<name>`: block nodes projected by `nodes/dm.rs` (live dm registry).
   `/dev/block/mapper/<name>`: projected by `nodes/block.rs` (`MapperDir`).
3. `/dev/block/by-name/<part>`: GPT by-name symlinks (`nodes/block.rs` + `gpt.rs`).

## boot wiring — LANDED (bring-up hook)

`fs_boot::android::android_first_stage_mount()` (called from
`mount_virtual_filesystems` when `androidboot.hardware` is on the cmdline):
wraps the `super` GPT partition as a byte `Device` (`BackingDevice` over
`BlockBacking`), calls `mount_super_dm(&disk, "ext4")` (map dm-linear + mount
`/system` etc. via `/dev/block/mapper/<name>`), then `mount_gpt_partition`
for `metadata`. `map_super_dm_linear` skips already-mapped names (idempotent).
Failures are warned, not fatal — init may still mount via `/dev/mapper/control`.

### Known bring-up gaps (runtime)

- The emulator `super` LP metadata hits `kerofs::image::android_logical_partitions`
  `Unsupported` (non-LINEAR/ZERO extent target type, image.rs:150); the boot
  pre-mount hook therefore fails with `OperationNotSupported` on the emulator
  image. init's own libdm path through `/dev/mapper/control` is the intended
  route; the kerofs LP target-type support is a follow-up.
- Forked-child MmSpace/task retention OOM (~6s) still blocks init progress
  (process-lifecycle domain, G11); dm wiring cannot be end-to-end verified until
  that lands.

## Bring-up posture / limitations

- `veritymode=disabled`: verity targets read data without verifying; root digest
  and salt are parsed and retained for a later switch to enforced verification.
- `/data` unencrypted (fscrypt is a later step); zram not created.
- `/metadata` mounted read-only here; writable `/metadata` for vold is later.
- `DM_TABLE_STATUS` reports a single linear-equivalent line (per-target status
  is a refinement); `DM_DEV_WAIT`/`DM_TABLE_DEPS`/rename not implemented.
- dm device minor range is monotonic (not reclaimed on remove).
## Linux dm naming / UUID / by-uuid — LANDED (G4c-after)

init's `FindDmDevice` matches the `devices/virtual/block/dm-<minor>` DEVPATH and
reads `/sys/block/dm-<minor>/dm/name`; ueventd rebuilds `/dev/block/mapper/<name>`
and `by-uuid/<uuid>` from `DM_NAME`/`DM_UUID` uevents after init overlays `/dev`.

- `add_dm_device_with_uuid(name, uuid, table)` names the block disk `dm-<minor>`
  (Linux convention) and keeps the Android name + UUID in `DmInfo`
  (`DM_DEVICES` keyed by name, `DM_UUIDS` keyed by UUID). `add_dm_device` is the
  empty-UUID wrapper used by the boot pre-mount hook.
- `DM_DEV_CREATE` captures the `dm_ioctl.uuid` field (offset 176, len 129);
  resume publishes with that UUID; `DM_DEV_STATUS` echoes it back.
- Public lookup: `dm_info`, `dm_info_by_number`, `dm_lookup_uuid`,
  `dm_uuid_entries` (uuid → disk_name, sorted).
- devfs: `/dev/block/dm-<minor>` (block inventory), `/dev/mapper/<name>`,
  `/dev/block/mapper/<name>`, and `/dev/block/mapper/by-uuid/<uuid>` →
  `../../dm-<minor>` symlink.
- sysfs: `/sys/devices/virtual/block/dm-<minor>/dm/{name,uuid}` attributes;
  the writable `uevent` republishes with `DM_NAME`/`DM_UUID` (and `render_uevent`
  carries them) so ueventd coldboot rebuilds the mapper/by-uuid links.
- `add`/`remove` uevents use `block_devpath` → `devices/virtual/block/dm-<minor>`
  (`FindDmDevice`), with `DM_NAME`/`DM_UUID` properties.

Tests: `ut-tests/dm/mod.rs` (dm-<minor> naming, uuid index, by-number lookup,
empty-uuid not indexed) and `ut-tests/dm/control.rs` (create_with_uuid → resume
publishes uuid, header uuid parsing).

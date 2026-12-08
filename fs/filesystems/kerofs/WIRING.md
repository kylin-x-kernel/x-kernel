# kerofs — WIRING (integrator edits)

This crate is **self-contained** and does not edit any other crate. The
following edits live outside `fs/filesystems/kerofs/` and must be made by the
integrator (they were intentionally left out of this change).

## 1. Workspace membership — root `Cargo.toml`

Add to `[workspace] members`:

```toml
    "fs/filesystems/kerofs",
```

Add to `[workspace.dependencies]` (near the other filesystem crates):

```toml
kerofs = { path = "fs/filesystems/kerofs" }
```

## 2. Kconfig — `fs/Kconfig`

Inside the `menu "File Systems"` (after the other `KFEAT_FS_*` entries), add:

```kconfig
source "fs/filesystems/kerofs/Kconfig"
```

This exposes `KFEAT_FS_EROFS` (depends on `KFEAT_FS`, default n).

## 3. Feature forwarding — `api/kfeat/Cargo.toml`

`xconfig` maps `KFEAT_FS_EROFS` → cargo feature `fs_erofs` (strip `KFEAT_`,
lowercase). Add the feature and optional dependency:

```toml
# under [features]
fs_erofs = ["dep:kerofs"]

# under [dependencies]
kerofs = { workspace = true, optional = true }
```

Add `"kerofs"` to `[package.metadata.cargo-shear] ignored` (it is selected
through a feature edge, not a direct code reference).

No `extern crate kerofs as _;` is required: the crate self-registers its
filesystem type through `#[macros::register_init]`, and the linker keeps the
initcall once the crate is linked via `dep:kerofs`.

## 4. Enable in a defconfig

```bash
cp platforms/kplat-aarch64/qemu_defconfig .config
# add: KFEAT_FS_EROFS=y
make defconfig
```

## 5. Mounting / fs_boot integration

The crate registers the `erofs` filesystem type, so a **raw EROFS block device**
mounts with the normal path:

```sh
mount -t erofs /dev/block/by-name/system /system
```

`get_tree_bdev` looks up the `block::BlockDevice` by `dev_t` and calls
`ErofsFilesystem::fill_super`. No `fs_boot` change is needed for that case.

### Android `super` / logical partitions — adapter landed

`kerofs::image` parses the chain and returns **byte devices** (`ErofsDevice`).
The read-only extent-loop adapter now bridges them to `block::BlockDevice`:

- `fs_block::loopdev::{LoopBacking, add_extent_loop}` — generic read-only
  dm-linear/loop equivalent (major 259, dynamic minor, 512-byte sectors,
  zero-fill past backing length, writes rejected). devfs projects `/dev/<name>`
  through the block inventory subscriber.
- `kerofs::block::{ErofsLoop, to_block_device}` — wraps a parsed `Device` as a
  `LoopBacking` and publishes it.
- `fs_boot::android` (feature `android-image`) —
  `logical_partition_block_devices`, `mount_logical_partitions` (mounts each at
  `/<partition>`), `mount_apex_payload` (mounts at `/apex/<name>`).

```rust
let disk: kerofs::Device = /* whole system.img wrapped */;
fs_boot::android::mount_logical_partitions(&disk)?;
```

**Integrator edits still required for the mount path:**

1. `api/kfeat`: add a feature edge so `fs_erofs` (or a dedicated
   `KFEAT_ANDROID_IMAGE`) enables `fs_boot/android-image`, e.g.
   `fs_erofs = ["dep:kerofs", "fs_boot/android-image"]`. `fs_boot` already has
   the `android-image = ["dep:kerofs", "dep:fs_block"]` feature.
2. Boot call site: after the initial namespace + devfs are up, select the
   `super` source block device, wrap it as a `kerofs::Device`
   (`ExtentDevice::slice` over a `SeekableDisk`-backed byte device), and call
   `mount_logical_partitions`. APEX mounting is driven by apexd/late-init.
3. Guest mount test: construct a super image, mount it, and verify EROFS
   lookup/read through the VFS (the unit tests cover the byte→block bridge, not
   the VFS mount path).

### APEX

`kerofs::image::apex_payload(apex_dev, "apex_payload.img")` resolves a flattened
or compressed APEX to its payload `Device`. `fs_boot::android::mount_apex_payload`
publishes it as `apex-<name>` and mounts it read-only at `/apex/<name>`.

## 6. Validation

```bash
make build
make clippy
make unittest UNITTEST_CRATE=kerofs   # core + image + compressor tests
```

The unit tests construct in-memory images (no real disk needed) and cover
superblock/inode/dir/flat/inline/LZ4 reads, GPT/LP/zip parsing, CRC-32, LZ4 and
DEFLATE. They do not exercise the VFS mount path; add a guest mount test once
the block-device adapter (section 5) exists.

## 7. Notes

- `KFEAT_FS_EROFS` is independent of `KFEAT_FS_EXT4`; Android images may need
  both (EROFS system + ext4 APEX payloads / userdata).
- The crate is read-only; do not expect `fs_boot` to mount it read-write.
- Keep `kerofs` out of `vendor/`: it is first-party code subject to CG rules and
  module-docs checks (unlike the zeroemu reference under `vendor/aosp-rs/`).
- LP `super` extents use the real 24-byte `LpMetadataExtent` layout
  (`num_sectors` u64 @0, `target_type` u32 @8, `target_data` u64 @12,
  `target_source` u32 @20; liblp `metadata_format.h`). For `TARGET_LINEAR`,
  `target_data` is the 512-byte sector on the physical `super` partition and
  `target_source` indexes the block-device table (validated). `TARGET_ZERO`
  reads as zeroes. The Android 12 emulator `super` (group
  `emulator_dynamic_partitions`, ext4 system/system_ext/product/vendor) parses
  via `super_partitions`/`android_logical_partitions`; regression tests in
  `ut-tests/image.rs` mirror its exact extent values. Unknown target types
  return `ErofsError::Unsupported` (mapped to `OperationNotSupported` by
  `fs_boot::android`); if first-stage mount reports that, verify the `super`
  block device window resolves to the real GPT `super` partition before
  suspecting the parser.
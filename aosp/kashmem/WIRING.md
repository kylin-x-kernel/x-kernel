# kashmem — WIRING (for the parent / integrator)

This crate is **not** yet a workspace member. The following edits are outside
this subagent's allowed paths (root `Cargo.toml`/`Kconfig`, `api/kfeat`,
`aosp/Kconfig`) and must be applied by the integrator.

## 1. root `Cargo.toml`

- `[workspace] members`: add `"aosp/kashmem"`.
- `[workspace.dependencies]`: add `kashmem = { path = "aosp/kashmem" }`.

## 2. root `Kconfig`

- Add `source "aosp/kashmem/Kconfig"` (or source it from `aosp/Kconfig`).

## 3. `aosp/Kconfig`

- Add `source "aosp/kashmem/Kconfig"` under the Android menu.

## 4. `api/kfeat/Cargo.toml`

- Feature: `aosp_ashmem = ["dep:kashmem", "devfs/aosp-ashmem"]`
  (Kconfig `KFEAT_AOSP_ASHMEM` maps to cargo feature `aosp_ashmem`).
- Dependency: `kashmem = { workspace = true, optional = true }`.
- `[package.metadata.cargo-shear] ignored`: add `"kashmem"`.

## 5. devfs (already done by this subagent)

- `fs/filesystems/devfs/Cargo.toml`: feature `aosp-ashmem = ["dep:kashmem"]`,
  optional dep `kashmem`.
- `fs/filesystems/devfs/src/nodes/ashmem.rs`: registers `/dev/ashmem`
  (misc 10:61) with `kashmem::AshmemDevice`.
- `nodes/mod.rs` / `root.rs`: `#[cfg(feature = "aosp-ashmem")]` wiring.

## 6. Enable for a build

```
KFEAT_AOSP_ASHMEM=y
```

## RESOLVED: device-backing mmap hook (second-wave integration)

`kvfs::MmapMapper` now has `map_backing_file(file: Arc<VfsFile>, max_prot_bits:
u32)` (default `Unsupported`). `filemap::FileMapper` implements it by building
the file runtime against the supplied backing file, swapping the VMA metadata
inode/path to that file, and intersecting current/max protection with the
Linux `PROT_*` mask. `AshmemDevice::mmap` calls `region.ensure_backing(...)`,
then `mapper.map_backing_file(region.backing(), region.prot_mask())`. The
syscall layer installs the VMA; ashmem no longer returns `Unsupported`.
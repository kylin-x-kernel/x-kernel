// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android image-chain mount wiring: GPT → super → logical partitions → EROFS,
//! and APEX zip → payload → EROFS.
//!
//! `kerofs::image` parses the chain into byte devices; `kerofs::block` publishes
//! each as a read-only extent-loop block device (major 259, projected by devfs).
//! This module mounts them through the registered `erofs` filesystem type into
//! the initial mount namespace. It is the `fs_boot` half of the adapter described
//! in `fs/filesystems/kerofs/WIRING.md` §5.
//!
//! These helpers run in sleepable boot/task context after the initial namespace
//! and devfs are up. They are not called automatically: the boot path (or a
//! late-init hook) selects the source `super` device and invokes them.

use alloc::{format, sync::Arc, vec, vec::Vec};

use block::BlockDevice;
use fs_block::{
    dm::{self, DmTable, linear::LinearTarget},
    loopdev::LoopBacking,
};
use kerofs::Device;
use kerrno::KError;
use kvfs::{MountFlags, SuperBlockFlags, VfsResult, get_filesystem_type};

use crate::BootVfs;

/// Android system partitions are mounted `nosuid,nodev,relatime`, read-only.
const ANDROID_MOUNT_FLAGS: MountFlags = MountFlags::NOSUID
    .union(MountFlags::NODEV)
    .union(MountFlags::RELATIME);

fn map_erofs(error: kerofs::ErofsError) -> KError {
    match error {
        kerofs::ErofsError::NoMemory => KError::NoMemory,
        kerofs::ErofsError::Unsupported => KError::OperationNotSupported,
        _ => KError::InvalidInput,
    }
}

fn erofs_type() -> VfsResult<&'static kvfs::FileSystemType> {
    get_filesystem_type("erofs").ok_or(KError::NoSuchDevice)
}

/// Publishes every logical partition of a `super` image as a read-only block
/// device, returning `(partition_name, block_device)` pairs.
///
/// The block devices are named `erofs-<partition>` and projected by devfs as
/// `/dev/erofs-<partition>`.
///
/// # Errors
///
/// Propagates image-parse failures and block-device publication conflicts.
pub fn logical_partition_block_devices(
    disk: &Device,
) -> VfsResult<Vec<(alloc::string::String, Arc<BlockDevice>)>> {
    let parts = kerofs::image::android_logical_partitions(disk).map_err(map_erofs)?;
    let mut out = Vec::new();
    for part in parts {
        let name = format!("erofs-{}", part.name);
        let device =
            kerofs::block::to_block_device(name, part.device).map_err(|_| KError::InvalidInput)?;
        out.push((part.name, device));
    }
    Ok(out)
}

/// Mounts every logical partition of a `super` image at `/<partition>`.
///
/// Creates the mountpoints, publishes the extent-loop block devices, and mounts
/// each read-only through the registered `erofs` type.
///
/// # Errors
///
/// Returns an error when the image cannot be parsed, a block device cannot be
/// published, the `erofs` type is not registered, or a mount fails.
pub fn mount_logical_partitions(disk: &Device) -> VfsResult<()> {
    let boot = BootVfs::initial();
    let erofs = erofs_type()?;
    for (name, _device) in logical_partition_block_devices(disk)? {
        let target = format!("/{name}");
        let source = format!("/dev/erofs-{name}");
        boot.ensure_directory_path(&target)?;
        boot.mount_at(
            &target,
            erofs,
            Some(&source),
            SuperBlockFlags::RDONLY,
            ANDROID_MOUNT_FLAGS,
        )?;
    }
    Ok(())
}

/// Mounts an APEX payload at `/apex/<name>`.
///
/// Resolves the payload (flattened `apex_payload.img` or compressed
/// `original_apex`), publishes it as `apex-<name>`, and mounts it read-only.
///
/// # Errors
///
/// Returns an error when the APEX cannot be resolved, the block device cannot
/// be published, the `erofs` type is not registered, or the mount fails.
pub fn mount_apex_payload(apex: &Device, name: &str) -> VfsResult<()> {
    let payload = kerofs::image::apex_payload(apex, "apex_payload.img").map_err(map_erofs)?;
    let devname = format!("apex-{name}");
    kerofs::block::to_block_device(devname.clone(), payload).map_err(|_| KError::InvalidInput)?;
    let boot = BootVfs::initial();
    let erofs = erofs_type()?;
    let target = format!("/apex/{name}");
    let source = format!("/dev/{devname}");
    boot.ensure_directory_path(&target)?;
    boot.mount_at(
        &target,
        erofs,
        Some(&source),
        SuperBlockFlags::RDONLY,
        ANDROID_MOUNT_FLAGS,
    )?;
    Ok(())
}

/// Maps every `super` logical partition as a device-mapper linear device.
///
/// Android first-stage init expects `system`, `vendor`, `product`, `system_ext`
/// as `/dev/block/mapper/<name>` (dm-linear over `super`), not as plain loop
/// devices. Each partition's parsed extent map is presented as a single linear
/// target over its byte window; the mapper node is named after the partition.
///
/// Returns `(partition_name, mapped_block_device)` pairs.
///
/// # Errors
///
/// Propagates image-parse and mapper-publication failures.
pub fn map_super_dm_linear(
    disk: &Device,
) -> VfsResult<Vec<(alloc::string::String, Arc<BlockDevice>)>> {
    let parts = kerofs::image::android_logical_partitions(disk).map_err(map_erofs)?;
    let mut out = Vec::new();
    for part in parts {
        if let Some(existing) = dm::dm_lookup(&part.name) {
            out.push((part.name, existing));
            continue;
        }
        let backing: Arc<dyn LoopBacking> = Arc::new(kerofs::block::ErofsLoop(part.device));
        let len = backing.len();
        let target = LinearTarget::new(backing, 0, len).map_err(|_| KError::InvalidInput)?;
        let table = DmTable::new(vec![(0, Arc::new(target))]).map_err(|_| KError::InvalidInput)?;
        let device =
            dm::add_dm_device(part.name.clone(), table).map_err(|_| KError::InvalidInput)?;
        out.push((part.name, device));
    }
    Ok(out)
}

/// Maps and mounts every `super` logical partition at `/<name>` using `fstype`.
///
/// `fstype` is `ext4` for the emulator image chain and `erofs` for Cuttlefish.
/// The mapper nodes are published by [`map_super_dm_linear`]; devfs projects
/// `/dev/block/mapper/<name>` (wiring layer) and `/dev/<name>` for the mount
/// source resolved here.
///
/// # Errors
///
/// Returns an error when the image cannot be parsed, a mapper cannot be
/// published, the filesystem type is not registered, or a mount fails.
pub fn mount_super_dm(disk: &Device, fstype: &str) -> VfsResult<()> {
    let boot = BootVfs::initial();
    let fs = get_filesystem_type(fstype).ok_or(KError::NoSuchDevice)?;
    for (name, _device) in map_super_dm_linear(disk)? {
        let target = format!("/{name}");
        let source = format!("/dev/block/mapper/{name}");
        boot.ensure_directory_path(&target)?;
        boot.mount_at(
            &target,
            fs,
            Some(&source),
            SuperBlockFlags::RDONLY,
            ANDROID_MOUNT_FLAGS,
        )?;
    }
    Ok(())
}

/// Publishes and mounts a named GPT partition (e.g. `metadata`) at `target`.
///
/// First-stage init requires the `metadata` partition to be discoverable before
/// it can mount `/data`. The partition is published as a read-only block device
/// named `part_name` and mounted with `fstype`. Bring-up mounts it read-only;
/// writable `/metadata` for vold is a later step.
///
/// # Errors
///
/// Returns an error when the GPT or partition is absent, publication fails, the
/// filesystem type is unregistered, or the mount fails.
pub fn mount_gpt_partition(
    disk: &Device,
    part_name: &str,
    target: &str,
    fstype: &str,
) -> VfsResult<()> {
    let parts = kerofs::image::gpt_partitions(disk).map_err(map_erofs)?;
    let part = parts
        .into_iter()
        .find(|p| p.name == part_name)
        .ok_or(KError::NoSuchDevice)?;
    kerofs::block::to_block_device(part_name.into(), part.device)
        .map_err(|_| KError::InvalidInput)?;
    let boot = BootVfs::initial();
    let fs = get_filesystem_type(fstype).ok_or(KError::NoSuchDevice)?;
    let source = format!("/dev/block/{part_name}");
    boot.ensure_directory_path(target)?;
    boot.mount_at(
        target,
        fs,
        Some(&source),
        SuperBlockFlags::RDONLY,
        ANDROID_MOUNT_FLAGS,
    )?;
    Ok(())
}

/// Parses an AVB `vbmeta` image into hashtree/hash descriptors.
///
/// Bring-up uses `veritymode=disabled`: the returned hashtree parameters are
/// mapped linearly (verification skipped) but retain the real structure for a
/// later switch to dm-verity.
///
/// # Errors
///
/// Propagates vbmeta parse failures.
pub fn vbmeta_info(vbmeta: &Device) -> VfsResult<fs_block::dm::vbmeta::VbmetaInfo> {
    let backing: Arc<dyn LoopBacking> = Arc::new(kerofs::block::ErofsLoop(vbmeta.clone()));
    fs_block::dm::vbmeta::parse_vbmeta(&backing).map_err(|_| KError::InvalidInput)
}

/// Read-only [`kerofs::ErofsDevice`] over a byte backing (block device bridge).
///
/// The GPT scanner publishes `super`/`metadata` as sector-granularity block
/// devices; the image-chain parsers want byte-granularity [`Device`]s. This
/// adapter bridges them through [`fs_block::dm::backing::BlockBacking`].
struct BackingDevice(Arc<dyn LoopBacking>);

impl kerofs::ErofsDevice for BackingDevice {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> kerofs::ErofsResult<()> {
        self.0
            .read_at(offset, buf)
            .map_err(|_| kerofs::ErofsError::Device)
    }
}

/// Wraps a published block device as a byte [`Device`].
fn block_to_device(device: Arc<BlockDevice>) -> Device {
    Arc::new(BackingDevice(Arc::new(
        fs_block::dm::backing::BlockBacking::new(device),
    )))
}

/// Android first-stage mount bring-up hook.
///
/// Runs after devfs is up (so `/dev/block/by-name/super` and the GPT scanner
/// have published the source partitions). Maps the `super` logical partitions
/// as dm-linear devices and mounts them read-only (`ext4` for the emulator
/// image chain), then mounts the `metadata` GPT partition. Bring-up posture:
/// `veritymode=disabled`, unencrypted `/data`.
///
/// Errors are reported but not fatal: first-stage init may still perform its
/// own mount path. The hook is idempotent — already-mapped names are skipped.
pub fn android_first_stage_mount() -> VfsResult<()> {
    let super_part = fs_block::gpt::partition_by_name("super").ok_or(KError::NoSuchDevice)?;
    let super_bdev =
        block::lookup_block_device(super_part.device_number).ok_or(KError::NoSuchDevice)?;
    let super_disk = block_to_device(super_bdev);
    mount_super_dm(&super_disk, "ext4")?;
    // metadata lives on its own GPT disk (vdd), not on super's disk (vda).
    let meta_part = fs_block::gpt::partition_by_name("metadata").ok_or(KError::NoSuchDevice)?;
    let boot = BootVfs::initial();
    let fs = get_filesystem_type("ext4").ok_or(KError::NoSuchDevice)?;
    let source = format!("/dev/block/{}", meta_part.devname);
    boot.ensure_directory_path("/metadata")?;
    boot.mount_at(
        "/metadata",
        fs,
        Some(&source),
        SuperBlockFlags::RDONLY,
        ANDROID_MOUNT_FLAGS,
    )?;
    Ok(())
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read-only block inventory and live Linux block statistics.

use ktime_types::NANOS_PER_MILLIS;

use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Attribute {
    Stat,
    Dev,
    Size,
    ReadOnly,
    Uevent,
    DmName,
    DmUuid,
    ReadAheadKb,
    LoopBackingFile,
}

pub(super) fn add_entries(
    tree: &mut BTreeMap<String, TreeEntry>,
    devices: &[Arc<block::BlockDevice>],
) {
    for device in devices {
        // Linux projects the real block device directory under
        // `/sys/devices/virtual/block/<name>` and exposes `/sys/block/<name>`
        // and `/sys/class/block/<name>` as symlinks to it. Android's
        // `UeventListener::RegenerateUevents` walks `/sys/devices` recursively;
        // projecting the real directory (with its writable `uevent`) there lets
        // init regenerate the partition uevent and discover `super`/`metadata`.
        let leaf = format!("devices/virtual/block/{}", device.disk().name());
        let number = device.device_number();
        for (name, attribute) in [
            ("stat", Attribute::Stat),
            ("dev", Attribute::Dev),
            ("size", Attribute::Size),
            ("ro", Attribute::ReadOnly),
            ("uevent", Attribute::Uevent),
            ("queue/read_ahead_kb", Attribute::ReadAheadKb),
        ] {
            add_entry(
                tree,
                format!("{leaf}/{name}"),
                TreeEntry::BlockAttribute(device.clone(), attribute),
            );
        }
        // Device-mapper disks expose `dm/name` and `dm/uuid`; init's
        // `FindDmDevice` and ueventd read `/sys/block/dm-<minor>/dm/name` to
        // correlate the `devices/virtual/block/dm-<minor>` uevent with the
        // Android name and build `/dev/block/mapper/<name>`.
        //
        // Identify dm disks by their `dm-<minor>` disk name (the Linux block
        // naming convention), NOT by `dm_info_by_number` at tree-build time.
        // `add_disk` fires this rebuild synchronously *before*
        // `add_dm_device_with_uuid` inserts the device into the dm registry, so
        // a registry probe here is always `None` for the device being added and
        // the `dm/name` file would never be projected. ueventd then reads
        // `dm/name` after the `add` uevent (which is published after the registry
        // insert) and gets ENOENT, so the mapper node is missing and libdm's
        // `WaitForDevice` times out. Projecting the attribute unconditionally for
        // dm disks makes the file exist deterministically; its content is read
        // live from the registry at read time (see `read_attribute`), by which
        // point the entry is present.
        if device.disk().name().starts_with("dm-") {
            for (name, attribute) in [
                ("dm/name", Attribute::DmName),
                ("dm/uuid", Attribute::DmUuid),
            ] {
                add_entry(
                    tree,
                    format!("{leaf}/{name}"),
                    TreeEntry::BlockAttribute(device.clone(), attribute),
                );
            }
        }
        // apexd rebuilds its database of active APEXes from /proc/mounts by
        // walking `dm-<minor>/slaves/<loop>` and `<loop>/loop/backing_file`
        // (`apexd_loop` / `BlockDevice::GetSlaves`). Without them every
        // mounted APEX is dropped and PackageManager never scans APEX apps.
        if device.disk().name().starts_with("dm-") {
            add_entry(
                tree,
                format!("{leaf}/slaves"),
                TreeEntry::BlockSlaves(device.clone()),
            );
        }
        if device.disk().name().starts_with("loop") {
            add_entry(
                tree,
                format!("{leaf}/loop/backing_file"),
                TreeEntry::BlockAttribute(device.clone(), Attribute::LoopBackingFile),
            );
        }
        for link in [
            format!("block/{}", device.disk().name()),
            format!("class/block/{}", device.disk().name()),
            format!("dev/block/{}:{}", number.major(), number.minor()),
        ] {
            add_entry(
                tree,
                link.clone(),
                TreeEntry::Symlink(relative_symlink(&link, &leaf)),
            );
        }
    }
}

pub(super) fn attribute_file(
    fs: Arc<SimpleFs>,
    device: Arc<block::BlockDevice>,
    attribute: Attribute,
) -> Arc<SimpleFile> {
    // The `uevent` attribute must be writable: Android's
    // `UeventListener::RegenerateUevents` walks /sys and writes "add" to each
    // block uevent, then matches the resulting netlink event's `PARTNAME` to
    // discover `super`/`metadata`/`vbmeta`. A read-only attribute makes init's
    // `InitDevices` partition wait time out. Writing republishes the partition
    // uevent through the same netlink pipeline as the GPT scanner.
    if attribute == Attribute::Uevent {
        let file = CommandFile::new(move |operation| -> VfsResult<Option<Vec<u8>>> {
            match operation {
                SimpleFileOperation::Read => read_attribute(&device, Attribute::Uevent).map(Some),
                SimpleFileOperation::Write { data, .. } => {
                    let action = parse_uevent_action(data)?;
                    let number = device.device_number();
                    // Device-mapper disks carry DM_NAME/DM_UUID so ueventd
                    // rebuilds /dev/block/mapper/<name> and by-uuid/<uuid>.
                    if let Some(info) = fs_block::dm::dm_info_by_number(number) {
                        let path =
                            kdevice_uevent::block_devpath(&info.disk_name(), &info.disk_name());
                        let mut properties = alloc::vec![
                            ("MAJOR".to_string(), number.major().to_string()),
                            ("MINOR".to_string(), number.minor().to_string()),
                            ("DEVNAME".to_string(), info.disk_name()),
                            ("DEVTYPE".to_string(), "disk".to_string()),
                            ("DM_NAME".to_string(), info.name.clone()),
                        ];
                        if !info.uuid.is_empty() {
                            properties.push(("DM_UUID".to_string(), info.uuid.clone()));
                        }
                        kdevice_uevent::publish_raw(action, &path, "block", &properties);
                        return Ok(None);
                    }
                    let partinfo = fs_block::gpt::partition_info(number);
                    let partname = partinfo.as_ref().map(|info| info.partname.clone());
                    // The vbd DEVPATH needs the owning whole-disk name so init's
                    // FindVbdDevicePrefix matches and ueventd rebuilds by-name.
                    let parent_disk = partinfo
                        .map(|info| info.disk_name)
                        .unwrap_or_else(|| device.disk().name().to_string());
                    kdevice_uevent::publish_block_uevent(
                        action,
                        device.name(),
                        number.major(),
                        number.minor(),
                        partname.as_deref(),
                        &parent_disk,
                    );
                    Ok(None)
                }
            }
        });
        return SimpleFile::new_regular_with_permission(fs, UEVENT_PERMISSION, file);
    }
    if attribute == Attribute::ReadAheadKb {
        // apexd writes read_ahead_kb when activating APEX loop devices.
        let file = CommandFile::new(move |operation| -> VfsResult<Option<Vec<u8>>> {
            match operation {
                SimpleFileOperation::Read => Ok(Some(b"128\n".to_vec())),
                SimpleFileOperation::Write { .. } => Ok(None),
            }
        });
        return SimpleFile::new_regular_with_permission(
            fs,
            kvfs::NodePermission::from_bits_truncate(0o644),
            file,
        );
    }
    SimpleFile::new_regular_with_permission(fs, READ_ONLY_PERMISSION, move || {
        read_attribute(&device, attribute)
    })
}

fn read_attribute(device: &Arc<block::BlockDevice>, attribute: Attribute) -> VfsResult<Vec<u8>> {
    let is_registered = block::lookup_block_device(device.device_number())
        .is_some_and(|current| Arc::ptr_eq(&current, device));
    if !is_registered {
        return Err(VfsError::NoSuchDevice);
    }
    Ok(match attribute {
        Attribute::Stat => render_stat(device.io_stats()),
        Attribute::Dev => {
            let number = device.device_number();
            append_line(&format!("{}:{}", number.major(), number.minor()))
        }
        Attribute::Size => append_line(&device.num_sectors().to_string()),
        Attribute::ReadOnly => append_line(if device.is_read_only() { "1" } else { "0" }),
        Attribute::Uevent => render_uevent(device),
        Attribute::ReadAheadKb => append_line("128"),
        Attribute::DmName => {
            let name = fs_block::dm::dm_info_by_number(device.device_number())
                .map(|info| info.name)
                .unwrap_or_default();
            append_line(&name)
        }
        Attribute::LoopBackingFile => {
            let path = fs_block::loopdev::loop_backing_file(device.disk().name())
                .ok_or(VfsError::NoSuchDevice)?;
            append_line(&path)
        }
        Attribute::DmUuid => {
            let uuid = fs_block::dm::dm_info_by_number(device.device_number())
                .map(|info| info.uuid)
                .unwrap_or_default();
            append_line(&uuid)
        }
    })
}

/// Renders the block `uevent` attribute, carrying `PARTNAME` for GPT partitions.
///
/// This mirrors the netlink uevent the kernel publishes so userspace `ueventd`
/// can coldboot `/dev/block/by-name/<PARTNAME>` from a sysfs replay.
/// `/sys/block/dm-<minor>/slaves`: one symlink per block device the table
/// reads from, resolved live because the table is attached after `add_disk`.
pub(super) struct SlavesDirectory {
    pub(super) fs: Arc<SimpleFs>,
    pub(super) device: Arc<block::BlockDevice>,
}

impl SlavesDirectory {
    fn slaves(&self) -> Vec<String> {
        fs_block::dm::dm_info_by_number(self.device.device_number())
            .map(|info| info.slaves)
            .unwrap_or_default()
    }
}

impl SimpleDirOps for SlavesDirectory {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names: Vec<Cow<'a, str>> = self.slaves().into_iter().map(Cow::Owned).collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if !self.slaves().iter().any(|slave| slave == name) {
            return Err(VfsError::NotFound);
        }
        // slaves/<name> -> devices/virtual/block/<name>
        let target = format!("../../{name}");
        lookup.file(
            name,
            SimpleFile::new(self.fs.clone(), NodeType::Symlink, move || {
                Ok(target.clone())
            }),
        )
    }
}

fn render_uevent(device: &Arc<block::BlockDevice>) -> Vec<u8> {
    let number = device.device_number();
    let mut contents = format!(
        "MAJOR={}\nMINOR={}\nDEVNAME={}\n",
        number.major(),
        number.minor(),
        device.name(),
    );
    match fs_block::gpt::partition_info(number) {
        Some(partition) => {
            contents.push_str("DEVTYPE=partition\n");
            contents.push_str(&format!("PARTNAME={}\n", partition.partname));
        }
        None => contents.push_str("DEVTYPE=disk\n"),
    }
    if let Some(info) = fs_block::dm::dm_info_by_number(number) {
        contents.push_str(&format!("DM_NAME={}\n", info.name));
        if !info.uuid.is_empty() {
            contents.push_str(&format!("DM_UUID={}\n", info.uuid));
        }
    }
    contents.into_bytes()
}

fn render_stat(stats: block::BlockIoStats) -> Vec<u8> {
    // Linux block/stat.rst: 17 fields, 512-byte sectors and milliseconds.
    // There is no request merging or discard operation in the current block
    // core, so their counters are zero. Explicit flushes have their own fields.
    format!(
        "{} 0 {} {} {} 0 {} {} {} {} {} 0 0 0 0 {} {}\n",
        stats.read_ios,
        stats.read_sectors,
        stats.read_time_ns / NANOS_PER_MILLIS,
        stats.write_ios,
        stats.write_sectors,
        stats.write_time_ns / NANOS_PER_MILLIS,
        stats.in_flight,
        stats.io_time_ns / NANOS_PER_MILLIS,
        stats.weighted_time_ns / NANOS_PER_MILLIS,
        stats.flush_ios,
        stats.flush_time_ns / NANOS_PER_MILLIS,
    )
    .into_bytes()
}

unittest::path_mod_test!(tests, "../ut-tests/block_nodes.rs");

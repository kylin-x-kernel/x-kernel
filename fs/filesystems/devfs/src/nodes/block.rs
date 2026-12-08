// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/block/` — block-device nodes and GPT `by-name` partition links.
//!
//! Android first-stage init resolves fstab entries through
//! `/dev/block/by-name/<PARTNAME>` (`super`, `metadata`, `vendor`, `boot`,
//! `vbmeta`, …). This directory projects every registered block device as
//! `/dev/block/<name>` and every scanned GPT partition as a
//! `/dev/block/by-name/<PARTNAME>` symlink pointing at its partition node.
//!
//! The projection subscribes to the block inventory and to the `fs_block`
//! partition registry, so links appear as disks are published and partitions
//! scanned. Because the links are built from the persistent kernel registry
//! rather than from userspace `ueventd`, they exist at coldboot before init
//! starts (the kernel also emits the matching `PARTNAME` uevent for ueventd).

use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use kalloc_types::KBox;
use klazy::Once;
use ksync::Mutex;
use kvfs::{
    Dentry, DeviceId, DirMapping, SimpleDir, SimpleDirLookup, SimpleDirOps, SimpleFs, SimpleFsNode,
    VfsError, VfsResult,
};
use lazyinit::LazyInit;

use crate::{DeviceFile, device_dentry};

/// Live block inventory and partition `by-name` index.
struct BlockProjection {
    fs: Arc<SimpleFs>,
    /// Device name → device number for every registered block device.
    devices: BTreeMap<String, kdevice::DeviceNumber>,
    /// GPT `PARTNAME` → partition device name.
    by_name: BTreeMap<String, String>,
}

static PROJECTION: LazyInit<Mutex<BlockProjection>> = LazyInit::new();
static INITIALIZATION: Once<()> = Once::new();

fn projection() -> &'static Mutex<BlockProjection> {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: add_root_entries installs the projection \
                  before any directory lookup or inventory callback can run"
    )]
    PROJECTION
        .get()
        .expect("block projection must initialize with its directory")
}

/// Rebuilds the projection from the current block and partition inventories.
///
/// Snapshots are taken before locking the projection so no inventory lock is
/// held under the projection lock.
fn refresh() {
    let devices = block::block_devices()
        .into_iter()
        .map(|device| (device.name().to_string(), device.device_number()))
        .collect();
    let by_name = fs_block::gpt::partitions()
        .into_iter()
        .map(|info| (info.partname, info.devname))
        .collect();
    let mut projection = projection().lock();
    projection.devices = devices;
    projection.by_name = by_name;
}

/// `/dev/block/by-name/` — GPT partition name symlinks.
struct ByNameDir;

impl SimpleDirOps for ByNameDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names: Vec<Cow<'a, str>> = projection()
            .lock()
            .by_name
            .keys()
            .map(|name| Cow::Owned(name.clone()))
            .collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let target = projection()
            .lock()
            .by_name
            .get(name)
            .cloned()
            .ok_or(VfsError::NotFound)?;
        // Relative to /dev/block/by-name/, ../<devname> resolves to the
        // partition node /dev/block/<devname>.
        let link = format!("../{target}");
        let fs = projection().lock().fs.clone();
        let inode = SimpleFsNode::new_symlink_inode(fs, link);
        Ok(lookup.file_from_inode(name, inode))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/mapper/` — device-mapper logical partition nodes.
///
/// Android first-stage init resolves `logical` fstab entries through
/// `/dev/block/mapper/<name>` (`system`, `vendor`, `product`, `system_ext`).
/// The names come from the live dm registry; each node is the mapped block
/// device published by `fs_block::dm::add_dm_device`. The `by-uuid` subdirectory
/// projects `/dev/block/mapper/by-uuid/<uuid>` symlinks to the `dm-<minor>` disk.
struct MapperDir {
    by_uuid: Arc<ByUuidDir>,
}

impl SimpleDirOps for MapperDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let mut names: Vec<Cow<'a, str>> = fs_block::dm::dm_names()
            .into_iter()
            .map(Cow::Owned)
            .collect();
        names.push(Cow::Borrowed("by-uuid"));
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if name == "by-uuid" {
            let fs = projection().lock().fs.clone();
            return Ok(lookup.dir(name, SimpleDir::new_maker(fs, self.by_uuid.clone())));
        }
        let device = fs_block::dm::dm_lookup(name).ok_or(VfsError::NotFound)?;
        let number = device.device_number();
        let fs = projection().lock().fs.clone();
        let file = DeviceFile::new_block(fs, DeviceId::new(number.major(), number.minor()));
        Ok(device_dentry(lookup, name, file))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/mapper/by-uuid/` — dm UUID symlinks to the `dm-<minor>` disk.
struct ByUuidDir;

impl SimpleDirOps for ByUuidDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names: Vec<Cow<'a, str>> = fs_block::dm::dm_uuid_entries()
            .into_iter()
            .map(|(uuid, _)| Cow::Owned(uuid))
            .collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let disk = fs_block::dm::dm_uuid_entries()
            .into_iter()
            .find(|(uuid, _)| uuid == name)
            .map(|(_, disk)| disk)
            .ok_or(VfsError::NotFound)?;
        // Relative to /dev/block/mapper/by-uuid/, ../../<disk> resolves to
        // /dev/block/<disk> (the dm-<minor> whole-disk node).
        let link = format!("../../{disk}");
        let fs = projection().lock().fs.clone();
        let inode = SimpleFsNode::new_symlink_inode(fs, link);
        Ok(lookup.file_from_inode(name, inode))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/pci/` — PCI-topology `by-name` partition links.
///
/// Android `fstab.ranchu` resolves some partitions (e.g. `metadata`) through
/// `/dev/block/pci/pci0000:00/0000:00:NN.0/by-name/<PARTNAME>`. This projects
/// the same GPT partition links under each virtio-blk disk's PCI BDF. The BDF
/// is derived from the disk name for the emulator/Cuttlefish virtio-blk slot
/// layout (`vda`→`0000:00:03.0`, `vdb`→`04.0`, …); production should read the
/// real PCI topology from the device model.
struct PciDir;

/// Maps a virtio disk name (`vda`, `vdb`, …) to its emulator PCI slot.
fn virtio_pci_slot(disk: &str) -> Option<u8> {
    let suffix = disk.strip_prefix("vd")?;
    let mut chars = suffix.chars();
    let letter = chars.next()?;
    if chars.next().is_some() || !letter.is_ascii_lowercase() {
        return None;
    }
    Some(3 + (letter as u8 - b'a'))
}

impl SimpleDirOps for PciDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        Ok(KBox::new(core::iter::once(Cow::Borrowed("pci0000:00")))?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if name != "pci0000:00" {
            return Err(VfsError::NotFound);
        }
        let fs = projection().lock().fs.clone();
        Ok(lookup.dir(name, SimpleDir::new_maker(fs, Arc::new(PciBusDir))))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/pci/pci0000:00/` — one directory per virtio-blk PCI BDF.
struct PciBusDir;

impl SimpleDirOps for PciBusDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let disks: Vec<String> = projection()
            .lock()
            .devices
            .keys()
            .filter(|name| virtio_pci_slot(name).is_some())
            .cloned()
            .collect();
        let names: Vec<Cow<'a, str>> = disks
            .iter()
            .filter_map(|disk| {
                virtio_pci_slot(disk).map(|slot| Cow::Owned(format!("0000:00:{slot:02x}.0")))
            })
            .collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let slot = parse_pci_slot(name).ok_or(VfsError::NotFound)?;
        let disk = projection()
            .lock()
            .devices
            .keys()
            .find(|disk| virtio_pci_slot(disk) == Some(slot))
            .cloned()
            .ok_or(VfsError::NotFound)?;
        let fs = projection().lock().fs.clone();
        Ok(lookup.dir(
            name,
            SimpleDir::new_maker(fs, Arc::new(PciDeviceDir { disk })),
        ))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

fn parse_pci_slot(bdf: &str) -> Option<u8> {
    let rest = bdf.strip_prefix("0000:00:")?;
    let slot = rest.strip_suffix(".0")?;
    u8::from_str_radix(slot, 16).ok()
}

/// `/dev/block/pci/pci0000:00/0000:00:NN.0/` — `by-name` for one disk.
struct PciDeviceDir {
    disk: String,
}

impl SimpleDirOps for PciDeviceDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        Ok(KBox::new(core::iter::once(Cow::Borrowed("by-name")))?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if name != "by-name" {
            return Err(VfsError::NotFound);
        }
        let fs = projection().lock().fs.clone();
        Ok(lookup.dir(
            name,
            SimpleDir::new_maker(
                fs,
                Arc::new(PciByNameDir {
                    disk: self.disk.clone(),
                }),
            ),
        ))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/pci/.../by-name/` — partition links for one PCI disk.
struct PciByNameDir {
    disk: String,
}

impl SimpleDirOps for PciByNameDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names: Vec<Cow<'a, str>> = fs_block::gpt::partitions()
            .into_iter()
            .filter(|info| info.disk_name == self.disk)
            .map(|info| Cow::Owned(info.partname))
            .collect();
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let target = fs_block::gpt::partitions()
            .into_iter()
            .find(|info| info.disk_name == self.disk && info.partname == name)
            .map(|info| info.devname)
            .ok_or(VfsError::NotFound)?;
        // Relative to /dev/block/pci/pci0000:00/0000:00:NN.0/by-name/,
        // ../../../../<devname> resolves to /dev/block/<devname>.
        let link = format!("../../../../{target}");
        let fs = projection().lock().fs.clone();
        let inode = SimpleFsNode::new_symlink_inode(fs, link);
        Ok(lookup.file_from_inode(name, inode))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// `/dev/block/` — block nodes plus the `by-name` subdirectory.
struct BlockDir {
    by_name: Arc<ByNameDir>,
    mapper: Arc<MapperDir>,
    pci: Arc<PciDir>,
}

impl SimpleDirOps for BlockDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let mut names: Vec<Cow<'a, str>> = projection()
            .lock()
            .devices
            .keys()
            .map(|name| Cow::Owned(name.clone()))
            .collect();
        names.push(Cow::Borrowed("by-name"));
        names.push(Cow::Borrowed("mapper"));
        names.push(Cow::Borrowed("pci"));
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if name == "by-name" {
            let fs = projection().lock().fs.clone();
            return Ok(lookup.dir(name, SimpleDir::new_maker(fs, self.by_name.clone())));
        }
        if name == "mapper" {
            let fs = projection().lock().fs.clone();
            return Ok(lookup.dir(name, SimpleDir::new_maker(fs, self.mapper.clone())));
        }
        if name == "pci" {
            let fs = projection().lock().fs.clone();
            return Ok(lookup.dir(name, SimpleDir::new_maker(fs, self.pci.clone())));
        }
        let number = projection()
            .lock()
            .devices
            .get(name)
            .copied()
            .ok_or(VfsError::NotFound)?;
        let fs = projection().lock().fs.clone();
        let file = DeviceFile::new_block(fs, DeviceId::new(number.major(), number.minor()));
        Ok(device_dentry(lookup, name, file))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// Registers the dynamic `/dev/block` directory and starts GPT scanning.
pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    INITIALIZATION.call_once(|| {
        PROJECTION.init_once(Mutex::new(BlockProjection {
            fs: fs.clone(),
            devices: BTreeMap::new(),
            by_name: BTreeMap::new(),
        }));
        let callback = Arc::new(refresh);
        block::subscribe_block_devices(callback.clone());
        fs_block::gpt::subscribe_partitions(callback);
        refresh();
    });
    root.add(
        "block",
        SimpleDir::new_maker(
            fs,
            Arc::new(BlockDir {
                by_name: Arc::new(ByNameDir),
                mapper: Arc::new(MapperDir {
                    by_uuid: Arc::new(ByUuidDir),
                }),
                pci: Arc::new(PciDir),
            }),
        ),
    );
    // Scan whole disks already present and keep scanning future publications.
    fs_block::gpt::init_scanner();
}

unittest::path_mod_test!(tests, "../../ut-tests/block_nodes.rs");

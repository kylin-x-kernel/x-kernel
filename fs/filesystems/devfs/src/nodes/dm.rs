// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! `/dev/mapper/` — device-mapper control node and logical partition nodes.
//!
//! Android first-stage init / libdm creates dynamic-partition maps through
//! `/dev/mapper/control` (`DM_DEV_CREATE`/`DM_TABLE_LOAD`/`DM_DEV_SUSPEND`) and
//! resolves the resulting `logical` fstab entries through
//! `/dev/mapper/<name>` (and `/dev/block/mapper/<name>`, projected by
//! [`super::block`]). The control ioctl surface and mapped-device core belong to
//! `fs_block::dm`; devfs owns the node projection and the path-based device
//! resolver injected into the control device.
//!
//! The control device is registered as a named misc character device
//! (`device-mapper`, major 10 minor 236) at boot so sysfs projects
//! `/sys/devices/virtual/misc/device-mapper/{dev,uevent}`. Android's
//! `BlockDevInitializer::InitDeviceMapper` regenerates that uevent and waits for
//! it before any partition mapping; without the named registration init aborts
//! first stage with "device-mapper device not found after polling timeout".
//! libdm opens `/dev/device-mapper` (the misc DEVNAME), so that node is published
//! as an alias of the same control device.

use alloc::{borrow::Cow, sync::Arc, vec, vec::Vec};

use fs_block::dm::{
    self,
    backing::{BlockBacking, resolve_device_ref},
    control::{DeviceResolver, DmControl},
};
use kalloc_types::KBox;
use klazy::Once;
use kvfs::{
    CharacterDeviceRegistration, Dentry, DeviceId, DirMapping, SimpleDir, SimpleDirLookup,
    SimpleDirOps, SimpleFs, VfsError, VfsResult, cdev_add_named,
};
use lazyinit::LazyInit;

use crate::{DeviceFile, add_device_entry, device_dentry};

/// Misc major 10, minor 236 (`/dev/mapper/control`, Linux dynamic minor).
const DM_CONTROL: DeviceId = DeviceId::new(10, 236);

/// The boot-registered control device, shared by `/dev/mapper/control` and
/// `/dev/device-mapper`. Registered once so sysfs projects the misc identity.
static CONTROL: LazyInit<CharacterDeviceRegistration> = LazyInit::new();
static INITIALIZATION: Once<()> = Once::new();

/// The registered control device.
///
/// # Panics
/// Panics if called before `add_root_entries` registered the control device;
/// every caller runs after devfs root construction.
fn control() -> &'static CharacterDeviceRegistration {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: add_root_entries registers the control \
                  device before any mapper lookup or alias node can be opened"
    )]
    CONTROL
        .get()
        .expect("device-mapper control must register with its directory")
}

/// Resolves a dm table device reference to a byte backing.
///
/// libdm emits path (`/dev/block/…`), `major:minor`, and dm-name forms. Paths
/// are resolved through the block inventory / GPT by-name registry / dm
/// registry; the dev_t and dm-name forms fall back to
/// [`resolve_device_ref`].
fn resolve(refstr: &str) -> Option<Arc<dyn fs_block::loopdev::LoopBacking>> {
    let by_block_name = |name: &str| {
        block::block_devices()
            .into_iter()
            .find(|device| device.name() == name)
            .map(|device| {
                Arc::new(BlockBacking::new(device)) as Arc<dyn fs_block::loopdev::LoopBacking>
            })
    };
    if let Some(name) = refstr.strip_prefix("/dev/block/mapper/")
        && let Some(device) = dm::dm_lookup(name)
    {
        return Some(Arc::new(BlockBacking::new(device)));
    }
    if let Some(part) = refstr.strip_prefix("/dev/block/by-name/")
        && let Some(info) = fs_block::gpt::partition_by_name(part)
        && let Some(device) = block::lookup_block_device(info.device_number)
    {
        return Some(Arc::new(BlockBacking::new(device)));
    }
    if let Some(name) = refstr.strip_prefix("/dev/block/")
        && let Some(backing) = by_block_name(name)
    {
        return Some(backing);
    }
    if let Some(name) = refstr.strip_prefix("/dev/")
        && let Some(backing) = by_block_name(name)
    {
        return Some(backing);
    }
    resolve_device_ref(refstr)
}

/// `/dev/mapper/` — `control` plus the live mapper device nodes.
struct MapperRoot {
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for MapperRoot {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let mut names: Vec<Cow<'a, str>> = vec![Cow::Borrowed("control")];
        names.extend(dm::dm_names().into_iter().map(Cow::Owned));
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if name == "control" {
            let file = DeviceFile::from_registration(self.fs.clone(), control())?;
            return Ok(device_dentry(lookup, name, file));
        }
        let device = dm::dm_lookup(name).ok_or(VfsError::NotFound)?;
        let number = device.device_number();
        let file = DeviceFile::new_block(
            self.fs.clone(),
            DeviceId::new(number.major(), number.minor()),
        );
        Ok(device_dentry(lookup, name, file))
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

/// Registers the dynamic `/dev/mapper` directory and the control device.
pub(crate) fn add_root_entries(root: &mut DirMapping, fs: Arc<SimpleFs>) {
    // Register the control device once as a named misc character device so
    // sysfs projects `/sys/devices/virtual/misc/device-mapper` and init's
    // `InitDeviceMapper` uevent regeneration finds it.
    INITIALIZATION.call_once(|| {
        let resolver: DeviceResolver = Arc::new(resolve);
        match cdev_add_named(
            DM_CONTROL,
            "device-mapper".into(),
            "misc".into(),
            Arc::new(DmControl::new(resolver, false)),
        ) {
            Ok(registration) => {
                CONTROL.init_once(registration);
            }
            Err(error) => warn!("devtmpfs: cannot register device-mapper control: {error:?}"),
        }
    });
    if !CONTROL.is_inited() {
        return;
    }
    // libdm opens `/dev/device-mapper` (the misc DEVNAME), not
    // `/dev/mapper/control`; publish it as an alias of the same control device.
    add_device_entry(
        root,
        "device-mapper",
        DeviceFile::from_registration(fs.clone(), control()),
    );
    root.add(
        "mapper",
        SimpleDir::new_maker(fs.clone(), Arc::new(MapperRoot { fs })),
    );
}

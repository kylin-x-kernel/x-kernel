// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! selinuxfs VFS transport tests: the `load` node accepts a whole binary
//! policydb in one write, beyond the 4 KiB complete-command cap that rejected
//! Android's precompiled_sepolicy (G5). Global-state tests are `serial` and
//! clear the policy afterwards so parallel tests are unaffected.

use alloc::{sync::Arc, vec, vec::Vec};

use iov_iter::iov_iter_kvec_source;
use kvfs::{Filename, Mount, NodePermission, Path, SuperBlockFlags, VfsFile};
use unittest::{assert_eq, def_test};

const O_RDWR: u32 = 2;

fn open(root: &Path, name: &str) -> Arc<VfsFile> {
    Filename::new(name)
        .open_with_flags_at(
            root,
            root,
            O_RDWR,
            NodePermission::default(),
            NodePermission::default(),
            kcred::initial_cred(),
        )
        .unwrap()
}

#[def_test(serial)]
fn load_accepts_binary_policy_beyond_command_cap() {
    let sb = crate::vfs::new_selinuxfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let load = open(&root, "load");

    // 8 KiB: twice the 4 KiB CommandFile cap. Android's policy is several MiB;
    // the transport must not impose an arbitrary size limit.
    let image: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    let mut iter = iov_iter_kvec_source(&image);
    assert_eq!(load.write_iter(&mut iter), Ok(image.len()));

    // The accepted image reads back from the `policy` node.
    let policy = open(&root, "policy");
    let mut buf = vec![0u8; image.len()];
    assert_eq!(policy.read(&mut buf), Ok(image.len()));
    assert_eq!(buf, image);

    crate::clear_policy();
}

#[def_test(serial)]
fn load_read_yields_no_content() {
    let sb = crate::vfs::new_selinuxfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let load = open(&root, "load");
    let mut buf = [0u8; 16];
    assert_eq!(load.read(&mut buf), Ok(0));
}
/// A recording mmap mapper: captures the physical range a node asks to map.
struct RecordingMapper {
    owned_range: Option<memaddr::PhysAddrRange>,
}

impl kvfs::MmapMapper for RecordingMapper {
    fn map_physical(&mut self, range: memaddr::PhysAddrRange) -> kvfs::VfsResult<()> {
        self.owned_range = Some(range);
        Ok(())
    }
    fn map_physical_owned(
        &mut self,
        range: memaddr::PhysAddrRange,
        _owner: Arc<dyn core::any::Any + Send + Sync>,
    ) -> kvfs::VfsResult<()> {
        self.owned_range = Some(range);
        Ok(())
    }
    fn map_file_backed(&mut self) -> kvfs::VfsResult<()> {
        Ok(())
    }
    fn map_anonymous_shared(&mut self) -> kvfs::VfsResult<()> {
        Ok(())
    }
}

#[def_test(serial)]
fn status_read_returns_status_page_and_mmap_maps_real_page() {
    let sb = crate::vfs::new_selinuxfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let status = open(&root, "status");
    // The read-based status path still returns the 20-byte selinux_kernel_status.
    let mut buf = [0u8; 64];
    assert_eq!(status.read(&mut buf), Ok(20));
    // mmap now succeeds by mapping a real kernel page (Linux sel_make_status_page).
    // The ENODEV rejection forced libselinux down a NETLINK_SELINUX fallback that
    // aborts servicemanager; the page-backed primary path is what it needs.
    let mut mapper = RecordingMapper { owned_range: None };
    assert_eq!(status.mmap(&mut mapper), Ok(()));
    let range = mapper
        .owned_range
        .expect("status must map a physical page, not reject");
    assert_eq!(range.size(), memaddr::PAGE_SIZE_4K);
}

#[def_test(serial)]
fn status_page_reflects_enforcing_update() {
    let sb = crate::vfs::new_selinuxfs(SuperBlockFlags::empty()).unwrap();
    let root = Mount::new_root(&sb).root_path();
    let status = open(&root, "status");
    // Allocate the shared page via mmap, then flip enforcing and confirm the
    // snapshot (which is mirrored into the page) reports it.
    let mut mapper = RecordingMapper { owned_range: None };
    assert_eq!(status.mmap(&mut mapper), Ok(()));
    crate::set_enforcing(true);
    let snap = crate::status_snapshot();
    assert_eq!(u32::from_le_bytes(snap[8..12].try_into().unwrap()), 1);
    crate::set_enforcing(false);
    let snap = crate::status_snapshot();
    assert_eq!(u32::from_le_bytes(snap[8..12].try_into().unwrap()), 0);
}

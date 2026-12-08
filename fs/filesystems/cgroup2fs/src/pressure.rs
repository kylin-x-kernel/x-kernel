// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The cgroup-v2 `memory.pressure` file node.
//!
//! Mirrors the procfs `/proc/pressure/<resource>` node pattern, but reads the
//! per-memcg data plane owned by `kpsi::memcg`. The accounting state is keyed by
//! [`memacct::MemcgId`] (not embedded here) because `memacct` cannot depend on
//! `kpsi`. Each open resolves the cgroup's effective memcg and keeps its own
//! `Arc<MemcgPressure>` so the state outlives registry pruning while the file is
//! open. Writes append stall triggers (bounded per open); a fired trigger adds
//! the `PRI|ERR` poll band lmkd waits on.

use alloc::{sync::Arc, vec::Vec};

use kcgroup::Cgroup;
use kpoll::{IoEvents, PollContext, PollRegisterError};
use kpsi::{memcg::MemcgPressure, trigger};
use ksync::Mutex;
use kvfs::{
    Dentry, FileOperations, GetattrQueryFlags, GetattrRequestMask, InodeOperations, Metadata,
    MetadataUpdate, MountIdmap, NodeFlags, NodePermission, NodeType, Path, SimpleFs, SimpleFsNode,
    VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult,
};

/// Per-open state: the resolved memcg pressure and this description's triggers.
struct PressureOpen {
    pressure: Option<Arc<MemcgPressure>>,
    triggers: Mutex<Vec<Arc<trigger::Trigger>>>,
}

/// One cgroup's `memory.pressure` regular file.
pub(crate) struct PressureFile {
    cgroup: Arc<Cgroup>,
    node: SimpleFsNode,
}

impl PressureFile {
    /// Creates the persistent node for one cgroup.
    pub(crate) fn new(fs: Arc<SimpleFs>, cgroup: Arc<Cgroup>) -> Arc<Self> {
        let node = SimpleFsNode::new(
            fs,
            NodeType::RegularFile,
            NodePermission::from_bits_truncate(0o644),
        );
        Arc::new(Self { cgroup, node })
    }

    /// Materializes the VFS inode backed by this node.
    pub(crate) fn inode(self: &Arc<Self>) -> Arc<VfsInode> {
        VfsInode::new_file_with_flags(
            self.clone(),
            NodeFlags::NON_CACHEABLE,
            self.node.inode_init(),
        )
    }
}

impl InodeOperations for PressureFile {
    fn getattr(
        &self,
        idmap: &MountIdmap,
        path: Option<&Path>,
        request_mask: GetattrRequestMask,
        query_flags: GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        self.node.getattr(idmap, path, request_mask, query_flags)
    }

    fn setattr(
        &self,
        idmap: &MountIdmap,
        dentry: &Dentry,
        update: MetadataUpdate,
    ) -> VfsResult<MetadataUpdate> {
        self.node.setattr(idmap, dentry, update)
    }
}

impl FileOperations for PressureFile {
    fn open(self: Arc<Self>, _inode: &VfsInode, file: &mut VfsFileBuilder) -> VfsResult<()> {
        let id = self.cgroup.effective_memcg().id();
        let pressure = kpsi::memcg::get_or_create(id);
        file.set_private_data(Arc::new(PressureOpen {
            pressure,
            triggers: Mutex::new(Vec::new()),
        }));
        Ok(())
    }

    fn supports_read(&self) -> bool {
        true
    }

    fn supports_write(&self) -> bool {
        true
    }

    fn read(&self, file: &VfsFile, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let open = file
            .private_data_get::<PressureOpen>()
            .ok_or(VfsError::InvalidData)?;
        let text = match &open.pressure {
            Some(pressure) => pressure.format(),
            // A cgroup with no memcg identity reports the all-zero shape rather
            // than failing the read.
            None => kpsi::memcg::format(memacct::MemcgId::NONE),
        };
        let data = text.as_bytes();
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let data = &data[offset as usize..];
        let count = data.len().min(buf.len());
        buf[..count].copy_from_slice(&data[..count]);
        Ok(count)
    }

    fn write(&self, file: &VfsFile, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        let open = file
            .private_data_get::<PressureOpen>()
            .ok_or(VfsError::InvalidData)?;
        let (kind, threshold_us, window_us) = trigger::parse_trigger_command(buf)?;
        let pressure = open.pressure.as_ref().ok_or(VfsError::InvalidInput)?;
        let mut triggers = open.triggers.lock();
        if triggers.len() >= trigger::TRIGGERS_PER_FILE_MAX {
            return Err(VfsError::OutOfRange);
        }
        let new_trigger = pressure.create_trigger(kind, threshold_us, window_us)?;
        triggers.push(new_trigger);
        Ok(buf.len())
    }

    fn poll(&self, file: &VfsFile) -> Option<IoEvents> {
        // Always readable (averages) and writable (trigger command); a fired
        // trigger adds the priority/error band lmkd waits on.
        let mut events = IoEvents::IN | IoEvents::OUT;
        if let Some(open) = file.private_data_get::<PressureOpen>() {
            let mut fired = false;
            for trigger in open.triggers.lock().iter() {
                fired |= trigger.take_event();
            }
            if fired {
                events |= IoEvents::PRI | IoEvents::ERR;
            }
        }
        Some(events)
    }

    fn register_poll(
        &self,
        file: &VfsFile,
        context: &mut PollContext<'_>,
        _events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        match file.private_data_get::<PressureOpen>() {
            Some(open) => match &open.pressure {
                Some(pressure) => pressure.register_poll(context),
                None => Ok(()),
            },
            None => Ok(()),
        }
    }
}

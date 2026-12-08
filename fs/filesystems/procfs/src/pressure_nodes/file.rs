// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The `/proc/pressure/<resource>` file node.

use alloc::{sync::Arc, vec::Vec};

use kpoll::{IoEvents, PollContext, PollRegisterError};
use kpsi::{Resource, account, trigger};
use ksync::Mutex;
use kvfs::{
    Dentry, FileOperations, GetattrQueryFlags, GetattrRequestMask, InodeOperations, Metadata,
    MetadataUpdate, MountIdmap, NodeFlags, NodePermission, NodeType, Path, SimpleFs, SimpleFsNode,
    VfsError, VfsFile, VfsFileBuilder, VfsInode, VfsResult,
};

/// Per-open state: the triggers registered by this file description.
///
/// Each write appends one trigger (Linux accumulates them); the list is bounded
/// by [`trigger::TRIGGERS_PER_FILE_MAX`] so one open cannot pin unbounded kernel
/// memory. Dropping the open drops every trigger, unregistering them.
struct PressureOpen {
    triggers: Mutex<Vec<Arc<trigger::Trigger>>>,
}

/// One `/proc/pressure/<resource>` regular file.
pub(crate) struct PressureFile {
    resource: Resource,
    node: SimpleFsNode,
}

impl PressureFile {
    /// Creates the persistent node for one resource.
    pub(crate) fn new(fs: Arc<SimpleFs>, resource: Resource) -> Arc<Self> {
        let node = SimpleFsNode::new(
            fs,
            NodeType::RegularFile,
            NodePermission::from_bits_truncate(0o644),
        );
        Arc::new(Self { resource, node })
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
        file.set_private_data(Arc::new(PressureOpen {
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

    fn read(&self, _file: &VfsFile, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let text = account::format(self.resource);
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
        let mut triggers = open.triggers.lock();
        if triggers.len() >= trigger::TRIGGERS_PER_FILE_MAX {
            return Err(VfsError::OutOfRange);
        }
        let new_trigger = trigger::create(self.resource, kind, threshold_us, window_us)?;
        triggers.push(new_trigger);
        Ok(buf.len())
    }

    fn poll(&self, file: &VfsFile) -> Option<IoEvents> {
        // The file is always readable (averages) and writable (trigger command);
        // a fired trigger adds the priority/error band lmkd waits on.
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
        _file: &VfsFile,
        context: &mut PollContext<'_>,
        _events: IoEvents,
    ) -> Result<(), PollRegisterError> {
        account::register_poll(self.resource, context)
    }
}

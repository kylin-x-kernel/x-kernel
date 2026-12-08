// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Minimal BPF filesystem (`bpffs`) support.
//!
//! This crate currently supports pinning loaded BPF programs, reopening them
//! through `BPF_OBJ_GET`, and holding anonymous map fds for the syscall layer.
//! Links are intentionally left for later BPF subsystem work.
//!
//! Superblock construction uses SimpleFs's fallible KERNEL-policy private owner
//! before building root nodes. Callers require reclaim-safe sleepable task
//! context; NoMemory propagates through the mount context before publication.
//! Nested inode, Arc and map allocations retain their existing behavior.

#![no_std]

extern crate alloc;

use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use anon_inodefs::AnonInodeFs;
use hashbrown::HashMap;
use kerrno::KResult;
use kpoll::IoEvents;
use ksync::{Mutex, static_lock};

pub mod device;
use kvfs::{
    Dentry, DirContext, FMode, FileDirOperations, FileOperations, FsContext, FsContextOperations,
    InodeDirOperations, InodeOperations, LockedDentry, Metadata, MetadataUpdate, NodeFlags,
    NodePermission, NodeType, OpenFlags, SimpleFs, SimpleFsNode, SuperBlock, SuperBlockFlags,
    VfsError, VfsFile, VfsInode, VfsResult, get_tree_nodev, inode_init_owner,
};

/// Linux `BPF_FS_MAGIC`.
const BPF_FS_MAGIC: u32 = 0xcafe4a11;

const DIR_PERMISSION: NodePermission = NodePermission::from_bits_truncate(0o755);

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &kvfs::Path,
    _lookup_pwd: &kvfs::Path,
) -> VfsResult<Arc<SuperBlock>> {
    get_tree_nodev(context, |file_system_type, flags| {
        new_bpffs_with_type(file_system_type, flags)
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered BPF filesystem type.
pub static FILE_SYSTEM_TYPE: kvfs::FileSystemType =
    kvfs::FileSystemType::nodev("bpf", init_fs_context);

#[macros::register_init]
fn init_bpf_fs() {
    device::install_policy();
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: Each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("BPF filesystem type must register once");
}
const PIN_PERMISSION: NodePermission = NodePermission::from_bits_truncate(0o600);

/// Read-only map value snapshot bound to a loaded BPF program.
pub struct BpfProgramMapValue {
    id: u32,
    bytes: Arc<[u8]>,
}

impl BpfProgramMapValue {
    /// Creates a program-visible map value snapshot.
    pub fn new(id: u32, bytes: Arc<[u8]>) -> Self {
        Self { id, bytes }
    }

    /// Returns the identifier encoded in `BPF_PSEUDO_MAP_VALUE`.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Returns the immutable bytes visible to the VM.
    pub fn bytes(&self) -> Arc<[u8]> {
        self.bytes.clone()
    }
}

/// Program ids are allocated monotonically from a `u32` counter for every
/// loaded program object; the counter is not expected to wrap (each load
/// consumes one id), so no wrap handling exists.
static NEXT_PROGRAM_ID: AtomicU32 = AtomicU32::new(1);

// Live programs by id, held weakly: an id is visible exactly while some fd
// (or bpffs pin) references the program. Entries whose object is gone are
// pruned on access, mirroring Linux's `prog_idr`.
static_lock! {
static PROGRAMS: Mutex<alloc::collections::BTreeMap<u32, alloc::sync::Weak<BpfProgram>>> =
    Mutex::new(alloc::collections::BTreeMap::new());
}

/// Loaded BPF program object shared by anonymous fds and bpffs pins.
pub struct BpfProgram {
    id: u32,
    insns: Arc<[u8]>,
    prog_type: u32,
    map_values: Arc<[BpfProgramMapValue]>,
}

impl BpfProgram {
    /// Creates a loaded BPF program object from validated instruction bytes,
    /// assigning it the next program id. The id becomes visible to
    /// [`from_id`](Self::from_id)/[`next_id_after`](Self::next_id_after) once
    /// the program is published through [`into_file`](Self::into_file).
    pub fn new(insns: Arc<[u8]>, prog_type: u32, map_values: Arc<[BpfProgramMapValue]>) -> Self {
        Self {
            id: NEXT_PROGRAM_ID.fetch_add(1, Ordering::Relaxed),
            insns,
            prog_type,
            map_values,
        }
    }

    /// Returns the program id user space addresses this object by
    /// (`BPF_PROG_GET_FD_BY_ID` / `BPF_PROG_QUERY`).
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Returns the Linux BPF program type supplied at load time.
    pub fn prog_type(&self) -> u32 {
        self.prog_type
    }

    /// Returns the raw eBPF instruction bytes backing this loaded program.
    pub fn insns(&self) -> &[u8] {
        &self.insns
    }

    /// Returns read-only map value snapshots bound during program load.
    pub fn map_values(&self) -> &[BpfProgramMapValue] {
        &self.map_values
    }

    pub fn new_file(
        insns: Arc<[u8]>,
        prog_type: u32,
        map_values: Arc<[BpfProgramMapValue]>,
        cred: Arc<kcred::Cred>,
    ) -> VfsResult<Arc<VfsFile>> {
        Arc::new(Self::new(insns, prog_type, map_values)).into_file(cred)
    }

    pub fn into_file(self: Arc<Self>, cred: Arc<kcred::Cred>) -> VfsResult<Arc<VfsFile>> {
        PROGRAMS.lock().insert(self.id, Arc::downgrade(&self));
        let fops: Arc<dyn FileOperations> = self.clone();
        AnonInodeFs::global().get_file(
            "bpf-prog",
            fops,
            self,
            FMode::READ | FMode::WRITE,
            OpenFlags::empty(),
            cred,
        )
    }

    pub fn from_file(file: &VfsFile) -> KResult<Arc<Self>> {
        file.private_data_get::<Self>()
            .ok_or(VfsError::BadFileDescriptor)
    }

    /// Returns a shareable handle to the program bytes the interpreter
    /// executes (device-controller attachments keep these alive).
    pub fn insns_shared(&self) -> Arc<[u8]> {
        self.insns.clone()
    }

    /// Returns the live program registered under `id`
    /// (`BPF_PROG_GET_FD_BY_ID`).
    ///
    /// # Errors
    ///
    /// [`kerrno::KError::NoSuchProcess`] when no live program holds that id.
    pub fn from_id(id: u32) -> KResult<Arc<Self>> {
        let mut programs = PROGRAMS.lock();
        prune_dead_programs(&mut programs);
        programs
            .get(&id)
            .and_then(alloc::sync::Weak::upgrade)
            .ok_or(kerrno::KError::NotFound)
    }

    /// Returns the lowest live program id above `start`
    /// (`BPF_PROG_GET_NEXT_ID`); `None` ends the scan (`ENOENT`).
    pub fn next_id_after(start: u32) -> Option<u32> {
        let mut programs = PROGRAMS.lock();
        prune_dead_programs(&mut programs);
        programs
            .range(start.saturating_add(1)..)
            .next()
            .map(|(id, _)| *id)
    }
}

/// Drops registry entries whose program object is gone (every fd and pin
/// closed, no attachment left).
fn prune_dead_programs(
    programs: &mut alloc::collections::BTreeMap<u32, alloc::sync::Weak<BpfProgram>>,
) {
    programs.retain(|_, program| program.strong_count() > 0);
}

impl FileOperations for BpfProgram {}

/// Returns whether `map_type` uses array (u32 index) semantics rather than
/// hash (arbitrary byte key) semantics. Per-CPU variants are modelled as a
/// single flat value for bring-up (one CPU), matching their index/key shape.
pub fn is_array_map_type(map_type: u32) -> bool {
    use kbpf::uapi::bpf_map_type::*;
    matches!(
        map_type,
        BPF_MAP_TYPE_ARRAY
            | BPF_MAP_TYPE_PERCPU_ARRAY
            | BPF_MAP_TYPE_PROG_ARRAY
            | BPF_MAP_TYPE_PERF_EVENT_ARRAY
            | BPF_MAP_TYPE_CGROUP_ARRAY
            | BPF_MAP_TYPE_ARRAY_OF_MAPS
            | BPF_MAP_TYPE_REUSEPORT_SOCKARRAY
            | BPF_MAP_TYPE_DEVMAP
    )
}

/// Returns whether `map_type` is accepted by this bring-up map model. Hash,
/// array and the common per-CPU/LRU/of-maps families are stored as flat
/// key/value entries; the more exotic types (ringbuf, queue, stack, bloom)
/// are not modelled and are rejected at creation.
pub fn is_supported_map_type(map_type: u32) -> bool {
    use kbpf::uapi::bpf_map_type::*;
    is_array_map_type(map_type)
        || matches!(
            map_type,
            BPF_MAP_TYPE_HASH
                | BPF_MAP_TYPE_PERCPU_HASH
                | BPF_MAP_TYPE_LRU_HASH
                | BPF_MAP_TYPE_LRU_PERCPU_HASH
                | BPF_MAP_TYPE_LPM_TRIE
                | BPF_MAP_TYPE_HASH_OF_MAPS
                | BPF_MAP_TYPE_SOCKMAP
                | BPF_MAP_TYPE_SOCKHASH
                | BPF_MAP_TYPE_DEVMAP_HASH
        )
}

/// Backing storage for a BPF map: a flat zero-initialized array indexed by a
/// `u32` key, or an ordered byte-keyed hash store.
enum MapStorage {
    Array(Mutex<Vec<u8>>),
    Hash(Mutex<alloc::collections::BTreeMap<Vec<u8>, Vec<u8>>>),
}

/// BPF map object used by the `bpf(2)` syscall implementation. Supports
/// array-style maps (u32 index keys, all entries present) and hash-style maps
/// (arbitrary byte keys, entries created on update). Per-CPU variants are
/// modelled as a single value for bring-up.
pub struct BpfMap {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    flags: u32,
    storage: MapStorage,
    frozen: Mutex<bool>,
}

impl BpfMap {
    /// Creates a map store for the given type. Array types require a 4-byte
    /// key and pre-allocate `max_entries` zero values; hash types accept any
    /// positive key size and start empty.
    pub fn new(
        map_type: u32,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        flags: u32,
    ) -> KResult<Self> {
        if !is_supported_map_type(map_type) || value_size == 0 || key_size == 0 {
            return Err(kerrno::KError::OperationNotSupported);
        }
        let storage = if is_array_map_type(map_type) {
            if key_size != 4 {
                return Err(kerrno::KError::InvalidInput);
            }
            let value_bytes = (value_size as usize)
                .checked_mul(max_entries as usize)
                .ok_or(kerrno::KError::InvalidInput)?;
            MapStorage::Array(Mutex::new(alloc::vec![0; value_bytes]))
        } else {
            MapStorage::Hash(Mutex::new(alloc::collections::BTreeMap::new()))
        };
        Ok(Self {
            map_type,
            key_size,
            value_size,
            max_entries,
            flags,
            storage,
            frozen: Mutex::new(false),
        })
    }

    /// Returns the Linux BPF map type supplied at creation time.
    pub fn map_type(&self) -> u32 {
        self.map_type
    }

    /// Returns the key size in bytes supplied at creation time.
    pub fn key_size(&self) -> u32 {
        self.key_size
    }

    /// Returns the value size in bytes supplied at creation time.
    pub fn value_size(&self) -> u32 {
        self.value_size
    }

    /// Returns the maximum number of entries.
    pub fn max_entries(&self) -> u32 {
        self.max_entries
    }

    /// Returns the map creation flags.
    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// Updates one entry by byte key. `flags` is `BPF_ANY`/`BPF_NOEXIST`/
    /// `BPF_EXIST` (Linux `bpf_map_update_elem`). Array entries always exist,
    /// so `BPF_NOEXIST` answers `EEXIST`; hash entries honour the existence
    /// flags and the `max_entries` capacity.
    pub fn update_elem_bytes(&self, key: &[u8], value: &[u8], flags: u64) -> KResult<()> {
        use kbpf::uapi::bpf_map_update_flags::{BPF_ANY, BPF_EXIST, BPF_NOEXIST};
        if *self.frozen.lock() || value.len() != self.value_size as usize {
            return Err(kerrno::KError::InvalidInput);
        }
        let flags32 = flags as u32;
        if flags32 != BPF_ANY && flags32 != BPF_EXIST && flags32 != BPF_NOEXIST {
            return Err(kerrno::KError::InvalidInput);
        }
        match &self.storage {
            MapStorage::Array(values) => {
                let index = array_index(key)?;
                if index >= self.max_entries {
                    return Err(kerrno::KError::InvalidInput);
                }
                if flags32 == BPF_NOEXIST {
                    return Err(kerrno::KError::AlreadyExists);
                }
                let start = index as usize * self.value_size as usize;
                let end = start + self.value_size as usize;
                values.lock()[start..end].copy_from_slice(value);
                Ok(())
            }
            MapStorage::Hash(entries) => {
                if key.len() != self.key_size as usize {
                    return Err(kerrno::KError::InvalidInput);
                }
                let mut entries = entries.lock();
                let present = entries.contains_key(key);
                if flags32 == BPF_NOEXIST && present {
                    return Err(kerrno::KError::AlreadyExists);
                }
                if flags32 == BPF_EXIST && !present {
                    return Err(kerrno::KError::NotFound);
                }
                if !present && entries.len() as u32 >= self.max_entries {
                    return Err(kerrno::KError::StorageFull);
                }
                entries.insert(key.to_vec(), value.to_vec());
                Ok(())
            }
        }
    }

    /// Reads one entry by byte key into `value` (must be `value_size` long).
    pub fn lookup_elem_bytes(&self, key: &[u8], value: &mut [u8]) -> KResult<()> {
        if value.len() != self.value_size as usize {
            return Err(kerrno::KError::InvalidInput);
        }
        match &self.storage {
            MapStorage::Array(values) => {
                let index = array_index(key)?;
                if index >= self.max_entries {
                    return Err(kerrno::KError::InvalidInput);
                }
                let start = index as usize * self.value_size as usize;
                let end = start + self.value_size as usize;
                value.copy_from_slice(&values.lock()[start..end]);
                Ok(())
            }
            MapStorage::Hash(entries) => {
                if key.len() != self.key_size as usize {
                    return Err(kerrno::KError::InvalidInput);
                }
                let entries = entries.lock();
                let stored = entries.get(key).ok_or(kerrno::KError::NotFound)?;
                value.copy_from_slice(stored);
                Ok(())
            }
        }
    }

    /// Deletes one hash entry by byte key. Array entries cannot be deleted.
    pub fn delete_elem_bytes(&self, key: &[u8]) -> KResult<()> {
        if *self.frozen.lock() {
            return Err(kerrno::KError::InvalidInput);
        }
        match &self.storage {
            MapStorage::Array(_) => Err(kerrno::KError::InvalidInput),
            MapStorage::Hash(entries) => {
                if key.len() != self.key_size as usize {
                    return Err(kerrno::KError::InvalidInput);
                }
                entries
                    .lock()
                    .remove(key)
                    .map(|_| ())
                    .ok_or(kerrno::KError::NotFound)
            }
        }
    }

    /// Writes the key following `prev` (or the first key when `prev` is
    /// `None`) into `next`. Answers `ENOENT` past the last key.
    pub fn get_next_key_bytes(&self, prev: Option<&[u8]>, next: &mut [u8]) -> KResult<()> {
        if next.len() != self.key_size as usize {
            return Err(kerrno::KError::InvalidInput);
        }
        match &self.storage {
            MapStorage::Array(_) => {
                let start = match prev {
                    None => 0u32,
                    Some(k) => array_index(k)?.saturating_add(1),
                };
                if start >= self.max_entries {
                    return Err(kerrno::KError::NotFound);
                }
                next.copy_from_slice(&start.to_le_bytes());
                Ok(())
            }
            MapStorage::Hash(entries) => {
                let entries = entries.lock();
                let found = match prev {
                    None => entries.keys().next(),
                    Some(k) => entries.range(k.to_vec()..).nth(1).map(|(key, _)| key),
                };
                let key = found.ok_or(kerrno::KError::NotFound)?;
                next.copy_from_slice(key);
                Ok(())
            }
        }
    }

    /// Updates one array entry by `u32` index (array maps only).
    pub fn update_elem(&self, key: u32, value: &[u8]) -> KResult<()> {
        self.update_elem_bytes(
            &key.to_le_bytes(),
            value,
            u64::from(kbpf::uapi::bpf_map_update_flags::BPF_ANY),
        )
    }

    /// Reads one array entry by `u32` index (array maps only).
    pub fn lookup_elem(&self, key: u32, value: &mut [u8]) -> KResult<()> {
        self.lookup_elem_bytes(&key.to_le_bytes(), value)
    }

    /// Captures the current flat map value storage for a loaded program.
    ///
    /// Array maps return their flat value bytes; hash maps return an empty
    /// snapshot (device-controller programs bind array maps only). Clones the
    /// bytes under the value lock, then allocates the shared owner after
    /// releasing it; callers must provide an allocation-safe task context.
    pub fn snapshot_values(&self) -> Arc<[u8]> {
        let values = match &self.storage {
            MapStorage::Array(values) => values.lock().clone(),
            MapStorage::Hash(_) => Vec::new(),
        };
        Arc::from(values)
    }

    /// Marks this map immutable to user updates.
    pub fn freeze(&self) {
        *self.frozen.lock() = true;
    }

    /// Creates an anonymous inode file for a newly allocated map.
    pub fn new_file(
        map_type: u32,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        flags: u32,
        cred: Arc<kcred::Cred>,
    ) -> KResult<Arc<VfsFile>> {
        Arc::new(Self::new(
            map_type,
            key_size,
            value_size,
            max_entries,
            flags,
        )?)
        .into_file(cred)
    }

    /// Wraps this map as an anonymous inode file.
    pub fn into_file(self: Arc<Self>, cred: Arc<kcred::Cred>) -> VfsResult<Arc<VfsFile>> {
        let fops: Arc<dyn FileOperations> = self.clone();
        AnonInodeFs::global().get_file(
            "bpf-map",
            fops,
            self,
            FMode::READ | FMode::WRITE,
            OpenFlags::empty(),
            cred,
        )
    }
}

/// Decodes a 4-byte little-endian array index key.
fn array_index(key: &[u8]) -> KResult<u32> {
    if key.len() != 4 {
        return Err(kerrno::KError::InvalidInput);
    }
    Ok(u32::from_le_bytes([key[0], key[1], key[2], key[3]]))
}

impl FileOperations for BpfMap {
    /// Implements `bpf_map_poll`.
    ///
    /// Linux delegates to the map type's `map_poll` and reports `EPOLLERR` when
    /// the type provides none (`kernel/bpf/syscall.c`). The map here is the
    /// minimal array map and implements no `map_poll`, so error is the whole
    /// answer — and `bpf_map_fops` does provide a poll operation, which is what
    /// `epoll_ctl` checks.
    fn poll(&self, _file: &VfsFile) -> Option<IoEvents> {
        Some(IoEvents::ERR)
    }
}

#[derive(Clone)]
enum BpfEntry {
    Dir(Arc<Inode>),
    Program(Arc<Inode>),
    Map(Arc<Inode>),
}

impl BpfEntry {
    fn inode(&self) -> Arc<Inode> {
        match self {
            Self::Dir(inode) | Self::Program(inode) | Self::Map(inode) => inode.clone(),
        }
    }
}

enum InodeKind {
    Dir(Mutex<HashMap<String, BpfEntry>>),
    Program(Arc<BpfProgram>),
    Map(Arc<BpfMap>),
}

struct Inode {
    node: SimpleFsNode,
    kind: InodeKind,
}

impl Inode {
    fn new_dir(fs: Arc<SimpleFs>, mode: NodePermission, uid: u32, gid: u32) -> Arc<Self> {
        Arc::new(Self {
            node: SimpleFsNode::new_with_owner(fs, NodeType::Directory, mode, uid, gid),
            kind: InodeKind::Dir(Mutex::new(HashMap::new())),
        })
    }

    fn new_program(
        fs: Arc<SimpleFs>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        program: Arc<BpfProgram>,
    ) -> Arc<Self> {
        Arc::new(Self {
            node: SimpleFsNode::new_with_owner(fs, NodeType::RegularFile, mode, uid, gid),
            kind: InodeKind::Program(program),
        })
    }

    fn new_map(
        fs: Arc<SimpleFs>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        map: Arc<BpfMap>,
    ) -> Arc<Self> {
        Arc::new(Self {
            node: SimpleFsNode::new_with_owner(fs, NodeType::RegularFile, mode, uid, gid),
            kind: InodeKind::Map(map),
        })
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, InodeKind::Dir(_))
    }

    fn as_dir(&self) -> VfsResult<&Mutex<HashMap<String, BpfEntry>>> {
        match &self.kind {
            InodeKind::Dir(entries) => Ok(entries),
            InodeKind::Program(_) | InodeKind::Map(_) => Err(VfsError::NotADirectory),
        }
    }

    fn as_program(&self) -> VfsResult<Arc<BpfProgram>> {
        match &self.kind {
            InodeKind::Program(program) => Ok(program.clone()),
            InodeKind::Dir(_) | InodeKind::Map(_) => Err(VfsError::IsADirectory),
        }
    }

    fn as_map(&self) -> VfsResult<Arc<BpfMap>> {
        match &self.kind {
            InodeKind::Map(map) => Ok(map.clone()),
            InodeKind::Dir(_) | InodeKind::Program(_) => Err(VfsError::IsADirectory),
        }
    }
}

/// A bpffs directory or pinned object node.
/// Resolves a bpffs-located program file into its program object: both an
/// anonymous program fd (private data is the [`BpfProgram`]) and a pinned
/// path (private data is the [`BpfNode`] wrapping the program inode)
/// resolve, so attach paths accept either form like Linux's
/// `bpf_prog_get()`.
pub fn program_from_file(file: &VfsFile) -> Option<Arc<BpfProgram>> {
    // An anonymous program fd carries the program as its file private data;
    // a pinned path's file carries no private data of its own — the location
    // node lives on the opened inode — so the fallback reads it from there.
    if let Some(program) = file.private_data_get::<BpfProgram>() {
        return Some(program);
    }
    let node = file.inode().private_data_get::<BpfNode>()?;
    node.program().ok()
}

pub struct BpfNode {
    fs: Arc<SimpleFs>,
    inode: Arc<Inode>,
}

impl BpfNode {
    fn new(fs: Arc<SimpleFs>, inode: Arc<Inode>) -> Arc<Self> {
        Arc::new(Self { fs, inode })
    }

    fn vfs_inode_for_entry(&self, entry: BpfEntry) -> Arc<VfsInode> {
        let inode = entry.inode();

        match entry {
            BpfEntry::Dir(_) => {
                BpfNode::new(self.fs.clone(), inode).into_vfs_inode(NodeFlags::empty())
            }
            BpfEntry::Program(_) | BpfEntry::Map(_) => {
                let node = BpfNode::new(self.fs.clone(), inode);
                node.into_vfs_inode(NodeFlags::NON_CACHEABLE)
            }
        }
    }

    fn into_vfs_inode(self: Arc<Self>, flags: NodeFlags) -> Arc<VfsInode> {
        let init = self.inode.node.inode_init();
        let is_dir = self.inode.is_dir();
        debug_assert_eq!(is_dir, init.node_type() == NodeType::Directory);
        let private_data: Arc<dyn core::any::Any + Send + Sync> = self.clone();
        let inode_operations: Arc<dyn InodeOperations> =
            Arc::new(BpfInodeOperations::new(self.clone()));
        let file_operations: Arc<dyn FileOperations> = Arc::new(BpfFileOperations::new(self));
        if is_dir {
            VfsInode::new_dir_with_operations(
                private_data,
                inode_operations,
                file_operations,
                flags,
                init,
            )
        } else {
            VfsInode::new_file_with_operations(
                private_data,
                inode_operations,
                file_operations,
                flags,
                init,
            )
        }
    }

    fn pin_program(
        &self,
        name: &str,
        program: Arc<BpfProgram>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
    ) -> VfsResult<()> {
        let inode = Inode::new_program(self.fs.clone(), mode, uid, gid, program);
        let mut entries = self.inode.as_dir()?.lock();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        entries.insert(name.into(), BpfEntry::Program(inode));
        Ok(())
    }

    fn pin_map(
        &self,
        name: &str,
        map: Arc<BpfMap>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
    ) -> VfsResult<()> {
        let inode = Inode::new_map(self.fs.clone(), mode, uid, gid, map);
        let mut entries = self.inode.as_dir()?.lock();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        entries.insert(name.into(), BpfEntry::Map(inode));
        Ok(())
    }

    fn program(&self) -> VfsResult<Arc<BpfProgram>> {
        self.inode.as_program()
    }

    fn map(&self) -> VfsResult<Arc<BpfMap>> {
        self.inode.as_map()
    }
}

struct BpfInodeOperations {
    node: Arc<BpfNode>,
}

impl BpfInodeOperations {
    fn new(node: Arc<BpfNode>) -> Self {
        Self { node }
    }
}

impl InodeOperations for BpfInodeOperations {
    fn directory_operations(&self) -> Option<&dyn InodeDirOperations> {
        if self.node.inode.is_dir() {
            Some(self)
        } else {
            None
        }
    }

    fn getattr(
        &self,
        idmap: &kvfs::MountIdmap,
        path: Option<&kvfs::Path>,
        request_mask: kvfs::GetattrRequestMask,
        query_flags: kvfs::GetattrQueryFlags,
    ) -> VfsResult<Metadata> {
        let mut metadata = self
            .node
            .inode
            .node
            .getattr(idmap, path, request_mask, query_flags)?;
        if let InodeKind::Dir(entries) = &self.node.inode.kind {
            metadata.size = entries.lock().len() as u64;
        }
        Ok(metadata)
    }

    fn setattr(
        &self,
        idmap: &kvfs::MountIdmap,
        dentry: &Dentry,
        update: MetadataUpdate,
    ) -> VfsResult<MetadataUpdate> {
        self.node.inode.node.setattr(idmap, dentry, update)
    }
}

impl InodeDirOperations for BpfInodeOperations {
    fn lookup(
        &self,
        _dir: &kvfs::VfsInode,
        dentry: &LockedDentry<'_>,
        _flags: kvfs::InodeLookupFlags,
    ) -> VfsResult<Option<Dentry>> {
        let name = dentry.name();
        let entry = self.node.inode.as_dir()?.lock().get(name).cloned();
        let Some(entry) = entry else {
            return Ok(None);
        };
        let inode = self.node.vfs_inode_for_entry(entry);
        dentry.instantiate_or_alias(inode)
    }

    fn mkdir(
        &self,
        _idmap: &kvfs::MountIdmap,
        dir_inode: &kvfs::VfsInode,
        dentry: &LockedDentry<'_>,
        mode: kvfs::Umode,
        cred: &kcred::Cred,
    ) -> VfsResult<()> {
        let name = dentry.name();
        let (mode, uid, gid) = inode_init_owner(dir_inode, mode, cred);
        let inode = Inode::new_dir(self.node.fs.clone(), mode.permission(), uid, gid);
        let entry = BpfEntry::Dir(inode.clone());
        let mut entries = self.node.inode.as_dir()?.lock();
        if entries.contains_key(name) {
            return Err(VfsError::AlreadyExists);
        }
        entries.insert(name.to_string(), entry.clone());
        drop(entries);
        let inode = self.node.vfs_inode_for_entry(entry);
        dentry.instantiate(inode)
    }

    fn link(
        &self,
        _old_dentry: &Dentry,
        _dir: &kvfs::VfsInode,
        _new_dentry: &LockedDentry<'_>,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotPermitted)
    }

    fn unlink(&self, _dir: &kvfs::VfsInode, dentry: &LockedDentry<'_>) -> VfsResult<()> {
        let name = dentry.name();
        let mut entries = self.node.inode.as_dir()?.lock();
        let entry = entries.get(name).ok_or(VfsError::NotFound)?;
        if let InodeKind::Dir(children) = &entry.inode().kind
            && !children.lock().is_empty()
        {
            return Err(VfsError::DirectoryNotEmpty);
        }
        entries.remove(name);
        Ok(())
    }

    fn rename(
        &self,
        _idmap: &kvfs::MountIdmap,
        _old_dir: &kvfs::VfsInode,
        _old_dentry: &LockedDentry<'_>,
        _new_dir: &kvfs::VfsInode,
        _new_dentry: &LockedDentry<'_>,
        _flags: kvfs::RenameFlags,
    ) -> VfsResult<()> {
        Err(VfsError::OperationNotPermitted)
    }
}

struct BpfFileOperations {
    node: Arc<BpfNode>,
}

impl BpfFileOperations {
    fn new(node: Arc<BpfNode>) -> Self {
        Self { node }
    }
}

impl FileOperations for BpfFileOperations {
    fn dir_operations(&self) -> Option<&dyn FileDirOperations> {
        if self.node.inode.is_dir() {
            Some(self)
        } else {
            None
        }
    }

    fn supports_read(&self) -> bool {
        self.node.inode.is_dir()
    }

    fn read(&self, _file: &VfsFile, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        if self.node.inode.is_dir() {
            Err(VfsError::IsADirectory)
        } else {
            Err(VfsError::InvalidInput)
        }
    }
}

impl FileDirOperations for BpfFileOperations {
    fn iterate_shared(&self, file: &VfsFile, ctx: &mut DirContext<'_>) -> VfsResult<usize> {
        let children: Vec<(String, Arc<Inode>)> = self
            .node
            .inode
            .as_dir()?
            .lock()
            .iter()
            .map(|(name, entry)| (name.clone(), entry.inode()))
            .collect();

        let current_metadata = file.path().metadata();
        let dotdot = {
            if let Some(parent) = file.path().parent() {
                let metadata = parent.metadata();
                (metadata.inode, metadata.mode.node_type())
            } else {
                (current_metadata.inode, current_metadata.mode.node_type())
            }
        };

        let total = 2 + children.len();
        let offset = ctx.pos();
        let start = offset as usize;
        if start >= total {
            return Ok(0);
        }

        let mut count = 0;
        for i in start..total {
            let (name, ino, node_type) = match i {
                0 => (
                    ".",
                    current_metadata.inode,
                    current_metadata.mode.node_type(),
                ),
                1 => ("..", dotdot.0, dotdot.1),
                j => {
                    let (name, inode) = &children[j - 2];
                    let init = inode.node.inode_init();
                    (name.as_str(), init.inode_number(), init.node_type())
                }
            };
            if !ctx.emit(name, ino, node_type, i as u64 + 1) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }
}

/// Creates a bpffs superblock.
///
/// Requires sleepable task context with IRQs/preemption enabled, outside
/// non-sleepable RCU and without locks needed by reclaim, I/O or filesystem
/// callbacks. Returns `NoMemory` if private-owner allocation fails. Nested
/// allocations retain their existing behavior.
pub fn new_bpffs(superblock_flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    new_bpffs_with_type(&FILE_SYSTEM_TYPE, superblock_flags)
}

fn new_bpffs_with_type(
    file_system_type: &'static kvfs::FileSystemType,
    superblock_flags: SuperBlockFlags,
) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(file_system_type, BPF_FS_MAGIC, superblock_flags, |fs| {
        let root = Inode::new_dir(fs.clone(), DIR_PERMISSION, 0, 0);
        Arc::new(move || {
            let node = BpfNode::new(fs.clone(), root.clone());
            node.into_vfs_inode(NodeFlags::empty())
        })
    })
}

/// Pins a BPF program in a resolved bpffs directory.
pub fn pin_program(
    parent: &kvfs::Path,
    name: &str,
    program: Arc<BpfProgram>,
    cred: &kcred::Cred,
) -> KResult<()> {
    parent.permission(
        kvfs::Permission::MAY_WRITE | kvfs::Permission::MAY_EXEC,
        cred,
    )?;
    parent.check_writable_mount()?;
    if !parent.is_dir() {
        return Err(VfsError::NotADirectory);
    }
    let dir = parent.downcast_node::<BpfNode>()?;
    let (mode, uid, gid) = inode_init_owner(
        &parent.inode(),
        kvfs::Umode::new(NodeType::RegularFile, PIN_PERMISSION),
        cred,
    );
    dir.pin_program(name, program, mode.permission(), uid, gid)?;
    // Drop any negative dentry cached by an earlier `access(F_OK)` probe so
    // the next path walk (chown/chmod, BPF_OBJ_GET) re-looks-up the new pin.
    parent.dentry().invalidate_cached_child(name)?;
    Ok(())
}

/// Returns the BPF program pinned at a resolved bpffs file location.
pub fn program_from_location(location: &kvfs::Path) -> KResult<Arc<BpfProgram>> {
    if !location.is_file() {
        return Err(VfsError::InvalidInput);
    }
    let file = location.downcast_node::<BpfNode>()?;
    file.program()
}

/// Pins a BPF map in a resolved bpffs directory.
pub fn pin_map(
    parent: &kvfs::Path,
    name: &str,
    map: Arc<BpfMap>,
    cred: &kcred::Cred,
) -> KResult<()> {
    parent.permission(
        kvfs::Permission::MAY_WRITE | kvfs::Permission::MAY_EXEC,
        cred,
    )?;
    parent.check_writable_mount()?;
    if !parent.is_dir() {
        return Err(VfsError::NotADirectory);
    }
    let dir = parent.downcast_node::<BpfNode>()?;
    let (mode, uid, gid) = inode_init_owner(
        &parent.inode(),
        kvfs::Umode::new(NodeType::RegularFile, PIN_PERMISSION),
        cred,
    );
    dir.pin_map(name, map, mode.permission(), uid, gid)?;
    // Drop any negative dentry cached by an earlier `access(F_OK)` probe so
    // the next path walk (chown/chmod, BPF_OBJ_GET) re-looks-up the new pin.
    parent.dentry().invalidate_cached_child(name)?;
    Ok(())
}

/// Returns the BPF map pinned at a resolved bpffs file location.
pub fn map_from_location(location: &kvfs::Path) -> KResult<Arc<BpfMap>> {
    if !location.is_file() {
        return Err(VfsError::InvalidInput);
    }
    let file = location.downcast_node::<BpfNode>()?;
    file.map()
}

/// Resolves a bpffs-located map file into its map object: an anonymous map fd
/// (private data is the [`BpfMap`]) or a pinned path (location node wraps the
/// map inode). Mirrors [`program_from_file`] for maps.
pub fn map_from_file(file: &VfsFile) -> Option<Arc<BpfMap>> {
    if let Some(map) = file.private_data_get::<BpfMap>() {
        return Some(map);
    }
    let node = file.inode().private_data_get::<BpfNode>()?;
    node.map().ok()
}

unittest::path_mod_test!(mod device_tests, "../ut-tests/device.rs");
unittest::path_mod_test!(mod map_tests, "../ut-tests/map.rs");

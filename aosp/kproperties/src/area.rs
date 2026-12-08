// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! bionic `prop_area`: the shared 1 MiB property region and its trie.
//!
//! # Format
//!
//! The area is a single 1 MiB byte region. The first [`HEADER`] bytes are the
//! area header; the rest is a bump-allocated data region holding `prop_bt` trie
//! nodes and `prop_info` records. All multi-byte fields are little-endian.
//! Trie offsets are relative to the data region start ([`HEADER`]); header
//! fields and the dirty-backup area are addressed by absolute file offset.
//!
//! ```text
//! absolute 0      bytes_used_   u32   bump pointer (data-relative)
//! absolute 4      serial_       u32   area serial, bumped on every set
//! absolute 8      magic         u32   PROP_AREA_MAGIC
//! absolute 12     version       u32   PROP_AREA_VERSION
//! absolute 128    data[0]       root prop_bt (20 bytes)
//! absolute 148    data[20]      dirty-backup area (PROP_VALUE_MAX bytes)
//! absolute 240    data[112]     first bump allocation
//! ```
//!
//! `prop_bt` (20 bytes): `namelen u32`, `prop u32` (offset of this node's
//! `prop_info`), `left u32`, `right u32`, `children u32`, then the name bytes.
//! Siblings are a binary search tree ordered by bionic's `cmp_prop_name`
//! (shorter names first, then bytewise). Each dot-separated name component is
//! one trie level.
//!
//! `prop_info`: `serial u32`, `value[92]`, then the full property name bytes.
//! The serial's high byte is the value length; bit 0 is the dirty bit; the low
//! 24 bits hold an even publication counter. A long (`ro.*`) value sets
//! [`LONG_FLAG`], stores the [`LONG_ERROR`] sentinel in `value`, and keeps a
//! positive relative offset to the real bytes at `value + 56`.
//!
//! # Publication protocol
//!
//! Readers (userspace, via the read-only mapping) never take a lock. A writer
//! fully writes a new node before linking it (Release fence), and updates an
//! existing value by backing it up, setting the dirty bit, writing the new
//! bytes, then publishing an even serial (SeqCst fences). This mirrors bionic
//! `SystemProperties::Update` and zeroemu's in-kernel property service.
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/properties.rs`
//! @ `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). The layout and
//! protocol are bionic's; this is a clean-room no_std adaptation.

use alloc::{sync::Arc, vec::Vec};
use core::{
    cmp::Ordering,
    sync::atomic::{Ordering as MemOrdering, fence},
};

use kcred::Cred;
use ksync::Mutex;
use kvfs::{NodePermission, VfsError, VfsFile, VfsResult};
use log::warn;

/// Size of the shared property area (1 MiB).
pub const AREA_SIZE: u64 = 1 << 20;
/// Absolute offset where the data region (trie) begins.
pub const HEADER: u64 = 128;
/// `PROP_AREA_MAGIC` ('PROP').
pub const MAGIC: u32 = 0x504f_5250;
/// `PROP_AREA_VERSION`.
pub const VERSION: u32 = 0xfc6e_d0ab;
/// Maximum inline property value length in bytes.
pub const PROP_VALUE_MAX: usize = 92;
/// `sizeof(prop_bt)`: namelen, prop, left, right, children.
pub const BT: u32 = 20;
/// `sizeof(prop_info)` without the trailing name: serial + value.
pub const INFO: u32 = 4 + PROP_VALUE_MAX as u32;
/// Serial flag marking a long value read via callback.
pub const LONG_FLAG: u32 = 1 << 16;
/// Sentinel value stored inline for a long property.
pub const LONG_ERROR: &[u8] = b"Must use __system_property_read_callback() to read\0";
/// Byte offset of the long-value relative pointer within `prop_info.value`.
const LONG_OFFSET_IN_VALUE: u32 = 56;
/// Upper bound on a long value read back by the kernel (matches zeroemu).
const LONG_READ_LIMIT: usize = 4096;

/// Property-service status: success.
pub const PROP_SUCCESS: u32 = 0;
/// Property-service status: `ro.*` already set.
pub const PROP_ERROR_READ_ONLY: u32 = 0x0b;
/// Property-service status: malformed name.
pub const PROP_ERROR_INVALID_NAME: u32 = 0x10;
/// Property-service status: malformed value or area full.
pub const PROP_ERROR_INVALID_VALUE: u32 = 0x14;

/// Round a byte count up to a 4-byte boundary.
fn align4(v: u32) -> u32 {
    (v + 3) & !3
}

/// bionic `cmp_prop_name`: shorter names sort first, then bytewise.
fn cmp_prop_name(a: &[u8], b: &[u8]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Whether `name` is a valid property name (bionic/zeroemu rules).
fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-@:".contains(&c))
}

/// Byte storage backing a [`PropArea`].
///
/// Implementations must read/write the same bytes that userspace maps, so the
/// publication fences order kernel writes against lock-free readers. Offsets
/// are absolute within the 1 MiB region.
pub trait PropStore: Send + Sync {
    /// Fill `buf` from `offset`, failing on out-of-bounds or short reads.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<()>;
    /// Write `buf` at `offset`, failing on out-of-bounds or short writes.
    fn write_at(&self, offset: u64, buf: &[u8]) -> VfsResult<()>;
}

/// In-memory backing for tests and early bring-up (no VFS required).
pub struct MemStore {
    bytes: Mutex<Vec<u8>>,
}

impl MemStore {
    /// A zeroed 1 MiB area.
    pub fn new() -> Self {
        let bytes = alloc::vec![0u8; AREA_SIZE as usize];
        Self {
            bytes: Mutex::new(bytes),
        }
    }
}

impl Default for MemStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PropStore for MemStore {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<()> {
        let guard = self.bytes.lock();
        let start = offset as usize;
        let end = start.checked_add(buf.len()).ok_or(VfsError::InvalidInput)?;
        let slice = guard.get(start..end).ok_or(VfsError::InvalidInput)?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> VfsResult<()> {
        let mut guard = self.bytes.lock();
        let start = offset as usize;
        let end = start.checked_add(buf.len()).ok_or(VfsError::InvalidInput)?;
        let slice = guard.get_mut(start..end).ok_or(VfsError::InvalidInput)?;
        slice.copy_from_slice(buf);
        Ok(())
    }
}

/// Production backing: a kernel-owned shmem file mapped read-only by readers.
pub struct FileStore {
    file: Arc<VfsFile>,
}

impl FileStore {
    /// Allocate and truncate a 1 MiB kernel shmem file.
    ///
    /// Requires sleepable task context with IRQs/preemption enabled (VFS
    /// create/open/truncate). The returned file is the object wiring publishes
    /// under `/dev/__properties__` and processes map read-only.
    pub fn new(cred: Arc<Cred>) -> VfsResult<Self> {
        let object = memfs::shmem::create_kernel_file(
            "kproperties",
            NodePermission::from_bits_truncate(0o600),
            cred.clone(),
        )?;
        let file = object.into_file(cred)?;
        file.truncate(AREA_SIZE)?;
        Ok(Self { file })
    }

    /// The backing file, for read-only mapping into readers.
    pub fn file(&self) -> Arc<VfsFile> {
        self.file.clone()
    }

    /// Wrap an already-created backing file sized to [`AREA_SIZE`].
    ///
    /// The wiring layer creates the file at `/dev/__properties__` (a devtmpfs
    /// content file, so the published node and the kernel's backing are the
    /// same inode) and hands it here. [`Self::new`] remains the standalone
    /// shmem-backed constructor for tests and alternative bring-up.
    pub fn from_file(file: Arc<VfsFile>) -> Self {
        Self { file }
    }
}

impl PropStore for FileStore {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<()> {
        let mut pos = offset;
        let mut filled = 0;
        while filled < buf.len() {
            let n = self.file.read_from(&mut buf[filled..], &mut pos)?;
            if n == 0 {
                // The area is preallocated to AREA_SIZE; a short read inside it
                // means the backing store is inconsistent, not a normal EOF.
                return Err(VfsError::InvalidInput);
            }
            filled += n;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> VfsResult<()> {
        let mut pos = offset;
        let mut written = 0;
        while written < buf.len() {
            let n = self.file.write_from(&buf[written..], &mut pos)?;
            if n == 0 {
                return Err(VfsError::InvalidInput);
            }
            written += n;
        }
        Ok(())
    }
}

/// Wake hook invoked after a publication so futex waiters re-check the serial.
///
/// The core does not resolve futex keys (that needs process/VMA context owned
/// by the wiring layer); it reports the absolute area offset that changed.
pub trait WakeHook: Send + Sync {
    /// Wake waiters on the shared futex at `offset` (absolute area offset).
    fn wake(&self, offset: u64);
}

/// No-op wake hook for tests and bring-up without futex wiring.
pub struct NoWake;

impl WakeHook for NoWake {
    fn wake(&self, _offset: u64) {}
}

/// Whether a trie search may allocate missing nodes.
#[derive(Clone, Copy, Eq, PartialEq)]
enum FindMode {
    /// Read-only navigation; missing nodes yield `None`.
    Lookup,
    /// Allocate and link missing nodes (writer holds the area lock).
    Insert,
}

/// The shared property area: trie storage plus a writer lock.
///
/// `set`/`get` serialize kernel-side access through `writer`; userspace readers
/// use the lock-free publication protocol on the mapped bytes instead.
pub struct PropArea<S: PropStore> {
    store: S,
    writer: Mutex<()>,
}

impl<S: PropStore> PropArea<S> {
    /// Initialize the header over an already-sized store.
    pub fn new(store: S) -> VfsResult<Self> {
        let area = Self {
            store,
            writer: Mutex::new(()),
        };
        // Reserve the root node (BT) and the dirty-backup area before the bump
        // pointer, exactly as bionic/zeroemu do.
        area.w32(0, BT + align4(PROP_VALUE_MAX as u32))?;
        area.w32(4, 0)?;
        area.w32(8, MAGIC)?;
        area.w32(12, VERSION)?;
        Ok(area)
    }

    /// The backing store (e.g. to obtain the [`FileStore`] file for mapping).
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Set a property, returning a property-service status code.
    ///
    /// Requires sleepable task context (the store may sleep and `writer` is a
    /// sleepable mutex). Not callable from IRQ/softirq or under a spinlock.
    pub fn set(&self, name: &str, value: &str, wake: &dyn WakeHook) -> u32 {
        if !is_valid_name(name) {
            return PROP_ERROR_INVALID_NAME;
        }
        let read_only = name.starts_with("ro.");
        if value.len() >= PROP_VALUE_MAX && !read_only {
            return PROP_ERROR_INVALID_VALUE;
        }

        let _guard = self.writer.lock();
        let existing = match self.find(name, &[], FindMode::Lookup) {
            Ok(found) => found,
            Err(error) => {
                warn!("kproperties: lookup {name} failed: {error:?}");
                return PROP_ERROR_INVALID_VALUE;
            }
        };
        match existing {
            Some(info) => {
                if read_only {
                    return PROP_ERROR_READ_ONLY;
                }
                if let Err(error) = self.update(info, value) {
                    warn!("kproperties: update {name} failed: {error:?}");
                    return PROP_ERROR_INVALID_VALUE;
                }
                wake.wake(Self::data(info));
            }
            None => match self.find(name, value.as_bytes(), FindMode::Insert) {
                Ok(Some(_)) => {}
                Ok(None) => return PROP_ERROR_INVALID_VALUE, // area full
                Err(error) => {
                    warn!("kproperties: insert {name} failed: {error:?}");
                    return PROP_ERROR_INVALID_VALUE;
                }
            },
        }

        // Bump the area serial so __system_property_wait(nullptr) wakes.
        if let Err(error) = self.bump_area_serial() {
            warn!("kproperties: area serial bump failed: {error:?}");
            return PROP_ERROR_INVALID_VALUE;
        }
        wake.wake(4);
        PROP_SUCCESS
    }

    /// Read a property's value bytes, or `None` if it is unset.
    ///
    /// Kernel-side reads serialize with writers; userspace readers instead use
    /// the lock-free mapped area. Requires sleepable task context.
    pub fn get(&self, name: &str) -> VfsResult<Option<Vec<u8>>> {
        let _guard = self.writer.lock();
        let Some(info) = self.find(name, &[], FindMode::Lookup)? else {
            return Ok(None);
        };
        let serial = self.r32(Self::data(info))?;
        let bytes = if serial & LONG_FLAG != 0 {
            let rel = self.r32(Self::data(info + 4 + LONG_OFFSET_IN_VALUE))?;
            let mut at = Self::data(info.wrapping_add(rel));
            let mut value = Vec::new();
            loop {
                let byte = self.rbytes(at, 1)?;
                if byte[0] == 0 || value.len() > LONG_READ_LIMIT {
                    break;
                }
                value.push(byte[0]);
                at += 1;
            }
            value
        } else {
            self.rbytes(Self::data(info + 4), (serial >> 24) as usize)?
        };
        Ok(Some(bytes))
    }

    /// In-place update following bionic's dirty-bit publication protocol.
    fn update(&self, info: u32, value: &str) -> VfsResult<()> {
        let serial_off = Self::data(info);
        // Back up the old value so a reader that sees the dirty bit can recover
        // it (bionic keeps the backup at data[BT]).
        let old = self.rbytes(Self::data(info + 4), PROP_VALUE_MAX)?;
        self.wbytes(Self::data(BT), &old)?;
        fence(MemOrdering::SeqCst);
        let dirty = self.r32(serial_off)? | 1;
        self.w32(serial_off, dirty)?;
        let mut padded = alloc::vec![0u8; PROP_VALUE_MAX];
        let bytes = value.as_bytes();
        padded[..bytes.len()].copy_from_slice(bytes);
        self.wbytes(Self::data(info + 4), &padded)?;
        fence(MemOrdering::SeqCst);
        // Publish an even counter (dirty bit cleared) with the new length.
        let published = ((value.len() as u32) << 24) | ((dirty + 1) & 0x00ff_ffff);
        self.w32(serial_off, published)
    }

    fn bump_area_serial(&self) -> VfsResult<()> {
        fence(MemOrdering::SeqCst);
        let serial = self.r32(4)?;
        self.w32(4, serial.wrapping_add(1))
    }

    /// Navigate/insert one dot-separated name down the trie.
    fn find(&self, name: &str, value: &[u8], mode: FindMode) -> VfsResult<Option<u32>> {
        let mut cur = 0u32; // root node
        for part in name.split('.') {
            if part.is_empty() {
                return Ok(None);
            }
            let children = Self::data(cur) + 16;
            let root = self.r32(children)?;
            let root = if root == 0 {
                if mode != FindMode::Insert {
                    return Ok(None);
                }
                let Some(node) = self.new_bt(part.as_bytes())? else {
                    return Ok(None);
                };
                self.link(children, node)?;
                node
            } else {
                root
            };
            let Some(found) = self.find_bt(root, part.as_bytes(), mode)? else {
                return Ok(None);
            };
            cur = found;
        }
        let slot = Self::data(cur) + 4;
        let info = self.r32(slot)?;
        if info != 0 {
            return Ok(Some(info));
        }
        if mode != FindMode::Insert {
            return Ok(None);
        }
        let Some(record) = self.new_info(name.as_bytes(), value)? else {
            return Ok(None);
        };
        self.link(slot, record)?;
        Ok(Some(record))
    }

    /// Binary-search siblings at one trie level, optionally inserting.
    fn find_bt(&self, mut cur: u32, name: &[u8], mode: FindMode) -> VfsResult<Option<u32>> {
        loop {
            let node_name = self.bt_name(cur)?;
            let ord = cmp_prop_name(name, &node_name);
            if ord == Ordering::Equal {
                return Ok(Some(cur));
            }
            let slot = Self::data(cur) + if ord == Ordering::Less { 8 } else { 12 };
            let next = self.r32(slot)?;
            if next != 0 {
                cur = next;
                continue;
            }
            if mode != FindMode::Insert {
                return Ok(None);
            }
            let Some(node) = self.new_bt(name)? else {
                return Ok(None);
            };
            self.link(slot, node)?;
            return Ok(Some(node));
        }
    }

    /// Bump-allocate `size` bytes in the data region; `None` when full.
    fn alloc(&self, size: u32) -> VfsResult<Option<u32>> {
        let used = self.r32(0)?;
        let aligned = align4(size);
        if used as u64 + aligned as u64 > AREA_SIZE - HEADER {
            return Ok(None);
        }
        self.w32(0, used + aligned)?;
        Ok(Some(used))
    }

    /// Allocate and write a `prop_bt` node (linking is the caller's job).
    fn new_bt(&self, name: &[u8]) -> VfsResult<Option<u32>> {
        let Some(off) = self.alloc(BT + name.len() as u32 + 1)? else {
            return Ok(None);
        };
        self.w32(Self::data(off), name.len() as u32)?;
        self.wbytes(Self::data(off + BT), name)?;
        Ok(Some(off))
    }

    /// Allocate and write a `prop_info` record, inline or long.
    fn new_info(&self, name: &[u8], value: &[u8]) -> VfsResult<Option<u32>> {
        if value.len() >= PROP_VALUE_MAX {
            // A long (read-only) value lives after its record; the record points
            // to it with a positive offset relative to itself (bionic's order).
            let Some(info) = self.alloc(INFO + name.len() as u32 + 1)? else {
                return Ok(None);
            };
            let Some(long) = self.alloc(value.len() as u32 + 1)? else {
                return Ok(None);
            };
            self.wbytes(Self::data(long), value)?;
            let serial = ((LONG_ERROR.len() as u32 - 1) << 24) | LONG_FLAG;
            self.w32(Self::data(info), serial)?;
            self.wbytes(Self::data(info + 4), LONG_ERROR)?;
            self.w32(
                Self::data(info + 4 + LONG_OFFSET_IN_VALUE),
                long.wrapping_sub(info),
            )?;
            self.wbytes(Self::data(info + INFO), name)?;
            return Ok(Some(info));
        }
        let Some(info) = self.alloc(INFO + name.len() as u32 + 1)? else {
            return Ok(None);
        };
        self.w32(Self::data(info), (value.len() as u32) << 24)?;
        self.wbytes(Self::data(info + 4), value)?;
        self.wbytes(Self::data(info + INFO), name)?;
        Ok(Some(info))
    }

    fn bt_name(&self, off: u32) -> VfsResult<Vec<u8>> {
        let len = self.r32(Self::data(off))? as usize;
        self.rbytes(Self::data(off + BT), len)
    }

    /// Link a fully-written node: Release fence orders the node's contents
    /// before the link becomes visible to lock-free readers.
    fn link(&self, slot: u64, target: u32) -> VfsResult<()> {
        fence(MemOrdering::Release);
        self.w32(slot, target)
    }

    fn data(off: u32) -> u64 {
        HEADER + off as u64
    }

    fn r32(&self, off: u64) -> VfsResult<u32> {
        let mut buf = [0u8; 4];
        self.store.read_at(off, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    fn w32(&self, off: u64, value: u32) -> VfsResult<()> {
        self.store.write_at(off, &value.to_le_bytes())
    }

    fn wbytes(&self, off: u64, bytes: &[u8]) -> VfsResult<()> {
        self.store.write_at(off, bytes)
    }

    fn rbytes(&self, off: u64, len: usize) -> VfsResult<Vec<u8>> {
        let mut buf = alloc::vec![0u8; len];
        self.store.read_at(off, &mut buf)?;
        Ok(buf)
    }
}

impl PropArea<FileStore> {
    /// Allocate a shmem-backed area and initialize its header.
    ///
    /// Requires sleepable task context (VFS create/open/truncate).
    pub fn new_file(cred: Arc<Cred>) -> VfsResult<Self> {
        Self::new(FileStore::new(cred)?)
    }
}

unittest::path_mod_test!(tests, "../ut-tests/area.rs");

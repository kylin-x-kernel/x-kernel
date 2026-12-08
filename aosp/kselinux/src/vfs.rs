// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! selinuxfs VFS projection (`/sys/fs/selinux`, fs_type `selinuxfs`).
//!
//! A synthetic `SimpleFs` whose directory/file operations forward to the
//! personality data plane (`selinuxfs_lookup` / `children` / `mode` / `read` /
//! `write` / `transact`). Android's init mounts this filesystem itself; the
//! kernel only registers the type. Permissive milestone: the data plane never
//! denies access.
//!
//! Transaction files (`context`, `access`, `create`, `member`, `relabel`,
//! `user`) are write-then-read: a write computes the reply and a read returns
//! it. The reply is held per inode (a single mutex) rather than per open file;
//! init's first-stage policy load is single-threaded, so this is sufficient for
//! bring-up. Per-open reply storage is a later refinement.
//!
//! The `load` node is the exception: one write carries the whole binary
//! policydb (several MiB), so it uses [`PolicyLoadFile`]'s unbounded
//! complete-write transport instead of the 4 KiB-bounded `CommandFile`.

use alloc::{borrow::Cow, string::String, sync::Arc, vec::Vec};
use core::any::Any;

use iov_iter::IovIterSource;
use kalloc::UsageKind;
use kalloc_types::KBox;
use ksync::Mutex;
use kvfs::{
    CommandFile, Dentry, FileSystemType, FsContext, FsContextOperations, Kiocb, MmapMapper, Path,
    SimpleDir, SimpleDirLookup, SimpleDirOps, SimpleFile, SimpleFileOperation, SimpleFileOps,
    SimpleFs, SimpleFsNode, SuperBlock, SuperBlockFlags, VfsError, VfsFile, VfsResult,
    get_tree_nodev,
};
use memaddr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange, VirtAddr};

use crate::selinuxfs::{self, ROOT};

const S_IFDIR: u32 = 0o040000;
const S_IFMT: u32 = 0o170000;
const SELINUXFS_MAGIC: u32 = 0xF97C_FF8C;

/// The selinuxfs `status` node: a read-only `selinux_kernel_status` page.
///
/// libselinux's `selinux_status_open()` mmaps this page (`PROT_READ`,
/// `MAP_PRIVATE`) and polls it for enforcing/policyload/seqcount changes. A
/// synthetic SimpleFile has no page backing, so the node is backed by a real
/// kernel page (Linux `sel_make_status_page`): the kernel writes status updates
/// to the page's kernel VA and userspace maps the same physical page read-only.
/// Rejecting mmap (ENODEV) forces libselinux down a fallback path that opens a
/// `NETLINK_SELINUX` socket; that fallback is not what the primary path needs,
/// so the page-backed mmap is the Linux-faithful behaviour.
struct StatusFile {
    node: SimpleFsNode,
    ino: u64,
}

/// The single page backing every `status` mapping. Allocated lazily on the first
/// mmap and never freed (a kernel-lifetime singleton, like Linux's status page).
struct StatusPage {
    /// Kernel virtual address the personality writes status updates to.
    kernel_va: usize,
    /// Physical address userspace maps read-only.
    phys: PhysAddr,
}

/// Keeps a `status` mapping's backing alive. The page itself is owned by
/// [`STATUS_PAGE`] for the kernel's lifetime, so dropping a mapping's owner does
/// not free it; this token only satisfies `map_physical_owned`'s ownership API.
struct StatusPageOwner;

static STATUS_PAGE: Mutex<Option<StatusPage>> = Mutex::new(None);

/// Allocates the status page on first use and seeds it with `status`, returning
/// the physical address and an ownership token for `map_physical_owned`.
fn status_page_ensure(status: &[u8]) -> VfsResult<(PhysAddr, Arc<dyn Any + Send + Sync>)> {
    let mut guard = STATUS_PAGE.lock();
    if guard.is_none() {
        let va = kalloc::global_allocator()
            .alloc_pages(1, PAGE_SIZE_4K, UsageKind::Global)
            .map_err(|_| VfsError::NoMemory)?;
        // SAFETY: `va` is a freshly allocated, exclusively owned base page; it is
        // zeroed before any user mapping can observe it.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, PAGE_SIZE_4K) };
        let phys = khal::mem::v2p(VirtAddr::from_usize(va));
        *guard = Some(StatusPage {
            kernel_va: va,
            phys,
        });
    }
    let Some(page) = guard.as_ref() else {
        // Unreachable: the branch above installs the page when absent.
        return Err(VfsError::NoMemory);
    };
    // SAFETY: the page is live and exclusively kernel-owned; `status` is at most
    // STATUS_LEN (20) bytes, far inside the base page.
    unsafe {
        core::ptr::copy_nonoverlapping(status.as_ptr(), page.kernel_va as *mut u8, status.len());
    }
    Ok((page.phys, Arc::new(StatusPageOwner)))
}

/// Mirrors a status update into the mapped page, if any mapping has allocated it.
/// Called under the personality lock after `state.status` changes; takes only the
/// page lock (no personality lock), so the lock order stays personality → page.
pub(crate) fn status_page_sync(status: &[u8]) {
    let guard = STATUS_PAGE.lock();
    if let Some(page) = guard.as_ref() {
        // SAFETY: the page is live and kernel-owned; `status` is at most
        // STATUS_LEN bytes, inside the base page.
        unsafe {
            core::ptr::copy_nonoverlapping(
                status.as_ptr(),
                page.kernel_va as *mut u8,
                status.len(),
            );
        }
    }
}

impl StatusFile {
    fn new(fs: Arc<SimpleFs>, ino: u64) -> Arc<Self> {
        let node = SimpleFsNode::new(
            fs,
            kvfs::NodeType::RegularFile,
            kvfs::NodePermission::from_bits_truncate(0o444),
        );
        Arc::new(Self { node, ino })
    }

    fn inode(self: &Arc<Self>) -> Arc<kvfs::VfsInode> {
        kvfs::VfsInode::new_file_with_flags(
            self.clone(),
            kvfs::NodeFlags::NON_CACHEABLE,
            self.node.inode_init(),
        )
    }
}

impl kvfs::InodeOperations for StatusFile {
    fn getattr(
        &self,
        idmap: &kvfs::MountIdmap,
        path: Option<&Path>,
        request_mask: kvfs::GetattrRequestMask,
        query_flags: kvfs::GetattrQueryFlags,
    ) -> VfsResult<kvfs::Metadata> {
        self.node.getattr(idmap, path, request_mask, query_flags)
    }

    fn setattr(
        &self,
        idmap: &kvfs::MountIdmap,
        dentry: &Dentry,
        update: kvfs::MetadataUpdate,
    ) -> VfsResult<kvfs::MetadataUpdate> {
        self.node.setattr(idmap, dentry, update)
    }
}

impl kvfs::FileOperations for StatusFile {
    fn open(
        self: Arc<Self>,
        _inode: &kvfs::VfsInode,
        _file: &mut kvfs::VfsFileBuilder,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn supports_read(&self) -> bool {
        true
    }

    fn read(&self, _file: &VfsFile, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let data = crate::selinuxfs_read(self.ino)?;
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let data = &data[offset as usize..];
        let count = data.len().min(buf.len());
        buf[..count].copy_from_slice(&data[..count]);
        Ok(count)
    }

    fn mmap(&self, _file: &VfsFile, mapper: &mut dyn MmapMapper) -> VfsResult<()> {
        // Snapshot the current status under the personality lock, then release it
        // before taking the page lock (lock order: personality → page).
        let status = crate::status_snapshot();
        let (phys, owner) = status_page_ensure(&status)?;
        let range = PhysAddrRange::from_start_size(phys, PAGE_SIZE_4K);
        mapper.map_physical_owned(range, owner)
    }
}

/// The selinuxfs `load` node: one write carries the whole binary policydb
/// (Android's precompiled_sepolicy is several MiB). `CommandFile` bounds a
/// command to 4 KiB, which rejects the policy with EFBIG, so `load` uses this
/// unbounded complete-write transport instead. Allocation is fallible; there
/// is no arbitrary size cap (Linux's selinuxfs load accepts the whole image).
struct PolicyLoadFile {
    ino: u64,
}

impl SimpleFileOps for PolicyLoadFile {
    fn read_all(&self) -> VfsResult<Cow<'_, [u8]>> {
        // `load` is write-only; reads yield no content.
        Ok(Cow::Borrowed(&[]))
    }

    fn write(&self, _file: &VfsFile, data: &[u8], _offset: u64) -> VfsResult<usize> {
        crate::selinuxfs_write(self.ino, data)
    }

    fn write_iter(&self, iocb: &mut Kiocb<'_>, iter: &mut IovIterSource<'_>) -> VfsResult<usize> {
        let count = iter.count();
        if count == 0 {
            return Ok(0);
        }
        let mut image = Vec::new();
        image
            .try_reserve_exact(count)
            .map_err(|_| VfsError::NoMemory)?;
        image.resize(count, 0);
        let mut copied = 0;
        while copied < count {
            match iter.copy_from_iter(&mut image[copied..]) {
                Ok(read) if read != 0 => copied += read,
                Ok(_) => {
                    iter.revert(copied)?;
                    return Err(VfsError::BadAddress);
                }
                Err(error) => {
                    iter.revert(copied)?;
                    return Err(error);
                }
            }
        }
        let written = match crate::selinuxfs_write(self.ino, &image) {
            Ok(written) => written,
            Err(error) => {
                iter.revert(count)?;
                return Err(error);
            }
        };
        iter.revert(count - written)?;
        iocb.advance(written);
        Ok(written)
    }
}

/// A selinuxfs directory keyed by its personality inode number.
struct SelinuxDir {
    ino: u64,
    fs: Arc<SimpleFs>,
}

impl SimpleDirOps for SelinuxDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let names = crate::selinuxfs_children(self.ino).unwrap_or_default();
        Ok(KBox::new(names.into_iter().map(|(n, _)| Cow::Owned(n)))?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let ino = crate::selinuxfs_lookup(self.ino, name).ok_or(VfsError::NotFound)?;
        let mode = crate::selinuxfs_mode(ino).ok_or(VfsError::NotFound)?;
        if mode & S_IFMT == S_IFDIR {
            return Ok(lookup.dir(
                name,
                SimpleDir::new_maker(
                    self.fs.clone(),
                    Arc::new(SelinuxDir {
                        ino,
                        fs: self.fs.clone(),
                    }),
                ),
            ));
        }
        let fname = String::from(name);
        if fname == "load" {
            return lookup.file(
                name,
                SimpleFile::new_regular(self.fs.clone(), PolicyLoadFile { ino }),
            );
        }
        if fname == "status" {
            return Ok(lookup.file_from_inode(name, StatusFile::new(self.fs.clone(), ino).inode()));
        }
        let reply: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let is_txn = selinuxfs::is_transaction(&fname);
        lookup.file(
            name,
            SimpleFile::new_regular(
                self.fs.clone(),
                CommandFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        if is_txn {
                            Ok(Some(reply.lock().clone().unwrap_or_default()))
                        } else {
                            crate::selinuxfs_read(ino).map(Some)
                        }
                    }
                    SimpleFileOperation::Write { data, .. } => {
                        if is_txn {
                            let out = crate::selinuxfs_transact(&fname, data)?;
                            *reply.lock() = Some(out);
                            Ok(None)
                        } else {
                            crate::selinuxfs_write(ino, data)?;
                            Ok(None)
                        }
                    }
                }),
            ),
        )
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &Path,
    _lookup_pwd: &Path,
) -> VfsResult<Arc<SuperBlock>> {
    get_tree_nodev(context, |file_system_type, flags| {
        SimpleFs::new_with_superblock_flags(file_system_type, SELINUXFS_MAGIC, flags, |fs| {
            SimpleDir::new_maker(
                fs.clone(),
                Arc::new(SelinuxDir {
                    ino: ROOT,
                    fs: fs.clone(),
                }),
            )
        })
    })
}

static FS_CONTEXT_OPERATIONS: FsContextOperations = FsContextOperations::new(get_tree);

fn init_fs_context(context: &mut FsContext<'_>) -> VfsResult<()> {
    context.set_operations(&FS_CONTEXT_OPERATIONS);
    Ok(())
}

/// Registered selinuxfs filesystem type (nodev; init mounts it).
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev("selinuxfs", init_fs_context);

/// Registers the selinuxfs type. Called from the crate's linker init entry.
pub fn register() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("selinuxfs type must register once");
}

/// Creates a selinuxfs superblock (used by tests and boot mounting helpers).
pub fn new_selinuxfs(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(&FILE_SYSTEM_TYPE, SELINUXFS_MAGIC, flags, |fs| {
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(SelinuxDir {
                ino: ROOT,
                fs: fs.clone(),
            }),
        )
    })
}

unittest::path_mod_test!(vfs_tests, "../ut-tests/vfs.rs");

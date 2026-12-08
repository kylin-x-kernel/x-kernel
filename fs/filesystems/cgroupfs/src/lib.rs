// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Linux cgroup v1 filesystem (`mount -t cgroup -o <controller> none <path>`).
//!
//! Android 12's libprocessgroup mounts cgroup v1 controllers (cpuset, cpuacct,
//! blkio, freezer, schedtune) alongside cgroup v2. X-Kernel's canonical
//! hierarchy is cgroup v2 (`cgroup2fs`); this crate provides the v1 mount ABI
//! so init/libprocessgroup do not abort with ENODEV.
//!
//! # Bring-up scope
//!
//! Each mount owns a private in-memory directory tree. Directories expose
//! `tasks` / `cgroup.procs` (pid list read/write) plus the common controller
//! files. Writes to controller files are accepted and reads return sane
//! defaults; actual resource accounting stays in the v2 hierarchy. This is
//! enough for init to set up process groups and continue booting. It is NOT a
//! faithful v1 controller implementation.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use kalloc_types::KBox;
use ksync::Mutex;
use kvfs::{
    CommandFile, Dentry, FileSystemType, FsContext, FsContextOperations, SimpleDir, SimpleDirLookup,
    SimpleDirOps, SimpleFile, SimpleFileOperation, SimpleFs, SuperBlock, SuperBlockFlags, Umode,
    VfsError, VfsInode, VfsResult, get_tree_nodev,
};

const CGROUPFS_MAGIC: u32 = 0x0027_e0eb;

/// One cgroup v1 directory in a mount's private tree.
struct CgroupNode {
    children: Mutex<BTreeMap<String, Arc<CgroupNode>>>,
    procs: Mutex<Vec<u32>>,
    is_root: bool,
}

impl CgroupNode {
    fn new(is_root: bool) -> Arc<Self> {
        Arc::new(Self {
            children: Mutex::new(BTreeMap::new()),
            procs: Mutex::new(Vec::new()),
            is_root,
        })
    }
}

/// Controller / core files exposed in every cgroup v1 directory.
const FILES: &[&str] = &[
    "tasks",
    "cgroup.procs",
    "notify_on_release",
    "cpuset.cpus",
    "cpuset.mems",
    "cpuset.effective_cpus",
    "cpuset.effective_mems",
    "cpuacct.usage",
    "cpuacct.stat",
    "blkio.weight",
    "freezer.state",
    "schedtune.boost",
    "schedtune.prefer_idle",
    "cgroup.clone_children",
];

fn default_content(name: &str) -> &'static str {
    match name {
        "cpuset.cpus" | "cpuset.effective_cpus" => "0-3\n",
        "cpuset.mems" | "cpuset.effective_mems" => "0\n",
        "cpuacct.usage" => "0\n",
        "cpuacct.stat" => "user 0\nsystem 0\n",
        "blkio.weight" => "500\n",
        "freezer.state" => "THAWED\n",
        "schedtune.boost" => "0\n",
        "schedtune.prefer_idle" => "0\n",
        "notify_on_release" | "cgroup.clone_children" => "0\n",
        _ => "",
    }
}

struct CgroupDir {
    fs: Arc<SimpleFs>,
    node: Arc<CgroupNode>,
}

impl CgroupDir {
    fn file_dentry(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        let node = self.node.clone();
        let fname = String::from(name);
        let is_procs = fname == "tasks" || fname == "cgroup.procs";
        lookup.file(
            name,
            SimpleFile::new_regular(
                self.fs.clone(),
                CommandFile::new(move |req| match req {
                    SimpleFileOperation::Read => {
                        if is_procs {
                            let procs = node.procs.lock();
                            let mut out = String::new();
                            for pid in procs.iter() {
                                out.push_str(&format!("{pid}\n"));
                            }
                            Ok(Some(out.into_bytes()))
                        } else {
                            Ok(Some(default_content(&fname).as_bytes().to_vec()))
                        }
                    }
                    SimpleFileOperation::Write { data, .. } => {
                        if is_procs {
                            let text = core::str::from_utf8(data)
                                .map_err(|_| VfsError::InvalidInput)?;
                            let pid: u32 = text
                                .trim()
                                .parse()
                                .map_err(|_| VfsError::InvalidInput)?;
                            let mut procs = node.procs.lock();
                            if !procs.contains(&pid) {
                                procs.push(pid);
                            }
                        }
                        // Controller writes are accepted as no-ops (bring-up).
                        Ok(None)
                    }
                }),
            ),
        )
    }
}

impl SimpleDirOps for CgroupDir {
    fn child_names<'a>(&'a self) -> VfsResult<KBox<dyn Iterator<Item = Cow<'a, str>> + 'a>> {
        let children = self.node.children.lock();
        let mut names: Vec<Cow<'a, str>> = children.keys().map(|n| Cow::Owned(n.clone())).collect();
        for f in FILES {
            names.push(Cow::Borrowed(f));
        }
        if self.node.is_root {
            names.push(Cow::Borrowed("release_agent"));
        }
        Ok(KBox::new(names.into_iter())?)
    }

    fn lookup_child(&self, lookup: SimpleDirLookup<'_>, name: &str) -> VfsResult<Dentry> {
        if let Some(child) = self.node.children.lock().get(name).cloned() {
            return Ok(lookup.dir(
                name,
                SimpleDir::new_maker(
                    self.fs.clone(),
                    Arc::new(CgroupDir {
                        fs: self.fs.clone(),
                        node: child,
                    }),
                ),
            ));
        }
        if FILES.contains(&name) || (self.node.is_root && name == "release_agent") {
            return self.file_dentry(lookup, name);
        }
        Err(VfsError::NotFound)
    }

    fn mkdir(
        &self,
        _dir: &VfsInode,
        name: &str,
        mode: Umode,
        _cred: &kcred::Cred,
    ) -> VfsResult<Arc<VfsInode>> {
        let child = CgroupNode::new(false);
        self.node
            .children
            .lock()
            .insert(name.to_string(), child.clone());
        let _ = mode;
        Ok(SimpleDir::new_inode_with_owner(
            self.fs.clone(),
            Arc::new(CgroupDir {
                fs: self.fs.clone(),
                node: child,
            }),
            kvfs::NodePermission::from_bits_truncate(0o755),
            0,
            0,
        ))
    }

    fn rmdir(&self, _dir: &VfsInode, victim: &kvfs::LockedDentry<'_>) -> VfsResult<()> {
        self.node
            .children
            .lock()
            .remove(victim.name())
            .map(|_| ())
            .ok_or(VfsError::NotFound)
    }

    fn supports_dentry_cache(&self) -> bool {
        false
    }
}

fn get_tree(
    context: &mut FsContext<'_>,
    _lookup_root: &kvfs::Path,
    _lookup_pwd: &kvfs::Path,
) -> VfsResult<Arc<SuperBlock>> {
    get_tree_nodev(context, |file_system_type, flags| {
        SimpleFs::new_with_superblock_flags(file_system_type, CGROUPFS_MAGIC, flags, |fs| {
            SimpleDir::new_maker(
                fs.clone(),
                Arc::new(CgroupDir {
                    fs: fs.clone(),
                    node: CgroupNode::new(true),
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

/// Registered cgroup v1 filesystem type (nodev; libprocessgroup mounts it).
pub static FILE_SYSTEM_TYPE: FileSystemType = FileSystemType::nodev("cgroup", init_fs_context);

/// Creates a cgroup v1 superblock (tests / boot helpers).
pub fn new_cgroupfs(flags: SuperBlockFlags) -> VfsResult<Arc<SuperBlock>> {
    SimpleFs::new_with_superblock_flags(&FILE_SYSTEM_TYPE, CGROUPFS_MAGIC, flags, |fs| {
        SimpleDir::new_maker(
            fs.clone(),
            Arc::new(CgroupDir {
                fs: fs.clone(),
                node: CgroupNode::new(true),
            }),
        )
    })
}

/// Registers the cgroup v1 type. Called from the crate's linker init entry.
pub fn register() {
    #[expect(
        clippy::expect_used,
        reason = "CG-021-no-panic-on-reachable-failure: each statically named filesystem is \
                  registered once by its unique linker initialization entry"
    )]
    kvfs::register_filesystem(&FILE_SYSTEM_TYPE).expect("cgroup type must register once");
}

// NOTE: cgroup2fs already registers the `cgroup` v1-compat alias
// (V1_COMPAT_FILE_SYSTEM_TYPE). This crate must NOT register a second
// `cgroup` type (double registration panics at boot). Kept as a reference
// implementation; not linked into the kernel.
#[cfg(any())]
#[macros::register_init]
fn register_cgroupfs() {
    register();
}

unittest::path_mod_test!(tests, "../ut-tests/cgroupfs.rs");
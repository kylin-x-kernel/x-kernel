// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Boot wiring: publish the area, wake futex waiters, serve the socket.
//!
//! This is the integration layer the core crate deliberately leaves open
//! (see `WIRING.md`). It runs as a late-init callback once the virtual
//! filesystems and network are ready:
//!
//! 1. Create `/dev/__properties__` as a devtmpfs content file and size it to
//!    [`AREA_SIZE`]. The published node and the kernel's [`FileStore`] backing
//!    are the same inode, so a process that opens the node read-only and mmaps
//!    it sees exactly the bytes the kernel publishes (bionic
//!    `__system_property_area_init`).
//! 2. Install a [`WakeHook`] that resolves the changed area offset to a shared
//!    [`FutexKey`] and wakes waiters, so `__system_property_wait` returns.
//! 3. Bind `/dev/socket/property_service` (AF_UNIX SOCK_STREAM) and feed each
//!    connection's bytes to [`PropertyService::handle`], writing replies back.
//! 4. Preload any visible `build.prop`-style files.
//!
//! # Execution context
//!
//! [`start`] runs in sleepable task context (VFS create/open/truncate, socket
//! bind). The accept/serve loops run on spawned kernel threads. The wake hook
//! is called under the area writer lock and only takes kfutex bucket locks; it
//! never re-acquires a kproperties lock (lock order: area writer → futex
//! bucket).

use alloc::{string::ToString, sync::Arc, vec::Vec};

use kalloc_types::KBox;
use kfutex::{FutexKey, global_table};
use knet::{
    AcceptOptions, RecvOptions, SendOptions, Socket, SocketAddrEx, SocketOps,
    options::PeerCredentials,
    unix::{StreamTransport, UnixAddr, UnixDomainSocket, UnixSocketType},
};
use kvfs::{Filename, NodePermission, VfsResult};
use linux_raw_sys::general::{O_CREAT, O_EXCL, O_RDONLY, O_RDWR};
use log::{info, warn};
use memaddr::PAGE_SIZE_4K;
use memspace::VmObjectId;

use crate::{AREA_SIZE, FileStore, PropArea, PropertyService, WakeHook};

/// The shared area node bionic maps read-only.
const PROPERTIES_PATH: &str = "/dev/__properties__";
/// The property-service control socket.
const SERVICE_PATH: &str = "/dev/socket/property_service";
/// Socket directory shared with logd and other kernel services.
const SOCKET_DIR: &str = "/dev/socket";
/// build.prop-style files preloaded when visible at boot.
const PROP_FILES: [&str; 5] = [
    "/system/build.prop",
    "/vendor/build.prop",
    "/product/build.prop",
    "/system_ext/build.prop",
    "/default.prop",
];

/// Split an absolute area offset into shared-futex page coordinates.
fn page_coords(offset: u64) -> (u64, u16) {
    (
        offset / (PAGE_SIZE_4K as u64),
        (offset % (PAGE_SIZE_4K as u64)) as u16,
    )
}

/// Wakes shared-futex waiters on the area's backing object.
struct FutexWake {
    object: VmObjectId,
}

impl FutexWake {
    fn new(object: VmObjectId) -> Self {
        Self { object }
    }
}

impl WakeHook for FutexWake {
    fn wake(&self, offset: u64) {
        let (page_index, offset_in_page) = page_coords(offset);
        match FutexKey::shared(self.object, page_index, offset_in_page) {
            Ok(key) => {
                global_table().wake(key, usize::MAX, u32::MAX);
            }
            Err(error) => {
                warn!("kproperties: futex key for offset {offset} failed: {error:?}");
            }
        }
    }
}

/// Publish the area and start the property service. Late-init entry point.
pub fn start() -> VfsResult<()> {
    let cred = Arc::new(kcred::Cred::root());
    let fs = kprocess::current_fs_context();
    let root = fs.lock().root().clone();

    let file = Filename::new(PROPERTIES_PATH).open_with_flags_at(
        &root,
        &root,
        O_RDWR | O_CREAT | O_EXCL,
        NodePermission::from_bits_truncate(0o444),
        NodePermission::empty(),
        cred.clone(),
    )?;
    file.truncate(AREA_SIZE)?;
    let object = file.mapping().object_id();
    let area = Arc::new(PropArea::new(FileStore::from_file(file))?);
    let wake: Arc<dyn WakeHook> = Arc::new(FutexWake::new(object));
    let service = Arc::new(PropertyService::new(area, wake));

    load_build_props(&service, &root, &cred);

    ensure_socket_dir()?;
    let listener = UnixDomainSocket::new(StreamTransport::new(), UnixSocketType::Stream);
    listener.bind_with_cred(
        SocketAddrEx::Unix(UnixAddr::Path(Arc::from(SERVICE_PATH))),
        &cred,
        NodePermission::from_bits_truncate(0o666),
    )?;
    listener.listen_with_credentials(16, &PeerCredentials::none())?;
    let listener = Socket::Unix(KBox::new(listener)?);
    ktask::spawn_with_name(move || accept_loop(listener, service), "kpropd".to_string());
    info!("kproperties: property area and service ready");
    Ok(())
}

/// Preload visible build.prop-style files; missing files are skipped.
fn load_build_props(
    service: &PropertyService<FileStore>,
    root: &kvfs::Path,
    cred: &Arc<kcred::Cred>,
) {
    for path in PROP_FILES {
        let Some(bytes) = read_file(root, path, cred) else {
            continue;
        };
        let applied = service.apply_lines(&bytes);
        if applied > 0 {
            info!("kproperties: loaded {applied} properties from {path}");
        }
    }
}

/// Read a whole file, or `None` when it cannot be opened/read.
fn read_file(root: &kvfs::Path, path: &str, cred: &Arc<kcred::Cred>) -> Option<Vec<u8>> {
    let file = Filename::new(path)
        .open_with_flags_at(
            root,
            root,
            O_RDONLY,
            NodePermission::empty(),
            NodePermission::empty(),
            cred.clone(),
        )
        .ok()?;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let mut pos = 0u64;
    loop {
        match file.read_from(&mut buf[..], &mut pos) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
    Some(bytes)
}

fn ensure_socket_dir() -> VfsResult<()> {
    let fs = kprocess::current_fs_context();
    let root = fs.lock().root().clone();
    let cred = kcred::Cred::root();
    match Filename::new(SOCKET_DIR).mkdir_at(
        &root,
        &root,
        NodePermission::from_bits_truncate(0o755),
        NodePermission::empty(),
        &cred,
    ) {
        Ok(_) => Ok(()),
        Err(e) if e.canonicalize() == kerrno::KError::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn accept_loop(listener: Socket, service: Arc<PropertyService<FileStore>>) {
    loop {
        let conn = match listener.accept(AcceptOptions::default()) {
            Ok(c) => Arc::new(c),
            Err(_) => continue,
        };
        let service = service.clone();
        ktask::spawn_with_name(move || serve_conn(conn, service), "kpropd-conn".to_string());
    }
}

/// Feed received bytes to the framed service handler; write replies back.
///
/// v1 requests consume 128 bytes and produce an empty reply (no answer); v2
/// requests produce a `u32` status. `None` means more bytes are needed.
fn serve_conn(conn: Arc<Socket>, service: Arc<PropertyService<FileStore>>) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let n = match conn.recv(&mut buf[..], RecvOptions::default()) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        pending.extend_from_slice(&buf[..n]);
        while let Some(reply) = service.handle(&mut pending) {
            if !reply.is_empty() && conn.send(&reply[..], SendOptions::default()).is_err() {
                return;
            }
        }
    }
}

/// Early initcall: defer the real work until the VFS/network are ready.
///
/// Skipped under unittest so the test boot does not start the service.
#[cfg(not(unittest))]
#[macros::register_init]
fn register_property_service() {
    kruntime::register_late_init(start_late);
}

#[cfg(not(unittest))]
fn start_late() {
    // Android init's PropertyInit creates and owns the /dev/__properties__
    // directory (property_info + per-context area files + properties_serial)
    // on the tmpfs it mounts over /dev. The kernel-side single-file area model
    // conflicts with that (ENOTDIR) and is hidden by the overmount. For Android
    // boots, let init own the property area; the kernel stand-in only serves
    // ordinary Linux bring-up.
    if khal::firmware::cmdline()
        .unwrap_or("")
        .split_ascii_whitespace()
        .any(|arg| arg.starts_with("androidboot.hardware="))
    {
        return;
    }
    if let Err(error) = start() {
        warn!("kproperties: property service start failed: {error:?}");
    }
}

unittest::path_mod_test!(tests, "../ut-tests/wiring.rs");

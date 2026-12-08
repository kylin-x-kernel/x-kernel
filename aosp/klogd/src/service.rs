// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Kernel-side logd socket service.
//!
//! Binds the three liblog endpoints and services them from kernel threads:
//!
//! - `/dev/socket/logdw` (datagram): receives `android_log_header_t` records,
//!   stores them in the ring and taps them to the kernel log. `SO_PASSCRED` is
//!   enabled, so each record carries the sender's real pid/uid/gid.
//! - `/dev/socket/logdr` (seqpacket): answers `dumpAndClose` / `stream` reader
//!   commands with `logger_entry` packets.
//! - `/dev/socket/logd` (stream): answers NUL-terminated control commands
//!   (`clear`, `getLogSize`, ...).
//!
//! # Execution context
//!
//! [`start`] runs in sleepable task context (it creates a directory and binds
//! pathname sockets, which need a filesystem context). The service loops run on
//! spawned kernel threads and block in `recv`/`accept`.
//!
//! # Coexistence with userspace logd
//!
//! The kernel service is a bring-up stand-in. It registers a pathname takeover
//! hook (knet) for each endpoint; when the real userspace logd later binds the
//! same path, [`stop`] runs, shuts the kernel sockets down and the service
//! threads exit, leaving the endpoint to userspace.

use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use kalloc_types::KBox;
use knet::{
    AcceptOptions, KernelAncillaryData, RecvOptions, SendOptions, Shutdown, Socket, SocketAddrEx,
    SocketOps,
    options::{Configurable, PeerCredentials, SetSocketOption},
    unix::{
        DgramTransport, SeqpacketTransport, StreamTransport, UnixAddr, UnixDomainSocket,
        UnixSocketType,
    },
};
use ksync::{Mutex, static_lock};
use kvfs::{Filename, NodePermission, VfsResult};

use crate::{
    buffer::{Filter, Logd},
    entry::{HEADER, PAYLOAD_MAX},
    tap,
};

const LOGDW: &str = "/dev/socket/logdw";
const LOGDR: &str = "/dev/socket/logdr";
const LOGD: &str = "/dev/socket/logd";
const SOCKET_DIR: &str = "/dev/socket";

/// Set by [`stop`]; service loops check it and exit.
static STOP: AtomicBool = AtomicBool::new(false);

static_lock! {
    /// Kernel service sockets, shut down by [`stop`] to wake blocked loops.
    static SOCKETS: Mutex<Vec<Arc<Socket>>> = Mutex::new(Vec::new());
}

/// Live `stream` readers, pushed each new matching record by the logdw loop.
struct Readers(Mutex<Vec<(Arc<Socket>, Filter)>>);

/// Binds the endpoints and spawns the service threads.
pub fn start() -> VfsResult<()> {
    let logd = Arc::new(Logd::new());
    let readers = Arc::new(Readers(Mutex::new(Vec::new())));
    ensure_socket_dir()?;
    let cred = Arc::new(kcred::Cred::root());

    let logdw = bind_unix(LOGDW, UnixSocketType::Datagram, &cred, 0o222)?;
    let logdr = bind_unix(LOGDR, UnixSocketType::Seqpacket, &cred, 0o666)?;
    let logd_ctl = bind_unix(LOGD, UnixSocketType::Stream, &cred, 0o666)?;
    // Real sender identity per datagram (SCM_CREDENTIALS / SO_PASSCRED).
    logdw.set_option(SetSocketOption::PassCredentials(&true))?;
    logdr.listen_with_credentials(16, &PeerCredentials::none())?;
    logd_ctl.listen_with_credentials(16, &PeerCredentials::none())?;

    let logdw = Arc::new(Socket::Unix(KBox::new(logdw)?));
    let logdr = Arc::new(Socket::Unix(KBox::new(logdr)?));
    let logd_ctl = Arc::new(Socket::Unix(KBox::new(logd_ctl)?));

    {
        let mut sockets = SOCKETS.lock();
        sockets.push(logdw.clone());
        sockets.push(logdr.clone());
        sockets.push(logd_ctl.clone());
    }
    // When userspace logd binds these paths, stop the kernel stand-in.
    knet::unix::register_path_takeover(LOGDW, stop);
    knet::unix::register_path_takeover(LOGDR, stop);
    knet::unix::register_path_takeover(LOGD, stop);

    {
        let logd = logd.clone();
        let readers = readers.clone();
        ktask::spawn_with_name(
            move || logdw_loop(logdw, logd, readers),
            "klogdw".to_string(),
        );
    }
    {
        let logd = logd.clone();
        let readers = readers.clone();
        ktask::spawn_with_name(
            move || accept_loop(logdr, logd, readers, true),
            "klogdr".to_string(),
        );
    }
    {
        let logd = logd.clone();
        ktask::spawn_with_name(
            move || accept_loop(logd_ctl, logd, readers, false),
            "klogd".to_string(),
        );
    }
    Ok(())
}

/// Stops the kernel service and releases its endpoints to userspace logd.
///
/// Idempotent. Shutting the sockets down wakes the blocked `recv`/`accept`
/// loops, which then observe [`STOP`] and exit.
pub fn stop() {
    STOP.store(true, Ordering::Release);
    for socket in SOCKETS.lock().iter() {
        let _ = socket.shutdown(Shutdown::Both);
    }
}

/// Whether the kernel service has been stopped.
pub fn is_stopped() -> bool {
    STOP.load(Ordering::Acquire)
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

fn bind_unix(
    path: &str,
    ty: UnixSocketType,
    cred: &Arc<kcred::Cred>,
    mode: u32,
) -> kerrno::KResult<UnixDomainSocket> {
    let socket = match ty {
        UnixSocketType::Datagram => UnixDomainSocket::new(DgramTransport::new(), ty),
        UnixSocketType::Seqpacket => UnixDomainSocket::new(SeqpacketTransport::new(), ty),
        UnixSocketType::Stream => UnixDomainSocket::new(StreamTransport::new(), ty),
    };
    socket.bind_with_cred(
        SocketAddrEx::Unix(UnixAddr::Path(Arc::from(path))),
        cred,
        NodePermission::from_bits_truncate(mode as u16),
    )?;
    Ok(socket)
}

/// Extracts the sender identity from `SO_PASSCRED` ancillary data.
///
/// Returns `(pid, uid, gid)`; kernel-origin or missing credentials yield zeros.
pub(crate) fn sender_from_ancillary(anc: &[knet::AncillaryData]) -> (i32, u32, u32) {
    for item in anc {
        if let Some(KernelAncillaryData::Credentials(cred)) =
            item.downcast_ref::<KernelAncillaryData>()
        {
            let pid = cred.pid.as_ref().map_or(0, |p| p.root_nr() as i32);
            return (pid, cred.uid, cred.gid);
        }
    }
    (0, 0, 0)
}

/// logdw: receive records, store + tap them, push to live stream readers.
fn logdw_loop(socket: Arc<Socket>, logd: Arc<Logd>, readers: Arc<Readers>) {
    let mut buf = [0u8; HEADER + PAYLOAD_MAX + 64];
    let mut anc = Vec::new();
    loop {
        if is_stopped() {
            break;
        }
        anc.clear();
        let options = RecvOptions {
            ancillary: Some(&mut anc),
            ..Default::default()
        };
        let n = match socket.recv(&mut buf[..], options) {
            Ok(n) => n,
            Err(_) => {
                if is_stopped() {
                    break;
                }
                continue;
            }
        };
        if n == 0 {
            continue;
        }
        let (pid, uid, gid) = sender_from_ancillary(&anc);
        let Some(entry) = logd.ingest(&buf[..n], pid, uid, gid) else {
            continue;
        };
        tap::tap(&entry);
        let packet = entry.packet();
        let mut readers = readers.0.lock();
        readers.retain(|(conn, filter)| {
            !filter.wants(&entry) || conn.send(&packet[..], SendOptions::default()).is_ok()
        });
    }
}

/// logdr/logd: accept connections and serve each on its own thread.
fn accept_loop(listener: Arc<Socket>, logd: Arc<Logd>, readers: Arc<Readers>, seqpacket: bool) {
    loop {
        if is_stopped() {
            break;
        }
        let conn = match listener.accept(AcceptOptions::default()) {
            Ok(c) => Arc::new(c),
            Err(_) => {
                if is_stopped() {
                    break;
                }
                continue;
            }
        };
        let logd = logd.clone();
        let readers = readers.clone();
        ktask::spawn_with_name(
            move || serve_conn(conn, logd, readers, seqpacket),
            "klogd-conn".to_string(),
        );
    }
}

fn serve_conn(conn: Arc<Socket>, logd: Arc<Logd>, readers: Arc<Readers>, seqpacket: bool) {
    if seqpacket {
        serve_reader(conn, logd, readers);
    } else {
        serve_control(conn, logd);
    }
}

/// logdr: one reader command, then either close or stream live records.
fn serve_reader(conn: Arc<Socket>, logd: Arc<Logd>, readers: Arc<Readers>) {
    let mut buf = [0u8; 4096];
    let n = match conn.recv(&mut buf[..], RecvOptions::default()) {
        Ok(n) => n,
        Err(_) => return,
    };
    let reply = logd.reader_command(&buf[..n]);
    for packet in &reply.packets {
        if conn.send(&packet[..], SendOptions::default()).is_err() {
            return;
        }
    }
    if reply.close {
        // Dropping `conn` closes the connection (dumpAndClose).
        return;
    }
    // stream: register for live pushes, then block until the peer closes.
    readers.0.lock().push((conn.clone(), reply.filter));
    loop {
        if is_stopped() {
            break;
        }
        match conn.recv(&mut buf[..], RecvOptions::default()) {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
    readers.0.lock().retain(|(c, _)| !Arc::ptr_eq(c, &conn));
}

/// logd: NUL-terminated control commands, each answered with a NUL-terminated
/// string.
fn serve_control(conn: Arc<Socket>, logd: Arc<Logd>) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        if is_stopped() {
            break;
        }
        let n = match conn.recv(&mut buf[..], RecvOptions::default()) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        pending.extend_from_slice(&buf[..n]);
        while let Some(pos) = pending.iter().position(|&c| c == 0) {
            let cmd = String::from_utf8_lossy(&pending[..pos]).into_owned();
            pending.drain(..=pos);
            let mut reply = logd.control(&cmd).into_bytes();
            reply.push(0);
            if conn.send(&reply[..], SendOptions::default()).is_err() {
                return;
            }
        }
    }
}

/// Early initcall: defer binding until `/dev` and the network are ready.
///
/// Skipped under unittest so the test boot does not start the service.
#[cfg(not(unittest))]
#[macros::register_init]
fn register_logd_service() {
    kruntime::register_late_init(start_late);
}

#[cfg(not(unittest))]
fn start_late() {
    if let Err(error) = start() {
        log::warn!("klogd: service start failed: {error:?}");
    }
}

unittest::path_mod_test!(tests, "../ut-tests/service.rs");

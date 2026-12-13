// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Socket creation and management syscalls.
//!
//! This module implements socket operations including:
//! - Socket creation (socket, socketpair, etc.)
//! - Socket configuration (setsockopt, getsockopt, etc.)
//! - Socket binding and connection (bind, connect, listen, etc.)
//! - Socket shutdown (shutdown, etc.)

use alloc::sync::Arc;

use kalloc_types::KBox;
use kerrno::{KError, KResult, LinuxError};
#[cfg(feature = "vsock")]
use knet::vsock::{VsockSocket, VsockStreamTransport};
use knet::{
    AcceptOptions, ConnectOptions, Shutdown, Socket, SocketAddrEx, SocketOps,
    netlink::{
        NETLINK_MAX_LINKS, NetlinkAddr, NetlinkSocket, NetlinkSocketType,
        netlink_protocol_supported,
    },
    packet::{PacketSocket, PacketSocketKind},
    raw::{IpProtocol, IpVersion, RawSocket},
    sock_alloc_file, sock_from_file,
    tcp::TcpSocket,
    udp::UdpSocket,
    unix::{
        DgramTransport, SeqpacketTransport, StreamTransport, UnixDomainSocket, UnixSocketType,
        current_peer_credentials,
    },
};
use linux_raw_sys::{
    general::{O_CLOEXEC, O_NONBLOCK, O_RDWR},
    net::{
        AF_INET, AF_INET6, AF_KEY, AF_NETLINK, AF_PACKET, AF_UNIX, AF_VSOCK, IPPROTO_TCP,
        IPPROTO_UDP, SHUT_RD, SHUT_RDWR, SHUT_WR, SOCK_DGRAM, SOCK_RAW, SOCK_SEQPACKET,
        SOCK_STREAM, sockaddr, socklen_t,
    },
};
use posix_types::{UserConstPtr, UserPtr};

use crate::addr::SocketAddrExt;

fn socket_from_fd(fd: i32) -> KResult<Arc<Socket>> {
    let file = kprocess::current_files().get_file(fd)?;
    sock_from_file(&file)
}

fn inet_raw_protocol(proto: u32) -> KResult<IpProtocol> {
    u8::try_from(proto)
        .map(IpProtocol::from)
        .map_err(|_| KError::from(LinuxError::EINVAL))
}

/// Create a new socket of the specified domain, type, and protocol.
///
/// Requires sleepable, reclaim-safe task context without locks needed by reclaim.
/// The KERNEL-policy owner is allocated before fd publication; failure destroys
/// the constructed socket and returns NoMemory. Nested transport and file
/// allocations retain their existing behavior.
#[expect(
    clippy::too_many_lines,
    reason = "socket creation dispatch across families; Android bring-up WIP, helper extraction \
              pending"
)]
pub fn sys_socket(domain: u32, raw_ty: u32, proto: u32) -> KResult<isize> {
    // Extract the type bits (lower 8 bits, ignoring flags like SOCK_CLOEXEC)
    let ty = raw_ty & 0xFF;

    // Linux `unix_create` accepts the default protocol and PF_UNIX itself and
    // refuses anything else, for every AF_UNIX type.
    if domain == AF_UNIX && proto != 0 && proto != AF_UNIX {
        return Err(KError::from(LinuxError::EPROTONOSUPPORT));
    }

    let cred = kprocess::current_cred();
    // The socket fixes its network namespace at creation; later `setns` calls
    // must not change which namespace authorizes its privileged operations.
    let net_ns = kprocess::try_current_user_process().and_then(|process| process.net_ns().ok());
    // Create the appropriate socket type based on domain and type
    let socket = match (domain, ty) {
        (AF_INET, SOCK_STREAM) => {
            // TCP socket - verify protocol if specified
            if proto != 0 && proto != IPPROTO_TCP as u32 {
                return Err(KError::from(LinuxError::EPROTONOSUPPORT));
            }
            let socket = match net_ns.clone() {
                Some(net_ns) => TcpSocket::new_in(net_ns),
                None => TcpSocket::new(),
            };
            knet::Socket::Tcp(KBox::new(socket)?)
        }
        (AF_INET, SOCK_DGRAM) => {
            // UDP socket - verify protocol if specified
            if proto != 0 && proto != IPPROTO_UDP as u32 {
                return Err(KError::from(LinuxError::EPROTONOSUPPORT));
            }
            let socket = match net_ns.clone() {
                Some(net_ns) => UdpSocket::new_in(net_ns),
                None => UdpSocket::new(),
            };
            knet::Socket::Udp(KBox::new(socket)?)
        }
        // SOCK_RAW requires CAP_NET_RAW. G70: IPv6 raw sockets serve
        // `ip6tables-legacy` as a control handle (IP6T_SO_*); never send packets.
        (AF_INET, SOCK_RAW) | (AF_INET6, SOCK_RAW) => {
            if !crate::net_capable(&cred, kcred::CAP_NET_RAW) {
                return Err(KError::from(LinuxError::EPERM));
            }
            let version = if domain == AF_INET6 {
                IpVersion::Ipv6
            } else {
                IpVersion::Ipv4
            };
            let socket = match (inet_raw_protocol(proto)?, net_ns.clone()) {
                (ip_proto, Some(net_ns)) => RawSocket::new_in(version, ip_proto, net_ns),
                (ip_proto, None) => RawSocket::new(version, ip_proto),
            };
            knet::Socket::Raw(KBox::new(socket)?)
        }
        (AF_INET6, _) => return Err(KError::from(LinuxError::EAFNOSUPPORT)),
        (AF_UNIX, SOCK_STREAM) => {
            // Unix domain stream socket
            knet::Socket::Unix(KBox::new(UnixDomainSocket::new(
                StreamTransport::new(),
                UnixSocketType::Stream,
            ))?)
        }
        (AF_UNIX, SOCK_SEQPACKET) => {
            // Unix domain seqpacket socket: connection-oriented, but every send
            // stays one message.
            knet::Socket::Unix(KBox::new(UnixDomainSocket::new(
                SeqpacketTransport::new(),
                UnixSocketType::Seqpacket,
            ))?)
        }
        (AF_UNIX, SOCK_DGRAM) => {
            // Unix domain datagram socket
            knet::Socket::Unix(KBox::new(UnixDomainSocket::new(
                DgramTransport::new(),
                UnixSocketType::Datagram,
            ))?)
        }
        (AF_NETLINK, SOCK_RAW) | (AF_NETLINK, SOCK_DGRAM) => {
            let protocol = i32::try_from(proto).map_err(|_| LinuxError::EPROTONOSUPPORT)?;
            if protocol >= NETLINK_MAX_LINKS || !netlink_protocol_supported(protocol) {
                return Err(KError::from(LinuxError::EPROTONOSUPPORT));
            }
            let socket_type = if ty == SOCK_RAW {
                NetlinkSocketType::Raw
            } else {
                NetlinkSocketType::Datagram
            };
            knet::Socket::Netlink(KBox::new(NetlinkSocket::new(protocol, socket_type))?)
        }
        (AF_PACKET, SOCK_RAW) | (AF_PACKET, SOCK_DGRAM) => {
            if !crate::net_capable(&cred, kcred::CAP_NET_RAW) {
                return Err(KError::from(LinuxError::EPERM));
            }
            if proto > u16::MAX as u32 {
                return Err(KError::from(LinuxError::EPROTONOSUPPORT));
            }
            let kind = if ty == SOCK_RAW {
                PacketSocketKind::Raw
            } else {
                PacketSocketKind::Datagram
            };
            knet::Socket::Packet(KBox::new(PacketSocket::new(kind, proto as u16)?)?)
        }
        // Bring-up stand-in for PF_KEY: Android netd opens and immediately
        // closes an AF_KEY socket purely to force a kernel RCU grace period
        // after swapping BPF stats maps (`synchronizeKernelRCU`). Nothing is
        // ever sent on it, so an inert datagram endpoint satisfies that use;
        // Linux requires CAP_NET_ADMIN for PF_KEY.
        (AF_KEY, SOCK_RAW) => {
            if !crate::net_capable(&cred, kcred::CAP_NET_ADMIN) {
                return Err(KError::from(LinuxError::EPERM));
            }
            knet::Socket::Unix(KBox::new(UnixDomainSocket::new(
                DgramTransport::new(),
                UnixSocketType::Datagram,
            ))?)
        }
        #[cfg(feature = "vsock")]
        (AF_VSOCK, SOCK_STREAM) => {
            // Virtio socket (hypervisor communication)
            knet::Socket::Vsock(KBox::new(VsockSocket::new(VsockStreamTransport::new()))?)
        }
        (AF_INET, _) | (AF_UNIX, _) | (AF_VSOCK, _) | (AF_NETLINK, _) | (AF_PACKET, _) => {
            // Socket type not supported for this domain
            warn!("Unsupported socket type: domain: {domain}, ty: {ty}");
            return Err(KError::from(LinuxError::ESOCKTNOSUPPORT));
        }
        _ => {
            // Address family not supported
            return Err(KError::from(LinuxError::EAFNOSUPPORT));
        }
    };
    let cloexec = raw_ty & O_CLOEXEC != 0;

    let file = sock_alloc_file(socket, O_RDWR | (raw_ty & O_NONBLOCK), cred)?;
    kprocess::current_files()
        .add_file(file, cloexec)
        .map(|fd| fd as isize)
}

/// Bind a socket to a local address
pub fn sys_bind(fd: i32, addr: UserConstPtr<sockaddr>, addrlen: u32) -> KResult<isize> {
    let socket = socket_from_fd(fd)?;
    // The generic parser dispatches on `sa_family`, which would turn a
    // non-AF_NETLINK address on a netlink socket into a protocol lookup error.
    // Linux `netlink_bind` instead owns both the family and length checks.
    let addr = if socket.socket_family() == AF_NETLINK as i32 {
        SocketAddrEx::Netlink(NetlinkAddr::read_from_user(addr, addrlen)?)
    } else if socket.socket_family() == AF_UNIX as i32 {
        crate::addr::read_unix_bind_addr(addr, addrlen)?
    } else {
        SocketAddrEx::read_from_user(addr, addrlen)?
    };

    // Linux `inet_bind()`: a fixed port below 1024 requires effective
    // `CAP_NET_BIND_SERVICE`; port zero asks for an ephemeral allocation.
    if let SocketAddrEx::Ip(ip) = &addr {
        let cred = kprocess::current_cred();
        // Authorize against the namespace the socket was created in, not the
        // caller's current one: `setns` does not move existing sockets.
        let socket_owner = socket.net_ns().map(|namespace| namespace.owner().as_ref());
        if !bind_port_permitted(ip.port(), &cred, socket_owner) {
            return Err(KError::from(LinuxError::EACCES));
        }
    }
    socket.bind_with_cred(addr, &kprocess::current_cred())?;

    Ok(0)
}

/// Returns whether `cred` may bind a fixed `port` on a socket.
///
/// Port zero selects an ephemeral port and is always allowed; ports at or
/// above 1024 are not privileged on Linux. `socket_owner` is the user
/// namespace owning the socket's creation network namespace; sockets recorded
/// without one fall back to the current network namespace.
fn bind_port_permitted(
    port: u16,
    cred: &kcred::Cred,
    socket_owner: Option<&kcred::UserNamespace>,
) -> bool {
    port == 0
        || port >= 1024
        || match socket_owner {
            Some(owner) => cred.has_cap_in(owner, kcred::CAP_NET_BIND_SERVICE),
            None => crate::net_capable(cred, kcred::CAP_NET_BIND_SERVICE),
        }
}

/// Initiate a connection to a remote address
pub fn sys_connect(fd: i32, addr: UserConstPtr<sockaddr>, addrlen: u32) -> KResult<isize> {
    // Linux resolves the descriptor before copying the address. Netlink also
    // owns its connect-time family policy, which the generic dispatcher would
    // otherwise report as EAFNOSUPPORT for an unknown family.
    let file = kprocess::current_files().get_file(fd)?;
    let socket = sock_from_file(&file)?;
    let addr = if socket.socket_family() == AF_NETLINK as i32 {
        crate::addr::read_netlink_connect_addr(addr, addrlen)?
    } else {
        SocketAddrEx::read_from_user(addr, addrlen)?
    };
    socket.connect_with_cred(
        addr,
        ConnectOptions {
            nonblocking: file.is_nonblocking(),
        },
        &kprocess::current_cred(),
    )?;

    Ok(0)
}

/// Mark a socket as ready to accept incoming connections
pub fn sys_listen(fd: i32, backlog: i32) -> KResult<isize> {
    if backlog < 0 && backlog != -1 {
        return Err(KError::InvalidInput);
    }
    let backlog = if backlog == -1 {
        usize::MAX
    } else {
        backlog as usize
    };

    socket_from_fd(fd)?.listen(backlog)?;

    Ok(0)
}

/// Accept an incoming connection on a listening socket
pub fn sys_accept(fd: i32, addr: UserPtr<sockaddr>, addrlen: UserPtr<socklen_t>) -> KResult<isize> {
    sys_accept4(fd, addr, addrlen, 0)
}

/// Accept an incoming connection with additional flags (CLOEXEC, NONBLOCK).
///
/// Requires sleepable, reclaim-safe task context without locks needed by reclaim.
/// No fd-table lock spans accept. Nonblocking mode does not prohibit the owner
/// reservation from sleeping. Owner-reservation failure returns NoMemory without
/// consuming a pending connection; later file/fd errors retain existing behavior.
pub fn sys_accept4(
    fd: i32,
    addr: UserPtr<sockaddr>,
    addrlen: UserPtr<socklen_t>,
    flags: u32,
) -> KResult<isize> {
    let cloexec = flags & O_CLOEXEC != 0;

    let file = kprocess::current_files().get_file(fd)?;
    let socket = sock_from_file(&file)?;
    let socket = socket.accept(AcceptOptions {
        nonblocking: file.is_nonblocking(),
    })?;

    let remote_addr = socket.peer_addr()?;
    let file = sock_alloc_file(
        socket,
        O_RDWR | (flags & O_NONBLOCK),
        kprocess::current_cred(),
    )?;
    let fd = kprocess::current_files()
        .add_file(file, cloexec)
        .map(|fd| fd as isize)?;

    if !addr.is_null() {
        let mut addrlen_value = addrlen.read_vm()?;
        remote_addr.write_to_user(addr, &mut addrlen_value)?;
        addrlen.write_vm(addrlen_value)?;
    }

    Ok(fd)
}

/// Shut down all or part of a full-duplex connection
pub fn sys_shutdown(fd: i32, how: u32) -> KResult<isize> {
    let socket = socket_from_fd(fd)?;
    let how = match how {
        SHUT_RD => Shutdown::Read,
        SHUT_WR => Shutdown::Write,
        SHUT_RDWR => Shutdown::Both,
        _ => return Err(KError::InvalidInput),
    };
    socket.shutdown(how).map(|_| 0)
}

/// Create a pair of connected sockets (Unix domain only).
///
/// Requires sleepable, reclaim-safe task context without locks needed by reclaim.
/// Both KERNEL-policy owners are prepared before either fd is published. Failure
/// of either owner allocation releases both endpoints and returns NoMemory.
pub fn sys_socketpair(
    domain: u32,
    raw_ty: u32,
    _proto: u32,
    fds: UserPtr<[i32; 2]>,
) -> KResult<isize> {
    let ty = raw_ty & 0xFF;

    if domain != AF_UNIX {
        return Err(KError::from(LinuxError::EAFNOSUPPORT));
    }

    let (sock1, sock2) = match ty {
        SOCK_STREAM => {
            let (sock1, sock2) = StreamTransport::new_pair(current_peer_credentials());
            (
                UnixDomainSocket::new(sock1, UnixSocketType::Stream),
                UnixDomainSocket::new(sock2, UnixSocketType::Stream),
            )
        }
        // Seqpacket keeps message boundaries and is connection-oriented, so it
        // gets its own pair; `SO_TYPE` reports the type the caller asked for, as
        // Linux keeps it in `sk_type`.
        SOCK_SEQPACKET => {
            let (sock1, sock2) = SeqpacketTransport::new_pair(current_peer_credentials());
            (
                UnixDomainSocket::new(sock1, UnixSocketType::Seqpacket),
                UnixDomainSocket::new(sock2, UnixSocketType::Seqpacket),
            )
        }
        SOCK_DGRAM => {
            let (sock1, sock2) = DgramTransport::new_pair(current_peer_credentials());
            (
                UnixDomainSocket::new(sock1, UnixSocketType::Datagram),
                UnixDomainSocket::new(sock2, UnixSocketType::Datagram),
            )
        }
        _ => {
            warn!("Unsupported socketpair type: {ty}");
            return Err(KError::from(LinuxError::ESOCKTNOSUPPORT));
        }
    };
    let sock1 = knet::Socket::Unix(KBox::new(sock1)?);
    let sock2 = knet::Socket::Unix(KBox::new(sock2)?);

    let cloexec = raw_ty & O_CLOEXEC != 0;
    let cred = kprocess::current_cred();
    let file1 = sock_alloc_file(sock1, O_RDWR | (raw_ty & O_NONBLOCK), cred.clone())?;
    let file2 = sock_alloc_file(sock2, O_RDWR | (raw_ty & O_NONBLOCK), cred)?;
    let resources = kprocess::current_files();
    let fd1 = resources.add_file(file1, cloexec)?;
    let fd2 = resources.add_file(file2, cloexec).inspect_err(|_| {
        if let Err(err) = resources.close_file(fd1) {
            warn!("sys_socketpair cleanup failed for fd {fd1}: {err:?}");
        }
    })?;

    fds.write_vm([fd1, fd2])?;
    Ok(0)
}

unittest::path_mod_test!(tests, "../ut-tests/socket.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! User-memory handlers for native legacy IPv4 iptables socket options.

use kerrno::{KError, KResult, LinuxError};
use knet::{
    ExtensionKind, IptGetEntries, IptGetInfo, IptReplace, LegacyTableHandle, SocketOps,
    TABLE_NAME_LEN, XtCounters, XtCountersInfo, XtGetRevision,
};
use osvm::VirtPtr;
use posix_types::{UserConstPtr, UserPtr};
use zerocopy::{FromBytes, IntoBytes};

// IPv4-specific option numbers are absent from `linux_raw_sys`.
const IPT_BASE_CTL: u32 = 64;
const IPT_SO_GET_INFO: u32 = IPT_BASE_CTL;
const IPT_SO_GET_ENTRIES: u32 = IPT_BASE_CTL + 1;
const IPT_SO_GET_REVISION_MATCH: u32 = IPT_BASE_CTL + 2;
const IPT_SO_GET_REVISION_TARGET: u32 = IPT_BASE_CTL + 3;
const IPT_SO_SET_REPLACE: u32 = IPT_BASE_CTL;
const IPT_SO_SET_ADD_COUNTERS: u32 = IPT_BASE_CTL + 1;
// G70: IPv6 `ip6tables-legacy` reuses the IPv4 get/set info/entries/replace
// option numbers (64/65) at `IPPROTO_IPV6`, but its revision queries are 68/69
// (Linux `ip6_tables.h`), not the IPv4 66/67.
const IP6T_SO_GET_REVISION_MATCH: u32 = IPT_BASE_CTL + 4;
const IP6T_SO_GET_REVISION_TARGET: u32 = IPT_BASE_CTL + 5;

/// Gated diagnostic (`xkernel.nftrace=1`): log the outcome of each legacy
/// iptables socket option so a failing netd/iptables command can be matched to
/// the exact family/option/table/errno. Zero hot-path cost beyond one relaxed
/// load when off.
fn nftrace_enabled() -> bool {
    use core::sync::atomic::{AtomicBool, Ordering};
    static CHECKED: AtomicBool = AtomicBool::new(false);
    static ON: AtomicBool = AtomicBool::new(false);
    if !CHECKED.load(Ordering::Relaxed) {
        let on = khal::firmware::cmdline()
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|arg| arg == "xkernel.nftrace=1");
        ON.store(on, Ordering::Relaxed);
        CHECKED.store(true, Ordering::Relaxed);
    }
    ON.load(Ordering::Relaxed)
}

fn nftrace(op: &str, socket: &knet::Socket, optname: u32, result: &KResult<()>) {
    if !nftrace_enabled() {
        return;
    }
    let family = socket.socket_family();
    match result {
        Ok(()) => warn!("NFTRACE {op} ok family={family} opt={optname}"),
        Err(e) => warn!("NFTRACE {op} ERR family={family} opt={optname} err={e:?}"),
    }
}

/// Gated diagnostic for an iptables-family option rejected by the generic
/// sockopt dispatch (e.g. IPv6 `IP6T_SO_*` at `IPPROTO_IPV6`, which has no
/// legacy adapter yet). Only logs the legacy control range to stay quiet.
pub(super) fn nftrace_reject(level: u32, optname: u32) {
    if !nftrace_enabled() {
        return;
    }
    let ip = linux_raw_sys::net::IPPROTO_IP as u32;
    let ipv6 = linux_raw_sys::net::IPPROTO_IPV6 as u32;
    if (level == ip || level == ipv6) && (IPT_BASE_CTL..=IPT_BASE_CTL + 3).contains(&optname) {
        warn!("NFTRACE reject level={level} opt={optname} (no legacy adapter)");
    }
}

/// Supported legacy IPv4 iptables query options.
#[derive(Clone, Copy)]
pub(super) enum LegacyGetOption {
    Info,
    Entries,
    Revision(ExtensionKind),
}

/// Selects a legacy get option by socket-option level: IPv4 `IPPROTO_IP` or
/// IPv6 `IPPROTO_IPV6` (G70). Returns `None` for other levels so the generic
/// sockopt dispatch handles them.
pub(super) fn legacy_get_option(level: u32, optname: u32) -> Option<LegacyGetOption> {
    if level == linux_raw_sys::net::IPPROTO_IP as u32 {
        LegacyGetOption::from_raw(optname)
    } else if level == linux_raw_sys::net::IPPROTO_IPV6 as u32 {
        LegacyGetOption::from_raw_ip6(optname)
    } else {
        None
    }
}

/// Selects a legacy set option by level (IPv4 `IPPROTO_IP` / IPv6 `IPPROTO_IPV6`).
pub(super) fn legacy_set_option(level: u32, optname: u32) -> Option<LegacySetOption> {
    if level == linux_raw_sys::net::IPPROTO_IP as u32 {
        LegacySetOption::from_raw(optname)
    } else if level == linux_raw_sys::net::IPPROTO_IPV6 as u32 {
        LegacySetOption::from_raw_ip6(optname)
    } else {
        None
    }
}

impl LegacyGetOption {
    pub(super) fn from_raw(option: u32) -> Option<Self> {
        match option {
            IPT_SO_GET_INFO => Some(Self::Info),
            IPT_SO_GET_ENTRIES => Some(Self::Entries),
            IPT_SO_GET_REVISION_MATCH => Some(Self::Revision(ExtensionKind::Match)),
            IPT_SO_GET_REVISION_TARGET => Some(Self::Revision(ExtensionKind::Target)),
            _ => None,
        }
    }

    /// IPv6 `IP6T_SO_*` get options (revision queries are 68/69, not 66/67).
    pub(super) fn from_raw_ip6(option: u32) -> Option<Self> {
        match option {
            IPT_SO_GET_INFO => Some(Self::Info),
            IPT_SO_GET_ENTRIES => Some(Self::Entries),
            IP6T_SO_GET_REVISION_MATCH => Some(Self::Revision(ExtensionKind::Match)),
            IP6T_SO_GET_REVISION_TARGET => Some(Self::Revision(ExtensionKind::Target)),
            _ => None,
        }
    }

    pub(super) fn get(self, socket: &knet::Socket, value: UserPtr<u8>, len: usize) -> KResult<()> {
        let optname = match self {
            Self::Info => IPT_SO_GET_INFO,
            Self::Entries => IPT_SO_GET_ENTRIES,
            Self::Revision(ExtensionKind::Match) => IPT_SO_GET_REVISION_MATCH,
            Self::Revision(ExtensionKind::Target) => IPT_SO_GET_REVISION_TARGET,
        };
        let result = (|| {
            check_access(socket)?;
            match self {
                Self::Info => self.get_info(socket, value, len),
                Self::Entries => self.get_entries(socket, value, len),
                Self::Revision(kind) => self.get_revision(kind, value, len),
            }
        })();
        nftrace("get", socket, optname, &result);
        result
    }

    fn get_info(self, socket: &knet::Socket, value: UserPtr<u8>, len: usize) -> KResult<()> {
        if len != size_of::<IptGetInfo>() {
            return Err(KError::InvalidInput);
        }
        let name = value.cast::<[u8; TABLE_NAME_LEN]>().read_vm()?;
        let result = lookup_table(socket, &name).and_then(|h| h.info());
        if nftrace_enabled() {
            let tname = core::str::from_utf8(&name)
                .unwrap_or("?")
                .trim_end_matches('\0');
            warn!(
                "NFTRACE get_info table={tname:?} result={:?}",
                result.as_ref().map(|_| ())
            );
        }
        let info = result?;
        osvm::write_vm_bytes(value.as_ptr().cast_mut(), info.as_bytes())?;
        Ok(())
    }

    fn get_entries(self, socket: &knet::Socket, value: UserPtr<u8>, len: usize) -> KResult<()> {
        const HEADER_SIZE: usize = size_of::<IptGetEntries>();
        if len < HEADER_SIZE {
            return Err(KError::InvalidInput);
        }
        let bytes = value.cast::<[u8; HEADER_SIZE]>().read_vm()?;
        let header = IptGetEntries::read_from_bytes(&bytes).map_err(|_| KError::InvalidInput)?;
        if HEADER_SIZE.checked_add(header.size as usize) != Some(len) {
            return Err(KError::InvalidInput);
        }
        let entries =
            lookup_table(socket, &header.name).and_then(|h| h.export_entries(header.size));
        if nftrace_enabled() && entries.is_err() {
            let tname = core::str::from_utf8(&header.name)
                .unwrap_or("?")
                .trim_end_matches('\0');
            warn!(
                "NFTRACE get_entries table={tname:?} expect={} err={:?}",
                header.size,
                entries.as_ref().err()
            );
        }
        let entries = entries?;
        // `export_entries` sizes the blob to `header.size` (the user-buffer
        // capacity), so this copy never overflows and never spins on EAGAIN.
        osvm::write_vm_bytes(
            value.as_ptr().wrapping_add(HEADER_SIZE).cast_mut(),
            entries.entries(),
        )?;
        Ok(())
    }

    fn get_revision(self, kind: ExtensionKind, value: UserPtr<u8>, len: usize) -> KResult<()> {
        const SIZE: usize = size_of::<XtGetRevision>();
        if len != SIZE {
            return Err(KError::InvalidInput);
        }
        let bytes = value.cast::<[u8; SIZE]>().read_vm()?;
        let query = XtGetRevision::read_from_bytes(&bytes).map_err(|_| KError::InvalidInput)?;
        kind.check_revision(&query.name, query.revision)
    }
}

/// Supported legacy IPv4 iptables write options.
#[derive(Clone, Copy)]
pub(super) enum LegacySetOption {
    Replace,
    AddCounters,
}

impl LegacySetOption {
    pub(super) fn from_raw(option: u32) -> Option<Self> {
        match option {
            IPT_SO_SET_REPLACE => Some(Self::Replace),
            IPT_SO_SET_ADD_COUNTERS => Some(Self::AddCounters),
            _ => None,
        }
    }

    /// IPv6 `IP6T_SO_SET_*` options (same numbers as IPv4 at `IPPROTO_IPV6`).
    pub(super) fn from_raw_ip6(option: u32) -> Option<Self> {
        Self::from_raw(option)
    }

    pub(super) fn set(
        self,
        socket: &knet::Socket,
        value: UserConstPtr<u8>,
        len: usize,
    ) -> KResult<()> {
        let optname = match self {
            Self::Replace => IPT_SO_SET_REPLACE,
            Self::AddCounters => IPT_SO_SET_ADD_COUNTERS,
        };
        let result = (|| {
            check_access(socket)?;
            match self {
                Self::Replace => self.replace(socket, value, len),
                Self::AddCounters => self.add_counters(socket, value, len),
            }
        })();
        nftrace("set", socket, optname, &result);
        result
    }

    fn replace(self, socket: &knet::Socket, value: UserConstPtr<u8>, len: usize) -> KResult<()> {
        const HEADER_SIZE: usize = size_of::<IptReplace>();
        if len < HEADER_SIZE {
            return Err(KError::InvalidInput);
        }
        let bytes = value.cast::<[u8; HEADER_SIZE]>().read_vm()?;
        let header = IptReplace::read_from_bytes(&bytes).map_err(|_| KError::InvalidInput)?;
        let entries_size_bytes = header.entries_size_bytes(len)?;
        let entries = osvm::load_vec(value.as_ptr().wrapping_add(HEADER_SIZE), entries_size_bytes)?;
        let table = lookup_table(socket, &header.name)?;
        let counters = table.replace(header.replacement(&entries))?;
        // The new table is already active, so a failed counter copy back to user memory is ignored.
        let _ = osvm::write_vm_bytes(header.counters as *mut u8, counters.as_slice().as_bytes());
        Ok(())
    }

    fn add_counters(
        self,
        socket: &knet::Socket,
        value: UserConstPtr<u8>,
        len: usize,
    ) -> KResult<()> {
        const HEADER_SIZE: usize = size_of::<XtCountersInfo>();
        if len <= HEADER_SIZE {
            return Err(KError::InvalidInput);
        }
        let bytes = value.cast::<[u8; HEADER_SIZE]>().read_vm()?;
        let header = XtCountersInfo::read_from_bytes(&bytes).map_err(|_| KError::InvalidInput)?;
        let counters_size_bytes = header.counters_size_bytes(len)?;
        let bytes = osvm::load_vec(
            value.as_ptr().wrapping_add(HEADER_SIZE),
            counters_size_bytes,
        )?;
        let counters = bytes
            .chunks_exact(size_of::<XtCounters>())
            .map(|bytes| XtCounters::read_from_bytes(bytes).map_err(|_| KError::InvalidInput))
            .collect::<KResult<alloc::vec::Vec<_>>>()?;
        lookup_table(socket, &header.name)?.add_counters(&counters)
    }
}

fn check_access(socket: &knet::Socket) -> KResult<()> {
    let family = socket.socket_family();
    if family != linux_raw_sys::net::AF_INET as i32 && family != linux_raw_sys::net::AF_INET6 as i32
    {
        return Err(LinuxError::ENOPROTOOPT.into());
    }
    if !crate::net_capable(&kprocess::current_cred(), kcred::CAP_NET_ADMIN) {
        return Err(LinuxError::EPERM.into());
    }
    Ok(())
}

/// Selects the IPv4 or IPv6 legacy table store by socket family. The
/// `GET_INFO`/`SET_REPLACE` headers are layout-identical; only the entry blob
/// and the table set differ (G70 IPv6 `ip6tables-legacy`).
fn lookup_table(
    socket: &knet::Socket,
    name: &[u8; TABLE_NAME_LEN],
) -> KResult<LegacyTableHandle<'static>> {
    if socket.socket_family() == linux_raw_sys::net::AF_INET6 as i32 {
        LegacyTableHandle::lookup_ip6(name)
    } else {
        LegacyTableHandle::lookup(name)
    }
}

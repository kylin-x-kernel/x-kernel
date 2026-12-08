// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bring-up IPv6 `ip6tables-legacy` blob stores.
//!
//! G70: netd drives `ip6tables-restore` (legacy) alongside the IPv4 tool. The
//! IPv6 `IP6T_SO_*` options live at `IPPROTO_IPV6` on an `AF_INET6` socket and
//! had no adapter, so `ip6tables-restore` aborted with "unable to initialize
//! table 'filter'" (exit 2) before programming any rule, tripping the
//! `updatable_crashing` restart storm.
//!
//! The `ip6t_getinfo`/`ip6t_replace`/`ip6t_get_entries`/`xt_counters_info`
//! headers are layout-identical to the IPv4 ones (shared `x_tables`), so the
//! IPv4 [`super::abi`] headers and the [`super::aux::AuxTable`] blob store are
//! reused verbatim. Only the entry blob differs: `ip6t_entry` carries a 16-byte
//! address `ip6t_ip6` (with an extra `tos` byte) instead of `ipt_ip`. The
//! accept-all initial blob is built in that layout so `ip6tables-restore` can
//! parse the current table on its first `GET_ENTRIES`; `SET_REPLACE` blobs are
//! then accepted verbatim and echoed back (the packet path never evaluates
//! these tables).

use alloc::{vec, vec::Vec};

use linux_raw_sys::net as linux;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::{
    HOOK_COUNT, IptGetInfo, TABLE_NAME_LEN, XtCounters,
    abi::{
        ERROR_ENTRY_SIZE, IPT_ENTRY_SIZE, STANDARD_ENTRY_SIZE, XT_ERROR_TARGET_SIZE,
        XT_STANDARD_TARGET_SIZE,
    },
    aux::AuxTable,
    encode,
};
use crate::netfilter::filter::{matcher::BaseMatch, rule::Verdict};

/// Native `ip6t_ip6` (Linux `ip6_tables.h`): 16-byte addresses plus the `tos`
/// byte IPv4 lacks. Network byte order addresses; native byte order integers.
#[repr(C, align(4))]
#[derive(Clone, Copy, Default, FromBytes, Immutable, IntoBytes, KnownLayout)]
struct Ip6Ip {
    source: [u8; 16],
    destination: [u8; 16],
    source_mask: [u8; 16],
    destination_mask: [u8; 16],
    input_interface: [u8; 16],
    output_interface: [u8; 16],
    input_interface_mask: [u8; 16],
    output_interface_mask: [u8; 16],
    protocol: u16,
    tos: u8,
    flags: u8,
    inverse_flags: u8,
    /// Tail padding to the 4-byte struct alignment (implicit in the C ABI).
    _pad: [u8; 3],
}

/// Native `ip6t_entry` header; the match/target elems follow at `target_offset`.
#[repr(C, align(8))]
#[derive(Clone, Copy, Default, FromBytes, Immutable, IntoBytes, KnownLayout)]
struct Ip6Entry {
    ipv6: Ip6Ip,
    nfcache: u32,
    target_offset: u16,
    next_offset: u16,
    comefrom: u32,
    /// Padding aligning `counters` to 8 bytes (implicit in the C ABI).
    _pad: [u8; 4],
    counters: XtCounters,
}

const IP6_ENTRY_SIZE: usize = size_of::<Ip6Entry>();
const IP6_STANDARD_ENTRY_SIZE: usize = IP6_ENTRY_SIZE + XT_STANDARD_TARGET_SIZE;
const IP6_ERROR_ENTRY_SIZE: usize = IP6_ENTRY_SIZE + XT_ERROR_TARGET_SIZE;

const _: () = {
    assert!(size_of::<Ip6Ip>() == size_of::<linux::ip6t_ip6>());
    assert!(size_of::<Ip6Entry>() == size_of::<linux::ip6t_entry>());
    assert!(core::mem::offset_of!(Ip6Entry, target_offset) == 140);
    assert!(core::mem::offset_of!(Ip6Entry, next_offset) == 142);
    assert!(core::mem::offset_of!(Ip6Entry, counters) == 152);
};

/// Builds the IPv6 accept-all legacy blob for a hook mask: one standard ACCEPT
/// entry per present hook (hook_entry == underflow, empty chain) plus an ERROR
/// tail, in `ip6t_entry` layout. The match/target elems are shared `x_tables`
/// records, so their bytes are produced by the validated IPv4 encoder and
/// copied after the wider `ip6t_entry` header.
fn accept_all_blob(name: [u8; TABLE_NAME_LEN], valid_hooks: u32) -> (IptGetInfo, Vec<u8>) {
    // Shared x_tables target bytes from the IPv4 encoder (identical for IPv6).
    let mut std_v4 = vec![0u8; STANDARD_ENTRY_SIZE];
    encode::encode_entry(
        &mut std_v4,
        &BaseMatch::default(),
        &[],
        encode::verdict_code(Verdict::Accept),
    )
    .expect("accept-all standard entry must encode");
    let std_target = &std_v4[IPT_ENTRY_SIZE..];
    let mut err_v4 = vec![0u8; ERROR_ENTRY_SIZE];
    encode::encode_error_entry(&mut err_v4, "ERROR").expect("ERROR entry must encode");
    let err_target = &err_v4[IPT_ENTRY_SIZE..];

    let mut entries = Vec::new();
    let mut hook_entry = [0u32; HOOK_COUNT];
    let mut underflow = [0u32; HOOK_COUNT];
    let mut num_entries = 0u32;
    for hook in 0..HOOK_COUNT {
        if valid_hooks & (1 << hook) == 0 {
            continue;
        }
        let offset = entries.len() as u32;
        let mut entry = vec![0u8; IP6_STANDARD_ENTRY_SIZE];
        let header = Ip6Entry {
            target_offset: IP6_ENTRY_SIZE as u16,
            next_offset: IP6_STANDARD_ENTRY_SIZE as u16,
            ..Default::default()
        };
        // Generated accept-all entries always fit; a failure here is a bug.
        header
            .write_to_prefix(&mut entry[..IP6_ENTRY_SIZE])
            .expect("ip6 accept-all header must fit");
        entry[IP6_ENTRY_SIZE..].copy_from_slice(std_target);
        entries.extend_from_slice(&entry);
        hook_entry[hook] = offset;
        underflow[hook] = offset;
        num_entries += 1;
    }
    let mut tail = vec![0u8; IP6_ERROR_ENTRY_SIZE];
    let header = Ip6Entry {
        target_offset: IP6_ENTRY_SIZE as u16,
        next_offset: IP6_ERROR_ENTRY_SIZE as u16,
        ..Default::default()
    };
    header
        .write_to_prefix(&mut tail[..IP6_ENTRY_SIZE])
        .expect("ip6 ERROR header must fit");
    tail[IP6_ENTRY_SIZE..].copy_from_slice(err_target);
    entries.extend_from_slice(&tail);
    num_entries += 1;
    let info = IptGetInfo {
        name,
        valid_hooks,
        hook_entry,
        underflow,
        num_entries,
        size: entries.len() as u32,
    };
    (info, entries)
}

/// Builds an IPv6 blob store for `valid_hooks` with an `ip6t_entry` accept-all
/// initial blob.
pub(super) fn ip6_table(name: &[u8], valid_hooks: u32) -> AuxTable {
    let mut abi_name = [0u8; TABLE_NAME_LEN];
    let len = name.len().min(TABLE_NAME_LEN - 1);
    abi_name[..len].copy_from_slice(&name[..len]);
    let (info, entries) = accept_all_blob(abi_name, valid_hooks);
    AuxTable::from_blob(abi_name, valid_hooks, info, entries)
}

unittest::path_mod_test!(
    tests,
    "../../../../ut-tests/netfilter/compat/iptables_legacy/ip6.rs"
);

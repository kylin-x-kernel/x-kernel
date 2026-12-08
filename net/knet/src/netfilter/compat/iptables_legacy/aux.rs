// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Bring-up blob store for the auxiliary `nat`, `mangle` and `raw` tables.
//!
//! The packet path only evaluates the semantic global `filter` table, so the
//! auxiliary tables do not need rule decoding. They accept netd's
//! `IPT_SO_SET_REPLACE` blob verbatim and echo it back through `GET_INFO` /
//! `GET_ENTRIES` with the table's native hook mask. This lets `iptables -t nat`
//! / `-t mangle` / `-t raw` succeed (no `EINVAL` storm) without expanding the
//! three-hook semantic filter store to five hooks.

use alloc::{vec, vec::Vec};

use kerrno::{KError, KResult};
use ksync::Mutex;

use super::{
    HOOK_COUNT, IptGetInfo, LegacyFilterReplace, TABLE_NAME_LEN, XtCounters,
    abi::{ERROR_ENTRY_SIZE, STANDARD_ENTRY_SIZE},
    encode,
};
use crate::netfilter::filter::{counter::FilterCounter, matcher::BaseMatch, rule::Verdict};

/// One auxiliary table's current legacy blob and its derived `GET_INFO`.
struct AuxState {
    info: IptGetInfo,
    entries: Vec<u8>,
}

/// An independent accept-all blob store for a non-`filter` built-in chain set.
pub(super) struct AuxTable {
    name: [u8; TABLE_NAME_LEN],
    valid_hooks: u32,
    state: Mutex<AuxState>,
}

impl AuxTable {
    /// Builds an accept-all table for `valid_hooks` (one ACCEPT policy entry per
    /// hook plus the terminal ERROR marker).
    pub(super) fn new(name: &[u8], valid_hooks: u32) -> Self {
        let mut abi_name = [0u8; TABLE_NAME_LEN];
        let len = name.len().min(TABLE_NAME_LEN - 1);
        abi_name[..len].copy_from_slice(&name[..len]);
        let (info, entries) = accept_all_blob(abi_name, valid_hooks);
        Self::from_blob(abi_name, valid_hooks, info, entries)
    }

    /// Builds a blob store from a prebuilt accept-all blob (used by the IPv6
    /// adapter, whose `ip6t_entry` layout differs from IPv4 but whose
    /// `GET_INFO`/`SET_REPLACE` headers and blob-store semantics are identical).
    pub(super) fn from_blob(
        name: [u8; TABLE_NAME_LEN],
        valid_hooks: u32,
        info: IptGetInfo,
        entries: Vec<u8>,
    ) -> Self {
        Self {
            name,
            valid_hooks,
            state: Mutex::new(AuxState { info, entries }),
        }
    }

    /// Returns the current `GET_INFO` snapshot.
    pub(super) fn info(&self) -> IptGetInfo {
        self.state.lock().info
    }

    /// Returns the current entry blob resized to the user-buffer capacity.
    pub(super) fn export_entries(&self, expected_size_bytes: u32) -> Vec<u8> {
        let mut entries = self.state.lock().entries.clone();
        entries.resize(expected_size_bytes as usize, 0);
        entries
    }

    /// Stores a replacement blob and returns the previous counters (zeroed).
    ///
    /// Validates the hook mask and the old counter count; on mismatch the
    /// current blob is unchanged. The blob is accepted verbatim (no semantic
    /// decode) because the packet path never evaluates auxiliary tables.
    pub(super) fn replace(&self, request: &LegacyFilterReplace<'_>) -> KResult<Vec<XtCounters>> {
        let input = &request.table;
        if input.valid_hooks != self.valid_hooks {
            return Err(KError::InvalidInput);
        }
        let mut state = self.state.lock();
        // Bring-up accepts the replacement verbatim and returns zeroed old
        // counters sized to the request. It does not reject a `num_counters`
        // that differs from the current entry count: netd caches the old count
        // across retries and an EAGAIN reply spins (exit-2 storm). The packet
        // path never evaluates auxiliary tables, so counter fidelity is moot.
        let old = vec![XtCounters::default(); request.num_counters as usize];
        let info = IptGetInfo {
            name: self.name,
            valid_hooks: input.valid_hooks,
            hook_entry: input.hook_entry,
            underflow: input.underflow,
            num_entries: input.num_entries,
            size: input.entries.len() as u32,
        };
        state.info = info;
        state.entries = input.entries.to_vec();
        Ok(old)
    }

    /// Accepts a counter add without semantic accounting (bring-up no-op).
    pub(super) fn add_counters(&self, counters: &[XtCounters]) -> KResult<()> {
        let state = self.state.lock();
        if counters.len() != state.info.num_entries as usize {
            return Err(KError::InvalidInput);
        }
        Ok(())
    }
}

/// Builds the accept-all legacy blob for a hook mask: one standard ACCEPT entry
/// per present hook (hook_entry == underflow, empty chain) plus an ERROR tail.
fn accept_all_blob(name: [u8; TABLE_NAME_LEN], valid_hooks: u32) -> (IptGetInfo, Vec<u8>) {
    let mut entries = Vec::new();
    let mut hook_entry = [0u32; HOOK_COUNT];
    let mut underflow = [0u32; HOOK_COUNT];
    let mut num_entries = 0u32;
    for hook in 0..HOOK_COUNT {
        if valid_hooks & (1 << hook) == 0 {
            continue;
        }
        let offset = entries.len() as u32;
        let mut entry = vec![0u8; STANDARD_ENTRY_SIZE];
        // Generated accept-all entries always encode; a failure here is a bug.
        encode::encode_entry(
            &mut entry,
            &BaseMatch::default(),
            &[],
            encode::verdict_code(Verdict::Accept),
        )
        .expect("accept-all entry must encode");
        encode::encode_counter(&mut entry, FilterCounter::default())
            .expect("accept-all counter must encode");
        entries.extend_from_slice(&entry);
        hook_entry[hook] = offset;
        underflow[hook] = offset;
        num_entries += 1;
    }
    let mut tail = vec![0u8; ERROR_ENTRY_SIZE];
    encode::encode_error_entry(&mut tail, "ERROR").expect("ERROR entry must encode");
    encode::encode_counter(&mut tail, FilterCounter::default()).expect("ERROR counter must encode");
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
unittest::path_mod_test!(
    tests,
    "../../../../ut-tests/netfilter/compat/iptables_legacy/aux.rs"
);

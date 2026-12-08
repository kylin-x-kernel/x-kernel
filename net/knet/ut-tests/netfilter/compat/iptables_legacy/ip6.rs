// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! G70 IPv6 `ip6tables-legacy` accept-all blob layout tests.

use unittest::{assert, assert_eq, def_test};
use zerocopy::FromBytes;

use super::{
    IP6_ENTRY_SIZE, IP6_ERROR_ENTRY_SIZE, IP6_STANDARD_ENTRY_SIZE, Ip6Entry, accept_all_blob,
};
use crate::netfilter::compat::iptables_legacy::{FILTER_VALID_HOOKS, HOOK_COUNT};

#[def_test]
fn ip6_accept_all_blob_is_parseable() {
    let name = [0u8; 32];
    let (info, entries) = accept_all_blob(name, FILTER_VALID_HOOKS);
    // filter has three valid hooks (LOCAL_IN/FORWARD/LOCAL_OUT) + ERROR tail.
    assert_eq!(info.num_entries, 4);
    assert_eq!(entries.len(), info.size as usize);
    assert_eq!(
        entries.len(),
        3 * IP6_STANDARD_ENTRY_SIZE + IP6_ERROR_ENTRY_SIZE
    );
    // Each built-in chain is empty: hook_entry == underflow, and the entry at
    // that offset is a standard ACCEPT whose next_offset advances one record.
    for hook in 0..HOOK_COUNT {
        if FILTER_VALID_HOOKS & (1 << hook) == 0 {
            continue;
        }
        let off = info.hook_entry[hook] as usize;
        assert_eq!(info.hook_entry[hook], info.underflow[hook]);
        let entry = Ip6Entry::read_from_bytes(&entries[off..off + IP6_ENTRY_SIZE])
            .expect("ip6 entry header must parse");
        assert_eq!(entry.target_offset as usize, IP6_ENTRY_SIZE);
        assert_eq!(entry.next_offset as usize, IP6_STANDARD_ENTRY_SIZE);
    }
}

#[def_test]
fn ip6_entry_layout_matches_linux() {
    assert_eq!(IP6_ENTRY_SIZE, 168);
    assert!(IP6_STANDARD_ENTRY_SIZE > IP6_ENTRY_SIZE);
    assert!(IP6_ERROR_ENTRY_SIZE > IP6_ENTRY_SIZE);
}

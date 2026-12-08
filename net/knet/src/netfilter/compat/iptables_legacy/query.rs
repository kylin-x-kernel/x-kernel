// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Read the current legacy filter table.

use kerrno::{KError, KResult};

use super::{IptGetInfo, LegacyFilterTable, LegacyTableHandle, TableLayout};

impl LegacyTableHandle<'_> {
    /// Reads the current table info without encoding entries or reading counters.
    ///
    /// Must be called in a context that can sleep.
    /// Returns an error if the table is too large for the ABI fields.
    pub fn info(&self) -> KResult<IptGetInfo> {
        if let Some(aux) = self.aux() {
            return Ok(aux.info());
        }
        let (config, _markers) = self.filter_parts().expect("filter handle");
        config.with_state(|state| {
            let layout = TableLayout::new(state.table()).map_err(KError::from)?;
            Ok(IptGetInfo::from(&layout))
        })
    }

    /// Exports legacy entries sized to the user buffer and reads their counters.
    ///
    /// Must be called in a context that can sleep. The current table is encoded
    /// and the entry blob is resized to `expected_size_bytes` (truncated or
    /// zero-extended). Bring-up does not return `EAGAIN` on a size mismatch:
    /// netd's legacy reader caches the `GET_INFO` size across a concurrent
    /// `SET_REPLACE` and retries `GET_ENTRIES` with the stale size without
    /// re-reading `GET_INFO`, so an `EAGAIN` reply spins (~18k retries burning a
    /// vCPU). Returning a buffer-sized blob lets the call succeed and the boot
    /// proceed; the packet path only evaluates the accept-all global table.
    /// Errors leave the rules and counters unchanged.
    pub fn export_entries(&self, expected_size_bytes: u32) -> KResult<LegacyFilterTable> {
        if let Some(aux) = self.aux() {
            return Ok(LegacyFilterTable::from_aux_blob(
                aux.info(),
                aux.export_entries(expected_size_bytes),
            ));
        }
        let (config, markers) = self.filter_parts().expect("filter handle");
        let markers = markers.lock();
        config.with_state(|state| {
            let layout = TableLayout::new(state.table()).map_err(KError::from)?;
            let marker_counters = markers.for_generation(state.generation());
            let mut table = LegacyFilterTable::encode(state.table(), &layout, marker_counters)?;
            table.entries.resize(expected_size_bytes as usize, 0);
            Ok(table)
        })
    }
}

unittest::path_mod_test!(
    tests,
    "../../../../ut-tests/netfilter/compat/iptables_legacy/query.rs"
);

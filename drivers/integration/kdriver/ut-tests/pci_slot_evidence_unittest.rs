// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! The slot-evidence key rule: report keys must equal registration keys.
//!
//! The ledger meets a report and a book entry only under identical bus
//! instances. The adoption pass books every PCI-to-PCI bridge — flat or
//! nested at a non-zero BDF bus — on the ROOT PCI bus instance, while
//! endpoints are booked on the instance that owns their bus. Keying a
//! bridge report through the bus map instead picks the bridge's own child
//! instance: the nested bridge then never meets its book entry, accrues
//! misses from silence, and escalates a live switch (whole subtree) to
//! teardown.

use unittest::{assert_eq, def_test};

use super::*;

#[def_test]
fn bridge_key_is_root_even_when_nested() {
    let root = BusId::new(10);
    let child = BusId::new(11);
    let mut map = BTreeMap::new();
    map.insert(0u8, root);
    map.insert(1u8, child);

    // The regression shape: a bridge living at bus 1 (switch downstream
    // port). Its descriptor is booked on `root`; the report must key root.
    assert_eq!(
        evidence_key_bus(root, &map, 1, true),
        root,
        "a nested bridge report must key on the root instance"
    );
    // A flat root-port bridge agrees under either reading — keep it pinned.
    assert_eq!(evidence_key_bus(root, &map, 0, true), root);
}

#[def_test]
fn endpoint_key_follows_the_owning_instance() {
    let root = BusId::new(10);
    let child = BusId::new(11);
    let mut map = BTreeMap::new();
    map.insert(0u8, root);
    map.insert(1u8, child);

    // Endpoints are registered under the secondary-bus instance; the
    // evidence pass must agree (and stays root-fallback for unknown buses).
    assert_eq!(evidence_key_bus(root, &map, 1, false), child);
    assert_eq!(evidence_key_bus(root, &map, 9, false), root);
}

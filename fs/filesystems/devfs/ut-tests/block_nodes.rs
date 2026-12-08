// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Block-node PCI slot / BDF parsing tests.

use unittest::{assert_eq, def_test};

use super::{parse_pci_slot, virtio_pci_slot};

#[def_test]
fn virtio_slot_maps_emulator_layout() {
    assert_eq!(virtio_pci_slot("vda"), Some(3));
    assert_eq!(virtio_pci_slot("vdb"), Some(4));
    assert_eq!(virtio_pci_slot("vdc"), Some(5));
    assert_eq!(virtio_pci_slot("vdd"), Some(6));
    assert_eq!(virtio_pci_slot("dm-0"), None);
    assert_eq!(virtio_pci_slot("sda"), None);
}

#[def_test]
fn pci_bdf_parses_slot() {
    assert_eq!(parse_pci_slot("0000:00:06.0"), Some(6));
    assert_eq!(parse_pci_slot("0000:00:0a.0"), Some(10));
    assert_eq!(parse_pci_slot("0000:01:06.0"), None);
    assert_eq!(parse_pci_slot("0000:00:06.1"), None);
}
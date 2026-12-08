// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Port-I/O CAM address-encoding tests (no hardware access).

use unittest::{assert_eq, def_test};
use virtio_drivers::transport::pci::bus::DeviceFunction;

use crate::portio::config_address;

#[def_test]
fn address_encodes_bdf_and_register() {
    let df = DeviceFunction {
        bus: 0x12,
        device: 0x03,
        function: 0x1,
    };
    // enable | bus<<16 | device<<11 | function<<8 | reg&0xFC
    let expected = 0x8000_0000 | (0x12 << 16) | (0x03 << 11) | (0x1 << 8) | 0x10;
    assert_eq!(config_address(df, 0x10), expected);
}

#[def_test]
fn address_clears_low_register_bits() {
    let df = DeviceFunction {
        bus: 0,
        device: 0,
        function: 0,
    };
    // Register 0x13 dword-aligns to 0x10.
    assert_eq!(config_address(df, 0x13), 0x8000_0000 | 0x10);
}

#[def_test]
fn address_host_bridge_vendor_id() {
    let df = DeviceFunction {
        bus: 0,
        device: 0,
        function: 0,
    };
    assert_eq!(config_address(df, 0), 0x8000_0000);
}
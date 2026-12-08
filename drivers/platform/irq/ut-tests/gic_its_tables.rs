// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use arm_gic_driver::v3::ItsTableType;
use unittest::{assert_eq, def_test};

use super::tables::{ItsTableSizing, ItsTables, TableError, TableRegisters, validate_for_test};

#[def_test]
fn qemu_and_rk_tables_match_the_reviewed_budget() {
    assert_eq!(
        ItsTableSizing::qemu().bytes(),
        (65_536, 65_536, 262_144, 65_536, 65_536, 65_536, 576 * 1024)
    );
    assert_eq!(
        ItsTableSizing::rk3588().bytes(),
        (65_536, 65_536, 524_288, 65_536, 65_536, 16_384, 784 * 1024)
    );
}

#[def_test]
fn table_address_validation_rejects_64k_4k_and_256b_misalignment() {
    for (phys, align) in [(0x1000, 64 * 1024), (0x1800, 4 * 1024), (0x80, 256)] {
        assert_eq!(
            validate_for_test(phys, 4096, align),
            Err(TableError::Misaligned {
                table: "fixture",
                alignment: align,
            })
        );
    }
}

#[def_test]
fn table_address_validation_accepts_tib_and_rejects_48_bit_overrun() {
    assert_eq!(validate_for_test(1u64 << 40, 8192, 4096), Ok(()));
    assert_eq!(
        validate_for_test(1u64 << 48, 8192, 4096),
        Err(TableError::AddressOutOfRange { table: "fixture" })
    );
}

struct FakeBasers {
    values: [u64; 8],
    types: [Option<ItsTableType>; 8],
    flip: Option<(usize, u64)>,
}

impl FakeBasers {
    fn new() -> Self {
        let mut types = [None; 8];
        types[0] = Some(ItsTableType::Device);
        types[1] = Some(ItsTableType::Collection);
        Self {
            values: [0; 8],
            types,
            flip: None,
        }
    }
}

impl TableRegisters for FakeBasers {
    fn write_baser(&mut self, index: usize, value: u64) {
        self.values[index] = value;
    }

    fn read_baser(&self, index: usize) -> u64 {
        if let Some((flip_index, mask)) = self.flip
            && flip_index == index
        {
            self.values[index] ^ mask
        } else {
            self.values[index]
        }
    }

    fn baser_type(&self, index: usize) -> Option<ItsTableType> {
        self.types[index]
    }
}

#[def_test]
fn its_table_program_verifies_both_basers_and_rejects_readback_mismatch() {
    let mut tables = ItsTables::allocate(ItsTableSizing::qemu()).unwrap();
    let mut fake = FakeBasers::new();
    tables.program_its(&mut fake).unwrap();
    assert_ne!(fake.values[0], 0);
    assert_ne!(fake.values[1], 0);
    assert_eq!((fake.values[0] >> 8) & 0x3, 2, "DEV BASER PageSize=64K");
    assert_eq!((fake.values[1] >> 8) & 0x3, 2, "COLL BASER PageSize=64K");

    // InnerCache is implementation-defined; the address-only comparison must
    // tolerate it. A full-register equality would fail here.
    fake.flip = Some((0, 1 << 59));
    assert_eq!(tables.program_its(&mut fake), Ok(()));

    // KVM forces PageSize=64K; a readback that changed the encoded page size
    // must not be accepted.
    fake.flip = Some((0, 1 << 8));
    let expected = fake.values[0];
    assert_eq!(
        tables.program_its(&mut fake),
        Err(TableError::BaserReadback {
            table: "device",
            expected,
            actual: expected ^ (1 << 8),
        })
    );

    // The physical address is safety-critical and remains a hard failure.
    fake.flip = Some((0, 1 << 12));
    let expected = fake.values[0];
    assert_eq!(
        tables.program_its(&mut fake),
        Err(TableError::BaserReadback {
            table: "device",
            expected,
            actual: expected ^ (1 << 12),
        })
    );
}

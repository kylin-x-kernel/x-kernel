// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Wiring-layer pure helpers: area offset → shared-futex page coordinates.

use unittest::{assert_eq, def_test};

use super::page_coords;

#[def_test]
fn page_coords_split_offset() {
    assert_eq!(page_coords(0), (0, 0));
    assert_eq!(page_coords(4), (0, 4));
    assert_eq!(page_coords(4095), (0, 4095));
    assert_eq!(page_coords(4096), (1, 0));
    assert_eq!(page_coords(4096 + 128), (1, 128));
    assert_eq!(page_coords(1 << 20), (256, 0));
}

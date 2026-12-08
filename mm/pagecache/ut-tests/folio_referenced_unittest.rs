// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Referenced-bit semantics behind second-chance reclaim.
//!
//! The bit is per-folio and parallel-safe; the global reclaim pass itself is
//! exercised by the guest pressure regression, not here, because it walks every
//! registered mapping and would race other tests' caches.

use unittest::{assert, def_test};

use crate::Folio;

#[def_test]
fn referenced_bit_grants_one_second_chance() {
    let folio = Folio::new_zeroed(0).unwrap();
    // A fresh folio is unmarked: the first reclaim pass may evict it.
    assert!(!folio.take_referenced());
    // Access marks it; marking is idempotent.
    folio.mark_referenced();
    folio.mark_referenced();
    // The next pass clears the mark and skips it (second chance)...
    assert!(folio.take_referenced());
    // ...and a pass after that finds it unmarked again.
    assert!(!folio.take_referenced());
}

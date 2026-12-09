// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

use unittest::{assert, def_test};

#[def_test]
fn its_domain_is_registered_by_the_boot_orchestration() {
    // A GICv2 QEMU run has no ITS; there is no domain to assert. On a
    // GICv3 run, the marker is set only by the boot-orchestration call in
    // rust_main, so moving register_domain into kdevmanager would clear it.
    if irq_driver::gic::its::declared() {
        assert!(crate::its_registered_in_boot());
        assert!(irq_driver::gic::its::registered());
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! reboot(2) magic validation and command-constant sanity.
//!
//! The terminal commands (HALT/POWER_OFF/RESTART) are not exercised here:
//! they never return and would stop the test machine, and `sys_reboot`'s
//! capability check requires a user-thread context. The full RESTART path
//! (Android init InitFatalReboot) is validated by the emulator guest probe.

use unittest::{assert, assert_eq, def_test};

use super::*;

#[def_test]
fn magic_pair_accepts_linux_variants() {
    assert!(reboot_magic_valid(LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2));
    assert!(reboot_magic_valid(LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2A));
    assert!(reboot_magic_valid(LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2B));
    assert!(reboot_magic_valid(LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2C));
}

#[def_test]
fn magic_pair_rejects_wrong_values() {
    assert!(!reboot_magic_valid(0x1234_5678, LINUX_REBOOT_MAGIC2));
    assert!(!reboot_magic_valid(LINUX_REBOOT_MAGIC1, 0xdead_beef));
    assert!(!reboot_magic_valid(0, 0));
}

#[def_test]
fn restart_commands_are_distinct_terminals() {
    // RESTART/RESTART2 share the reset terminal but are distinct commands,
    // and neither collides with HALT/POWER_OFF/SW_SUSPEND.
    assert!(LINUX_REBOOT_CMD_RESTART != LINUX_REBOOT_CMD_RESTART2);
    assert!(LINUX_REBOOT_CMD_RESTART != LINUX_REBOOT_CMD_HALT);
    assert!(LINUX_REBOOT_CMD_RESTART != LINUX_REBOOT_CMD_POWER_OFF);
    assert!(LINUX_REBOOT_CMD_RESTART != LINUX_REBOOT_CMD_SW_SUSPEND);
    assert_eq!(LINUX_REBOOT_CMD_RESTART, 0x0123_4567);
    assert_eq!(LINUX_REBOOT_CMD_RESTART2, 0xa1b2_c3d4);
}
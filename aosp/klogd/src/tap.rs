// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Kernel-side log printing (the "tap").
//!
//! Prints text records the way `logcat -v threadtime` does, through the kernel
//! logger. Binary buffers and records below the tap level are skipped.

use log::info;

use crate::entry::Entry;

/// Default lowest priority printed: INFO (4), as Android's `I`.
pub const DEFAULT_LEVEL: u8 = 4;

/// Prints one record's text lines, if it passes `level`.
pub fn print(entry: &Entry, level: u8) {
    if let Some(text) = entry.text(level) {
        for line in text.lines() {
            info!("{}", line);
        }
    }
}

/// Prints one record at the default level.
pub fn tap(entry: &Entry) {
    print(entry, DEFAULT_LEVEL);
}

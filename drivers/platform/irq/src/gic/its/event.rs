// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Architecture-neutral ITS event-ID pool used by the MSI backend.
//!
//! The event ID is the device-visible `MsiMessage.data`; the devid is not part
//! of the message and stays in the ITS binding layer.

/// Maximum event IDs represented by one pool.
pub(super) const MAX_EVENTS: usize = 64;

/// Fixed-capacity event-ID allocator. Event ID 0 is valid.
pub(super) struct EventPool {
    max_events: usize,
    used: u64,
}

impl EventPool {
    pub(super) fn new(max_events: usize) -> Self {
        Self {
            max_events: max_events.min(MAX_EVENTS),
            used: 0,
        }
    }

    pub(super) fn alloc(&mut self) -> Option<u32> {
        for event in 0..self.max_events {
            let bit = 1u64 << event;
            if self.used & bit == 0 {
                self.used |= bit;
                return Some(event as u32);
            }
        }
        None
    }

    pub(super) fn is_allocated(&self, event: u32) -> bool {
        let event = event as usize;
        event < self.max_events && self.used & (1u64 << event) != 0
    }

    pub(super) fn free(&mut self, event: u32) -> bool {
        let event = event as usize;
        let Some(bit) = 1u64.checked_shl(event as u32) else {
            return false;
        };
        if event >= self.max_events || self.used & bit == 0 {
            return false;
        }
        self.used &= !bit;
        true
    }
}

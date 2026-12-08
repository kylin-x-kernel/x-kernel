// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! A small handle table mapping integer handles to shared objects.
//!
//! ION names each allocated buffer with a per-open handle. The table is pure
//! bookkeeping (no VFS, no allocation of the underlying buffer), so its insert /
//! lookup / release transitions are unit-tested directly. The ION device stores
//! one table per open file description as its private data.

use alloc::collections::BTreeMap;

/// Maps monotonically increasing handles to cloned-on-lookup objects.
///
/// Handle `0` is never handed out, so a caller can use it as "unset".
pub struct HandleTable<T> {
    next: u32,
    entries: BTreeMap<u32, T>,
}

impl<T: Clone> HandleTable<T> {
    /// Creates an empty table.
    pub fn new() -> Self {
        Self {
            next: 1,
            entries: BTreeMap::new(),
        }
    }

    /// Inserts `value` under a fresh handle and returns that handle.
    pub fn insert(&mut self, value: T) -> u32 {
        let handle = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.entries.insert(handle, value);
        handle
    }

    /// Returns a clone of the object named by `handle`, if present.
    pub fn get(&self, handle: u32) -> Option<T> {
        self.entries.get(&handle).cloned()
    }

    /// Removes and returns the object named by `handle`, if present.
    pub fn remove(&mut self, handle: u32) -> Option<T> {
        self.entries.remove(&handle)
    }

    /// Returns the number of live handles.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns whether no handles are live.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl<T: Clone> Default for HandleTable<T> {
    fn default() -> Self {
        Self::new()
    }
}

unittest::path_mod_test!(tests, "../ut-tests/handle.rs");

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Security-identifier (SID) interning.
//!
//! Contexts are interned as dense `u32` SIDs so process/thread/socket security
//! state carries plain integers instead of strings. SID `0` means "none" (an
//! unset `exec`/`fscreate`/`keycreate`/`sockcreate` attribute); the first real
//! context gets SID `1`.
//!
//! Allocation-only: no kernel crate, no lock. The global table lives behind the
//! personality state lock in [`crate`].

use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};

/// A security identifier: an index into the interned context table.
///
/// `0` is reserved for "none".
pub type Sid = u32;

/// The "none" SID (an unset creation attribute).
pub const SID_NONE: Sid = 0;

/// Interns context strings to dense SIDs and resolves them back.
#[derive(Default)]
pub struct SidTable {
    contexts: Vec<Arc<str>>,
    ids: BTreeMap<Arc<str>, Sid>,
}

impl SidTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Interns `ctx`, returning its SID (idempotent).
    ///
    /// An empty string interns to a real SID like any other context; callers
    /// that mean "unset" must use [`SID_NONE`] explicitly.
    pub fn intern(&mut self, ctx: &str) -> Sid {
        if let Some(&s) = self.ids.get(ctx) {
            return s;
        }
        let s: Arc<str> = Arc::from(ctx);
        self.contexts.push(Arc::clone(&s));
        let n = self.contexts.len() as Sid;
        self.ids.insert(s, n);
        n
    }

    /// Resolves a SID to its context, or `None` for `0`/out-of-range.
    pub fn get(&self, sid: Sid) -> Option<Arc<str>> {
        self.contexts.get((sid as usize).checked_sub(1)?).cloned()
    }

    /// Resolves a SID to a owned `String`, or `None`.
    pub fn get_string(&self, sid: Sid) -> Option<String> {
        self.get(sid).map(|c| String::from(c.as_ref()))
    }

    /// A context as the kernel hands it out (`SO_PEERSEC`, `/proc` attr files):
    /// NUL-terminated. `None` for an unset/unknown SID.
    pub fn context_bytes(&self, sid: Sid) -> Option<Vec<u8>> {
        let c = self.get(sid)?;
        let mut v = Vec::with_capacity(c.len() + 1);
        v.extend_from_slice(c.as_bytes());
        v.push(0);
        Some(v)
    }

    /// Number of interned contexts (excluding the reserved `0`).
    pub fn len(&self) -> usize {
        self.contexts.len()
    }

    /// Whether no context has been interned.
    pub fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Process, thread and socket security contexts, and `/proc/<pid>/attr` data.
//!
//! This module owns the context *storage model* and the attr-file read logic.
//! It is allocation-only; the global instance lives behind the personality
//! state lock in [`crate`].
//!
//! # Storage model (bring-up)
//!
//! Contexts are kept in crate-local side tables keyed by PID/TID. This keeps the
//! personality self-contained while the LSM hooks are not yet wired. The
//! production integration should embed [`ProcSec`]/[`ThreadSec`] into the
//! process credential and task so lifetime follows the task and PID reuse cannot
//! alias a stale label; see `WIRING.md`. The side tables here are cleared on the
//! exit hooks the integration calls.
//!
//! # Reference
//!
//! Behavior adapted from [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0).

use alloc::{collections::BTreeMap, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use crate::sid::{SID_NONE, Sid, SidTable};

/// `/proc/<pid>/attr` file names, in index order.
///
/// `current`/`prev` are per process; the rest are per thread. Linux keeps
/// `current`/`prev` per thread but changes them for the whole process; this
/// personality follows the per-process model (as zeroemu does).
pub const ATTRS: [&str; 6] = [
    "current",
    "prev",
    "exec",
    "fscreate",
    "keycreate",
    "sockcreate",
];

/// Index of `current` in [`ATTRS`].
pub const CURRENT: usize = 0;
/// Index of `prev` in [`ATTRS`].
pub const PREV: usize = 1;
/// Index of `exec` in [`ATTRS`].
pub const EXEC: usize = 2;
/// Index of `fscreate` in [`ATTRS`].
pub const FSCREATE: usize = 3;
/// Index of `keycreate` in [`ATTRS`].
pub const KEYCREATE: usize = 4;
/// Index of `sockcreate` in [`ATTRS`].
pub const SOCKCREATE: usize = 5;

/// A process's current context and the one it had before its last `execve`.
pub struct ProcSec {
    current: AtomicU32,
    prev: AtomicU32,
}

impl ProcSec {
    /// A process security state with the given current/previous SIDs.
    pub fn new(current: Sid, prev: Sid) -> Self {
        Self {
            current: AtomicU32::new(current),
            prev: AtomicU32::new(prev),
        }
    }

    /// The current SID.
    pub fn current(&self) -> Sid {
        self.current.load(Ordering::Relaxed)
    }

    /// The previous (pre-exec) SID.
    pub fn prev(&self) -> Sid {
        self.prev.load(Ordering::Relaxed)
    }

    /// Sets the current SID.
    pub fn set_current(&self, sid: Sid) {
        self.current.store(sid, Ordering::Relaxed);
    }

    /// Sets the previous SID.
    pub fn set_prev(&self, sid: Sid) {
        self.prev.store(sid, Ordering::Relaxed);
    }
}

impl Clone for ProcSec {
    fn clone(&self) -> Self {
        Self::new(self.current(), self.prev())
    }
}

/// A thread's next-exec / file / key / socket creation contexts.
///
/// `0` ([`SID_NONE`]) means "use the default" for each attribute.
#[derive(Default)]
pub struct ThreadSec {
    exec: AtomicU32,
    fscreate: AtomicU32,
    keycreate: AtomicU32,
    sockcreate: AtomicU32,
}

impl ThreadSec {
    /// Reads a creation attribute by its [`ATTRS`] index (`EXEC`..=`SOCKCREATE`).
    ///
    /// Indices outside that range read as [`SID_NONE`].
    pub fn get(&self, which: usize) -> Sid {
        match which {
            EXEC => self.exec.load(Ordering::Relaxed),
            FSCREATE => self.fscreate.load(Ordering::Relaxed),
            KEYCREATE => self.keycreate.load(Ordering::Relaxed),
            SOCKCREATE => self.sockcreate.load(Ordering::Relaxed),
            _ => SID_NONE,
        }
    }

    /// Sets a creation attribute by its [`ATTRS`] index.
    pub fn set(&self, which: usize, sid: Sid) {
        let slot = match which {
            EXEC => &self.exec,
            FSCREATE => &self.fscreate,
            KEYCREATE => &self.keycreate,
            SOCKCREATE => &self.sockcreate,
            _ => return,
        };
        slot.store(sid, Ordering::Relaxed);
    }

    /// Copies the creating thread's attributes on clone/fork, as Linux copies
    /// its credential.
    pub fn inherit(&self, from: &Self) {
        for which in [EXEC, FSCREATE, KEYCREATE, SOCKCREATE] {
            self.set(which, from.get(which));
        }
    }

    /// Resets the file/key/socket creation attributes (not `exec`).
    ///
    /// Called after an exec transition, as Linux drops the creation contexts.
    pub fn reset_creation(&self) {
        for which in [FSCREATE, KEYCREATE, SOCKCREATE] {
            self.set(which, SID_NONE);
        }
    }
}

/// Crate-local context side tables, keyed by PID/TID.
///
/// See the module note on the bring-up storage model and `WIRING.md`.
#[derive(Default)]
pub struct ContextStore {
    procs: BTreeMap<u32, ProcSec>,
    threads: BTreeMap<u32, ThreadSec>,
}

impl ContextStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a process with the given current/previous SIDs.
    pub fn init_process(&mut self, pid: u32, current: Sid, prev: Sid) {
        self.procs.insert(pid, ProcSec::new(current, prev));
    }

    /// A process's security state, if registered.
    pub fn process(&self, pid: u32) -> Option<&ProcSec> {
        self.procs.get(&pid)
    }

    /// Copies a parent's process context to a child on fork.
    pub fn fork_process(&mut self, parent: u32, child: u32) {
        if let Some(p) = self.procs.get(&parent) {
            let c = p.clone();
            self.procs.insert(child, c);
        }
    }

    /// Drops a process's context on exit.
    pub fn exit_process(&mut self, pid: u32) {
        self.procs.remove(&pid);
    }

    /// Registers a thread with default (unset) creation attributes.
    pub fn init_thread(&mut self, tid: u32) {
        self.threads.entry(tid).or_default();
    }

    /// A thread's security state, if registered.
    pub fn thread(&self, tid: u32) -> Option<&ThreadSec> {
        self.threads.get(&tid)
    }

    /// Copies a parent thread's creation attributes to a child on clone.
    pub fn fork_thread(&mut self, parent: u32, child: u32) {
        let inherited = self.threads.get(&parent).map(|p| {
            [
                p.get(EXEC),
                p.get(FSCREATE),
                p.get(KEYCREATE),
                p.get(SOCKCREATE),
            ]
        });
        let child_sec = self.threads.entry(child).or_default();
        if let Some(vals) = inherited {
            for (which, v) in [EXEC, FSCREATE, KEYCREATE, SOCKCREATE]
                .into_iter()
                .zip(vals)
            {
                child_sec.set(which, v);
            }
        }
    }

    /// Drops a thread's context on exit.
    pub fn exit_thread(&mut self, tid: u32) {
        self.threads.remove(&tid);
    }

    /// The label a socket created by `tid` in process `pid` gets: the thread's
    /// `sockcreate` context, else the process's current context.
    pub fn socket_sid(&self, tid: u32, pid: u32) -> Sid {
        match self.thread(tid).map_or(SID_NONE, |t| t.get(SOCKCREATE)) {
            SID_NONE => self.process(pid).map_or(SID_NONE, |p| p.current()),
            s => s,
        }
    }

    /// Reads `/proc/<pid>/attr/<which>` as NUL-terminated bytes (empty if unset).
    ///
    /// `current`/`prev` come from the process; the rest from the thread.
    pub fn attr_read(&self, sids: &SidTable, pid: u32, tid: u32, which: usize) -> Vec<u8> {
        let sid = match which {
            CURRENT => self.process(pid).map_or(SID_NONE, |p| p.current()),
            PREV => self.process(pid).map_or(SID_NONE, |p| p.prev()),
            _ => self.thread(tid).map_or(SID_NONE, |t| t.get(which)),
        };
        if sid == SID_NONE && which == CURRENT {
            // Linux always reports a security context for a live task; an
            // unlabeled task carries the initial kernel SID. Returning empty
            // here makes libselinux `getcon()` yield NULL, and callers that
            // stream the context (servicemanager/hwservicemanager logging)
            // crash in `strlen(NULL)`. Report the initial context instead.
            return b"u:r:kernel:s0\0".to_vec();
        }
        sids.context_bytes(sid).unwrap_or_default()
    }
}

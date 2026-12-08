// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Android SELinux personality for X-Kernel (permissive default, enforcing-capable).
//!
//! # Status
//!
//! Crate-local implementation of the SELinux *personality*: SID interning,
//! process/thread/socket security contexts, `/proc/<pid>/attr` data, selinuxfs
//! nodes, CIL policy parsing (including `allow` rules), file labels from
//! `security.selinux` xattrs, exec domain transitions, and an access-vector
//! cache (AVC) that evaluates `allow` rules. **Default permissive**: contexts,
//! transitions and denials are tracked and audited, but access is only denied
//! when userspace sets `enforce=1` (selinuxfs `enforce` write or
//! [`set_enforcing`]). With no policy loaded every access is allowed.
//!
//! The LSM hook call sites in `kvfs`, `kprocess`, `knet` and `kbinder` are NOT
//! wired here; this crate exposes the personality API and `WIRING.md` defines the
//! hook traits and call sites the integration phase adds.
//!
//! # Ownership boundary
//!
//! `kselinux` owns the SELinux policy model, SID table, context side tables and
//! selinuxfs data plane. It does not own VFS, process or socket state: it
//! consumes identities (PID/TID) and xattr bytes supplied by the host hooks.
//!
//! # Reference
//!
//! Behavior adapted from [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux.rs` and `src/kernel/selinux/policy.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). Clean-room
//! reimplementation for X-Kernel `no_std`; not a copy of GPL Linux SELinux code.
//!
//! # Configuration
//!
//! Selected by Kconfig `KFEAT_AOSP_SELINUX` (integration maps it to a
//! `kfeat/aosp_selinux` Cargo feature). Default off.

#![no_std]

extern crate alloc;

pub mod cil;
pub mod context;
pub mod policy;
pub mod selinuxfs;
pub mod sid;
pub mod vfs;

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering, fence};

use context::{CURRENT, EXEC, PREV};
use kerrno::{KError, KResult};
use klazy::Lazy;
use ksync::Mutex;
use policy::Policy;
use selinuxfs::STATUS_LEN;
use sid::{SID_NONE, Sid, SidTable};

/// The unlabeled initial context for a file with no `security.selinux` xattr.
pub const UNLABELED: &str = "u:object_r:unlabeled:s0";
/// The context handed to servicemanager for a caller with no label yet.
pub const SECCTX_UNLABELED: &[u8] = b"u:r:kernel:s0\0";

/// The mutable personality state, behind one lock.
struct State {
    sids: SidTable,
    policy: Option<Arc<Policy>>,
    /// Raw binary policydb image accepted through the selinuxfs `load` node
    /// (Android's precompiled_sepolicy). Bring-up keeps the image without
    /// parsing it; the permissive data plane decides from the CIL model.
    raw_policy: Option<Vec<u8>>,
    contexts: context::ContextStore,
    bools: BTreeMap<String, (bool, bool)>,
    policyload: u32,
    seq: u32,
    status: [u8; STATUS_LEN],
    /// Access-vector cache: (subject SID, object SID, class) -> granted mask.
    avc: BTreeMap<(Sid, Sid, u16), u32>,
    avc_lookups: u64,
    avc_hits: u64,
    avc_misses: u64,
    avc_allocs: u64,
    avc_reclaims: u64,
}

/// The AVC entry bound before a wholesale reclaim (selinuxfs `cache_threshold`).
const AVC_THRESHOLD: usize = 512;

/// The SELinux personality instance.
pub struct Selinux {
    state: Mutex<State>,
    enforcing: AtomicBool,
}

impl Selinux {
    fn new() -> Self {
        let mut status = [0u8; STATUS_LEN];
        // version = 1, sequence = 2 (even, stable), enforcing/policyload = 0.
        status[0..4].copy_from_slice(&1u32.to_le_bytes());
        status[4..8].copy_from_slice(&2u32.to_le_bytes());
        Self {
            state: Mutex::new(State {
                sids: SidTable::new(),
                policy: None,
                raw_policy: None,
                contexts: context::ContextStore::new(),
                bools: BTreeMap::new(),
                policyload: 0,
                seq: 2,
                status,
                avc: BTreeMap::new(),
                avc_lookups: 0,
                avc_hits: 0,
                avc_misses: 0,
                avc_allocs: 0,
                avc_reclaims: 0,
            }),
            enforcing: AtomicBool::new(false),
        }
    }
}

/// The global personality instance.
static SELINUX: Lazy<Selinux> = Lazy::new(Selinux::new);

/// Locks the global state.
fn state() -> ksync::MutexGuard<'static, State> {
    SELINUX.state.lock()
}

/// A snapshot of the parsed policy (empty/default if none loaded).
pub fn policy_snapshot() -> Arc<Policy> {
    state().policy.clone().unwrap_or_default()
}

/// Publishes the status page around the current enforcing/policyload.
///
/// The sequence is odd while the other fields change and the even value is
/// stored last: libselinux accepts a read only when the sequence is even and
/// unchanged, and the page is mapped `MAP_SHARED`.
fn update_status(st: &mut State) {
    st.seq = st.seq.wrapping_add(1);
    st.status[4..8].copy_from_slice(&st.seq.to_le_bytes());
    fence(Ordering::SeqCst);
    let enf = SELINUX.enforcing.load(Ordering::Relaxed) as u32;
    st.status[8..12].copy_from_slice(&enf.to_le_bytes());
    st.status[12..16].copy_from_slice(&st.policyload.to_le_bytes());
    st.status[16..20].copy_from_slice(&0u32.to_le_bytes());
    st.status[0..4].copy_from_slice(&1u32.to_le_bytes());
    fence(Ordering::SeqCst);
    st.seq = st.seq.wrapping_add(1);
    st.status[4..8].copy_from_slice(&st.seq.to_le_bytes());
    // Mirror the update into the page userspace maps (if any mapping exists).
    // Called with the personality lock held; takes only the page lock.
    crate::vfs::status_page_sync(&st.status);
}

/// Copies the current 20-byte `selinux_kernel_status` image. The status-page
/// mmap path seeds the shared page from this snapshot.
pub fn status_snapshot() -> [u8; STATUS_LEN] {
    state().status
}

// ---------------------------------------------------------------------------
// SID interning and context resolution
// ---------------------------------------------------------------------------

/// Interns a context string, returning its SID (idempotent).
pub fn sid(ctx: &str) -> Sid {
    state().sids.intern(ctx)
}

/// Resolves a SID to its context string, or `None` for unset/unknown.
pub fn context(sid: Sid) -> Option<String> {
    state().sids.get_string(sid)
}

/// A context as the kernel hands it out (`SO_PEERSEC`, attr files): NUL-terminated.
pub fn context_bytes(sid: Sid) -> Option<Vec<u8>> {
    state().sids.context_bytes(sid)
}

/// Canonicalizes a context against the loaded policy.
pub fn canonical(ctx: &str) -> KResult<String> {
    policy_snapshot()
        .canonical(ctx)
        .map_err(|_| KError::InvalidInput)
}

/// `security_compute_create` against the loaded policy.
pub fn compute_create(scon: &str, tcon: &str, class: u16, name: Option<&str>) -> KResult<String> {
    policy_snapshot()
        .compute_create(scon, tcon, class, name)
        .map_err(|_| KError::InvalidInput)
}

/// The label of a file from its `security.selinux` xattr value.
pub fn file_context(xattr: Option<&[u8]>) -> String {
    selinuxfs::file_context_from_xattr(xattr)
}

// ---------------------------------------------------------------------------
// Policy load and enforcing flag
// ---------------------------------------------------------------------------

/// Loads a policy from CIL texts (the files init's first stage compiles).
///
/// Replaces the cached policy, clears pending booleans, bumps the policyload
/// counter and republishes the status page. The binary `load` node stores the
/// raw policydb image separately (see [`selinuxfs_write`]); it does not parse
/// the binary format at the permissive milestone.
pub fn load_policy(texts: &[&str]) {
    let parsed = Arc::new(cil::parse_cil(texts));
    log::debug!(
        "kselinux: loaded CIL policy ({} classes)",
        parsed.classes.len()
    );
    let mut st = state();
    st.policy = Some(parsed);
    st.bools.clear();
    st.avc.clear();
    st.policyload = st.policyload.wrapping_add(1);
    update_status(&mut st);
}

/// Drops the cached policy (next use sees an empty policy until [`load_policy`]).
pub fn clear_policy() {
    let mut st = state();
    st.policy = None;
    st.raw_policy = None;
    st.bools.clear();
    st.avc.clear();
    st.policyload = st.policyload.wrapping_add(1);
    update_status(&mut st);
}

/// Sets the enforcing flag. Permissive milestone: reported, never denies.
pub fn set_enforcing(on: bool) {
    if SELINUX.enforcing.swap(on, Ordering::Relaxed) != on {
        update_status(&mut state());
    }
}

/// Whether the enforcing flag is set.
pub fn is_enforcing() -> bool {
    SELINUX.enforcing.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Process / thread / socket contexts
// ---------------------------------------------------------------------------

/// Registers a process with the given current/previous context strings.
pub fn init_process(pid: u32, current: &str, prev: &str) {
    let mut st = state();
    let c = st.sids.intern(current);
    let p = st.sids.intern(prev);
    st.contexts.init_process(pid, c, p);
}

/// A process's current SID (`0` if unregistered).
pub fn process_current(pid: u32) -> Sid {
    state()
        .contexts
        .process(pid)
        .map_or(SID_NONE, |p| p.current())
}

/// A process's previous (pre-exec) SID.
pub fn process_prev(pid: u32) -> Sid {
    state().contexts.process(pid).map_or(SID_NONE, |p| p.prev())
}

/// Sets a process's current SID (a `setcon` dyntransition).
pub fn set_process_current(pid: u32, sid: Sid) {
    if let Some(p) = state().contexts.process(pid) {
        p.set_current(sid);
    }
}

/// Copies a parent's process context to a child on fork.
pub fn fork_process(parent: u32, child: u32) {
    state().contexts.fork_process(parent, child);
}

/// Drops a process's context on exit.
pub fn exit_process(pid: u32) {
    state().contexts.exit_process(pid);
}

/// Registers a thread with default (unset) creation attributes.
pub fn init_thread(tid: u32) {
    state().contexts.init_thread(tid);
}

/// Copies a parent thread's creation attributes to a child on clone.
pub fn fork_thread(parent: u32, child: u32) {
    state().contexts.fork_thread(parent, child);
}

/// Drops a thread's context on exit.
pub fn exit_thread(tid: u32) {
    state().contexts.exit_thread(tid);
}

/// Reads a thread's creation attribute by [`context::ATTRS`] index.
pub fn thread_attr(tid: u32, which: usize) -> Sid {
    state()
        .contexts
        .thread(tid)
        .map_or(SID_NONE, |t| t.get(which))
}

/// Sets a thread's creation attribute by [`context::ATTRS`] index.
pub fn set_thread_attr(tid: u32, which: usize, sid: Sid) {
    if let Some(t) = state().contexts.thread(tid) {
        t.set(which, sid);
    }
}

/// The label a socket created by `tid` in process `pid` gets.
pub fn socket_sid(tid: u32, pid: u32) -> Sid {
    state().contexts.socket_sid(tid, pid)
}

/// Applies an execve's transition to process `pid` / thread `tid`.
///
/// Uses the thread's `exec` context if set, else the policy's `process` type
/// transition for the executable's label `file_ctx`. Stores the new current
/// context, keeps the old as `prev`, and resets the file/key/socket creation
/// attributes. Returns the new current SID.
pub fn exec_transition(pid: u32, tid: u32, file_ctx: &str) -> Sid {
    let mut st = state();
    let cur = st.contexts.process(pid).map_or(SID_NONE, |p| p.current());
    let exec_attr = st.contexts.thread(tid).map_or(SID_NONE, |t| t.get(EXEC));

    let new = if exec_attr != SID_NONE {
        if let Some(t) = st.contexts.thread(tid) {
            t.set(EXEC, SID_NONE);
        }
        exec_attr
    } else {
        let p = st.policy.clone().unwrap_or_default();
        let scon = st.sids.get_string(cur).unwrap_or_default();
        let computed = p
            .class_index("process")
            .and_then(|c| p.compute_create(&scon, file_ctx, c, None).ok());
        match computed {
            Some(c) => st.sids.intern(&c),
            None => cur,
        }
    };

    if let Some(p) = st.contexts.process(pid) {
        p.set_prev(cur);
        p.set_current(new);
    }
    if let Some(t) = st.contexts.thread(tid) {
        t.reset_creation();
    }
    new
}

// ---------------------------------------------------------------------------
// Access decision: AVC + allow-rule evaluation (permissive / enforcing)
// ---------------------------------------------------------------------------

/// Count of access-audit events recorded by the hooks.
static ACCESS_AUDITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Count of access decisions the policy denied (audited in both modes).
static ACCESS_DENIED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// AVC denial console rate-limit (printk-style: 10 bursts per 5s window).
///
/// Permissive boot generates thousands of identical `avc: denied` audits (the
/// kernel context accessing unlabeled objects). At 38400 baud each console line
/// costs ~20ms, so an unbounded flood adds seconds of boot latency and can trip
/// the system_server Watchdog. The decision itself is unaffected — only the
/// console emission is throttled; every denial is still counted in
/// [`ACCESS_DENIED`] and cached in the AVC.
static AVC_WARN_WINDOW_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static AVC_WARN_BURST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static AVC_WARN_SUPPRESSED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Rate-limit window length (5s) and burst budget, mirroring Linux
/// `DEFAULT_RATELIMIT_INTERVAL` / `DEFAULT_RATELIMIT_BURST`.
const AVC_WARN_INTERVAL_NS: u64 = 5_000_000_000;
const AVC_WARN_BURST_MAX: u64 = 10;

/// Returns true if this denial may be printed to the console now.
fn avc_warn_allowed() -> bool {
    let now = khal::time::monotonic_time_nanos();
    let start = AVC_WARN_WINDOW_NS.load(Ordering::Relaxed);
    if now.saturating_sub(start) >= AVC_WARN_INTERVAL_NS {
        // New window: report how many were suppressed in the previous one, then
        // reset the budget. Best-effort under concurrency (ratelimit is advisory).
        let suppressed = AVC_WARN_SUPPRESSED.swap(0, Ordering::Relaxed);
        if suppressed > 0 {
            log::warn!("avc: {suppressed} denied messages suppressed in last window");
        }
        AVC_WARN_WINDOW_NS.store(now, Ordering::Relaxed);
        AVC_WARN_BURST.store(0, Ordering::Relaxed);
    }
    if AVC_WARN_BURST.fetch_add(1, Ordering::Relaxed) < AVC_WARN_BURST_MAX {
        true
    } else {
        AVC_WARN_SUPPRESSED.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// Decides an access against the loaded policy's `allow` rules through the AVC.
///
/// `scon`/`tcon` are the subject/object contexts, `class` the object class name
/// (`file`, `dir`, …), `perms` the requested permission mask.
///
/// - No policy loaded, or an unknown class (`deny_unknown=0`): allow.
/// - Granted: allow.
/// - Denied: audit the denial; return `false` only in enforcing mode. Permissive
///   mode records the denial but still allows, so boot and tests are unchanged
///   until userspace writes `enforce=1`.
///
/// The AVC caches the granted mask per (subject SID, object SID, class); a policy
/// load clears it. The decision takes the personality lock (lock order: caller
/// inode/data locks -> personality); it never takes VFS locks.
pub fn audit_access(scon: &str, tcon: &str, class: &str, perms: u32) -> bool {
    ACCESS_AUDITS.fetch_add(1, Ordering::Relaxed);
    let mut st = state();
    let Some(p) = st.policy.clone() else {
        return true;
    };
    if p.is_empty() {
        return true;
    }
    let Some(class_ix) = p.class_index(class) else {
        return true;
    };

    let ssid = st.sids.intern(scon);
    let tsid = st.sids.intern(tcon);
    let key = (ssid, tsid, class_ix);
    st.avc_lookups = st.avc_lookups.wrapping_add(1);
    let allowed = match st.avc.get(&key) {
        Some(&mask) => {
            st.avc_hits = st.avc_hits.wrapping_add(1);
            mask
        }
        None => {
            st.avc_misses = st.avc_misses.wrapping_add(1);
            let mask = p.mask_for(scon, tcon, class_ix);
            if st.avc.len() >= AVC_THRESHOLD {
                st.avc.clear();
                st.avc_reclaims = st.avc_reclaims.wrapping_add(1);
            }
            st.avc.insert(key, mask);
            st.avc_allocs = st.avc_allocs.wrapping_add(1);
            mask
        }
    };

    if allowed & perms == perms {
        return true;
    }
    ACCESS_DENIED.fetch_add(1, Ordering::Relaxed);
    let enforcing = SELINUX.enforcing.load(Ordering::Relaxed);
    if avc_warn_allowed() {
        log::warn!(
            "avc: denied {{ scontext={scon} tcontext={tcon} tclass={class} perms={perms:#x} }} \
             permissive={}",
            !enforcing
        );
    }
    !enforcing
}

/// The number of access-audit events recorded so far.
pub fn access_audit_count() -> u64 {
    ACCESS_AUDITS.load(Ordering::Relaxed)
}

/// The number of access decisions the policy denied so far.
pub fn access_denied_count() -> u64 {
    ACCESS_DENIED.load(Ordering::Relaxed)
}

/// AVC counters as (lookups, hits, misses, allocations, reclaims), for selinuxfs.
pub fn avc_stats() -> (u64, u64, u64, u64, u64) {
    let st = state();
    (
        st.avc_lookups,
        st.avc_hits,
        st.avc_misses,
        st.avc_allocs,
        st.avc_reclaims,
    )
}

/// The number of cached AVC entries.
pub fn avc_entries() -> usize {
    state().avc.len()
}

// ---------------------------------------------------------------------------
// /proc/<pid>/attr interface
// ---------------------------------------------------------------------------

/// Reads `/proc/<pid>/attr/<which>` as NUL-terminated bytes (empty if unset).
pub fn attr_read(pid: u32, tid: u32, which: usize) -> Vec<u8> {
    let st = state();
    st.contexts.attr_read(&st.sids, pid, tid, which)
}

/// Writes `/proc/<pid>/attr/<which>`, as Linux's `selinux_setprocattr`.
///
/// Only the thread itself may write (`caller_tid == tid`). An empty value (or a
/// lone NUL/newline) clears; a trailing newline is dropped. Writing `current`
/// with a non-empty value is a dyntransition; writing `prev` is rejected; the
/// creation attributes accept any canonical context (or clear).
pub fn attr_write(
    pid: u32,
    tid: u32,
    which: usize,
    data: &[u8],
    caller_tid: u32,
) -> KResult<usize> {
    if caller_tid != tid {
        return Err(KError::PermissionDenied);
    }
    let mut st = state();
    let sid = match data {
        [] | [0, ..] | [b'\n', ..] => SID_NONE,
        _ => {
            let v = data.strip_suffix(b"\n").unwrap_or(data);
            let ctx = String::from_utf8_lossy(v);
            let p = st.policy.clone().unwrap_or_default();
            let canon = match p.canonical(&ctx) {
                Ok(c) => c,
                // A binary policydb is loaded but not parsed at the permissive
                // milestone, so the CIL model may lack types the real policy
                // defines (e.g. `vendor_init`). Rejecting such a well-formed
                // context makes init's setexeccon fail with EINVAL, which aborts
                // the vendor_init subcontext and apexd-bootstrap and triggers a
                // reboot loop. Trust the shape when the raw image is present.
                Err(_) if st.raw_policy.is_some() => {
                    policy::canonical_shape(&ctx).map_err(|_| KError::InvalidInput)?
                }
                Err(_) => return Err(KError::InvalidInput),
            };
            st.sids.intern(&canon)
        }
    };
    match which {
        CURRENT if sid != SID_NONE => {
            if let Some(p) = st.contexts.process(pid) {
                p.set_current(sid);
            }
        }
        CURRENT | PREV => return Err(KError::InvalidInput),
        w => {
            if let Some(t) = st.contexts.thread(tid) {
                t.set(w, sid);
            }
        }
    }
    Ok(data.len())
}

// ---------------------------------------------------------------------------
// selinuxfs data plane
// ---------------------------------------------------------------------------

/// Reads a selinuxfs node's contents.
pub fn selinuxfs_read(ino: u64) -> KResult<Vec<u8>> {
    // The `policy` node reads back the raw binary policydb image accepted by
    // the `load` node (Linux /sys/fs/selinux/policy). Empty before any load.
    if selinuxfs::fixed_name(ino) == Some("policy") {
        let st = state();
        return Ok(st.raw_policy.clone().unwrap_or_default());
    }
    let (p, bools, status, enf) = {
        let st = state();
        (
            st.policy.clone().unwrap_or_default(),
            st.bools.clone(),
            st.status,
            SELINUX.enforcing.load(Ordering::Relaxed),
        )
    };
    selinuxfs::read(ino, &p, enf, &bools, &status)
}

/// Writes a selinuxfs node (enforce/load/booleans/commit/etc.).
pub fn selinuxfs_write(ino: u64, data: &[u8]) -> KResult<usize> {
    let mut st = state();
    match selinuxfs::fixed_name(ino) {
        Some("enforce") => {
            let on = selinuxfs::int_arg(data)? != 0;
            if SELINUX.enforcing.swap(on, Ordering::Relaxed) != on {
                update_status(&mut st);
            }
        }
        Some("checkreqprot" | "disable" | "cache_threshold") => {
            selinuxfs::int_arg(data)?;
        }
        Some("load") => {
            // A binary policydb load (Android's precompiled_sepolicy, several
            // MiB in one write). Bring-up stores the raw image and marks the
            // policy loaded without parsing the binary format; the permissive
            // data plane keeps deciding from any CIL model already loaded.
            // The write transport must not cap the image size (Linux's
            // selinuxfs load accepts the whole policy in one write).
            let mut raw = Vec::new();
            raw.try_reserve_exact(data.len())
                .map_err(|_| KError::NoMemory)?;
            raw.extend_from_slice(data);
            st.raw_policy = Some(raw);
            st.bools.clear();
            st.avc.clear();
            st.policyload = st.policyload.wrapping_add(1);
            update_status(&mut st);
        }
        Some("commit_pending_bools") => {
            if selinuxfs::int_arg(data)? != 0 {
                for v in st.bools.values_mut() {
                    v.0 = v.1;
                }
            }
        }
        Some("validatetrans") => {}
        _ => {
            if let Some(a) = selinuxfs::bool_ino_index(ino) {
                let on = selinuxfs::int_arg(data)? != 0;
                let p = st.policy.clone().unwrap_or_default();
                let (name, default) = p.bools.get(a).ok_or(KError::NotFound)?;
                st.bools
                    .entry(name.clone())
                    .or_insert((*default, *default))
                    .1 = on;
            } else {
                return Err(KError::InvalidInput);
            }
        }
    }
    Ok(data.len())
}

/// Answers a selinuxfs write-then-read transaction.
pub fn selinuxfs_transact(name: &str, req: &[u8]) -> KResult<Vec<u8>> {
    let (p, policyload) = {
        let st = state();
        (st.policy.clone().unwrap_or_default(), st.policyload)
    };
    selinuxfs::transact(name, req, &p, policyload)
}

/// A selinuxfs directory's entries.
pub fn selinuxfs_children(dir: u64) -> Option<Vec<(String, u64)>> {
    selinuxfs::children(dir, &policy_snapshot())
}

/// A selinuxfs node's mode.
pub fn selinuxfs_mode(ino: u64) -> Option<u32> {
    selinuxfs::mode(ino, &policy_snapshot())
}

/// The parent of a selinuxfs directory.
pub fn selinuxfs_parent(dir: u64) -> u64 {
    selinuxfs::parent(dir)
}

/// Looks up `name` in selinuxfs directory `dir`.
pub fn selinuxfs_lookup(dir: u64, name: &str) -> Option<u64> {
    match name {
        "." => Some(dir),
        ".." => Some(selinuxfs::parent(dir)),
        _ => selinuxfs_children(dir)?
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, i)| i),
    }
}

/// A copy of the current `selinux_kernel_status` page (for the mappable node).
pub fn selinuxfs_status_page() -> [u8; STATUS_LEN] {
    state().status
}

/// Registers the selinuxfs filesystem type at linker init. Android's init
/// mounts `/sys/fs/selinux` itself; the kernel only provides the type.
#[macros::register_init]
fn init_selinuxfs() {
    vfs::register();
    kvfs::security::register_access_sink(kvfs_access_sink);
    kvfs::security::register_initial_label_sink(initial_inode_label);
}

/// The initial context an inode carries before any `security.selinux` xattr is
/// stored. Linux labels every inode at creation with its initial SID, so a
/// `getxattr(security.selinux)` on a fresh inode returns a context rather than
/// `ENODATA`; restorecon's `lgetfilecon`→`lsetfilecon` sequence depends on it.
fn initial_inode_label() -> &'static str {
    UNLABELED
}

/// The VFS access sink: resolves the subject context from the process side
/// table and the object label supplied by the hook, then decides through the
/// AVC. Returns the decision so the VFS layer can deny in enforcing mode.
///
/// `perms` is the Linux `MAY_*` access mask from the VFS hook; it is translated
/// into the loaded policy's class permission bits before evaluation.
fn kvfs_access_sink(
    class: &str,
    perms: u32,
    subject_pid: u32,
    _subject_tid: u32,
    object_label: Option<&str>,
) -> bool {
    let scon = context(process_current(subject_pid)).unwrap_or_else(|| UNLABELED.to_string());
    let tcon = object_label.unwrap_or(UNLABELED);
    let policy_perms = may_to_policy_perms(class, perms);
    audit_access(&scon, tcon, class, policy_perms)
}

/// Linux `MAY_*` access bits, matching `kvfs::Permission` (the VFS hook contract).
const MAY_EXEC: u32 = 0x1;
const MAY_WRITE: u32 = 0x2;
const MAY_READ: u32 = 0x4;

/// Translates a `MAY_*` access mask into the loaded policy's class permission
/// bits. `read`/`write` map to the same-named permissions; `MAY_EXEC` maps to
/// `execute` for files and `search` for directories. An unknown class or a
/// permission the class does not declare contributes no bit (the AVC then treats
/// the request as granted, consistent with `deny_unknown=0`).
fn may_to_policy_perms(class: &str, may: u32) -> u32 {
    let policy = policy_snapshot();
    let Some(class_ix) = policy.class_index(class) else {
        return 0;
    };
    let mut names: Vec<&str> = Vec::new();
    if may & MAY_READ != 0 {
        names.push("read");
    }
    if may & MAY_WRITE != 0 {
        names.push("write");
    }
    if may & MAY_EXEC != 0 {
        names.push(if class == "dir" { "search" } else { "execute" });
    }
    policy.perm_mask(class_ix, &names)
}

// Test modules are mounted here so the pure modules stay free of `unittest`
// references (they are validated standalone as well).
unittest::path_mod_test!(test_common, "../ut-tests/common.rs");
unittest::path_mod_test!(cil_tests, "../ut-tests/cil.rs");
unittest::path_mod_test!(policy_tests, "../ut-tests/policy.rs");
unittest::path_mod_test!(sid_tests, "../ut-tests/sid.rs");
unittest::path_mod_test!(context_tests, "../ut-tests/context.rs");
unittest::path_mod_test!(selinuxfs_tests, "../ut-tests/selinuxfs.rs");
unittest::path_mod_test!(audit_tests, "../ut-tests/audit.rs");

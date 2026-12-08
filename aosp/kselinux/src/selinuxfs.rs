// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! selinuxfs node model and request handling (`/sys/fs/selinux`).
//!
//! This module owns the inode layout (fixed nodes plus policy-generated
//! class/boolean/initial-context/capability trees), the read contents of each
//! node, and the write-then-read transaction files (`context`, `access`,
//! `create`, `member`, `relabel`, `user`). It is the data plane libselinux
//! talks to; the VFS projection and the state-mutating writes live in
//! [`crate`] (which owns the global personality state).
//!
//! The `access` transaction reports the policy's real granted/denied mask;
//! `enforce` is reported back and drives denying in the personality's AVC.
//!
//! # Reference
//!
//! Behavior adapted from [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0).

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};

use kerrno::{KError, KResult};

use crate::policy::Policy;

/// The root directory inode.
pub const ROOT: u64 = 1;

const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFCHR: u32 = 0o020000;

/// selinuxfs's fixed nodes as (name, parent directory, mode); inode = index + 2.
const FIXED: &[(&str, &str, u32)] = &[
    ("load", "", S_IFREG | 0o600),
    ("enforce", "", S_IFREG | 0o644),
    ("context", "", S_IFREG | 0o666),
    ("access", "", S_IFREG | 0o666),
    ("create", "", S_IFREG | 0o666),
    ("relabel", "", S_IFREG | 0o666),
    ("user", "", S_IFREG | 0o666),
    ("member", "", S_IFREG | 0o666),
    ("policyvers", "", S_IFREG | 0o444),
    ("commit_pending_bools", "", S_IFREG | 0o200),
    ("mls", "", S_IFREG | 0o444),
    ("disable", "", S_IFREG | 0o200),
    ("checkreqprot", "", S_IFREG | 0o644),
    ("reject_unknown", "", S_IFREG | 0o444),
    ("deny_unknown", "", S_IFREG | 0o444),
    ("status", "", S_IFREG | 0o444),
    ("validatetrans", "", S_IFREG | 0o200),
    ("null", "", S_IFCHR | 0o666),
    ("avc", "", S_IFDIR | 0o555),
    ("cache_threshold", "avc", S_IFREG | 0o644),
    ("hash_stats", "avc", S_IFREG | 0o444),
    ("cache_stats", "avc", S_IFREG | 0o444),
    ("class", "", S_IFDIR | 0o555),
    ("booleans", "", S_IFDIR | 0o555),
    ("initial_contexts", "", S_IFDIR | 0o555),
    ("policy_capabilities", "", S_IFDIR | 0o555),
    // Appended last so existing fixed-node inode numbers stay stable.
    ("policy", "", S_IFREG | 0o444),
];

/// Write-then-read files: the answer to a request is read back on the same fd.
const TRANSACTIONS: [&str; 6] = ["access", "create", "relabel", "user", "member", "context"];

/// Policy capabilities a 6.6 kernel knows (listed whether or not the policy sets them).
const KERNEL_CAPS: [&str; 9] = [
    "network_peer_controls",
    "open_perms",
    "extended_socket_class",
    "always_check_network",
    "cgroup_seclabel",
    "nnp_nosuid_transition",
    "genfs_seclabel_symlinks",
    "ioctl_skip_cloexec",
    "userspace_initial_context",
];

// Policy-generated nodes: a kind in the low byte, then two 16-bit indices.
const K_CLASS: u64 = 0x40;
const K_INDEX: u64 = 0x41;
const K_PERMS: u64 = 0x42;
const K_PERM: u64 = 0x43;
const K_BOOL: u64 = 0x44;
const K_INITCON: u64 = 0x45;
const K_CAP: u64 = 0x46;

/// Encodes a policy-generated inode from a kind and two indices.
fn ino(kind: u64, a: usize, b: usize) -> u64 {
    kind | (a as u64) << 8 | (b as u64) << 24
}

/// The inode of a fixed node by name.
fn fixed(name: &str) -> u64 {
    FIXED.iter().position(|f| f.0 == name).unwrap_or(0) as u64 + 2
}

/// The name of a fixed node by inode, if it is one.
pub fn fixed_name(ino: u64) -> Option<&'static str> {
    FIXED.get((ino as usize).checked_sub(2)?).map(|f| f.0)
}

/// Whether `name` is a write-then-read transaction file.
pub fn is_transaction(name: &str) -> bool {
    TRANSACTIONS.contains(&name)
}

/// If `ino` is a policy-generated boolean node, its index into [`Policy::bools`].
pub fn bool_ino_index(ino: u64) -> Option<usize> {
    if ino & 0xff == K_BOOL {
        Some((ino >> 8 & 0xffff) as usize)
    } else {
        None
    }
}

/// The kernel's `struct selinux_kernel_status` page length in bytes.
pub const STATUS_LEN: usize = 20;

/// (name, inode) of a directory's entries, or `None` if `dir` is not a directory.
pub fn children(dir: u64, p: &Policy) -> Option<Vec<(String, u64)>> {
    let fixed_in = |parent: &str| -> Vec<(String, u64)> {
        FIXED
            .iter()
            .enumerate()
            .filter(|f| f.1.1 == parent)
            .map(|(i, f)| (f.0.to_string(), i as u64 + 2))
            .collect()
    };
    if dir == ROOT {
        return Some(fixed_in(""));
    }
    let kind = dir & 0xff;
    let a = (dir >> 8 & 0xffff) as usize;
    Some(match (fixed_name(dir), kind) {
        (Some("avc"), _) => fixed_in("avc"),
        (Some("class"), _) => p
            .classes
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name.clone(), ino(K_CLASS, i + 1, 0)))
            .collect(),
        (Some("booleans"), _) => p
            .bools
            .iter()
            .enumerate()
            .map(|(i, b)| (b.0.clone(), ino(K_BOOL, i, 0)))
            .collect(),
        (Some("initial_contexts"), _) => initial_sids(p)
            .map(|(i, s)| (s.0.clone(), ino(K_INITCON, i, 0)))
            .collect(),
        (Some("policy_capabilities"), _) => caps(p)
            .iter()
            .enumerate()
            .map(|(i, c)| (c.to_string(), ino(K_CAP, i, 0)))
            .collect(),
        (None, K_CLASS) if p.class(a as u16).is_some() => alloc::vec![
            ("index".into(), ino(K_INDEX, a, 0)),
            ("perms".into(), ino(K_PERMS, a, 0)),
        ],
        (None, K_PERMS) => p
            .class(a as u16)?
            .perms
            .iter()
            .enumerate()
            .map(|(b, n)| (n.clone(), ino(K_PERM, a, b)))
            .collect(),
        _ => return None,
    })
}

/// The parent of a directory, for `..`.
pub fn parent(dir: u64) -> u64 {
    match (fixed_name(dir), dir & 0xff) {
        (None, K_CLASS) => fixed("class"),
        (None, K_PERMS) => ino(K_CLASS, (dir >> 8 & 0xffff) as usize, 0),
        _ => ROOT,
    }
}

/// A node's mode, or `None` if the inode does not exist.
pub fn mode(ino: u64, p: &Policy) -> Option<u32> {
    if ino == ROOT {
        return Some(S_IFDIR | 0o555);
    }
    if let Some(name) = fixed_name(ino) {
        return FIXED.iter().find(|f| f.0 == name).map(|f| f.2);
    }
    let kind = ino & 0xff;
    let a = (ino >> 8 & 0xffff) as usize;
    let b = (ino >> 24 & 0xffff) as usize;
    let class = || p.class(a as u16);
    match kind {
        K_CLASS | K_PERMS if class().is_some() => Some(S_IFDIR | 0o555),
        K_INDEX if class().is_some() => Some(S_IFREG | 0o444),
        K_PERM if class().is_some_and(|c| b < c.perms.len()) => Some(S_IFREG | 0o444),
        K_BOOL if a < p.bools.len() => Some(S_IFREG | 0o644),
        K_INITCON if a < p.sids.len() => Some(S_IFREG | 0o444),
        K_CAP if a < caps(p).len() => Some(S_IFREG | 0o444),
        _ => None,
    }
}

/// The policy capabilities selinuxfs lists: the kernel's plus the policy's.
pub fn caps(p: &Policy) -> Vec<&str> {
    let mut out: Vec<&str> = KERNEL_CAPS.to_vec();
    out.extend(
        p.caps
            .iter()
            .map(String::as_str)
            .filter(|c| !KERNEL_CAPS.contains(c)),
    );
    out
}

/// Initial SIDs selinuxfs names (skipping CIL's `UNKNOWN<n>` placeholders).
pub fn initial_sids(p: &Policy) -> impl Iterator<Item = (usize, &(String, String))> {
    p.sids
        .iter()
        .enumerate()
        .filter(|(_, (n, _))| !n.starts_with("UNKNOWN"))
}

/// A boolean's (current, pending) state, defaulting to the policy default.
fn bool_state(
    p: &Policy,
    bools: &BTreeMap<String, (bool, bool)>,
    i: usize,
) -> Option<(bool, bool)> {
    let (name, default) = p.bools.get(i)?;
    Some(bools.get(name).copied().unwrap_or((*default, *default)))
}

/// A node's contents as a read sees them.
///
/// `status` is the 20-byte `selinux_kernel_status` page; `seq_policyload` is the
/// current policyload counter (not needed for reads but kept for symmetry).
pub fn read(
    ino: u64,
    p: &Policy,
    enforcing: bool,
    bools: &BTreeMap<String, (bool, bool)>,
    status: &[u8; STATUS_LEN],
) -> KResult<Vec<u8>> {
    let text = |s: &str| Ok(s.as_bytes().to_vec());
    if let Some(name) = fixed_name(ino) {
        return match name {
            "enforce" => text(if enforcing { "1" } else { "0" }),
            "deny_unknown" | "reject_unknown" | "checkreqprot" => text("0"),
            "policyvers" => text("33"),
            "mls" => text("1"),
            "cache_threshold" => text("512"),
            "hash_stats" => text("entries: 0\nbuckets used: 0/512\nlongest chain: 0\n"),
            "cache_stats" => text("lookups hits misses allocations reclaims frees\n0 0 0 0 0 0\n"),
            "status" => Ok(status.to_vec()),
            n if is_transaction(n) => Ok(Vec::new()),
            _ => Err(KError::InvalidInput), // write-only
        };
    }
    let kind = ino & 0xff;
    let a = (ino >> 8 & 0xffff) as usize;
    let b = (ino >> 24 & 0xffff) as usize;
    match kind {
        K_INDEX => text(&a.to_string()),
        K_PERM => text(&(b + 1).to_string()),
        K_BOOL => {
            let (cur, pending) = bool_state(p, bools, a).ok_or(KError::NotFound)?;
            text(&alloc::format!("{} {}", cur as u8, pending as u8))
        }
        K_INITCON => p
            .sids
            .get(a)
            .map(|s| {
                let mut v = s.1.as_bytes().to_vec();
                v.push(0);
                v
            })
            .ok_or(KError::NotFound),
        K_CAP => text(
            if caps(p)
                .get(a)
                .is_some_and(|c| p.caps.iter().any(|x| x == c))
            {
                "1"
            } else {
                "0"
            },
        ),
        _ => Err(KError::IsADirectory),
    }
}

/// Answers a selinuxfs transaction (`name` is the file, `req` the written request).
///
/// `access` reports the granted mask (`allowed`), the requested mask (`decided`)
/// and the denied bits (`auditdeny`) computed from the policy's `allow` rules.
pub fn transact(name: &str, req: &[u8], p: &Policy, policyload: u32) -> KResult<Vec<u8>> {
    let req = String::from_utf8_lossy(req);
    let req = req.trim_end_matches('\0');
    let a: Vec<&str> = req.split_ascii_whitespace().collect();
    let class = || {
        a.get(2)
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or(KError::InvalidInput)
    };
    let nul = |s: String| {
        let mut v = s.into_bytes();
        v.push(0);
        v
    };
    let canonical = |c: &str| p.canonical(c).map_err(|_| KError::InvalidInput);
    Ok(match name {
        "context" => nul(canonical(req)?),
        "access" if a.len() >= 3 => {
            canonical(a[0])?;
            canonical(a[1])?;
            let cls = class()?;
            // Requested mask is the 4th field; libselinux omits it for "all".
            let requested = a
                .get(3)
                .and_then(|x| x.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            let granted = p.mask_for(a[0], a[1], cls);
            let allowed = requested & granted;
            let auditdeny = requested & !granted;
            // allowed decided auditallow auditdeny seqno flags
            alloc::format!("{allowed:08x} {requested:08x} 0 {auditdeny:08x} {policyload} 0")
                .into_bytes()
        }
        "create" if (3..=4).contains(&a.len()) => {
            let objname = a.get(3).map(|n| decode_name(n)).transpose()?;
            let created = p
                .compute_create(a[0], a[1], class()?, objname.as_deref())
                .map_err(|_| KError::InvalidInput)?;
            nul(created)
        }
        "member" | "relabel" if a.len() >= 3 => {
            canonical(a[0])?;
            class()?;
            nul(canonical(a[1])?)
        }
        "user" if a.len() >= 2 => {
            canonical(a[0])?;
            b"0\0".to_vec() // no reachable contexts listed
        }
        _ => return Err(KError::InvalidInput),
    })
}

/// Parses an integer the way the kernel's `sscanf("%d")` does: leading
/// whitespace, an optional sign, then digits; anything after is ignored.
pub fn int_arg(data: &[u8]) -> KResult<i64> {
    let s = String::from_utf8_lossy(data);
    let s = s.trim_start();
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || i == 0 && (c == '-' || c == '+')))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().map_err(|_| KError::InvalidInput)
}

/// Undoes libselinux's encoding of an object name in a create request:
/// `+` is a space, `%XX` a byte.
pub fn decode_name(s: &str) -> KResult<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = s
                    .get(i + 1..i + 3)
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or(KError::InvalidInput)?;
                out.push(hex);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The `security.selinux` xattr name.
pub const XATTR_SELINUX: &str = "security.selinux";

/// The label of a file from its `security.selinux` xattr value.
///
/// An absent, empty, or NUL-led value yields the unlabeled initial context. The
/// value is taken up to its first NUL. This is the pure labeling rule; reading
/// the xattr itself is the VFS hook's job (see `WIRING.md`).
pub fn file_context_from_xattr(xattr: Option<&[u8]>) -> String {
    match xattr {
        Some(v) if !v.is_empty() && v[0] != 0 => {
            let end = v.iter().position(|&b| b == 0).unwrap_or(v.len());
            String::from_utf8_lossy(&v[..end]).into_owned()
        }
        _ => crate::UNLABELED.to_string(),
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux CIL policy parsing scaffold.
//!
//! # Status
//!
//! Analysis/scaffold only. Not a workspace member, not compiled. This is the
//! parser submodule of the SELinux personality; in the production crate it
//! should live at `security/kselinux/src/policy.rs` (or `selinux/policy.rs`).
//!
//! # Reference
//!
//! [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux/policy.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). zeroemu builds a
//! permissive selinuxfs from the image's CIL policy; it parses types, roles,
//! allow rules, domain transitions and file contexts, but never denies access.
//!
//! # Contract highlights
//!
//! - Android ships policy as CIL (Common Intermediate Language), compiled from
//!   `.te`/`.if`/`.fc` sources. The kernel's `security_load_policy` accepts a
//!   binary policydb; Android's init loads CIL via libselinux/sepolgen.
//! - For the permissive milestone we need: type/role/attribute declarations,
//!   `allow` rules, `type_transition` (exec domain transitions), and file
//!   context labeling (`filecon`/`genfscon`).
//! - Enforcing additionally needs: class/perm declarations, constraints, MLS
//!   ranges, booleans, and an AVC with cache statistics.
//!
//! # Implementation TODO
//!
//! - [ ] CIL tokenizer/parser (s-expressions).
//! - [ ] Policydb representation: types, roles, attributes, classes, perms.
//! - [ ] `allow`/`dontaudit`/`auditallow` rule storage.
//! - [ ] `type_transition`/`type_change`/`type_member` for exec/file transitions.
//! - [ ] File context matching (regex/path prefix) for `security.selinux`.
//! - [ ] Binary policydb load path (`security_load_policy`) for enforcing.
//! - [ ] AVC cache and `avc/cache_stats` reporting.
//! - [ ] Unknown class/perm handling policy (`handle_unknown`).

/// A security identifier (SID) index into the interned context table.
pub type Sid = u32;
/// A type identifier in the policy.
pub type TypeId = u32;
/// A role identifier in the policy.
pub type RoleId = u32;
/// An object class identifier.
pub type ClassId = u32;
/// A permission bit within a class.
pub type PermId = u32;

/// One `allow` rule: source type, target type, class, permission mask.
pub struct AllowRule {
    pub source: TypeId,
    pub target: TypeId,
    pub class: ClassId,
    pub perms: u64,
}

/// One exec-time domain transition: source type, executable type, new type.
pub struct TypeTransition {
    pub source: TypeId,
    pub exec_type: TypeId,
    pub new_type: TypeId,
}

/// One file context entry: path pattern, context string.
pub struct FileContext {
    pub pattern: &'static str,
    pub context: &'static str,
}

/// The parsed policy. Production version owns interned strings, rule tables,
/// transition tables and the AVC. This skeleton only records the shape.
pub struct Policy {
    pub type_count: u32,
    pub role_count: u32,
    pub class_count: u32,
    pub allow_count: u32,
    pub transition_count: u32,
    pub filecon_count: u32,
    pub enforcing: bool,
}

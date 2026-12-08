// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! SELinux policy model and security-context computation.
//!
//! This module owns the in-memory policydb shape (classes, types, attributes,
//! roles, users, booleans, initial SIDs, policy capabilities and type
//! transitions) and the pure context algebra: canonicalization, validity and
//! `security_compute_create`-style transition computation. It is allocation-only
//! (`alloc` + `core`): no kernel crate, no lock, no I/O. The CIL text that fills
//! this model is parsed by [`crate::cil`].
//!
//! # Reference
//!
//! Behavior adapted from [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux/policy.rs` and `src/kernel/selinux.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). This is a
//! clean-room reimplementation for X-Kernel's `no_std` ownership model, not a
//! copy of GPL Linux SELinux code.
//!
//! # Access rules
//!
//! `allow` rules are modeled as a source/target/class permission grant and
//! evaluated by [`Policy::allowed_mask`] / [`Policy::allows`]. The AVC and the
//! enforcing decision live in [`crate`]; this module stays allocation-only and
//! lock-free. `neverallow` is a compile-time assertion, not a runtime rule, and
//! `dontaudit`/`auditallow` are not yet modeled (every denial is audited).

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};

/// A object class: its name and its permission names in kernel bit order.
///
/// A class's own permissions follow the permissions of its `common`, so the
/// position of a name in `perms` is its permission bit.
pub struct Class {
    /// Class name, e.g. `process`, `file`, `unix_stream_socket`.
    pub name: String,
    /// Permission names; index = bit position (common permissions come first).
    pub perms: Vec<String>,
}

/// A set of type ids, as a bitmap over type ids.
#[derive(Clone, Default)]
pub struct TypeSet(Vec<u64>);

impl TypeSet {
    /// An empty set sized for `n` types.
    pub fn with(n: usize) -> Self {
        Self(alloc::vec![0; n.div_ceil(64)])
    }

    /// Adds type `i`.
    pub fn insert(&mut self, i: u32) {
        self.0[i as usize / 64] |= 1 << (i % 64);
    }

    /// Whether type `i` is a member.
    pub fn has(&self, i: u32) -> bool {
        self.0
            .get(i as usize / 64)
            .is_some_and(|w| w >> (i % 64) & 1 != 0)
    }

    /// Union with `other`, growing to fit.
    pub fn or(&mut self, other: &Self) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    /// Intersection with `other`.
    pub fn and(&mut self, other: &Self) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a &= b;
        }
    }

    /// Symmetric difference with `other`.
    pub fn xor(&mut self, other: &Self) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a ^= b;
        }
    }

    /// Subtracts `other` from `self` (`self &= !other`).
    ///
    /// Words beyond `other`'s length are left unchanged, so subtracting a short
    /// set from a full one yields the correct complement over the larger range.
    pub fn and_not(&mut self, other: &Self) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a &= !*b;
        }
    }
}

/// A rule's source or target: a single type or an attribute's member set.
#[derive(Clone)]
pub enum Who {
    /// One concrete type id.
    Type(u32),
    /// Index into [`Policy::attr_sets`].
    Attr(usize),
}

/// One `typetransition` rule.
#[derive(Clone)]
pub struct Transition {
    /// Source domain (type or attribute).
    pub src: Who,
    /// Target type (type or attribute), e.g. the executable's label.
    pub tgt: Who,
    /// Object class the rule applies to (1-based kernel index).
    pub class: u16,
    /// Optional object name the rule is keyed on (named transitions).
    pub name: Option<String>,
    /// The new type id the object gets.
    pub new: u32,
}

/// One `allow` rule: a source/target type pair granted a permission mask on a
/// class. The mask uses the class's kernel permission bit order (see [`Class`]).
#[derive(Clone)]
pub struct AllowRule {
    /// Source domain (type or attribute).
    pub src: Who,
    /// Target type (type or attribute).
    pub tgt: Who,
    /// Object class the rule applies to (1-based kernel index).
    pub class: u16,
    /// Granted permission bits.
    pub perms: u32,
}

/// The parsed policy model.
///
/// Built by [`crate::cil::parse_cil`], which populates the crate-private fields
/// directly. External callers query through the public methods so names and ids
/// stay consistent.
#[derive(Default)]
pub struct Policy {
    /// Classes in kernel order: a class's index is its position + 1.
    pub classes: Vec<Class>,
    pub(crate) class_ix: BTreeMap<String, u16>,
    /// Booleans as (name, default), sorted by name.
    pub bools: Vec<(String, bool)>,
    /// Initial SIDs in sidorder: (name, context).
    pub sids: Vec<(String, String)>,
    /// Policy capability names the policy sets.
    pub caps: Vec<String>,
    /// Type and alias names -> type id.
    pub(crate) types: BTreeMap<String, u32>,
    /// Canonical type names by id.
    pub(crate) type_names: Vec<String>,
    /// Evaluated attribute member sets, indexed by `Who::Attr`.
    pub(crate) attr_sets: Vec<TypeSet>,
    /// role -> the types it may hold (`object_r` holds every type).
    pub(crate) roles: BTreeMap<String, TypeSet>,
    /// user -> the roles it may hold.
    pub(crate) users: BTreeMap<String, Vec<String>>,
    /// Type transition rules.
    pub(crate) transitions: Vec<Transition>,
    /// Access (`allow`) rules.
    pub(crate) allow_rules: Vec<AllowRule>,
}

/// A context failed canonicalization or computation (maps to `EINVAL`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextError {
    /// The context is malformed or names an unknown user/role/type/level.
    Invalid,
}

impl Policy {
    /// Whether no classes and no types were parsed (an empty/default policy).
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty() && self.types.is_empty()
    }

    /// A class's 1-based kernel index, as `selinuxfs class/<name>/index` reports.
    pub fn class_index(&self, name: &str) -> Option<u16> {
        self.class_ix.get(name).copied()
    }

    /// The class at a 1-based kernel index.
    pub fn class(&self, index: u16) -> Option<&Class> {
        self.classes.get((index as usize).checked_sub(1)?)
    }

    /// The canonical name of a type or alias.
    pub fn type_name(&self, name: &str) -> Option<&str> {
        self.types
            .get(name)
            .map(|&t| self.type_names[t as usize].as_str())
    }

    /// The type id of a type or alias name.
    pub fn type_id(&self, name: &str) -> Option<u32> {
        self.types.get(name).copied()
    }

    /// Whether `who` covers type `t`.
    fn covers(&self, who: &Who, t: u32) -> bool {
        match who {
            Who::Type(x) => *x == t,
            Who::Attr(a) => self.attr_sets[*a].has(t),
        }
    }

    /// The type a `typetransition` rule gives an object of `class` that `src`
    /// creates in `tgt`. A rule naming the object wins over an unnamed one.
    ///
    /// For class `process`, `tgt` is the executable's label and the result is
    /// the domain `src` enters by executing it.
    pub fn transition(&self, src: &str, tgt: &str, class: u16, name: Option<&str>) -> Option<&str> {
        let s = *self.types.get(src)?;
        let t = *self.types.get(tgt)?;
        let hit =
            |r: &&Transition| r.class == class && self.covers(&r.src, s) && self.covers(&r.tgt, t);
        let named = name.and_then(|n| {
            self.transitions
                .iter()
                .filter(|r| r.name.as_deref() == Some(n))
                .find(hit)
        });
        let r = named.or_else(|| {
            self.transitions
                .iter()
                .filter(|r| r.name.is_none())
                .find(hit)
        })?;
        Some(&self.type_names[r.new as usize])
    }

    /// The union of permission bits the `allow` rules grant to subject type `s`
    /// on object type `t` for `class`. Multiple rules accumulate (union).
    pub fn allowed_mask(&self, s: u32, t: u32, class: u16) -> u32 {
        let mut mask = 0u32;
        for r in &self.allow_rules {
            if r.class == class && self.covers(&r.src, s) && self.covers(&r.tgt, t) {
                mask |= r.perms;
            }
        }
        mask
    }

    /// The permission-bit mask for named permissions of a class.
    ///
    /// A name's bit is its position in the class's permission list (common
    /// permissions first), as the CIL parser records it. Unknown names contribute
    /// no bit; an unknown class yields `0`. This lets the VFS hook translate the
    /// kernel `MAY_*` access mask into the loaded policy's class bit order.
    pub fn perm_mask(&self, class_ix: u16, names: &[&str]) -> u32 {
        let Some(class) = self.class(class_ix) else {
            return 0;
        };
        let mut mask = 0u32;
        for name in names {
            if let Some(bit) = class.perms.iter().position(|p| p == name) {
                mask |= 1u32 << bit;
            }
        }
        mask
    }

    /// The granted permission mask for the `scon`/`tcon` contexts on `class`.
    /// Unknown subject/object types grant nothing.
    pub fn mask_for(&self, scon: &str, tcon: &str, class: u16) -> u32 {
        let st = split_context(scon.trim_end_matches('\0')).map(|(.., t, _)| t);
        let tt = split_context(tcon.trim_end_matches('\0')).map(|(.., t, _)| t);
        match (
            st.and_then(|t| self.type_id(t)),
            tt.and_then(|t| self.type_id(t)),
        ) {
            (Some(s), Some(t)) => self.allowed_mask(s, t, class),
            _ => 0,
        }
    }

    /// Whether the policy grants every requested permission bit for the
    /// `scon`/`tcon` contexts on `class`.
    ///
    /// Unknown subject/object types or an unknown class grant nothing (the
    /// caller treats that as a denial in enforcing mode). A zero request is
    /// trivially granted.
    pub fn allows(&self, scon: &str, tcon: &str, class: u16, perms: u32) -> bool {
        self.mask_for(scon, tcon, class) & perms == perms
    }

    /// Whether `user:role:type` names an existing combination.
    ///
    /// As the kernel's `policydb_context_isvalid`, `object_r` skips the role
    /// checks (it may hold any type). Unknown names fail.
    pub fn valid(&self, user: &str, role: &str, ty: &str) -> bool {
        let Some(&t) = self.types.get(ty) else {
            return false;
        };
        let Some(roles) = self.users.get(user) else {
            return false;
        };
        role == "object_r"
            || roles.iter().any(|r| r == role) && self.roles.get(role).is_some_and(|s| s.has(t))
    }

    /// Canonicalizes a context string against the policy.
    ///
    /// Resolves type aliases and shortens `s0-s0` to `s0`. Without a policy
    /// (`is_empty`) only the `user:role:type:level` shape is checked. A trailing
    /// NUL is tolerated. Returns [`ContextError::Invalid`] for malformed or
    /// unknown contexts.
    pub fn canonical(&self, ctx: &str) -> Result<String, ContextError> {
        let shape = canonical_shape(ctx)?;
        if self.is_empty() {
            return Ok(shape);
        }
        let mut f = shape.splitn(4, ':');
        let (u, r, t, level) = (
            f.next().unwrap_or(""),
            f.next().unwrap_or(""),
            f.next().unwrap_or(""),
            f.next().unwrap_or(""),
        );
        if !self.valid(u, r, t) {
            return Err(ContextError::Invalid);
        }
        Ok(alloc::format!(
            "{}:{r}:{}:{level}",
            u,
            self.type_name(t).unwrap_or(t)
        ))
    }

    /// `security_compute_create`: the context of an object of `class` that
    /// `scon` creates with `tcon` as its parent.
    ///
    /// For class `process` this is the domain `scon` enters by executing a
    /// `tcon` file. With no `default_*` statements: processes and sockets keep
    /// the creator's role, type and level unless a type transition applies;
    /// other objects take `object_r`, the parent's type and the creator's low
    /// level.
    pub fn compute_create(
        &self,
        scon: &str,
        tcon: &str,
        class: u16,
        name: Option<&str>,
    ) -> Result<String, ContextError> {
        let s = self.canonical(scon)?;
        let t = self.canonical(tcon)?;
        let sf: Vec<&str> = s.splitn(4, ':').collect();
        let tf: Vec<&str> = t.splitn(4, ':').collect();
        let cname = self.class(class).map_or("", |c| c.name.as_str());
        let subject = cname == "process" || cname.ends_with("socket");
        let (role, ty, level) = if subject {
            (sf[1], sf[2], sf[3])
        } else {
            ("object_r", tf[2], sf[3].split('-').next().unwrap_or(sf[3]))
        };
        let ty = self.transition(sf[2], tf[2], class, name).unwrap_or(ty);
        Ok(alloc::format!("{}:{role}:{ty}:{level}", sf[0]))
    }
}

/// Validates only the `user:role:type:level` shape of a context (no policy
/// lookup), returning the canonical form with a normalized level.
///
/// Used when a binary policydb is loaded but not parsed: the authoritative
/// policy lives in the raw image, so permissive bring-up trusts well-formed
/// userspace contexts (e.g. `u:r:vendor_init:s0`) rather than rejecting types
/// absent from the partial CIL model. A trailing NUL is tolerated.
pub fn canonical_shape(ctx: &str) -> Result<String, ContextError> {
    let ctx = ctx.trim_end_matches('\0');
    let mut f = ctx.splitn(4, ':');
    let (Some(u), Some(r), Some(t), Some(l)) = (f.next(), f.next(), f.next(), f.next()) else {
        return Err(ContextError::Invalid);
    };
    if [u, r, t, l]
        .iter()
        .any(|s| s.is_empty() || s.contains(|c: char| c.is_whitespace() || c == '\0'))
    {
        return Err(ContextError::Invalid);
    }
    let level = canonical_level(l)?;
    Ok(alloc::format!("{u}:{r}:{t}:{level}"))
}

/// An MLS level in canonical form: `s0-s0` becomes `s0`.
///
/// Validates the sensitivity (`sN`) and category (`cN`) syntax. Categories may
/// be a comma list or a `c0.c1023` range.
pub fn canonical_level(l: &str) -> Result<String, ContextError> {
    let (lo, hi) = l.split_once('-').unwrap_or((l, l));
    for part in [lo, hi] {
        let (sens, cats) = part.split_once(':').unwrap_or((part, ""));
        let number = |s: &str, prefix: char| {
            s.strip_prefix(prefix)
                .is_some_and(|n| !n.is_empty() && n.parse::<u32>().is_ok())
        };
        if !number(sens, 's')
            || !(cats.is_empty() || cats.split([',', '.']).all(|c| number(c, 'c')))
        {
            return Err(ContextError::Invalid);
        }
    }
    Ok(if lo == hi {
        lo.to_string()
    } else {
        alloc::format!("{lo}-{hi}")
    })
}

/// Splits a canonical `user:role:type:level` context into its four fields.
pub fn split_context(ctx: &str) -> Option<(&str, &str, &str, &str)> {
    let mut f = ctx.splitn(4, ':');
    Some((f.next()?, f.next()?, f.next()?, f.next()?))
}

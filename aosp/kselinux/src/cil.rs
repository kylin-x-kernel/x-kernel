// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! CIL (Common Intermediate Language) policy parser.
//!
//! Android ships its SELinux policy as CIL text (the files init's first stage
//! hands to `secilc`). This module parses the statements the permissive
//! personality needs — classes/commons, booleans, initial SIDs, policy
//! capabilities, types/aliases/attributes, roles, users and type transitions —
//! and builds a [`Policy`]. Access rules (`allow`) are parsed into grant rules;
//! `neverallow`/`dontaudit`/`auditallow` and other unknown statements are skipped
//! by paren matching.
//!
//! The parser is allocation-only and infallible: malformed or unknown
//! statements are skipped, never panicked on, because the CIL text is
//! partially-trusted input read from the system image.
//!
//! # Reference
//!
//! Behavior adapted from [zeroemu](https://github.com/zeroemu/zeroemu)
//! `src/kernel/selinux/policy.rs` at commit
//! `752b8ca9e812dd38c002967b672125c1bdfa77f3` (Apache-2.0). Clean-room
//! reimplementation for X-Kernel `no_std`; not a copy of GPL Linux SELinux code.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    vec::Vec,
};

use crate::policy::{AllowRule, Class, Policy, Transition, TypeSet, Who};

/// An s-expression borrowed from the policy text.
enum Sx<'a> {
    Atom(&'a str),
    Str(&'a str),
    List(Vec<Sx<'a>>),
}

impl<'a> Sx<'a> {
    fn atom(&self) -> Option<&'a str> {
        match self {
            Sx::Atom(a) => Some(a),
            _ => None,
        }
    }

    fn list(&self) -> &[Sx<'a>] {
        match self {
            Sx::List(l) => l,
            _ => &[],
        }
    }

    /// The atoms of a list (permission lists, orders).
    fn atoms(&self) -> Vec<&'a str> {
        self.list().iter().filter_map(Sx::atom).collect()
    }
}

/// The atom at index `i` of a statement list, or `""`.
fn atom<'a>(s: &[Sx<'a>], i: usize) -> &'a str {
    s.get(i).and_then(Sx::atom).unwrap_or("")
}

/// Statements the model needs; everything else is skipped by paren matching.
/// Attributes need no declaration: a name with members is one.
fn wanted(keyword: &str) -> bool {
    matches!(
        keyword,
        "class"
            | "common"
            | "classcommon"
            | "classorder"
            | "boolean"
            | "sid"
            | "sidcontext"
            | "sidorder"
            | "policycap"
            | "type"
            | "typealiasactual"
            | "typeattributeset"
            | "typetransition"
            | "allow"
            | "role"
            | "roletype"
            | "user"
            | "userrole"
    )
}

/// The keyword and first argument of a statement's text.
fn head(stmt: &str) -> (&str, &str) {
    let mut w = stmt[1..]
        .split([' ', '\t', '\n', '(', ')'])
        .filter(|w| !w.is_empty());
    (w.next().unwrap_or(""), w.next().unwrap_or(""))
}

/// Bytes the paren matcher stops at.
const SPECIAL: [bool; 256] = {
    let mut t = [false; 256];
    t[b'(' as usize] = true;
    t[b')' as usize] = true;
    t[b'"' as usize] = true;
    t[b';' as usize] = true;
    t
};

/// The index just past the expression starting with `(` at `i`.
///
/// Bounds-checked throughout: the CIL text is untrusted, so a truncated or
/// malformed expression must end the scan, not panic.
fn skip(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += 1;
                }
            }
            b';' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
        while i < b.len() && !SPECIAL[b[i] as usize] {
            i += 1;
        }
    }
    b.len()
}

/// The texts of a CIL file's top-level statements that the model uses; the rest
/// (mostly allow rules) are only paren-matched.
fn statements<'a>(text: &'a str, out: &mut Vec<&'a str>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' => {
                let kw = b[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_lowercase() || **c == b'_')
                    .count();
                let end = skip(b, i);
                if wanted(&text[i + 1..i + 1 + kw]) {
                    out.push(&text[i..end]);
                }
                i = end;
            }
            b';' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// Parses one expression at `i` (just past leading whitespace); returns it and
/// the index after it.
fn parse(text: &str, i: usize) -> (Sx<'_>, usize) {
    let b = text.as_bytes();
    if i >= b.len() {
        return (Sx::List(Vec::new()), i);
    }
    match b[i] {
        b'(' => parse_list(text, i + 1),
        b'"' => {
            let end = b[i + 1..]
                .iter()
                .position(|&c| c == b'"')
                .map_or(b.len(), |p| i + 1 + p);
            (Sx::Str(&text[i + 1..end]), (end + 1).min(b.len()))
        }
        _ => {
            let end = b[i..]
                .iter()
                .position(|c| c.is_ascii_whitespace() || matches!(c, b'(' | b')' | b'"' | b';'))
                .map_or(b.len(), |p| i + p);
            (Sx::Atom(&text[i..end]), end.max(i + 1))
        }
    }
}

/// Parses a list body starting just past its `(`.
fn parse_list(text: &str, mut i: usize) -> (Sx<'_>, usize) {
    let b = text.as_bytes();
    let mut items = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b';') {
            if b[i] == b';' {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        if i >= b.len() {
            return (Sx::List(items), i);
        }
        if b[i] == b')' {
            return (Sx::List(items), i + 1);
        }
        let (sx, next) = parse(text, i);
        items.push(sx);
        i = next;
    }
}

/// A CIL level `(s0)`, `(s0 (c0 c1))` or `(s0 (range c0 c1023))` as text.
fn level(sx: &Sx<'_>) -> String {
    let l = sx.list();
    let mut s = l.first().and_then(Sx::atom).unwrap_or("s0").to_string();
    if let Some(cats) = l.get(1) {
        let c = cats.list();
        let parts: Vec<String> = if c.first().and_then(Sx::atom) == Some("range") {
            alloc::vec![alloc::format!(
                "{}.{}",
                c.get(1).and_then(Sx::atom).unwrap_or(""),
                c.get(2).and_then(Sx::atom).unwrap_or("")
            )]
        } else {
            c.iter().filter_map(Sx::atom).map(String::from).collect()
        };
        if !parts.is_empty() {
            s += &alloc::format!(":{}", parts.join(","));
        }
    }
    s
}

/// A CIL context `(user role type ((low) (high)))` as `user:role:type:level`.
fn context(sx: &Sx<'_>) -> Option<String> {
    let l = sx.list();
    let u = l.first()?.atom()?;
    let r = l.get(1)?.atom()?;
    let t = l.get(2)?.atom()?;
    let range = l.get(3).map(Sx::list).unwrap_or(&[]);
    let lo = range.first().map(level).unwrap_or_else(|| "s0".into());
    let hi = range.get(1).map(level).unwrap_or_else(|| lo.clone());
    Some(if lo == hi {
        alloc::format!("{u}:{r}:{t}:{lo}")
    } else {
        alloc::format!("{u}:{r}:{t}:{lo}-{hi}")
    })
}

/// Merges CIL order statements (`classorder`, `sidorder`) into one order;
/// members of `unordered` lists that no ordered list places go last.
fn merge_order<'a>(orders: &[Vec<&'a str>]) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for unordered in [false, true] {
        for o in orders
            .iter()
            .filter(|o| (o.first() == Some(&"unordered")) == unordered)
        {
            for &n in o.iter().filter(|&&n| n != "unordered") {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// Intermediate declarations collected in the first pass.
#[derive(Default)]
struct Ctx<'a> {
    commons: BTreeMap<&'a str, Vec<&'a str>>,
    class_perms: BTreeMap<&'a str, Vec<&'a str>>,
    class_common: BTreeMap<&'a str, &'a str>,
    class_orders: Vec<Vec<&'a str>>,
    sid_orders: Vec<Vec<&'a str>>,
    sid_ctx: BTreeMap<&'a str, Option<String>>,
    aliases: Vec<(&'a str, &'a str)>,
    roletypes: Vec<(&'a str, &'a str)>,
    /// Indices into the parsed statement list of `typetransition` statements.
    transitions: Vec<usize>,
    /// Indices into the parsed statement list of `allow` statements.
    allows: Vec<usize>,
}

/// Builds the policy model from CIL files, in secilc's order.
pub fn parse_cil(texts: &[&str]) -> Policy {
    let mut raw = Vec::new();
    for t in texts {
        statements(t, &mut raw);
    }
    let (attr_raw, stmts) = partition(raw);

    let mut p = Policy::default();
    let mut c = Ctx::default();
    collect_declarations(&stmts, &mut p, &mut c);
    resolve_aliases(&mut p, &c.aliases);
    build_classes(&mut p, &c);
    build_sids(&mut p, &c);
    p.bools.sort();
    p.bools.dedup_by(|a, b| a.0 == b.0);
    build_rules(&mut p, &stmts, &attr_raw, &c);
    p
}

/// Splits raw statements into attribute definitions and parsed statement lists.
fn partition<'a>(raw: Vec<&'a str>) -> (BTreeMap<&'a str, Vec<&'a str>>, Vec<Vec<Sx<'a>>>) {
    let mut attr_raw: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut stmts: Vec<Vec<Sx<'_>>> = Vec::new();
    for s in raw {
        match head(s) {
            ("typeattributeset", name) => attr_raw.entry(name).or_default().push(s),
            ("roletype", "object_r") => {} // object_r holds every type anyway
            _ => {
                if let (Sx::List(l), _) = parse(s, 0) {
                    stmts.push(l);
                }
            }
        }
    }
    (attr_raw, stmts)
}

/// First pass: intern types and collect declarations into `p` and `c`.
fn collect_declarations<'a>(stmts: &[Vec<Sx<'a>>], p: &mut Policy, c: &mut Ctx<'a>) {
    for (idx, s) in stmts.iter().enumerate() {
        match atom(s, 0) {
            "common" => {
                c.commons
                    .insert(atom(s, 1), s.get(2).map(Sx::atoms).unwrap_or_default());
            }
            "class" => {
                c.class_perms
                    .insert(atom(s, 1), s.get(2).map(Sx::atoms).unwrap_or_default());
            }
            "classcommon" => {
                c.class_common.insert(atom(s, 1), atom(s, 2));
            }
            "classorder" => c
                .class_orders
                .push(s.get(1).map(Sx::atoms).unwrap_or_default()),
            "sidorder" => c
                .sid_orders
                .push(s.get(1).map(Sx::atoms).unwrap_or_default()),
            "sidcontext" => {
                c.sid_ctx.insert(atom(s, 1), s.get(2).and_then(context));
            }
            "sid" => c.sid_orders.push(alloc::vec!["unordered", atom(s, 1)]),
            "boolean" => p.bools.push((atom(s, 1).to_string(), atom(s, 2) == "true")),
            "policycap" => p.caps.push(atom(s, 1).to_string()),
            "type" => intern_type(p, atom(s, 1)),
            "typealiasactual" => c.aliases.push((atom(s, 1), atom(s, 2))),
            "typetransition" => c.transitions.push(idx),
            "allow" => c.allows.push(idx),
            "role" => {
                p.roles.entry(atom(s, 1).to_string()).or_default();
            }
            "roletype" => c.roletypes.push((atom(s, 1), atom(s, 2))),
            "user" => {
                p.users.entry(atom(s, 1).to_string()).or_default();
            }
            "userrole" => p
                .users
                .entry(atom(s, 1).to_string())
                .or_default()
                .push(atom(s, 2).to_string()),
            _ => {}
        }
    }
}

/// Interns a type name if new (id = current type count).
fn intern_type(p: &mut Policy, name: &str) {
    if !p.types.contains_key(name) {
        let id = p.type_names.len() as u32;
        p.types.insert(name.to_string(), id);
        p.type_names.push(name.to_string());
    }
}

/// Maps aliases to their already-interned type ids.
fn resolve_aliases(p: &mut Policy, aliases: &[(&str, &str)]) {
    for &(alias, actual) in aliases {
        if let Some(&id) = p.types.get(actual) {
            p.types.insert(alias.to_string(), id);
        }
    }
}

/// Builds classes in classorder; a class's own permissions follow its common's.
fn build_classes(p: &mut Policy, c: &Ctx<'_>) {
    let mut declared: Vec<&str> = c.class_perms.keys().copied().collect();
    declared.sort();
    let mut orders = c.class_orders.clone();
    orders.push([["unordered"].as_slice(), declared.as_slice()].concat());
    for name in merge_order(&orders) {
        let Some(own) = c.class_perms.get(name) else {
            continue;
        };
        let mut perms: Vec<String> = c
            .class_common
            .get(name)
            .and_then(|cm| c.commons.get(cm))
            .map(|cm| cm.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        perms.extend(own.iter().map(|s| s.to_string()));
        p.class_ix
            .insert(name.to_string(), p.classes.len() as u16 + 1);
        p.classes.push(Class {
            name: name.to_string(),
            perms,
        });
    }
}

/// Builds initial SIDs in sidorder.
fn build_sids(p: &mut Policy, c: &Ctx<'_>) {
    for name in merge_order(&c.sid_orders) {
        if let Some(Some(ctx)) = c.sid_ctx.get(name) {
            p.sids.push((name.to_string(), ctx.clone()));
        }
    }
}

/// Evaluates attributes and builds transition rules and role grants.
fn build_rules(
    p: &mut Policy,
    stmts: &[Vec<Sx<'_>>],
    attr_raw: &BTreeMap<&str, Vec<&str>>,
    c: &Ctx<'_>,
) {
    let n = p.type_names.len();
    let mut ev = Eval {
        types: &p.types,
        n,
        raw: attr_raw,
        memo: BTreeMap::new(),
    };
    let mut used: BTreeMap<String, usize> = BTreeMap::new();
    let mut sets: Vec<TypeSet> = Vec::new();

    let mut role_grants: Vec<(&str, Who)> = Vec::new();
    for &(role, name) in &c.roletypes {
        if let Some(w) = who(name, &mut ev, &mut used, &mut sets) {
            role_grants.push((role, w));
        }
    }

    let mut rules: Vec<Transition> = Vec::new();
    for &idx in &c.transitions {
        let s = &stmts[idx];
        if let Some(t) = parse_transition(s, p, &mut ev, &mut used, &mut sets) {
            rules.push(t);
        }
    }

    let mut grants: Vec<AllowRule> = Vec::new();
    for &idx in &c.allows {
        let s = &stmts[idx];
        if let Some(g) = parse_allow(s, p, &mut ev, &mut used, &mut sets) {
            grants.push(g);
        }
    }

    // `ev` borrowed `p.types`; it is no longer used, so the fields can be moved.
    p.attr_sets = sets;
    p.transitions = rules;
    p.allow_rules = grants;
    for (role, w) in role_grants {
        let mut add = TypeSet::with(n);
        match w {
            Who::Type(t) => add.insert(t),
            Who::Attr(a) => add.or(&p.attr_sets[a]),
        }
        p.roles.entry(role.to_string()).or_default().or(&add);
    }
}

/// Parses one `(typetransition src tgt class ["name"] new)` statement.
fn parse_transition(
    s: &[Sx<'_>],
    p: &Policy,
    ev: &mut Eval<'_, '_>,
    used: &mut BTreeMap<String, usize>,
    sets: &mut Vec<TypeSet>,
) -> Option<Transition> {
    let (name, new) = match s.get(4) {
        Some(Sx::Str(name)) => (Some(name.to_string()), atom(s, 5)),
        _ => (None, atom(s, 4)),
    };
    let src = who(atom(s, 1), ev, used, sets)?;
    let tgt = who(atom(s, 2), ev, used, sets)?;
    let class = p.class_ix.get(atom(s, 3)).copied()?;
    let new = p.types.get(new).copied()?;
    Some(Transition {
        src,
        tgt,
        class,
        name,
        new,
    })
}

/// Parses one `(allow src tgt (class (perm ...)))` statement into a grant.
///
/// The permission list is mapped to bits through the class's kernel permission
/// order; an unknown permission name contributes no bit. Malformed statements
/// yield `None` (skipped, never panicked on).
fn parse_allow(
    s: &[Sx<'_>],
    p: &Policy,
    ev: &mut Eval<'_, '_>,
    used: &mut BTreeMap<String, usize>,
    sets: &mut Vec<TypeSet>,
) -> Option<AllowRule> {
    let src = who(atom(s, 1), ev, used, sets)?;
    let tgt = who(atom(s, 2), ev, used, sets)?;
    let cp = s.get(3)?.list();
    let class = p.class_ix.get(cp.first()?.atom()?).copied()?;
    let perms = p.class(class)?;
    let mut mask = 0u32;
    for name in cp.get(1).map(Sx::atoms).unwrap_or_default() {
        if let Some(bit) = perms.perms.iter().position(|n| n == name) {
            mask |= 1u32 << bit;
        }
    }
    Some(AllowRule {
        src,
        tgt,
        class,
        perms: mask,
    })
}

/// A rule's source or target, with attributes evaluated (through nested
/// attributes and expressions) when first used.
fn who(
    name: &str,
    ev: &mut Eval<'_, '_>,
    used: &mut BTreeMap<String, usize>,
    sets: &mut Vec<TypeSet>,
) -> Option<Who> {
    if let Some(&t) = ev.types.get(name) {
        return Some(Who::Type(t));
    }
    if !ev.raw.contains_key(name) {
        return None; // an unknown name, or an attribute without members
    }
    let i = *used.entry(name.to_string()).or_insert_with(|| {
        sets.push(ev.attr(name));
        sets.len() - 1
    });
    Some(Who::Attr(i))
}

/// Evaluates attributes from their `typeattributeset` statements.
struct Eval<'p, 'a> {
    types: &'p BTreeMap<String, u32>,
    n: usize,
    raw: &'p BTreeMap<&'a str, Vec<&'a str>>,
    /// `None` while an attribute is being evaluated, so a cycle adds nothing.
    memo: BTreeMap<String, Option<TypeSet>>,
}

impl Eval<'_, '_> {
    fn attr(&mut self, name: &str) -> TypeSet {
        match self.memo.get(name) {
            Some(Some(s)) => return s.clone(),
            Some(None) => return TypeSet::with(self.n),
            None => {}
        }
        self.memo.insert(name.to_string(), None);
        let mut s = TypeSet::with(self.n);
        let stmts: Vec<&str> = self.raw.get(name).cloned().unwrap_or_default();
        for stmt in stmts {
            // (typeattributeset name expr)
            if let (Sx::List(l), _) = parse(stmt, 0)
                && let Some(e) = l.get(2)
            {
                let m = self.expr(e);
                s.or(&m);
            }
        }
        self.memo.insert(name.to_string(), Some(s.clone()));
        s
    }

    fn name(&mut self, name: &str) -> TypeSet {
        let mut s = TypeSet::with(self.n);
        match self.types.get(name) {
            Some(&t) => s.insert(t),
            None if self.raw.contains_key(name) => s = self.attr(name),
            None => {}
        }
        s
    }

    fn all_set(&self) -> TypeSet {
        let mut s = TypeSet::with(self.n);
        for t in 0..self.n as u32 {
            s.insert(t);
        }
        s
    }

    fn arg(&mut self, l: &[Sx<'_>], i: usize) -> TypeSet {
        l.get(i)
            .map(|x| self.expr(x))
            .unwrap_or_else(|| TypeSet::with(self.n))
    }

    /// `(a b …)` is a union; `(and E E)`, `(or E E)`, `(xor E E)`, `(not E)`
    /// and `(all)` are operators.
    fn expr(&mut self, e: &Sx<'_>) -> TypeSet {
        match e {
            Sx::Atom(a) => self.name(a),
            Sx::Str(_) => TypeSet::with(self.n),
            Sx::List(l) => self.expr_list(l),
        }
    }

    fn expr_list(&mut self, l: &[Sx<'_>]) -> TypeSet {
        match l.first().and_then(Sx::atom) {
            Some("all") => self.all_set(),
            Some("not") => {
                let a = self.arg(l, 1);
                let mut s = self.all_set();
                s.and_not(&a);
                s
            }
            Some(op @ ("and" | "or" | "xor")) => {
                let mut a = self.arg(l, 1);
                let b = self.arg(l, 2);
                match op {
                    "and" => a.and(&b),
                    "or" => a.or(&b),
                    _ => a.xor(&b),
                }
                a
            }
            _ => self.expr_union(l),
        }
    }

    fn expr_union(&mut self, l: &[Sx<'_>]) -> TypeSet {
        let mut s = TypeSet::with(self.n);
        for x in l {
            match x.atom().and_then(|a| self.types.get(a)) {
                Some(&t) => s.insert(t),
                None => {
                    let m = self.expr(x);
                    s.or(&m);
                }
            }
        }
        s
    }
}

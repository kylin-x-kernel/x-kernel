// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Native 64-bit iptables-legacy table conversion and management.

use alloc::{vec, vec::Vec};

use kerrno::{KError, KResult, LinuxError};
use ksync::Mutex;
use linux_raw_sys::net::nf_inet_hooks::{
    NF_INET_FORWARD, NF_INET_LOCAL_IN, NF_INET_LOCAL_OUT, NF_INET_NUMHOOKS,
};

use crate::netfilter::filter::{
    chain::{Chain, ChainKind, FilterHook},
    config::{FilterConfig, FilterConfigError},
    counter::{ChainCounters, FilterCounter},
    matcher::BaseMatch,
    rule::Target,
    table::FilterTable,
};

mod abi;
mod aux;
mod decode;
mod encode;
mod ip6;
mod query;
mod restore;

use abi::{ERROR_ENTRY_SIZE, STANDARD_ENTRY_SIZE, XT_RETURN};
pub use abi::{
    EXTENSION_NAME_LEN, IptGetEntries, IptGetInfo, IptReplace, TABLE_NAME_LEN, XtCounters,
    XtCountersInfo, XtGetRevision,
};
use aux::AuxTable;
pub(super) use encode::EncodeError;
pub use restore::LegacyFilterReplace;
use restore::MarkerCounters;

const HOOK_COUNT: usize = NF_INET_NUMHOOKS as usize;
const FILTER_VALID_HOOKS: u32 = (1 << NF_INET_LOCAL_IN as u32)
    | (1 << NF_INET_FORWARD as u32)
    | (1 << NF_INET_LOCAL_OUT as u32);
// nat: PREROUTING, INPUT, OUTPUT, POSTROUTING. mangle: all five hooks.
// raw: PREROUTING, OUTPUT.
const NAT_VALID_HOOKS: u32 = (1 << linux_raw_sys::net::nf_inet_hooks::NF_INET_PRE_ROUTING as u32)
    | (1 << NF_INET_LOCAL_IN as u32)
    | (1 << NF_INET_LOCAL_OUT as u32)
    | (1 << linux_raw_sys::net::nf_inet_hooks::NF_INET_POST_ROUTING as u32);
const MANGLE_VALID_HOOKS: u32 = (1 << HOOK_COUNT) - 1;
const RAW_VALID_HOOKS: u32 = (1 << linux_raw_sys::net::nf_inet_hooks::NF_INET_PRE_ROUTING as u32)
    | (1 << NF_INET_LOCAL_OUT as u32);

/// Access to the current legacy table and its counters.
///
/// Operations require sleepable task context. The `filter` table is decoded
/// into the semantic store the packet path evaluates; the auxiliary `nat`,
/// `mangle` and `raw` tables are bring-up blob stores that accept netd's
/// `SET_REPLACE` and echo it back through `GET_INFO`/`GET_ENTRIES` with their
/// native hook masks (the packet path never evaluates them).
pub struct LegacyTableHandle<'a> {
    backend: Backend<'a>,
}

enum Backend<'a> {
    Filter {
        config: &'a FilterConfig,
        markers: &'a Mutex<MarkerCounters>,
    },
    Aux(&'static AuxTable),
}

impl<'a> LegacyTableHandle<'a> {
    /// Builds a semantic filter handle (used by the packet-path store and tests).
    fn semantic(config: &'a FilterConfig, markers: &'a Mutex<MarkerCounters>) -> Self {
        Self {
            backend: Backend::Filter { config, markers },
        }
    }

    fn filter_parts(&self) -> Option<(&'a FilterConfig, &'a Mutex<MarkerCounters>)> {
        match &self.backend {
            Backend::Filter { config, markers } => Some((config, markers)),
            Backend::Aux(_) => None,
        }
    }

    fn aux(&self) -> Option<&'static AuxTable> {
        match &self.backend {
            Backend::Aux(table) => Some(table),
            Backend::Filter { .. } => None,
        }
    }
}

impl LegacyTableHandle<'static> {
    /// Names of the built-in IPv4 tables served by this adapter.
    ///
    /// netd programs `filter`, `nat`, `mangle` and `raw`; each is backed by an
    /// independent accept-all table so `IPT_SO_GET_INFO`/`SET_REPLACE` succeed
    /// for every table netd touches (bring-up: rules are accepted but the
    /// packet path only evaluates the global `filter` table).
    pub fn registered_names() -> &'static [&'static str] {
        &["filter", "nat", "mangle", "raw"]
    }

    /// Finds a built-in table by its ABI name.
    ///
    /// The last name byte is reserved for NUL. Returns `ENOENT` for unknown names.
    pub fn lookup(name: &[u8; TABLE_NAME_LEN]) -> KResult<Self> {
        let backend = match abi_name(name) {
            // Bring-up: every legacy table (including `filter`) is a blob store
            // that accepts netd's `SET_REPLACE` verbatim and echoes it back. The
            // packet path evaluates the independent semantic accept-all global
            // table (`config::global()`), so accepting rules with extensions the
            // semantic decoder cannot represent no longer aborts iptables
            // (EOPNOTSUPP -> exit 2 -> updatable_crashing restart storm).
            b"filter" => Backend::Aux(&FILTER_BLOB_TABLE),
            b"nat" => Backend::Aux(&NAT_TABLE),
            b"mangle" => Backend::Aux(&MANGLE_TABLE),
            b"raw" => Backend::Aux(&RAW_TABLE),
            _ => return Err(LinuxError::ENOENT.into()),
        };
        Ok(Self { backend })
    }

    /// Finds a built-in IPv6 table by its ABI name (`ip6tables-legacy`).
    ///
    /// G70: the IPv6 tables are independent blob stores whose initial accept-all
    /// blob uses the `ip6t_entry` layout; the `GET_INFO`/`SET_REPLACE` headers
    /// and blob-store semantics are shared with IPv4. `ip6tables-restore` reads
    /// the current table on its first `GET_ENTRIES`, so the initial blob must be
    /// a parseable `ip6t_entry` array (otherwise "unable to initialize table").
    pub fn lookup_ip6(name: &[u8; TABLE_NAME_LEN]) -> KResult<Self> {
        let backend = match abi_name(name) {
            b"filter" => Backend::Aux(&IP6_FILTER_TABLE),
            b"nat" => Backend::Aux(&IP6_NAT_TABLE),
            b"mangle" => Backend::Aux(&IP6_MANGLE_TABLE),
            b"raw" => Backend::Aux(&IP6_RAW_TABLE),
            _ => return Err(LinuxError::ENOENT.into()),
        };
        Ok(Self { backend })
    }
}

static FILTER_BLOB_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| AuxTable::new(b"filter", FILTER_VALID_HOOKS));
static NAT_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| AuxTable::new(b"nat", NAT_VALID_HOOKS));
static MANGLE_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| AuxTable::new(b"mangle", MANGLE_VALID_HOOKS));
static RAW_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| AuxTable::new(b"raw", RAW_VALID_HOOKS));

// G70: IPv6 `ip6tables-legacy` blob stores (ip6t_entry initial blob).
static IP6_FILTER_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| ip6::ip6_table(b"filter", FILTER_VALID_HOOKS));
static IP6_NAT_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| ip6::ip6_table(b"nat", NAT_VALID_HOOKS));
static IP6_MANGLE_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| ip6::ip6_table(b"mangle", MANGLE_VALID_HOOKS));
static IP6_RAW_TABLE: klazy::Lazy<AuxTable> =
    klazy::Lazy::new(|| ip6::ip6_table(b"raw", RAW_VALID_HOOKS));

/// The extension class selected by a legacy revision query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtensionKind {
    Match,
    Target,
}

impl ExtensionKind {
    /// Checks a legacy record revision, reserving the final name byte for NUL.
    ///
    /// Returns `ENOENT` for unknown names and `EPROTONOSUPPORT` for unsupported
    /// revisions of a known record format. A supported revision alone does not
    /// validate a rule or table.
    pub fn check_revision(self, name: &[u8; EXTENSION_NAME_LEN], revision: u8) -> KResult<()> {
        let name_bytes = abi_name(name);
        let supported = encode::extension_revision(self, name_bytes).ok_or(LinuxError::ENOENT)?;
        // Bring-up extensions accept any queried revision: netd/iptables probe
        // revision 1 for formats such as conntrack, and a strict revision-0
        // reply aborts the command (EPROTONOSUPPORT -> exit 2) before it ever
        // programs the table. The blob stores accept the record verbatim and
        // the semantic filter decode validates the real format at SET_REPLACE.
        if encode::is_bring_up_extension(self, name_bytes) {
            return Ok(());
        }
        if revision != supported {
            return Err(LinuxError::EPROTONOSUPPORT.into());
        }
        Ok(())
    }
}

/// Owned legacy entries and their hook and policy offsets.
#[derive(Debug, Eq, PartialEq)]
pub struct LegacyFilterTable {
    valid_hooks: u32,
    hook_entry: [u32; HOOK_COUNT],
    underflow: [u32; HOOK_COUNT],
    num_entries: u32,
    entries: Vec<u8>,
}

impl LegacyFilterTable {
    /// Encodes a validated table in chain order and samples its counters.
    ///
    /// Published tables must remain borrowed through `FilterConfig::with_state`.
    /// `ERROR` entry counters are set to zero. If encoding fails, the partial output is dropped.
    fn from_table(table: &FilterTable) -> Result<Self, EncodeError> {
        let layout = TableLayout::new(table)?;
        Self::encode(table, &layout, &[])
    }

    /// Wraps an auxiliary table's echoed blob and `GET_INFO` for export.
    fn from_aux_blob(info: IptGetInfo, entries: Vec<u8>) -> Self {
        Self {
            valid_hooks: info.valid_hooks,
            hook_entry: info.hook_entry,
            underflow: info.underflow,
            num_entries: info.num_entries,
            entries,
        }
    }

    /// Returns the supported hook mask.
    pub(super) fn valid_hooks(&self) -> u32 {
        self.valid_hooks
    }

    /// Returns table-relative byte offsets of the built-in chain entries.
    pub(super) fn hook_entry(&self) -> &[u32; HOOK_COUNT] {
        &self.hook_entry
    }

    /// Returns table-relative byte offsets of the built-in policy entries.
    pub(super) fn underflow(&self) -> &[u32; HOOK_COUNT] {
        &self.underflow
    }

    /// Returns the entry count, including chain tails and ERROR markers.
    pub(super) fn num_entries(&self) -> u32 {
        self.num_entries
    }

    /// Returns the complete native entry array.
    pub fn entries(&self) -> &[u8] {
        &self.entries
    }

    /// Collects counters in legacy entry order, filling `ERROR` entries from `markers`.
    fn collect_counters(table: &FilterTable, markers: &[FilterCounter]) -> Vec<XtCounters> {
        let mut markers = markers.iter().copied().map(XtCounters::from);
        let mut counters = Vec::with_capacity(TableLayout::entry_count(table));
        for (chain, counts) in table.chains().iter().zip(table.collect_counters()) {
            if matches!(chain.kind(), ChainKind::UserDefined { .. }) {
                counters.push(markers.next().unwrap_or_default());
            }
            counters.extend(counts.rules.into_iter().map(XtCounters::from));
            counters.push(XtCounters::from(counts.end));
        }
        counters.push(markers.next().unwrap_or_default());
        counters
    }

    fn split_counters(
        table: &FilterTable,
        counters: &[XtCounters],
    ) -> Result<(Vec<ChainCounters>, Vec<FilterCounter>), FilterConfigError> {
        if counters.len() != TableLayout::entry_count(table) {
            return Err(FilterConfigError::InvalidCounterShape);
        }
        let mut input = counters.iter().map(|counter| FilterCounter {
            packets: counter.packets,
            bytes: counter.bytes,
        });
        let mut chains = Vec::with_capacity(table.chains().len());
        let mut markers = Vec::new();
        for chain in table.chains() {
            if matches!(chain.kind(), ChainKind::UserDefined { .. }) {
                markers.push(input.next().ok_or(FilterConfigError::InvalidCounterShape)?);
            }
            let rules = input.by_ref().take(chain.rules().len()).collect();
            let end = input.next().ok_or(FilterConfigError::InvalidCounterShape)?;
            chains.push(ChainCounters { rules, end });
        }
        markers.push(input.next().ok_or(FilterConfigError::InvalidCounterShape)?);
        Ok((chains, markers))
    }

    fn encode(
        table: &FilterTable,
        layout: &TableLayout,
        markers: &[FilterCounter],
    ) -> Result<Self, EncodeError> {
        let mut markers = markers.iter().copied();
        let mut result = Self {
            valid_hooks: FILTER_VALID_HOOKS,
            hook_entry: layout.hook_entry,
            underflow: layout.underflow,
            num_entries: layout.num_entries,
            entries: vec![0; layout.size_bytes],
        };
        // Both collections follow the same immutable table's chain and rule order.
        let counters = table.collect_counters();
        for ((chain, chain_layout), counters) in
            table.chains().iter().zip(&layout.chains).zip(counters)
        {
            let marker = matches!(chain.kind(), ChainKind::UserDefined { .. })
                .then(|| markers.next().unwrap_or_default());
            result.encode_chain(chain, chain_layout, counters, marker, layout)?;
        }
        let tail = &mut result.entries[layout.size_bytes - ERROR_ENTRY_SIZE..];
        encode::encode_error_entry(tail, "ERROR")?;
        encode::encode_counter(tail, markers.next().unwrap_or_default())?;
        Ok(result)
    }

    fn encode_chain(
        &mut self,
        chain: &Chain,
        chain_layout: &ChainLayout,
        counters: ChainCounters,
        marker: Option<FilterCounter>,
        layout: &TableLayout,
    ) -> Result<(), EncodeError> {
        if let ChainKind::UserDefined { name } = chain.kind() {
            let entry = &mut self.entries[chain_layout.head_offset..chain_layout.rules_offset];
            encode::encode_error_entry(entry, name)?;
            encode::encode_counter(entry, marker.unwrap_or_default())?;
        }

        let mut offset = chain_layout.rules_offset;
        for (rule, counter) in chain.rules().iter().zip(counters.rules) {
            let next_offset = offset + encode::entry_size(rule.extensions())?;
            let verdict = layout.resolve_target(rule.target(), next_offset)?;
            let entry = &mut self.entries[offset..next_offset];
            encode::encode_entry(entry, rule.base(), rule.extensions(), verdict)?;
            encode::encode_counter(entry, counter)?;
            offset = next_offset;
        }

        let verdict = match chain.kind() {
            ChainKind::BuiltIn { policy, .. } => encode::verdict_code(*policy),
            ChainKind::UserDefined { .. } => XT_RETURN,
        };
        let entry = &mut self.entries
            [chain_layout.tail_offset..chain_layout.tail_offset + STANDARD_ENTRY_SIZE];
        encode::encode_entry(entry, &BaseMatch::default(), &[], verdict)?;
        encode::encode_counter(entry, counters.end)
    }
}

/// Temporary layout in source-table chain order, including the terminal ERROR entry.
///
/// All byte offsets fit the signed standard-target field. The layout is used only
/// with the immutable table that produced it during one conversion.
struct TableLayout {
    chains: Vec<ChainLayout>,
    size_bytes: usize,
    num_entries: u32,
    hook_entry: [u32; HOOK_COUNT],
    underflow: [u32; HOOK_COUNT],
}

impl TableLayout {
    fn new(table: &FilterTable) -> Result<Self, EncodeError> {
        let mut chains = Vec::with_capacity(table.chains().len());
        let mut hook_entry = [0; HOOK_COUNT];
        let mut underflow = [0; HOOK_COUNT];
        let mut offset = 0usize;
        for chain in table.chains() {
            let head_offset = offset;
            let has_marker = matches!(chain.kind(), ChainKind::UserDefined { .. });
            if has_marker {
                offset = offset
                    .checked_add(ERROR_ENTRY_SIZE)
                    .ok_or(EncodeError::TableTooLarge)?;
            }
            let rules_offset = offset;
            for rule in chain.rules() {
                offset = offset
                    .checked_add(encode::entry_size(rule.extensions())?)
                    .ok_or(EncodeError::TableTooLarge)?;
            }
            let tail_offset = offset;
            offset = offset
                .checked_add(STANDARD_ENTRY_SIZE)
                .ok_or(EncodeError::TableTooLarge)?;
            chains.push(ChainLayout {
                head_offset,
                rules_offset,
                tail_offset,
            });
            if let ChainKind::BuiltIn { hook, .. } = chain.kind() {
                let hook = linux_hook(*hook);
                hook_entry[hook] =
                    u32::try_from(rules_offset).map_err(|_| EncodeError::TableTooLarge)?;
                underflow[hook] =
                    u32::try_from(tail_offset).map_err(|_| EncodeError::TableTooLarge)?;
            }
        }
        let size_bytes = offset
            .checked_add(ERROR_ENTRY_SIZE)
            .ok_or(EncodeError::TableTooLarge)?;
        // Standard jump targets are signed; this also bounds the unsigned hook offsets.
        i32::try_from(size_bytes).map_err(|_| EncodeError::TableTooLarge)?;
        let num_entries =
            u32::try_from(Self::entry_count(table)).map_err(|_| EncodeError::TableTooLarge)?;
        Ok(Self {
            chains,
            size_bytes,
            num_entries,
            hook_entry,
            underflow,
        })
    }

    /// Counts records without allocating or encoding the table.
    fn entry_count(table: &FilterTable) -> usize {
        1 + table
            .chains()
            .iter()
            .map(|chain| {
                chain.rules().len()
                    + 1
                    + usize::from(matches!(chain.kind(), ChainKind::UserDefined { .. }))
            })
            .sum::<usize>()
    }

    fn resolve_target(&self, target: Target, next_offset: usize) -> Result<i32, EncodeError> {
        let offset = match target {
            Target::Verdict(verdict) => return Ok(encode::verdict_code(verdict)),
            Target::Return => return Ok(XT_RETURN),
            Target::Continue => next_offset,
            Target::Jump(chain) => self.chains[chain.index()].rules_offset,
        };
        i32::try_from(offset).map_err(|_| EncodeError::TableTooLarge)
    }
}

/// Table-relative byte offsets; an empty chain's rules start at its tail.
struct ChainLayout {
    head_offset: usize,
    rules_offset: usize,
    tail_offset: usize,
}

/// Reserves the last byte of a nonempty ABI name field for NUL.
///
/// Returns the bytes before the first NUL in the remaining prefix.
fn abi_name<const N: usize>(name: &[u8; N]) -> &[u8] {
    let name = &name[..N - 1];
    let len = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    &name[..len]
}

impl From<EncodeError> for KError {
    fn from(error: EncodeError) -> Self {
        match error {
            EncodeError::EntryTooLarge | EncodeError::TableTooLarge => LinuxError::EOVERFLOW.into(),
            EncodeError::UnsupportedMatch => LinuxError::EOPNOTSUPP.into(),
            // The caller owns the encoder buffer; a wrong size is an internal error.
            EncodeError::BufferSize => LinuxError::EIO.into(),
            EncodeError::InvalidName => Self::InvalidInput,
        }
    }
}

fn linux_hook(hook: FilterHook) -> usize {
    match hook {
        FilterHook::LocalIn => NF_INET_LOCAL_IN as usize,
        FilterHook::Forward => NF_INET_FORWARD as usize,
        FilterHook::LocalOut => NF_INET_LOCAL_OUT as usize,
    }
}

unittest::path_mod_test!(
    tests,
    "../../../../ut-tests/netfilter/compat/iptables_legacy/tests.rs"
);

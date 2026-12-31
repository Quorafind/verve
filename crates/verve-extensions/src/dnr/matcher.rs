//! Flat-arena, domain-interned, CSR-indexed Chromium MV3 DNR rule compiler and evaluator.
//!
//! Eliminates per-rule and per-domain heap fragmentation so large real-world filter lists
//! (e.g. uBlock Origin Lite's 20,000+ rules and 127,000+ unique domains) stay tightly bounded:
//! - `DomainArena`: packs every unique domain string back-to-back in ONE `Box<[u8]>` + `offsets`
//!   + flat open-addressed `Box<[u32]>` hash table (zero per-domain `Box<str>` allocations).
//! - `url_arena`: packs every normalized `urlFilter` pattern into ONE `Box<[u8]>` indexed by
//!   inline `(uf_offset: u32, uf_len: u16, uf_flags: u8)` on `CompiledRule`.
//! - `rule_domains_pool`: packs all per-rule sorted domain ID lists into ONE flat `Box<[u32]>`.
//! - `req_offsets` + `req_bucket_rules`: CSR request-domain index (single flat allocation), plus
//!   a sparse `init_buckets` map only for domains referenced as `initiatorDomains`.

use std::collections::{HashMap, HashSet};

use regex::Regex;
use url::Url;
use verve::browser_net::ResourceType;

use super::{
    DnrActionType, DnrCondition, DnrDecision, DnrRule, DomainType, ModifyHeaderInfo,
    RedirectTarget, UrlTransform,
};
use crate::id::ExtensionId;

pub(super) const ALL_RESOURCE_MASK: u16 = u16::MAX;

const FLAG_ACTION_MASK: u8 = 0x07;
const FLAG_DOMAIN_SHIFT: u8 = 3;
const FLAG_DOMAIN_MASK: u8 = 0x03 << FLAG_DOMAIN_SHIFT;
const FLAG_HAS_RESP_HEADER_COND: u8 = 1 << 5;

const UF_PRESENT: u8 = 1 << 0;
const UF_CASE_SENSITIVE: u8 = 1 << 1;
const UF_DOMAIN_ANCHOR: u8 = 1 << 2;
const UF_START_ANCHOR: u8 = 1 << 3;
const UF_END_ANCHOR: u8 = 1 << 4;
const UF_HAS_WILDCARD: u8 = 1 << 5;
const UF_HAS_SEP: u8 = 1 << 6;

const EMPTY_SLOT: u32 = u32::MAX;

/// Flat contiguous string arena + open-addressed `u32` hash table for interned domain names.
/// Zero per-string heap allocations; O(1) lookup by `&str`.
#[derive(Default)]
struct DomainArena {
    bytes: Box<[u8]>,
    offsets: Box<[u32]>,
    table: Box<[u32]>,
    mask: usize,
}

impl DomainArena {
    fn from_domains(domains: &[String]) -> Self {
        if domains.is_empty() {
            return Self::default();
        }
        let total_bytes: usize = domains.iter().map(String::len).sum();
        let mut bytes = Vec::with_capacity(total_bytes);
        let mut offsets = Vec::with_capacity(domains.len() + 1);
        for dom in domains {
            offsets.push(bytes.len() as u32);
            bytes.extend_from_slice(dom.as_bytes());
        }
        offsets.push(bytes.len() as u32);

        // ~70% max load factor keeps probe chains tiny (~1.4 probes avg) with minimal RAM.
        let cap = (domains.len() * 4 / 3 + 1).next_power_of_two().max(16);
        let mask = cap - 1;
        let mut table = vec![EMPTY_SLOT; cap];
        for (id, dom) in domains.iter().enumerate() {
            let mut slot = hash_bytes(dom.as_bytes()) & mask;
            while table[slot] != EMPTY_SLOT {
                slot = (slot + 1) & mask;
            }
            table[slot] = id as u32;
        }
        Self {
            bytes: bytes.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            table: table.into_boxed_slice(),
            mask,
        }
    }

    fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, key: &str) -> Option<u32> {
        if self.table.is_empty() {
            return None;
        }
        let needle = key.as_bytes();
        let mut slot = hash_bytes(needle) & self.mask;
        loop {
            let id = self.table[slot];
            if id == EMPTY_SLOT {
                return None;
            }
            let idx = id as usize;
            let start = self.offsets[idx] as usize;
            let end = self.offsets[idx + 1] as usize;
            if &self.bytes[start..end] == needle {
                return Some(id);
            }
            slot = (slot + 1) & self.mask;
        }
    }

    fn heap_bytes(&self) -> usize {
        self.bytes.len()
            + self.offsets.len() * size_of::<u32>()
            + self.table.len() * size_of::<u32>()
    }
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> usize {
    // 64-bit FNV-1a fast non-cryptographic hash for ASCII domain labels.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h ^ (h >> 32)) as usize
}

fn compile_url_filter_into(
    raw: &str,
    case_sensitive: bool,
    arena: &mut Vec<u8>,
) -> (u32, u16, u8, Option<String>) {
    let normalized = if case_sensitive {
        raw.to_owned()
    } else {
        raw.to_ascii_lowercase()
    };
    let (domain_anchor, rest) = match normalized.strip_prefix("||") {
        Some(r) => (true, r),
        None => (false, normalized.as_str()),
    };
    let (start_anchor, rest) = if !domain_anchor {
        match rest.strip_prefix('|') {
            Some(r) => (true, r),
            None => (false, rest),
        }
    } else {
        (false, rest)
    };
    let (end_anchor, rest) = match rest.strip_suffix('|') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let anchored_domain = if domain_anchor && !rest.starts_with('*') {
        extract_exact_anchored_domain(rest, end_anchor)
    } else {
        None
    };

    let mut flags = UF_PRESENT;
    if case_sensitive {
        flags |= UF_CASE_SENSITIVE;
    }
    if domain_anchor {
        flags |= UF_DOMAIN_ANCHOR;
    }
    if start_anchor {
        flags |= UF_START_ANCHOR;
    }
    if end_anchor {
        flags |= UF_END_ANCHOR;
    }
    if rest.contains('*') {
        flags |= UF_HAS_WILDCARD;
    }
    if rest.contains('^') {
        flags |= UF_HAS_SEP;
    }

    let capped = &rest[..rest.len().min(u16::MAX as usize)];
    let offset = arena.len() as u32;
    arena.extend_from_slice(capped.as_bytes());
    (offset, capped.len() as u16, flags, anchored_domain)
}

fn extract_exact_anchored_domain(rest: &str, end_anchor: bool) -> Option<String> {
    let first = rest.split('*').find(|p| !p.is_empty())?;
    let mut delim_idx = None;
    for (i, ch) in first.char_indices() {
        if matches!(ch, '/' | '^' | ':' | '?' | '#') {
            delim_idx = Some(i);
            break;
        }
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.')) {
            return None;
        }
    }
    let has_only_one_part = !rest.contains('*');
    let prefix = match delim_idx {
        Some(idx) => &first[..idx],
        None if has_only_one_part && end_anchor => first,
        None => return None,
    };
    if prefix.is_empty() || prefix.starts_with('.') || prefix.ends_with('.') {
        return None;
    }
    Some(prefix.to_ascii_lowercase())
}

fn url_filter_matches(pat: &str, flags: u8, raw_url: &str, lower_url: &str) -> bool {
    let u = if (flags & UF_CASE_SENSITIVE) != 0 {
        raw_url
    } else {
        lower_url
    };
    if pat.is_empty() {
        return true;
    }
    let end_anchor = (flags & UF_END_ANCHOR) != 0;
    let has_wildcard = (flags & UF_HAS_WILDCARD) != 0;
    let has_sep = (flags & UF_HAS_SEP) != 0;

    if (flags & UF_START_ANCHOR) != 0 {
        return match_anchored_pattern(pat, has_wildcard, has_sep, u, end_anchor);
    }
    if (flags & UF_DOMAIN_ANCHOR) != 0 {
        let Some((_, after_scheme)) = u.split_once("://") else {
            return false;
        };
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let mut offset = 0usize;
        while offset <= authority_end {
            if match_anchored_pattern(
                pat,
                has_wildcard,
                has_sep,
                &after_scheme[offset..],
                end_anchor,
            ) {
                return true;
            }
            match after_scheme[offset..authority_end].find('.') {
                Some(dot) => offset += dot + 1,
                None => break,
            }
        }
        return false;
    }
    match_floating_pattern(pat, has_wildcard, has_sep, u, end_anchor)
}

#[derive(Clone, Debug)]
enum CompactActionPayload {
    Redirect(Box<RedirectTarget>),
    ModifyHeaders {
        request_headers: Box<[ModifyHeaderInfo]>,
        response_headers: Box<[ModifyHeaderInfo]>,
    },
}

impl CompactActionPayload {
    fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + match self {
                Self::Redirect(r) => size_of::<RedirectTarget>() + redirect_heap_bytes(r),
                Self::ModifyHeaders {
                    request_headers,
                    response_headers,
                } => header_slice_bytes(request_headers) + header_slice_bytes(response_headers),
            }
    }
}

#[derive(Clone, Debug)]
struct RuleExtras {
    regex: Option<Regex>,
    tab_ids: Box<[i64]>,
    excluded_tab_ids: Box<[i64]>,
    request_methods_mask: u16,
    excluded_request_methods_mask: u16,
    other_request_methods: Box<[Box<str>]>,
    other_excluded_methods: Box<[Box<str>]>,
}

impl RuleExtras {
    fn heap_bytes(&self) -> usize {
        let rx_bytes = usize::from(self.regex.is_some()) * 2048;
        size_of::<Self>()
            + rx_bytes
            + (self.tab_ids.len() + self.excluded_tab_ids.len()) * size_of::<i64>()
            + self
                .other_request_methods
                .iter()
                .chain(self.other_excluded_methods.iter())
                .map(|s| size_of::<Box<str>>() + s.len())
                .sum::<usize>()
    }
}

/// Ultra-compact compiled rule referencing flat arenas on [`DnrIndex`].
///
/// Primary bucket domains (`requestDomains`, or `initiatorDomains` when no `requestDomains` /
/// `anchored_domain` is present) are already enforced structurally by CSR bucket membership in
/// `collect_candidates`, so only secondary/exclusion domain lists are stored in `rule_domains_pool`.
#[derive(Clone, Debug)]
pub(super) struct CompiledRule {
    ext_idx: u16,
    ruleset_idx: u16,
    rule_id: u32,
    priority: u32,
    resource_types_mask: u16,
    excluded_resource_types_mask: u16,
    flags: u8,
    uf_flags: u8,
    uf_len: u16,
    uf_offset: u32,
    dom_offset: u32,
    /// Counts for secondary lists in `rule_domains_pool`: `[excl_req, unbucketed_init, excl_init]`.
    domain_counts: [u16; 3],
    action_payload: Option<Box<CompactActionPayload>>,
    extras: Option<Box<RuleExtras>>,
}

impl CompiledRule {
    fn excluded_request_domains<'a>(&self, pool: &'a [u32]) -> &'a [u32] {
        let s = self.dom_offset as usize;
        &pool[s..s + usize::from(self.domain_counts[0])]
    }

    fn unbucketed_initiator_domains<'a>(&self, pool: &'a [u32]) -> &'a [u32] {
        let s = self.dom_offset as usize + usize::from(self.domain_counts[0]);
        &pool[s..s + usize::from(self.domain_counts[1])]
    }

    fn excluded_initiator_domains<'a>(&self, pool: &'a [u32]) -> &'a [u32] {
        let s = self.dom_offset as usize
            + usize::from(self.domain_counts[0])
            + usize::from(self.domain_counts[1]);
        &pool[s..s + usize::from(self.domain_counts[2])]
    }

    fn total_domain_refs(&self) -> usize {
        self.domain_counts.iter().map(|&c| usize::from(c)).sum()
    }

    fn action_kind(&self) -> DnrActionType {
        decode_action_type(self.flags & FLAG_ACTION_MASK)
    }

    fn domain_type(&self) -> Option<DomainType> {
        match (self.flags & FLAG_DOMAIN_MASK) >> FLAG_DOMAIN_SHIFT {
            1 => Some(DomainType::FirstParty),
            2 => Some(DomainType::ThirdParty),
            _ => None,
        }
    }

    fn has_response_header_cond(&self) -> bool {
        (self.flags & FLAG_HAS_RESP_HEADER_COND) != 0
    }

    fn own_bytes(&self) -> usize {
        size_of::<Self>()
            + self.total_domain_refs() * size_of::<u32>()
            + usize::from(self.uf_len)
            + self.action_payload.as_deref().map_or(0, |a| a.heap_bytes())
            + self.extras.as_deref().map_or(0, |e| e.heap_bytes())
    }
}

enum BucketKey {
    RequestDomains(Vec<u32>),
    AnchoredDomain(u32),
    InitiatorDomains(Vec<u32>),
    Global,
}

/// Incremental builder that interns strings into flat arenas and compiles rules into a compact
/// CSR [`DnrIndex`].
#[derive(Default)]
pub(super) struct DnrIndexBuilder {
    ext_ids: Vec<ExtensionId>,
    ext_map: HashMap<ExtensionId, u16>,
    ext_domain_bytes: Vec<usize>,
    ruleset_ids: Vec<Box<str>>,
    ruleset_map: HashMap<Box<str>, u16>,
    domain_list: Vec<String>,
    domain_map: HashMap<String, u32>,
    rule_domains_pool: Vec<u32>,
    url_arena: Vec<u8>,
    entries: Vec<(CompiledRule, BucketKey)>,
}

impl DnrIndexBuilder {
    pub(super) fn intern_extension(&mut self, id: &ExtensionId) -> u16 {
        if let Some(&idx) = self.ext_map.get(id) {
            return idx;
        }
        let idx = self.ext_ids.len().min(u16::MAX as usize) as u16;
        self.ext_ids.push(id.clone());
        self.ext_domain_bytes.push(0);
        self.ext_map.insert(id.clone(), idx);
        idx
    }

    pub(super) fn intern_ruleset(&mut self, id: &str) -> u16 {
        if let Some(&idx) = self.ruleset_map.get(id) {
            return idx;
        }
        let idx = self.ruleset_ids.len().min(u16::MAX as usize) as u16;
        let boxed: Box<str> = id.into();
        self.ruleset_ids.push(boxed.clone());
        self.ruleset_map.insert(boxed, idx);
        idx
    }

    fn intern_domain(&mut self, raw: &str, owner_ext: u16) -> u32 {
        let trimmed = raw.trim_start_matches('.');
        let lower;
        let key: &str = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = trimmed.to_ascii_lowercase();
            &lower
        } else {
            trimmed
        };
        if let Some(&id) = self.domain_map.get(key) {
            return id;
        }
        let id = self.domain_list.len() as u32;
        let owned = key.to_owned();
        if let Some(slot) = self.ext_domain_bytes.get_mut(usize::from(owner_ext)) {
            *slot += owned.len() + 10;
        }
        self.domain_list.push(owned.clone());
        self.domain_map.insert(owned, id);
        id
    }

    fn intern_domain_vec(&mut self, list: &[String], owner_ext: u16) -> Vec<u32> {
        if list.is_empty() {
            return Vec::new();
        }
        let mut ids: Vec<u32> = list
            .iter()
            .map(|d| self.intern_domain(d, owner_ext))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.truncate(u16::MAX as usize);
        ids
    }

    pub(super) fn push_rule(&mut self, ext_idx: u16, ruleset_idx: u16, rule: &DnrRule) {
        let c = &rule.condition;
        let (uf_offset, uf_len, uf_flags, anchored_id) = match c.url_filter.as_deref() {
            Some(pat) => {
                let cs = c.is_url_filter_case_sensitive.unwrap_or(false);
                let (off, len, fl, anchor) = compile_url_filter_into(pat, cs, &mut self.url_arena);
                let aid = anchor.map(|dom| self.intern_domain(&dom, ext_idx));
                (off, len, fl, aid)
            }
            None => (0, 0, 0, None),
        };
        let resource_types_mask = if c.resource_types.is_empty() {
            ALL_RESOURCE_MASK
        } else {
            resource_list_mask(&c.resource_types)
        };
        let excluded_resource_types_mask = resource_list_mask(&c.excluded_resource_types);
        let (bucket_key, dom_offset, domain_counts) =
            self.pack_rule_domains(c, ext_idx, anchored_id);
        let compiled = CompiledRule {
            ext_idx,
            ruleset_idx,
            rule_id: rule.id,
            priority: rule.priority,
            resource_types_mask,
            excluded_resource_types_mask,
            flags: encode_rule_flags(rule),
            uf_flags,
            uf_len,
            uf_offset,
            dom_offset,
            domain_counts,
            action_payload: build_action_payload(&rule.action),
            extras: build_rule_extras(c),
        };
        self.entries.push((compiled, bucket_key));
    }

    fn pack_rule_domains(
        &mut self,
        c: &DnrCondition,
        ext_idx: u16,
        anchored_id: Option<u32>,
    ) -> (BucketKey, u32, [u16; 3]) {
        let req_dom = self.intern_domain_vec(&c.request_domains, ext_idx);
        let excl_req = self.intern_domain_vec(&c.excluded_request_domains, ext_idx);
        let init_dom = self.intern_domain_vec(&c.initiator_domains, ext_idx);
        let excl_init = self.intern_domain_vec(&c.excluded_initiator_domains, ext_idx);
        let (bucket_key, unbucketed_init): (BucketKey, &[u32]) = if !req_dom.is_empty() {
            (BucketKey::RequestDomains(req_dom), &init_dom)
        } else if let Some(aid) = anchored_id {
            (BucketKey::AnchoredDomain(aid), &init_dom)
        } else if !init_dom.is_empty() {
            (BucketKey::InitiatorDomains(init_dom), &[])
        } else {
            (BucketKey::Global, &[])
        };
        let domain_counts = [
            excl_req.len() as u16,
            unbucketed_init.len() as u16,
            excl_init.len() as u16,
        ];
        let dom_offset = self.rule_domains_pool.len() as u32;
        self.rule_domains_pool.extend_from_slice(&excl_req);
        self.rule_domains_pool.extend_from_slice(unbucketed_init);
        self.rule_domains_pool.extend_from_slice(&excl_init);
        (bucket_key, dom_offset, domain_counts)
    }

    pub(super) fn build(mut self) -> DnrIndex {
        self.entries.sort_by(|(a, _), (b, _)| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| action_rank(b.action_kind()).cmp(&action_rank(a.action_kind())))
                .then_with(|| a.rule_id.cmp(&b.rule_id))
        });

        let domains = DomainArena::from_domains(&self.domain_list);
        let pool = self.rule_domains_pool.into_boxed_slice();
        let url_arena = self.url_arena.into_boxed_slice();
        let packed = pack_csr_buckets(self.entries, domains.len(), self.ext_ids.len());

        let shared_arena_bytes = domains.heap_bytes()
            + packed.req_offsets.len() * size_of::<u32>()
            + packed.init_buckets.len() * (size_of::<(u32, (u32, u32))>() + 8)
            + self.ruleset_ids.iter().map(|s| s.len() + 16).sum::<usize>()
            + self.ext_ids.len() * size_of::<ExtensionId>();
        let mut per_ext_bytes = packed.per_ext_bytes;
        let dom_weight_sum: usize = self.ext_domain_bytes.iter().sum();
        if !per_ext_bytes.is_empty() {
            for (slot, &w) in per_ext_bytes.iter_mut().zip(&self.ext_domain_bytes) {
                let share = shared_arena_bytes
                    .saturating_mul(w)
                    .checked_div(dom_weight_sum)
                    .unwrap_or(shared_arena_bytes / self.ext_ids.len());
                *slot += share;
            }
        }
        let total_bytes: usize = per_ext_bytes.iter().sum();

        DnrIndex {
            ext_ids: self.ext_ids.into_boxed_slice(),
            ruleset_ids: self.ruleset_ids.into_boxed_slice(),
            domains,
            rule_domains_pool: pool,
            url_arena,
            rules: packed.rules,
            req_offsets: packed.req_offsets,
            req_bucket_rules: packed.req_bucket_rules,
            init_buckets: packed.init_buckets,
            init_bucket_rules: packed.init_bucket_rules,
            global_rules: packed.global_rules,
            per_ext_bytes: per_ext_bytes.into_boxed_slice(),
            total_bytes,
        }
    }
}

struct PackedBuckets {
    rules: Box<[CompiledRule]>,
    req_offsets: Box<[u32]>,
    req_bucket_rules: Box<[u32]>,
    init_buckets: HashMap<u32, (u32, u32)>,
    init_bucket_rules: Box<[u32]>,
    global_rules: Box<[u32]>,
    per_ext_bytes: Vec<usize>,
}

fn pack_csr_buckets(
    entries: Vec<(CompiledRule, BucketKey)>,
    domain_count: usize,
    ext_count: usize,
) -> PackedBuckets {
    let mut req_counts = vec![0u32; domain_count];
    let mut init_lists: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut global_count = 0usize;
    for (_, key) in &entries {
        match key {
            BucketKey::RequestDomains(doms) => {
                for &dom in doms {
                    req_counts[dom as usize] += 1;
                }
            }
            BucketKey::AnchoredDomain(aid) => req_counts[*aid as usize] += 1,
            BucketKey::InitiatorDomains(_) => {}
            BucketKey::Global => global_count += 1,
        }
    }
    let (req_offsets, req_total) = prefix_sums(&req_counts);
    let mut req_cursor = req_offsets[..domain_count].to_vec();
    let mut req_bucket_rules = vec![0u32; req_total].into_boxed_slice();
    let mut global_rules = Vec::with_capacity(global_count);
    let mut per_ext_bytes = vec![0usize; ext_count];
    let mut rules = Vec::with_capacity(entries.len());

    for (idx, (rule, key)) in entries.into_iter().enumerate() {
        let r_idx = idx as u32;
        let ext_slot = usize::from(rule.ext_idx);
        let mut bytes = rule.own_bytes();
        match key {
            BucketKey::RequestDomains(doms) => {
                bytes += doms.len() * size_of::<u32>();
                for dom in doms {
                    let pos = req_cursor[dom as usize] as usize;
                    req_bucket_rules[pos] = r_idx;
                    req_cursor[dom as usize] += 1;
                }
            }
            BucketKey::AnchoredDomain(aid) => {
                bytes += size_of::<u32>();
                let pos = req_cursor[aid as usize] as usize;
                req_bucket_rules[pos] = r_idx;
                req_cursor[aid as usize] += 1;
            }
            BucketKey::InitiatorDomains(doms) => {
                bytes += doms.len() * size_of::<u32>();
                for dom in doms {
                    init_lists.entry(dom).or_default().push(r_idx);
                }
            }
            BucketKey::Global => {
                bytes += size_of::<u32>();
                global_rules.push(r_idx);
            }
        }
        if let Some(slot) = per_ext_bytes.get_mut(ext_slot) {
            *slot += bytes;
        }
        rules.push(rule);
    }

    let init_total: usize = init_lists.values().map(Vec::len).sum();
    let mut init_bucket_rules = Vec::with_capacity(init_total);
    let mut init_buckets = HashMap::with_capacity(init_lists.len());
    for (dom, list) in init_lists {
        let start = init_bucket_rules.len() as u32;
        let len = list.len() as u32;
        init_bucket_rules.extend_from_slice(&list);
        init_buckets.insert(dom, (start, len));
    }

    PackedBuckets {
        rules: rules.into_boxed_slice(),
        req_offsets,
        req_bucket_rules,
        init_buckets,
        init_bucket_rules: init_bucket_rules.into_boxed_slice(),
        global_rules: global_rules.into_boxed_slice(),
        per_ext_bytes,
    }
}

fn build_rule_extras(c: &DnrCondition) -> Option<Box<RuleExtras>> {
    let regex = c.regex_filter.as_deref().and_then(|pat| {
        let cs = c.is_url_filter_case_sensitive.unwrap_or(true);
        compile_regex(pat, cs).ok()
    });
    let (req_method_mask, other_req_methods) = compile_methods(&c.request_methods);
    let (excl_method_mask, other_excl_methods) = compile_methods(&c.excluded_request_methods);
    let needed = regex.is_some()
        || !c.tab_ids.is_empty()
        || !c.excluded_tab_ids.is_empty()
        || req_method_mask != 0
        || excl_method_mask != 0
        || !other_req_methods.is_empty()
        || !other_excl_methods.is_empty();
    needed.then(|| {
        Box::new(RuleExtras {
            regex,
            tab_ids: c.tab_ids.clone().into_boxed_slice(),
            excluded_tab_ids: c.excluded_tab_ids.clone().into_boxed_slice(),
            request_methods_mask: req_method_mask,
            excluded_request_methods_mask: excl_method_mask,
            other_request_methods: other_req_methods,
            other_excluded_methods: other_excl_methods,
        })
    })
}

fn build_action_payload(action: &super::DnrAction) -> Option<Box<CompactActionPayload>> {
    match action.kind {
        DnrActionType::Redirect => action
            .redirect
            .clone()
            .map(|r| Box::new(CompactActionPayload::Redirect(Box::new(r)))),
        DnrActionType::ModifyHeaders => Some(Box::new(CompactActionPayload::ModifyHeaders {
            request_headers: action.request_headers.clone().into_boxed_slice(),
            response_headers: action.response_headers.clone().into_boxed_slice(),
        })),
        _ => None,
    }
}

fn encode_rule_flags(rule: &DnrRule) -> u8 {
    let mut flags = encode_action_type(rule.action.kind);
    if let Some(dt) = rule.condition.domain_type {
        let bits = match dt {
            DomainType::FirstParty => 1u8,
            DomainType::ThirdParty => 2u8,
        };
        flags |= bits << FLAG_DOMAIN_SHIFT;
    }
    if !rule.condition.response_headers.is_empty()
        || !rule.condition.excluded_response_headers.is_empty()
    {
        flags |= FLAG_HAS_RESP_HEADER_COND;
    }
    flags
}

#[derive(Default)]
pub(super) struct DnrIndex {
    ext_ids: Box<[ExtensionId]>,
    ruleset_ids: Box<[Box<str>]>,
    domains: DomainArena,
    rule_domains_pool: Box<[u32]>,
    url_arena: Box<[u8]>,
    pub(super) rules: Box<[CompiledRule]>,
    req_offsets: Box<[u32]>,
    req_bucket_rules: Box<[u32]>,
    init_buckets: HashMap<u32, (u32, u32)>,
    init_bucket_rules: Box<[u32]>,
    global_rules: Box<[u32]>,
    per_ext_bytes: Box<[usize]>,
    total_bytes: usize,
}

pub(super) struct EvalOutcome {
    pub(super) decision: DnrDecision,
    pub(super) matched: Option<(ExtensionId, u32, String)>,
}

impl DnrIndex {
    pub(super) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub(super) fn estimated_bytes_for_extension(&self, id: &ExtensionId) -> usize {
        self.ext_ids
            .iter()
            .position(|ext| ext == id)
            .and_then(|idx| self.per_ext_bytes.get(idx).copied())
            .unwrap_or(0)
    }

    pub(super) fn total_estimated_bytes(&self) -> usize {
        self.total_bytes
    }

    pub(super) fn unique_domain_count(&self) -> usize {
        self.domains.len()
    }

    pub(super) fn evaluate(
        &self,
        url: &Url,
        method: &str,
        initiator: Option<&Url>,
        resource_type: ResourceType,
        tab_id: i64,
    ) -> Option<EvalOutcome> {
        if self.rules.is_empty() {
            return None;
        }
        let req_host_lower = url.host_str().unwrap_or("").to_ascii_lowercase();
        let init_host_lower = initiator
            .and_then(Url::host_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let raw_url = url.as_str();
        let lower_url = raw_url.to_ascii_lowercase();
        let method_lower = method.to_ascii_lowercase();
        let method_bit = standard_method_bit(&method_lower);
        let rbit = resource_bit(resource_type);

        let req_ids = self.resolve_host_ids(&req_host_lower);
        let init_ids = self.resolve_host_ids(&init_host_lower);
        let candidates = self.collect_candidates(req_ids.as_slice(), init_ids.as_slice());

        let ctx = MatchCtx {
            raw_url,
            lower_url: &lower_url,
            req_host: &req_host_lower,
            init_host: &init_host_lower,
            req_ids: req_ids.as_slice(),
            init_ids: init_ids.as_slice(),
            method: &method_lower,
            method_bit,
            resource_bit: rbit,
            tab_id,
            pool: &self.rule_domains_pool,
            url_arena: &self.url_arena,
        };
        let mut req_headers = Vec::new();
        let mut resp_headers = Vec::new();
        let mut winner: Option<(&CompiledRule, DnrDecision)> = None;
        for idx in candidates {
            let entry = &self.rules[idx as usize];
            if !rule_matches(entry, &ctx) {
                continue;
            }
            if let Some(decision) =
                self.apply_action(entry, url, &mut req_headers, &mut resp_headers)
            {
                winner = Some((entry, decision));
                break;
            }
        }
        if let Some((entry, decision)) = winner {
            return Some(EvalOutcome {
                decision,
                matched: Some((
                    self.ext_ids[usize::from(entry.ext_idx)].clone(),
                    entry.rule_id,
                    self.ruleset_ids[usize::from(entry.ruleset_idx)].to_string(),
                )),
            });
        }
        if !req_headers.is_empty() || !resp_headers.is_empty() {
            return Some(EvalOutcome {
                decision: DnrDecision::ModifyHeaders {
                    request_headers: req_headers,
                    response_headers: resp_headers,
                },
                matched: None,
            });
        }
        None
    }

    fn resolve_host_ids(&self, host_lower: &str) -> SmallDomainIds {
        let mut ids = SmallDomainIds::new();
        if host_lower.is_empty() || self.domains.is_empty() {
            return ids;
        }
        let mut slice = host_lower;
        loop {
            if let Some(id) = self.domains.get(slice) {
                ids.push(id);
            }
            match slice.find('.') {
                Some(dot) => slice = &slice[dot + 1..],
                None => break,
            }
        }
        ids
    }

    fn collect_candidates(&self, req_ids: &[u32], init_ids: &[u32]) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.global_rules.len() + 32);
        out.extend_from_slice(&self.global_rules);
        for &id in req_ids {
            let start = self.req_offsets[id as usize] as usize;
            let end = self.req_offsets[id as usize + 1] as usize;
            out.extend_from_slice(&self.req_bucket_rules[start..end]);
        }
        for &id in init_ids {
            if let Some(&(start, len)) = self.init_buckets.get(&id) {
                let s = start as usize;
                out.extend_from_slice(&self.init_bucket_rules[s..s + len as usize]);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    fn apply_action(
        &self,
        entry: &CompiledRule,
        url: &Url,
        req_headers: &mut Vec<ModifyHeaderInfo>,
        resp_headers: &mut Vec<ModifyHeaderInfo>,
    ) -> Option<DnrDecision> {
        let ext_id = &self.ext_ids[usize::from(entry.ext_idx)];
        match entry.action_kind() {
            DnrActionType::Allow | DnrActionType::AllowAllRequests => Some(DnrDecision::Allow),
            DnrActionType::Block => Some(DnrDecision::Block {
                extension_id: ext_id.clone(),
                rule_id: entry.rule_id,
            }),
            DnrActionType::Redirect => {
                resolve_redirect(entry, ext_id, url).map(|target| DnrDecision::Redirect {
                    extension_id: ext_id.clone(),
                    rule_id: entry.rule_id,
                    target,
                })
            }
            DnrActionType::UpgradeScheme => {
                if url.scheme() == "http" {
                    let mut upgraded = url.clone();
                    let _ = upgraded.set_scheme("https");
                    Some(DnrDecision::Redirect {
                        extension_id: ext_id.clone(),
                        rule_id: entry.rule_id,
                        target: upgraded.to_string(),
                    })
                } else {
                    None
                }
            }
            DnrActionType::ModifyHeaders => {
                if let Some(CompactActionPayload::ModifyHeaders {
                    request_headers,
                    response_headers,
                }) = entry.action_payload.as_deref()
                {
                    req_headers.extend(request_headers.iter().cloned());
                    resp_headers.extend(response_headers.iter().cloned());
                }
                None
            }
        }
    }
}

struct SmallDomainIds {
    stack: [u32; 16],
    len: usize,
    spill: Vec<u32>,
}

impl SmallDomainIds {
    fn new() -> Self {
        Self {
            stack: [0; 16],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, id: u32) {
        if self.spill.is_empty() && self.len < self.stack.len() {
            self.stack[self.len] = id;
            self.len += 1;
        } else {
            if self.spill.is_empty() {
                self.spill.extend_from_slice(&self.stack[..self.len]);
            }
            self.spill.push(id);
        }
    }

    fn as_slice(&self) -> &[u32] {
        if self.spill.is_empty() {
            &self.stack[..self.len]
        } else {
            &self.spill
        }
    }
}

struct MatchCtx<'a> {
    raw_url: &'a str,
    lower_url: &'a str,
    req_host: &'a str,
    init_host: &'a str,
    req_ids: &'a [u32],
    init_ids: &'a [u32],
    method: &'a str,
    method_bit: u16,
    resource_bit: u16,
    tab_id: i64,
    pool: &'a [u32],
    url_arena: &'a [u8],
}

fn rule_matches(entry: &CompiledRule, ctx: &MatchCtx<'_>) -> bool {
    if (entry.resource_types_mask & ctx.resource_bit) == 0
        || (entry.excluded_resource_types_mask & ctx.resource_bit) != 0
        || entry.has_response_header_cond()
    {
        return false;
    }
    let excl_req = entry.excluded_request_domains(ctx.pool);
    if !excl_req.is_empty() && ids_intersect_sorted(ctx.req_ids, excl_req) {
        return false;
    }
    let init_doms = entry.unbucketed_initiator_domains(ctx.pool);
    if !init_doms.is_empty() && !ids_intersect_sorted(ctx.init_ids, init_doms) {
        return false;
    }
    let excl_init = entry.excluded_initiator_domains(ctx.pool);
    if !ctx.init_host.is_empty()
        && !excl_init.is_empty()
        && ids_intersect_sorted(ctx.init_ids, excl_init)
    {
        return false;
    }
    if let Some(extras) = entry.extras.as_deref()
        && !extras_match(extras, ctx)
    {
        return false;
    }
    if let Some(dtype) = entry.domain_type() {
        let same = is_same_site(ctx.req_host, ctx.init_host);
        match dtype {
            DomainType::FirstParty if !same => return false,
            DomainType::ThirdParty if same => return false,
            _ => {}
        }
    }
    if let Some(rx) = entry.extras.as_deref().and_then(|e| e.regex.as_ref()) {
        return rx.is_match(ctx.raw_url);
    }
    if (entry.uf_flags & UF_PRESENT) != 0 {
        let start = entry.uf_offset as usize;
        let end = start + usize::from(entry.uf_len);
        if let Ok(pat) = std::str::from_utf8(&ctx.url_arena[start..end]) {
            return url_filter_matches(pat, entry.uf_flags, ctx.raw_url, ctx.lower_url);
        }
        return false;
    }
    true
}

fn extras_match(extras: &RuleExtras, ctx: &MatchCtx<'_>) -> bool {
    if !extras.tab_ids.is_empty() && !extras.tab_ids.contains(&ctx.tab_id) {
        return false;
    }
    if !extras.excluded_tab_ids.is_empty() && extras.excluded_tab_ids.contains(&ctx.tab_id) {
        return false;
    }
    if (extras.request_methods_mask != 0 || !extras.other_request_methods.is_empty())
        && !method_matches(
            ctx.method,
            ctx.method_bit,
            extras.request_methods_mask,
            &extras.other_request_methods,
        )
    {
        return false;
    }
    if (extras.excluded_request_methods_mask != 0 || !extras.other_excluded_methods.is_empty())
        && method_matches(
            ctx.method,
            ctx.method_bit,
            extras.excluded_request_methods_mask,
            &extras.other_excluded_methods,
        )
    {
        return false;
    }
    true
}

fn ids_intersect_sorted(host_ids: &[u32], sorted_rule_ids: &[u32]) -> bool {
    for &id in host_ids {
        if sorted_rule_ids.binary_search(&id).is_ok() {
            return true;
        }
    }
    false
}

fn prefix_sums(counts: &[u32]) -> (Box<[u32]>, usize) {
    let mut offsets = Vec::with_capacity(counts.len() + 1);
    let mut acc = 0u32;
    for &c in counts {
        offsets.push(acc);
        acc += c;
    }
    offsets.push(acc);
    (offsets.into_boxed_slice(), acc as usize)
}

fn encode_action_type(kind: DnrActionType) -> u8 {
    match kind {
        DnrActionType::Block => 0,
        DnrActionType::Redirect => 1,
        DnrActionType::Allow => 2,
        DnrActionType::UpgradeScheme => 3,
        DnrActionType::ModifyHeaders => 4,
        DnrActionType::AllowAllRequests => 5,
    }
}

fn decode_action_type(bits: u8) -> DnrActionType {
    match bits {
        0 => DnrActionType::Block,
        1 => DnrActionType::Redirect,
        2 => DnrActionType::Allow,
        3 => DnrActionType::UpgradeScheme,
        4 => DnrActionType::ModifyHeaders,
        _ => DnrActionType::AllowAllRequests,
    }
}

fn standard_method_bit(method_lower: &str) -> u16 {
    match method_lower {
        "get" => 1 << 0,
        "post" => 1 << 1,
        "head" => 1 << 2,
        "put" => 1 << 3,
        "delete" => 1 << 4,
        "patch" => 1 << 5,
        "options" => 1 << 6,
        "connect" => 1 << 7,
        "trace" => 1 << 8,
        _ => 0,
    }
}

fn compile_methods(list: &[String]) -> (u16, Box<[Box<str>]>) {
    let mut mask = 0u16;
    let mut other = Vec::new();
    for m in list {
        let lower = m.to_ascii_lowercase();
        let bit = standard_method_bit(&lower);
        if bit != 0 {
            mask |= bit;
        } else {
            other.push(lower.into_boxed_str());
        }
    }
    (mask, other.into_boxed_slice())
}

fn method_matches(method: &str, bit: u16, mask: u16, other: &[Box<str>]) -> bool {
    (bit != 0 && (mask & bit) != 0) || other.iter().any(|m| m.as_ref() == method)
}

fn is_same_site(req_host: &str, init_host: &str) -> bool {
    if req_host.is_empty() || init_host.is_empty() {
        return false;
    }
    req_host == init_host
        || host_is_subdomain(req_host, init_host)
        || host_is_subdomain(init_host, req_host)
}

fn host_is_subdomain(host: &str, parent: &str) -> bool {
    host.len() > parent.len()
        && host.ends_with(parent)
        && host.as_bytes()[host.len() - parent.len() - 1] == b'.'
}

pub(super) fn compile_regex(pattern: &str, case_sensitive: bool) -> Result<Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(1 << 20)
        .build()
}

fn action_rank(kind: DnrActionType) -> u8 {
    match kind {
        DnrActionType::Allow | DnrActionType::AllowAllRequests => 4,
        DnrActionType::Block => 3,
        DnrActionType::Redirect | DnrActionType::UpgradeScheme => 2,
        DnrActionType::ModifyHeaders => 1,
    }
}

fn resource_bit(kind: ResourceType) -> u16 {
    match kind {
        ResourceType::MainFrame => 1 << 0,
        ResourceType::SubFrame => 1 << 1,
        ResourceType::Stylesheet => 1 << 2,
        ResourceType::Script => 1 << 3,
        ResourceType::Image => 1 << 4,
        ResourceType::Font => 1 << 5,
        ResourceType::Object => 1 << 6,
        ResourceType::Xhr => 1 << 7,
        ResourceType::Ping => 1 << 8,
        ResourceType::CspReport => 1 << 9,
        ResourceType::Media => 1 << 10,
        ResourceType::WebSocket => 1 << 11,
        ResourceType::Other => 1 << 12,
    }
}

fn resource_name_bit(name: &str) -> u16 {
    match name {
        "main_frame" => 1 << 0,
        "sub_frame" => 1 << 1,
        "stylesheet" => 1 << 2,
        "script" => 1 << 3,
        "image" => 1 << 4,
        "font" => 1 << 5,
        "object" => 1 << 6,
        "xmlhttprequest" => 1 << 7,
        "ping" => 1 << 8,
        "csp_report" => 1 << 9,
        "media" => 1 << 10,
        "websocket" => 1 << 11,
        "other" | "webtransport" | "webbundle" => 1 << 12,
        _ => 0,
    }
}

fn resource_list_mask(list: &[String]) -> u16 {
    list.iter().fold(0u16, |acc, s| acc | resource_name_bit(s))
}

fn is_separator(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '%'))
}

fn segment_matches_at(pattern: &str, text: &str) -> Option<usize> {
    let mut t_iter = text.char_indices().peekable();
    for pc in pattern.chars() {
        if pc == '^' {
            match t_iter.peek() {
                None => continue,
                Some(&(_, tc)) if is_separator(tc) => {
                    t_iter.next();
                }
                _ => return None,
            }
        } else {
            let (_, tc) = t_iter.next()?;
            if pc != tc {
                return None;
            }
        }
    }
    Some(t_iter.peek().map_or(text.len(), |&(idx, _)| idx))
}

fn match_anchored_pattern(
    pat: &str,
    has_wildcard: bool,
    has_sep: bool,
    text: &str,
    end_anchor: bool,
) -> bool {
    if !has_wildcard {
        if !has_sep {
            return if end_anchor {
                text == pat
            } else {
                text.starts_with(pat)
            };
        }
        return match segment_matches_at(pat, text) {
            Some(c) => !end_anchor || c == text.len(),
            None => false,
        };
    }
    let mut parts = pat.split('*').filter(|p| !p.is_empty()).peekable();
    let Some(first) = parts.next() else {
        return true;
    };
    let consumed = if !has_sep || !first.contains('^') {
        if !text.starts_with(first) {
            return false;
        }
        first.len()
    } else {
        match segment_matches_at(first, text) {
            Some(c) => c,
            None => return false,
        }
    };
    if parts.peek().is_none() {
        return !end_anchor || consumed == text.len();
    }
    match_floating_iter(parts, has_sep, &text[consumed..], end_anchor)
}

fn match_floating_pattern(
    pat: &str,
    has_wildcard: bool,
    has_sep: bool,
    text: &str,
    end_anchor: bool,
) -> bool {
    if !has_wildcard && !has_sep {
        return if end_anchor {
            text.ends_with(pat)
        } else {
            text.contains(pat)
        };
    }
    let parts = pat.split('*').filter(|p| !p.is_empty()).peekable();
    match_floating_iter(parts, has_sep, text, end_anchor)
}

fn match_floating_iter<'a>(
    mut parts: std::iter::Peekable<impl Iterator<Item = &'a str>>,
    has_sep: bool,
    mut text: &str,
    end_anchor: bool,
) -> bool {
    while let Some(part) = parts.next() {
        let is_last = parts.peek().is_none();
        if !has_sep || !part.contains('^') {
            if is_last && end_anchor {
                return text.ends_with(part);
            }
            let Some(pos) = text.find(part) else {
                return false;
            };
            text = &text[pos + part.len()..];
            continue;
        }
        let mut found = None;
        for (byte_pos, _) in text.char_indices() {
            if let Some(len) = segment_matches_at(part, &text[byte_pos..])
                && (!is_last || !end_anchor || byte_pos + len == text.len())
            {
                found = Some(byte_pos + len);
                break;
            }
        }
        let Some(next) = found else {
            return false;
        };
        text = &text[next..];
    }
    true
}

fn resolve_redirect(entry: &CompiledRule, ext_id: &ExtensionId, url: &Url) -> Option<String> {
    let Some(CompactActionPayload::Redirect(target)) = entry.action_payload.as_deref() else {
        return None;
    };
    if let Some(ref direct) = target.url {
        return Some(direct.clone());
    }
    if let Some(ref ext_path) = target.extension_path {
        return Some(ext_id.url_for(ext_path));
    }
    if let Some(ref transform) = target.transform {
        return apply_url_transform(url, transform);
    }
    if let (Some(rx), Some(sub)) = (
        entry.extras.as_deref().and_then(|e| e.regex.as_ref()),
        &target.regex_substitution,
    ) {
        return Some(rx.replace(url.as_str(), sub.as_str()).into_owned());
    }
    None
}

fn apply_url_transform(url: &Url, transform: &UrlTransform) -> Option<String> {
    let mut next = url.clone();
    if let Some(ref scheme) = transform.scheme {
        let _ = next.set_scheme(scheme);
    }
    if let Some(ref host) = transform.host {
        let _ = next.set_host(Some(host));
    }
    if let Some(ref port) = transform.port {
        let parsed = if port.is_empty() {
            None
        } else {
            port.parse::<u16>().ok()
        };
        let _ = next.set_port(parsed);
    }
    if let Some(ref user) = transform.username {
        let _ = next.set_username(user);
    }
    if let Some(ref pass) = transform.password {
        let _ = next.set_password(if pass.is_empty() { None } else { Some(pass) });
    }
    if let Some(ref path) = transform.path {
        next.set_path(path);
    }
    if let Some(ref query) = transform.query {
        let q = query.strip_prefix('?').unwrap_or(query);
        next.set_query(if q.is_empty() { None } else { Some(q) });
    } else if let Some(ref qt) = transform.query_transform {
        apply_query_transform(&mut next, qt);
    }
    if let Some(ref frag) = transform.fragment {
        let f = frag.strip_prefix('#').unwrap_or(frag);
        next.set_fragment(if f.is_empty() { None } else { Some(f) });
    }
    let out = next.to_string();
    (out != url.as_str()).then_some(out)
}

fn apply_query_transform(url: &mut Url, qt: &super::QueryTransform) {
    let remove: HashSet<&str> = qt.remove_params.iter().map(String::as_str).collect();
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !remove.contains(k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    for kv in &qt.add_or_replace_params {
        let replace = kv.replace_only.unwrap_or(false);
        let mut found = false;
        for (k, v) in &mut pairs {
            if k == &kv.key {
                v.clone_from(&kv.value);
                found = true;
            }
        }
        if !found && !replace {
            pairs.push((kv.key.clone(), kv.value.clone()));
        }
    }
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
}

fn redirect_heap_bytes(r: &RedirectTarget) -> usize {
    let mut b = r.url.as_ref().map_or(0, String::len)
        + r.extension_path.as_ref().map_or(0, String::len)
        + r.regex_substitution.as_ref().map_or(0, String::len);
    if let Some(t) = &r.transform {
        b += t.scheme.as_ref().map_or(0, String::len)
            + t.host.as_ref().map_or(0, String::len)
            + t.port.as_ref().map_or(0, String::len)
            + t.path.as_ref().map_or(0, String::len)
            + t.query.as_ref().map_or(0, String::len)
            + t.fragment.as_ref().map_or(0, String::len)
            + t.username.as_ref().map_or(0, String::len)
            + t.password.as_ref().map_or(0, String::len);
        if let Some(qt) = &t.query_transform {
            b += qt
                .remove_params
                .iter()
                .map(|s| size_of::<String>() + s.len())
                .sum::<usize>()
                + qt.add_or_replace_params
                    .iter()
                    .map(|kv| size_of::<super::QueryKeyValue>() + kv.key.len() + kv.value.len())
                    .sum::<usize>();
        }
    }
    b
}

fn header_slice_bytes(headers: &[ModifyHeaderInfo]) -> usize {
    headers
        .iter()
        .map(|h| {
            size_of::<ModifyHeaderInfo>() + h.header.len() + h.value.as_ref().map_or(0, String::len)
        })
        .sum()
}

/// Estimates resident heap bytes of an uncompiled [`DnrRule`] AST (used for in-memory static sets).
pub(super) fn estimate_raw_rule_bytes(rule: &DnrRule) -> usize {
    let c = &rule.condition;
    let str_vec = |v: &[String]| -> usize { v.iter().map(|s| size_of::<String>() + s.len()).sum() };
    size_of::<DnrRule>()
        + c.url_filter.as_ref().map_or(0, String::len)
        + c.regex_filter.as_ref().map_or(0, String::len)
        + str_vec(&c.initiator_domains)
        + str_vec(&c.excluded_initiator_domains)
        + str_vec(&c.request_domains)
        + str_vec(&c.excluded_request_domains)
        + str_vec(&c.resource_types)
        + str_vec(&c.excluded_resource_types)
        + str_vec(&c.request_methods)
        + str_vec(&c.excluded_request_methods)
        + (c.tab_ids.len() + c.excluded_tab_ids.len()) * size_of::<i64>()
        + rule.action.redirect.as_ref().map_or(0, redirect_heap_bytes)
        + header_slice_bytes(&rule.action.request_headers)
        + header_slice_bytes(&rule.action.response_headers)
}

/// Validates a DNR condition's structural constraints.
pub(super) fn validate_condition(cond: &DnrCondition) -> Result<(), String> {
    if cond.url_filter.is_some() && cond.regex_filter.is_some() {
        return Err("DNR rule cannot specify both urlFilter and regexFilter.".to_owned());
    }
    Ok(())
}

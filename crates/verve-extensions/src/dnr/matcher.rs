//! Indexed, low-allocation Chromium MV3 DNR rule compiler and evaluator.

use std::collections::{HashMap, HashSet};

use regex::Regex;
use url::Url;
use verve::browser_net::ResourceType;

use super::{
    DnrActionType, DnrCondition, DnrDecision, DnrRule, DomainType, ModifyHeaderInfo,
    RedirectTarget, UrlTransform,
};
use crate::id::ExtensionId;

pub(super) const ALL_RESOURCE_MASK: u32 = u32::MAX;

#[derive(Clone, Debug)]
struct UrlPart {
    text: String,
    has_sep: bool,
}

#[derive(Clone, Debug)]
pub(super) struct CompiledUrlFilter {
    case_sensitive: bool,
    domain_anchor: bool,
    start_anchor: bool,
    end_anchor: bool,
    parts: Vec<UrlPart>,
    /// Present only when `domain_anchor` guarantees the request host ends with this exact
    /// dot-delimited domain suffix (i.e. followed by `/`, `^`, `:`, `?`, `#`, or end-of-URL).
    anchored_domain: Option<String>,
}

impl CompiledUrlFilter {
    pub(super) fn compile(raw: &str, case_sensitive: bool) -> Self {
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
        let parts: Vec<UrlPart> = rest
            .split('*')
            .filter(|p| !p.is_empty())
            .map(|p| UrlPart {
                has_sep: p.contains('^'),
                text: p.to_owned(),
            })
            .collect();
        let anchored_domain = if domain_anchor && !rest.starts_with('*') {
            extract_exact_anchored_domain(&parts, end_anchor)
        } else {
            None
        };
        Self {
            case_sensitive,
            domain_anchor,
            start_anchor,
            end_anchor,
            parts,
            anchored_domain,
        }
    }

    fn matches(&self, raw_url: &str, lower_url: &str) -> bool {
        let u = if self.case_sensitive {
            raw_url
        } else {
            lower_url
        };
        if self.parts.is_empty() {
            return true;
        }
        if self.start_anchor {
            return match_anchored_parts(&self.parts, u, self.end_anchor);
        }
        if self.domain_anchor {
            let Some((_, after_scheme)) = u.split_once("://") else {
                return false;
            };
            let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
            let mut offset = 0usize;
            while offset <= authority_end {
                if match_anchored_parts(&self.parts, &after_scheme[offset..], self.end_anchor) {
                    return true;
                }
                match after_scheme[offset..authority_end].find('.') {
                    Some(dot) => offset += dot + 1,
                    None => break,
                }
            }
            return false;
        }
        match_floating_parts(&self.parts, u, self.end_anchor)
    }
}

fn extract_exact_anchored_domain(parts: &[UrlPart], end_anchor: bool) -> Option<String> {
    let first = &parts.first()?.text;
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
    let prefix = match delim_idx {
        Some(idx) => &first[..idx],
        None if parts.len() == 1 && end_anchor => first.as_str(),
        None => return None,
    };
    if prefix.is_empty() || prefix.starts_with('.') || prefix.ends_with('.') {
        return None;
    }
    Some(prefix.to_ascii_lowercase())
}

#[derive(Clone, Debug)]
pub(super) struct CompiledRule {
    pub(super) extension_id: ExtensionId,
    pub(super) ruleset_id: String,
    pub(super) rule: DnrRule,
    pub(super) regex: Option<Regex>,
    pub(super) url_filter: Option<CompiledUrlFilter>,
    pub(super) resource_types_mask: u32,
    pub(super) excluded_resource_types_mask: u32,
    pub(super) request_domains: HashSet<String>,
    pub(super) excluded_request_domains: HashSet<String>,
    pub(super) initiator_domains: HashSet<String>,
    pub(super) excluded_initiator_domains: HashSet<String>,
    pub(super) request_methods: Vec<String>,
    pub(super) excluded_request_methods: Vec<String>,
}

impl CompiledRule {
    pub(super) fn compile(extension_id: ExtensionId, ruleset_id: String, rule: DnrRule) -> Self {
        let c = &rule.condition;
        let regex = c.regex_filter.as_deref().and_then(|pat| {
            let cs = c.is_url_filter_case_sensitive.unwrap_or(true);
            compile_regex(pat, cs).ok()
        });
        let url_filter = c.url_filter.as_deref().map(|pat| {
            let cs = c.is_url_filter_case_sensitive.unwrap_or(false);
            CompiledUrlFilter::compile(pat, cs)
        });
        let resource_types_mask = if c.resource_types.is_empty() {
            ALL_RESOURCE_MASK
        } else {
            resource_list_mask(&c.resource_types)
        };
        let excluded_resource_types_mask = resource_list_mask(&c.excluded_resource_types);
        let request_domains = lower_set(&c.request_domains);
        let excluded_request_domains = lower_set(&c.excluded_request_domains);
        let initiator_domains = lower_set(&c.initiator_domains);
        let excluded_initiator_domains = lower_set(&c.excluded_initiator_domains);
        let request_methods = c
            .request_methods
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .collect();
        let excluded_request_methods = c
            .excluded_request_methods
            .iter()
            .map(|m| m.to_ascii_lowercase())
            .collect();
        Self {
            extension_id,
            ruleset_id,
            rule,
            regex,
            url_filter,
            resource_types_mask,
            excluded_resource_types_mask,
            request_domains,
            excluded_request_domains,
            initiator_domains,
            excluded_initiator_domains,
            request_methods,
            excluded_request_methods,
        }
    }
}

#[derive(Default)]
pub(super) struct DnrIndex {
    pub(super) rules: Vec<CompiledRule>,
    by_request_domain: HashMap<String, Vec<usize>>,
    by_initiator_domain: HashMap<String, Vec<usize>>,
    global_rules: Vec<usize>,
}

pub(super) struct EvalOutcome {
    pub(super) decision: DnrDecision,
    pub(super) matched: Option<(ExtensionId, u32, String)>,
}

impl DnrIndex {
    pub(super) fn build(mut rules: Vec<CompiledRule>) -> Self {
        rules.sort_by(|a, b| {
            b.rule
                .priority
                .cmp(&a.rule.priority)
                .then_with(|| action_rank(b.rule.action.kind).cmp(&action_rank(a.rule.action.kind)))
                .then_with(|| a.rule.id.cmp(&b.rule.id))
        });
        let mut by_request_domain: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_initiator_domain: HashMap<String, Vec<usize>> = HashMap::new();
        let mut global_rules = Vec::new();
        for (idx, compiled) in rules.iter().enumerate() {
            if !compiled.request_domains.is_empty() {
                for dom in &compiled.request_domains {
                    by_request_domain.entry(dom.clone()).or_default().push(idx);
                }
            } else if let Some(ref anchor) = compiled
                .url_filter
                .as_ref()
                .and_then(|uf| uf.anchored_domain.clone())
            {
                by_request_domain
                    .entry(anchor.clone())
                    .or_default()
                    .push(idx);
            } else if !compiled.initiator_domains.is_empty() {
                for dom in &compiled.initiator_domains {
                    by_initiator_domain
                        .entry(dom.clone())
                        .or_default()
                        .push(idx);
                }
            } else {
                global_rules.push(idx);
            }
        }
        Self {
            rules,
            by_request_domain,
            by_initiator_domain,
            global_rules,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rules.is_empty()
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
        let rbit = resource_bit(resource_type);

        let candidates = self.collect_candidates(&req_host_lower, &init_host_lower);
        let ctx = MatchCtx {
            url,
            raw_url,
            lower_url: &lower_url,
            req_host: &req_host_lower,
            init_host: &init_host_lower,
            method: &method_lower,
            resource_bit: rbit,
            tab_id,
        };
        let mut req_headers = Vec::new();
        let mut resp_headers = Vec::new();
        let mut winner: Option<(&CompiledRule, DnrDecision)> = None;
        for idx in candidates {
            let entry = &self.rules[idx];
            if !rule_matches(entry, &ctx) {
                continue;
            }
            if let Some(decision) = apply_action(entry, url, &mut req_headers, &mut resp_headers) {
                winner = Some((entry, decision));
                break;
            }
        }
        if let Some((entry, decision)) = winner {
            return Some(EvalOutcome {
                decision,
                matched: Some((
                    entry.extension_id.clone(),
                    entry.rule.id,
                    entry.ruleset_id.clone(),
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

    fn collect_candidates(&self, req_host_lower: &str, init_host_lower: &str) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.global_rules.len() + 32);
        out.extend_from_slice(&self.global_rules);
        collect_domain_buckets(&self.by_request_domain, req_host_lower, &mut out);
        collect_domain_buckets(&self.by_initiator_domain, init_host_lower, &mut out);
        out.sort_unstable();
        out.dedup();
        out
    }
}

fn collect_domain_buckets(
    map: &HashMap<String, Vec<usize>>,
    host_lower: &str,
    out: &mut Vec<usize>,
) {
    if host_lower.is_empty() || map.is_empty() {
        return;
    }
    let mut slice = host_lower;
    loop {
        if let Some(bucket) = map.get(slice) {
            out.extend_from_slice(bucket);
        }
        match slice.find('.') {
            Some(dot) => slice = &slice[dot + 1..],
            None => break,
        }
    }
}

struct MatchCtx<'a> {
    url: &'a Url,
    raw_url: &'a str,
    lower_url: &'a str,
    req_host: &'a str,
    init_host: &'a str,
    method: &'a str,
    resource_bit: u32,
    tab_id: i64,
}

fn apply_action(
    entry: &CompiledRule,
    url: &Url,
    req_headers: &mut Vec<ModifyHeaderInfo>,
    resp_headers: &mut Vec<ModifyHeaderInfo>,
) -> Option<DnrDecision> {
    match entry.rule.action.kind {
        DnrActionType::Allow | DnrActionType::AllowAllRequests => Some(DnrDecision::Allow),
        DnrActionType::Block => Some(DnrDecision::Block {
            extension_id: entry.extension_id.clone(),
            rule_id: entry.rule.id,
        }),
        DnrActionType::Redirect => {
            resolve_redirect(entry, url).map(|target| DnrDecision::Redirect {
                extension_id: entry.extension_id.clone(),
                rule_id: entry.rule.id,
                target,
            })
        }
        DnrActionType::UpgradeScheme => {
            if url.scheme() == "http" {
                let mut upgraded = url.clone();
                let _ = upgraded.set_scheme("https");
                Some(DnrDecision::Redirect {
                    extension_id: entry.extension_id.clone(),
                    rule_id: entry.rule.id,
                    target: upgraded.to_string(),
                })
            } else {
                None
            }
        }
        DnrActionType::ModifyHeaders => {
            req_headers.extend(entry.rule.action.request_headers.iter().cloned());
            resp_headers.extend(entry.rule.action.response_headers.iter().cloned());
            None
        }
    }
}

fn rule_matches(entry: &CompiledRule, ctx: &MatchCtx<'_>) -> bool {
    if (entry.resource_types_mask & ctx.resource_bit) == 0
        || (entry.excluded_resource_types_mask & ctx.resource_bit) != 0
    {
        return false;
    }
    let c = &entry.rule.condition;
    // Rules conditioned on `responseHeaders` require response-phase evaluation; skip at request time.
    if !c.response_headers.is_empty() || !c.excluded_response_headers.is_empty() {
        return false;
    }
    if !c.tab_ids.is_empty() && !c.tab_ids.contains(&ctx.tab_id) {
        return false;
    }
    if !c.excluded_tab_ids.is_empty() && c.excluded_tab_ids.contains(&ctx.tab_id) {
        return false;
    }
    if !entry.request_methods.is_empty() && !entry.request_methods.iter().any(|m| m == ctx.method) {
        return false;
    }
    if !entry.excluded_request_methods.is_empty()
        && entry
            .excluded_request_methods
            .iter()
            .any(|m| m == ctx.method)
    {
        return false;
    }
    if !entry.request_domains.is_empty() && !host_matches_set(ctx.req_host, &entry.request_domains)
    {
        return false;
    }
    if !entry.excluded_request_domains.is_empty()
        && host_matches_set(ctx.req_host, &entry.excluded_request_domains)
    {
        return false;
    }
    if !entry.initiator_domains.is_empty()
        && !host_matches_set(ctx.init_host, &entry.initiator_domains)
    {
        return false;
    }
    if !ctx.init_host.is_empty()
        && !entry.excluded_initiator_domains.is_empty()
        && host_matches_set(ctx.init_host, &entry.excluded_initiator_domains)
    {
        return false;
    }
    if let Some(dtype) = c.domain_type {
        let same = is_same_site(ctx.req_host, ctx.init_host);
        match dtype {
            DomainType::FirstParty if !same => return false,
            DomainType::ThirdParty if same => return false,
            _ => {}
        }
    }
    if let Some(ref rx) = entry.regex {
        return rx.is_match(ctx.raw_url);
    }
    if let Some(ref filter) = entry.url_filter {
        return filter.matches(ctx.raw_url, ctx.lower_url);
    }
    let _ = ctx.url;
    true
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

fn host_matches_set(host_lower: &str, set: &HashSet<String>) -> bool {
    if host_lower.is_empty() {
        return false;
    }
    let mut slice = host_lower;
    loop {
        if set.contains(slice) {
            return true;
        }
        match slice.find('.') {
            Some(dot) => slice = &slice[dot + 1..],
            None => return false,
        }
    }
}

fn lower_set(list: &[String]) -> HashSet<String> {
    list.iter()
        .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
        .collect()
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

fn resource_bit(kind: ResourceType) -> u32 {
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

fn resource_name_bit(name: &str) -> u32 {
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

fn resource_list_mask(list: &[String]) -> u32 {
    list.iter().fold(0u32, |acc, s| acc | resource_name_bit(s))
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

fn match_anchored_parts(parts: &[UrlPart], text: &str, end_anchor: bool) -> bool {
    let first = &parts[0];
    let consumed = if !first.has_sep {
        if !text.starts_with(&first.text) {
            return false;
        }
        first.text.len()
    } else {
        match segment_matches_at(&first.text, text) {
            Some(c) => c,
            None => return false,
        }
    };
    if parts.len() == 1 {
        return !end_anchor || consumed == text.len();
    }
    match_floating_parts(&parts[1..], &text[consumed..], end_anchor)
}

fn match_floating_parts(parts: &[UrlPart], mut text: &str, end_anchor: bool) -> bool {
    for (idx, part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        if !part.has_sep {
            if is_last && end_anchor {
                return text.ends_with(&part.text);
            }
            let Some(pos) = text.find(&part.text) else {
                return false;
            };
            text = &text[pos + part.text.len()..];
            continue;
        }
        let mut found = None;
        for (byte_pos, _) in text.char_indices() {
            if let Some(len) = segment_matches_at(&part.text, &text[byte_pos..])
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

fn resolve_redirect(entry: &CompiledRule, url: &Url) -> Option<String> {
    let target: &RedirectTarget = entry.rule.action.redirect.as_ref()?;
    if let Some(ref direct) = target.url {
        return Some(direct.clone());
    }
    if let Some(ref ext_path) = target.extension_path {
        return Some(entry.extension_id.url_for(ext_path));
    }
    if let Some(ref transform) = target.transform {
        return apply_url_transform(url, transform);
    }
    if let (Some(rx), Some(sub)) = (&entry.regex, &target.regex_substitution) {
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

/// Validates a DNR condition's structural constraints.
pub(super) fn validate_condition(cond: &DnrCondition) -> Result<(), String> {
    if cond.url_filter.is_some() && cond.regex_filter.is_some() {
        return Err("DNR rule cannot specify both urlFilter and regexFilter.".to_owned());
    }
    Ok(())
}

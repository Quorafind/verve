//! `chrome.declarativeNetRequest` (DNR) rule evaluation engine and Verve `RequestFilter` bridge.
//!
//! Supports static rulesets loaded from `manifest.json`, persistent dynamic rules, session-scoped
//! rules, priority resolution (`allow` > `block` > `redirect` > `upgradeScheme` > `modifyHeaders`
//! at equal priority), and URL filter + regex + domain + resource-type matching.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};

use crate::id::ExtensionId;

/// Maximum dynamic rules per extension (matches Chromium MV3 limit).
pub const MAX_DYNAMIC_RULES: usize = 30_000;
/// Maximum session rules per extension (matches Chromium MV3 limit).
pub const MAX_SESSION_RULES: usize = 5_000;

/// DNR rule action type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DnrActionType {
    Block,
    Redirect,
    Allow,
    UpgradeScheme,
    ModifyHeaders,
    AllowAllRequests,
}

/// Header modification operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderOperation {
    Append,
    Set,
    Remove,
}

/// One request/response header modification inside a `modifyHeaders` DNR rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyHeaderInfo {
    pub header: String,
    pub operation: HeaderOperation,
    #[serde(default)]
    pub value: Option<String>,
}

/// Redirect target description.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedirectTarget {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub extension_path: Option<String>,
    #[serde(default)]
    pub regex_substitution: Option<String>,
}

/// Action executed when a DNR rule matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnrAction {
    #[serde(rename = "type")]
    pub kind: DnrActionType,
    #[serde(default)]
    pub redirect: Option<RedirectTarget>,
    #[serde(default)]
    pub request_headers: Vec<ModifyHeaderInfo>,
    #[serde(default)]
    pub response_headers: Vec<ModifyHeaderInfo>,
}

/// Domain scope constraint (`firstParty` / `thirdParty`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DomainType {
    FirstParty,
    ThirdParty,
}

/// Condition evaluated against each outgoing request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnrCondition {
    #[serde(default)]
    pub url_filter: Option<String>,
    #[serde(default)]
    pub regex_filter: Option<String>,
    #[serde(default)]
    pub is_url_filter_case_sensitive: Option<bool>,
    #[serde(default)]
    pub initiator_domains: Vec<String>,
    #[serde(default)]
    pub excluded_initiator_domains: Vec<String>,
    #[serde(default)]
    pub request_domains: Vec<String>,
    #[serde(default)]
    pub excluded_request_domains: Vec<String>,
    #[serde(default)]
    pub resource_types: Vec<String>,
    #[serde(default)]
    pub excluded_resource_types: Vec<String>,
    #[serde(default)]
    pub domain_type: Option<DomainType>,
}

/// A single Chrome `declarativeNetRequest.Rule`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnrRule {
    pub id: u32,
    #[serde(default = "default_priority")]
    pub priority: u32,
    pub action: DnrAction,
    pub condition: DnrCondition,
}

fn default_priority() -> u32 {
    1
}

/// Outcome of evaluating DNR rules against a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DnrDecision {
    Allow,
    Block {
        extension_id: ExtensionId,
        rule_id: u32,
    },
    Redirect {
        extension_id: ExtensionId,
        rule_id: u32,
        target: String,
    },
    ModifyHeaders {
        request_headers: Vec<ModifyHeaderInfo>,
        response_headers: Vec<ModifyHeaderInfo>,
    },
}

/// Record returned by `chrome.declarativeNetRequest.getMatchedRules`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchedRuleInfo {
    pub rule_id: u32,
    pub ruleset_id: String,
    pub tab_id: i64,
    pub time_stamp: u64,
}

#[derive(Clone, Debug)]
struct CompiledRule {
    extension_id: ExtensionId,
    ruleset_id: String,
    rule: DnrRule,
    regex: Option<Regex>,
}

struct ExtensionRulesets {
    enabled: bool,
    static_sets: BTreeMap<String, (bool, Vec<DnrRule>)>,
    dynamic_rules: BTreeMap<u32, DnrRule>,
    session_rules: BTreeMap<u32, DnrRule>,
    matched: Vec<MatchedRuleInfo>,
}

impl Default for ExtensionRulesets {
    fn default() -> Self {
        Self {
            enabled: true,
            static_sets: BTreeMap::new(),
            dynamic_rules: BTreeMap::new(),
            session_rules: BTreeMap::new(),
            matched: Vec::new(),
        }
    }
}

/// Remote IPC client allowing an out-of-process extension worker to mutate/query the host's
/// authoritative [`DnrEngine`].
pub trait RemoteDnrClient: Send + Sync {
    fn update_dynamic_rules(
        &self,
        extension_id: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String>;
    fn update_session_rules(
        &self,
        extension_id: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String>;
    fn dynamic_rules(&self, extension_id: &ExtensionId) -> Vec<DnrRule>;
    fn session_rules(&self, extension_id: &ExtensionId) -> Vec<DnrRule>;
    fn update_enabled_rulesets(
        &self,
        extension_id: &ExtensionId,
        enable_ids: &[String],
        disable_ids: &[String],
    ) -> Result<(), String>;
    fn enabled_rulesets(&self, extension_id: &ExtensionId) -> Vec<String>;
    fn matched_rules(&self, extension_id: &ExtensionId) -> Vec<MatchedRuleInfo>;
}

/// Shared, thread-safe `declarativeNetRequest` engine across all extensions in a profile.
#[derive(Clone, Default)]
pub struct DnrEngine {
    inner: Arc<RwLock<DnrState>>,
    remote: Option<Arc<dyn RemoteDnrClient>>,
}

#[derive(Default)]
struct DnrState {
    by_ext: BTreeMap<ExtensionId, ExtensionRulesets>,
    compiled: Vec<CompiledRule>,
}

impl DnrEngine {
    /// Creates an empty DNR engine.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an IPC-backed proxy DNR engine delegating mutations/queries to the host process.
    pub fn remote(client: Arc<dyn RemoteDnrClient>) -> Self {
        Self {
            inner: Arc::default(),
            remote: Some(client),
        }
    }

    /// Registers an extension's static rulesets loaded from its manifest.
    pub fn register_extension(
        &self,
        extension_id: ExtensionId,
        enabled: bool,
        static_sets: Vec<(String, bool, Vec<DnrRule>)>,
    ) -> Result<(), String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.by_ext.entry(extension_id).or_default();
        entry.enabled = enabled;
        entry.static_sets.clear();
        for (id, set_enabled, rules) in static_sets {
            for r in &rules {
                validate_rule(r)?;
            }
            entry.static_sets.insert(id, (set_enabled, rules));
        }
        rebuild_compiled(&mut guard);
        Ok(())
    }

    /// Enables or disables all DNR rules belonging to `extension_id`.
    pub fn set_extension_enabled(&self, extension_id: &ExtensionId, enabled: bool) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.by_ext.get_mut(extension_id) {
            entry.enabled = enabled;
            rebuild_compiled(&mut guard);
        }
    }

    /// Removes all DNR rules for an uninstalled extension.
    pub fn unregister_extension(&self, extension_id: &ExtensionId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.by_ext.remove(extension_id).is_some() {
            rebuild_compiled(&mut guard);
        }
    }

    /// Applies `updateDynamicRules` (`removeRuleIds`, `addRules`).
    pub fn update_dynamic_rules(
        &self,
        extension_id: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        if let Some(remote) = &self.remote {
            return remote.update_dynamic_rules(extension_id, remove_ids, add_rules);
        }
        self.update_rule_bucket(extension_id, remove_ids, add_rules, false)
    }

    /// Applies `updateSessionRules` (`removeRuleIds`, `addRules`).
    pub fn update_session_rules(
        &self,
        extension_id: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        if let Some(remote) = &self.remote {
            return remote.update_session_rules(extension_id, remove_ids, add_rules);
        }
        self.update_rule_bucket(extension_id, remove_ids, add_rules, true)
    }

    fn update_rule_bucket(
        &self,
        extension_id: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
        session: bool,
    ) -> Result<(), String> {
        for r in &add_rules {
            validate_rule(r)?;
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.by_ext.entry(extension_id.clone()).or_default();
        let bucket = if session {
            &mut entry.session_rules
        } else {
            &mut entry.dynamic_rules
        };
        let limit = if session {
            MAX_SESSION_RULES
        } else {
            MAX_DYNAMIC_RULES
        };
        let mut next = bucket.clone();
        for id in remove_ids {
            next.remove(id);
        }
        for rule in add_rules {
            next.insert(rule.id, rule);
        }
        if next.len() > limit {
            return Err(format!("Rule limit of {limit} exceeded."));
        }
        *bucket = next;
        rebuild_compiled(&mut guard);
        Ok(())
    }

    /// Returns dynamic rules for `extension_id`.
    pub fn dynamic_rules(&self, extension_id: &ExtensionId) -> Vec<DnrRule> {
        if let Some(remote) = &self.remote {
            return remote.dynamic_rules(extension_id);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_ext
            .get(extension_id)
            .map(|e| e.dynamic_rules.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns session rules for `extension_id`.
    pub fn session_rules(&self, extension_id: &ExtensionId) -> Vec<DnrRule> {
        if let Some(remote) = &self.remote {
            return remote.session_rules(extension_id);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_ext
            .get(extension_id)
            .map(|e| e.session_rules.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Enables/disables static rulesets by ID (`updateEnabledRulesets`).
    pub fn update_enabled_rulesets(
        &self,
        extension_id: &ExtensionId,
        enable_ids: &[String],
        disable_ids: &[String],
    ) -> Result<(), String> {
        if let Some(remote) = &self.remote {
            return remote.update_enabled_rulesets(extension_id, enable_ids, disable_ids);
        }
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.by_ext.entry(extension_id.clone()).or_default();
        for id in disable_ids {
            let Some((flag, _)) = entry.static_sets.get_mut(id) else {
                return Err(format!("Unknown static ruleset '{id}'."));
            };
            *flag = false;
        }
        for id in enable_ids {
            let Some((flag, _)) = entry.static_sets.get_mut(id) else {
                return Err(format!("Unknown static ruleset '{id}'."));
            };
            *flag = true;
        }
        rebuild_compiled(&mut guard);
        Ok(())
    }

    /// Returns enabled static ruleset IDs (`getEnabledRulesets`).
    pub fn enabled_rulesets(&self, extension_id: &ExtensionId) -> Vec<String> {
        if let Some(remote) = &self.remote {
            return remote.enabled_rulesets(extension_id);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_ext
            .get(extension_id)
            .map(|e| {
                e.static_sets
                    .iter()
                    .filter(|(_, (on, _))| *on)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns recorded matched rules for `extension_id`.
    pub fn matched_rules(&self, extension_id: &ExtensionId) -> Vec<MatchedRuleInfo> {
        if let Some(remote) = &self.remote {
            return remote.matched_rules(extension_id);
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_ext
            .get(extension_id)
            .map(|e| e.matched.clone())
            .unwrap_or_default()
    }

    /// Checks whether a regex is valid and within safe compilation bounds (`isRegexSupported`).
    pub fn is_regex_supported(pattern: &str, case_sensitive: bool) -> Result<(), String> {
        if pattern.len() > 2048 {
            return Err("Regex exceeds 2048 byte limit.".to_owned());
        }
        compile_regex(pattern, case_sensitive)
            .map(|_| ())
            .map_err(|e| format!("Invalid regex: {e}"))
    }

    /// Evaluates all enabled rules against a request and returns the highest-priority decision.
    pub fn evaluate(
        &self,
        url: &Url,
        initiator: Option<&Url>,
        resource_type: ResourceType,
        tab_id: i64,
    ) -> Option<DnrDecision> {
        let compiled = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if guard.compiled.is_empty() {
                return None;
            }
            guard.compiled.clone()
        };
        let mut req_headers = Vec::new();
        let mut resp_headers = Vec::new();
        let mut winner: Option<(&CompiledRule, DnrDecision)> = None;
        for entry in &compiled {
            if !rule_matches(entry, url, initiator, resource_type) {
                continue;
            }
            match entry.rule.action.kind {
                DnrActionType::Allow | DnrActionType::AllowAllRequests => {
                    winner = Some((entry, DnrDecision::Allow));
                    break;
                }
                DnrActionType::Block => {
                    winner = Some((
                        entry,
                        DnrDecision::Block {
                            extension_id: entry.extension_id.clone(),
                            rule_id: entry.rule.id,
                        },
                    ));
                    break;
                }
                DnrActionType::Redirect => {
                    if let Some(target) = resolve_redirect(entry, url) {
                        winner = Some((
                            entry,
                            DnrDecision::Redirect {
                                extension_id: entry.extension_id.clone(),
                                rule_id: entry.rule.id,
                                target,
                            },
                        ));
                        break;
                    }
                }
                DnrActionType::UpgradeScheme => {
                    if url.scheme() == "http" {
                        let mut upgraded = url.clone();
                        let _ = upgraded.set_scheme("https");
                        winner = Some((
                            entry,
                            DnrDecision::Redirect {
                                extension_id: entry.extension_id.clone(),
                                rule_id: entry.rule.id,
                                target: upgraded.to_string(),
                            },
                        ));
                        break;
                    }
                }
                DnrActionType::ModifyHeaders => {
                    req_headers.extend(entry.rule.action.request_headers.iter().cloned());
                    resp_headers.extend(entry.rule.action.response_headers.iter().cloned());
                }
            }
        }
        if let Some((entry, decision)) = winner {
            self.record_match(
                &entry.extension_id,
                entry.rule.id,
                &entry.ruleset_id,
                tab_id,
            );
            return Some(decision);
        }
        if !req_headers.is_empty() || !resp_headers.is_empty() {
            return Some(DnrDecision::ModifyHeaders {
                request_headers: req_headers,
                response_headers: resp_headers,
            });
        }
        None
    }

    fn record_match(&self, ext_id: &ExtensionId, rule_id: u32, ruleset_id: &str, tab_id: i64) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.by_ext.get_mut(ext_id) {
            if entry.matched.len() >= 1024 {
                entry.matched.remove(0);
            }
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            entry.matched.push(MatchedRuleInfo {
                rule_id,
                ruleset_id: ruleset_id.to_owned(),
                tab_id,
                time_stamp: ts,
            });
        }
    }

    /// Creates a Verve [`RequestFilter`] backed by this DNR engine.
    pub fn as_request_filter(&self) -> Arc<dyn RequestFilter> {
        Arc::new(DnrRequestFilter {
            engine: self.clone(),
            initiator: None,
        })
    }
}

struct DnrRequestFilter {
    engine: DnrEngine,
    initiator: Option<Url>,
}

impl RequestFilter for DnrRequestFilter {
    fn for_document(&self, url: &Url) -> Arc<dyn RequestFilter> {
        Arc::new(Self {
            engine: self.engine.clone(),
            initiator: Some(url.clone()),
        })
    }

    fn blocks(&self, url: &Url, kind: ResourceType) -> bool {
        matches!(
            self.engine.evaluate(url, self.initiator.as_ref(), kind, -1),
            Some(DnrDecision::Block { .. })
        )
    }
}

fn validate_rule(rule: &DnrRule) -> Result<(), String> {
    if rule.id == 0 {
        return Err("DNR rule id must be >= 1.".to_owned());
    }
    if rule.priority == 0 {
        return Err("DNR rule priority must be >= 1.".to_owned());
    }
    if rule.condition.url_filter.is_some() && rule.condition.regex_filter.is_some() {
        return Err("DNR rule cannot specify both urlFilter and regexFilter.".to_owned());
    }
    if let Some(ref rx) = rule.condition.regex_filter {
        let cs = rule.condition.is_url_filter_case_sensitive.unwrap_or(true);
        DnrEngine::is_regex_supported(rx, cs)?;
    }
    Ok(())
}

fn compile_regex(pattern: &str, case_sensitive: bool) -> Result<Regex, regex::Error> {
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

fn rebuild_compiled(state: &mut DnrState) {
    let mut compiled = Vec::new();
    for (ext_id, sets) in &state.by_ext {
        if !sets.enabled {
            continue;
        }
        let mut push_rules = |ruleset_id: &str, rules: &[DnrRule]| {
            for rule in rules {
                let regex = rule.condition.regex_filter.as_deref().and_then(|pat| {
                    let cs = rule.condition.is_url_filter_case_sensitive.unwrap_or(true);
                    compile_regex(pat, cs).ok()
                });
                compiled.push(CompiledRule {
                    extension_id: ext_id.clone(),
                    ruleset_id: ruleset_id.to_owned(),
                    rule: rule.clone(),
                    regex,
                });
            }
        };
        for (set_id, (on, rules)) in &sets.static_sets {
            if *on {
                push_rules(set_id, rules);
            }
        }
        let dyn_vec: Vec<DnrRule> = sets.dynamic_rules.values().cloned().collect();
        push_rules("_dynamic", &dyn_vec);
        let sess_vec: Vec<DnrRule> = sets.session_rules.values().cloned().collect();
        push_rules("_session", &sess_vec);
    }
    compiled.sort_by(|a, b| {
        b.rule
            .priority
            .cmp(&a.rule.priority)
            .then_with(|| action_rank(b.rule.action.kind).cmp(&action_rank(a.rule.action.kind)))
            .then_with(|| a.rule.id.cmp(&b.rule.id))
    });
    state.compiled = compiled;
}

fn dnr_resource_name(kind: ResourceType) -> &'static str {
    match kind {
        ResourceType::MainFrame => "main_frame",
        ResourceType::SubFrame => "sub_frame",
        ResourceType::Stylesheet => "stylesheet",
        ResourceType::Script => "script",
        ResourceType::Image => "image",
        ResourceType::Font => "font",
        ResourceType::Object => "object",
        ResourceType::Xhr => "xmlhttprequest",
        ResourceType::Ping => "ping",
        ResourceType::CspReport => "csp_report",
        ResourceType::Media => "media",
        ResourceType::WebSocket => "websocket",
        ResourceType::Other => "other",
    }
}

fn host_matches_any(host: &str, domains: &[String]) -> bool {
    let lower = host.to_ascii_lowercase();
    domains.iter().any(|d| {
        let d = d.to_ascii_lowercase();
        lower == d
            || (lower.len() > d.len()
                && lower.ends_with(&d)
                && lower.as_bytes()[lower.len() - d.len() - 1] == b'.')
    })
}

fn rule_matches(
    entry: &CompiledRule,
    url: &Url,
    initiator: Option<&Url>,
    resource_type: ResourceType,
) -> bool {
    let c = &entry.rule.condition;
    let rname = dnr_resource_name(resource_type);
    if !c.resource_types.is_empty() && !c.resource_types.iter().any(|t| t == rname) {
        return false;
    }
    if c.excluded_resource_types.iter().any(|t| t == rname) {
        return false;
    }
    let req_host = url.host_str().unwrap_or("");
    if !c.request_domains.is_empty() && !host_matches_any(req_host, &c.request_domains) {
        return false;
    }
    if host_matches_any(req_host, &c.excluded_request_domains) {
        return false;
    }
    let init_host = initiator.and_then(Url::host_str).unwrap_or("");
    if !c.initiator_domains.is_empty() && !host_matches_any(init_host, &c.initiator_domains) {
        return false;
    }
    if !init_host.is_empty() && host_matches_any(init_host, &c.excluded_initiator_domains) {
        return false;
    }
    if let Some(dtype) = c.domain_type {
        let same = !init_host.is_empty()
            && (req_host.eq_ignore_ascii_case(init_host)
                || host_matches_any(req_host, &[init_host.to_owned()])
                || host_matches_any(init_host, &[req_host.to_owned()]));
        match dtype {
            DomainType::FirstParty if !same => return false,
            DomainType::ThirdParty if same => return false,
            _ => {}
        }
    }
    if let Some(ref rx) = entry.regex {
        return rx.is_match(url.as_str());
    }
    if let Some(ref filter) = c.url_filter {
        let cs = c.is_url_filter_case_sensitive.unwrap_or(false);
        return url_filter_matches(filter, url.as_str(), cs);
    }
    true
}

/// Evaluates Chromium DNR `urlFilter` syntax (`||` domain anchor, `|` start/end anchor, `^`
/// separator, `*` wildcard).
fn url_filter_matches(filter: &str, url: &str, case_sensitive: bool) -> bool {
    let (f_owned, u_owned);
    let (f, u) = if case_sensitive {
        (filter, url)
    } else {
        f_owned = filter.to_ascii_lowercase();
        u_owned = url.to_ascii_lowercase();
        (f_owned.as_str(), u_owned.as_str())
    };
    let (domain_anchor, f) = match f.strip_prefix("||") {
        Some(rest) => (true, rest),
        None => (false, f),
    };
    let (start_anchor, f) = if !domain_anchor {
        match f.strip_prefix('|') {
            Some(rest) => (true, rest),
            None => (false, f),
        }
    } else {
        (false, f)
    };
    let (end_anchor, f) = match f.strip_suffix('|') {
        Some(rest) => (true, rest),
        None => (false, f),
    };
    let parts: Vec<&str> = f.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    if start_anchor {
        return match_anchored_parts(&parts, u, end_anchor);
    }
    if domain_anchor {
        let Some((_, after_scheme)) = u.split_once("://") else {
            return false;
        };
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let mut offset = 0usize;
        while offset <= authority_end {
            if match_anchored_parts(&parts, &after_scheme[offset..], end_anchor) {
                return true;
            }
            match after_scheme[offset..authority_end].find('.') {
                Some(dot) => offset += dot + 1,
                None => break,
            }
        }
        return false;
    }
    match_floating_parts(&parts, u, end_anchor)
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

fn match_anchored_parts(parts: &[&str], text: &str, end_anchor: bool) -> bool {
    let Some(consumed) = segment_matches_at(parts[0], text) else {
        return false;
    };
    if parts.len() == 1 {
        return !end_anchor || consumed == text.len();
    }
    match_floating_parts(&parts[1..], &text[consumed..], end_anchor)
}

fn match_floating_parts(parts: &[&str], mut text: &str, end_anchor: bool) -> bool {
    for (idx, part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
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

fn resolve_redirect(entry: &CompiledRule, url: &Url) -> Option<String> {
    let target = entry.rule.action.redirect.as_ref()?;
    if let Some(ref direct) = target.url {
        return Some(direct.clone());
    }
    if let Some(ref ext_path) = target.extension_path {
        return Some(entry.extension_id.url_for(ext_path));
    }
    if let (Some(rx), Some(sub)) = (&entry.regex, &target.regex_substitution) {
        return Some(rx.replace(url.as_str(), sub.as_str()).into_owned());
    }
    None
}

/// Validates a set of static rulesets serialized as JSON strings.
pub fn parse_ruleset_json(text: &str) -> Result<Vec<DnrRule>, String> {
    let rules: Vec<DnrRule> = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Invalid DNR ruleset JSON: {e}"))?;
    let mut ids = BTreeSet::new();
    for rule in &rules {
        if !ids.insert(rule.id) {
            return Err(format!("Duplicate DNR rule id {}.", rule.id));
        }
        validate_rule(rule)?;
    }
    Ok(rules)
}

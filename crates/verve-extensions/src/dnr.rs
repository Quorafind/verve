//! `chrome.declarativeNetRequest` (DNR) rule evaluation engine and Verve `RequestFilter` bridge.
//!
//! Supports lazy-loaded static rulesets from `manifest.json`, persistent dynamic rules,
//! session-scoped rules, priority resolution (`allow` > `block` > `redirect` > `upgradeScheme` >
//! `modifyHeaders` at equal priority), `UrlTransform` redirects, and domain-indexed evaluation.

mod matcher;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::sync::{Arc, RwLock};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};

use self::matcher::{
    DnrIndex, DnrIndexBuilder, compile_regex, estimate_raw_rule_bytes, validate_condition,
};
use crate::id::ExtensionId;
use crate::sandbox::ExtensionVfs;

/// Maximum dynamic rules per extension (matches Chromium MV3 limit).
pub const MAX_DYNAMIC_RULES: usize = 30_000;
/// Maximum session rules per extension (matches Chromium MV3 limit).
pub const MAX_SESSION_RULES: usize = 5_000;
/// Maximum enabled static rulesets per extension (matches Chromium MV3 limit).
pub const MAX_ENABLED_STATIC_RULESETS: usize = 50;
/// Maximum declared static rulesets per extension (matches Chromium MV3 limit).
pub const MAX_STATIC_RULESETS: usize = 100;
/// Guaranteed minimum static rule budget per extension (matches Chromium MV3 limit).
pub const GUARANTEED_MINIMUM_STATIC_RULES: usize = 30_000;
/// Maximum regex rules per extension (matches Chromium MV3 limit).
pub const MAX_REGEX_RULES: usize = 1_000;
/// Global static rule budget across extensions.
const GLOBAL_STATIC_RULE_BUDGET: usize = 330_000;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// Key/value replacement entry inside [`QueryTransform`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryKeyValue {
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_only: Option<bool>,
}

/// Query parameter transformation inside [`UrlTransform`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryTransform {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_or_replace_params: Vec<QueryKeyValue>,
}

/// URL component transformation inside a `redirect` DNR rule (`action.redirect.transform`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UrlTransform {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_transform: Option<QueryTransform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

/// Redirect target description.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedirectTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<UrlTransform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex_substitution: Option<String>,
}

/// Action executed when a DNR rule matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnrAction {
    #[serde(rename = "type")]
    pub kind: DnrActionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect: Option<RedirectTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<ModifyHeaderInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<ModifyHeaderInfo>,
}

/// Domain scope constraint (`firstParty` / `thirdParty`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DomainType {
    FirstParty,
    ThirdParty,
}

/// Header matching condition (`condition.responseHeaders` / `excludedResponseHeaders`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderCondition {
    pub header: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_values: Vec<String>,
}

/// Condition evaluated against each outgoing request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DnrCondition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_url_filter_case_sensitive: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initiator_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_initiator_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_request_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_resource_types: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_request_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tab_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_tab_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<HeaderCondition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_response_headers: Vec<HeaderCondition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

/// Registration entry for one static ruleset (pre-parsed or lazy-loaded from [`ExtensionVfs`]).
pub struct StaticRulesetSpec {
    id: String,
    enabled: bool,
    source: StaticRulesetSource,
}

impl StaticRulesetSpec {
    /// Creates an eagerly loaded static ruleset entry.
    pub fn loaded(id: String, enabled: bool, rules: Vec<DnrRule>) -> Self {
        Self {
            id,
            enabled,
            source: StaticRulesetSource::Loaded(rules),
        }
    }

    /// Creates a VFS-backed static ruleset entry parsed on demand when enabled, releasing its raw
    /// JSON AST immediately after compiling into the compact [`DnrIndex`].
    pub fn lazy(id: String, enabled: bool, path: String, vfs: ExtensionVfs) -> Self {
        Self {
            id,
            enabled,
            source: StaticRulesetSource::VfsBacked {
                path,
                vfs,
                rule_count: None,
            },
        }
    }
}

enum StaticRulesetSource {
    Loaded(Vec<DnrRule>),
    VfsBacked {
        path: String,
        vfs: ExtensionVfs,
        rule_count: Option<usize>,
    },
}

struct StaticRulesetEntry {
    enabled: bool,
    source: StaticRulesetSource,
}

impl StaticRulesetEntry {
    fn compile_into(
        &mut self,
        builder: &mut DnrIndexBuilder,
        ext_idx: u16,
        ruleset_idx: u16,
    ) -> Result<(), String> {
        match &mut self.source {
            StaticRulesetSource::Loaded(rules) => {
                for rule in rules.iter() {
                    builder.push_rule(ext_idx, ruleset_idx, rule);
                }
                Ok(())
            }
            StaticRulesetSource::VfsBacked {
                path,
                vfs,
                rule_count,
            } => {
                let text = vfs.read_utf8(path).map_err(|e| e.to_string())?;
                let rules = parse_ruleset_json(&text)?;
                *rule_count = Some(rules.len());
                for rule in &rules {
                    builder.push_rule(ext_idx, ruleset_idx, rule);
                }
                // `rules` AST is dropped immediately here; only the compact CSR index stays in RAM!
                Ok(())
            }
        }
    }

    fn rule_count(&self) -> usize {
        match &self.source {
            StaticRulesetSource::Loaded(rules) => rules.len(),
            StaticRulesetSource::VfsBacked { rule_count, .. } => rule_count.unwrap_or(0),
        }
    }

    fn resident_ast_bytes(&self) -> usize {
        match &self.source {
            StaticRulesetSource::Loaded(rules) => rules.iter().map(estimate_raw_rule_bytes).sum(),
            StaticRulesetSource::VfsBacked { path, .. } => path.len(),
        }
    }
}

/// Deflate-compressed cold store for dynamic/session DNR rules so idle rules consume ~8x-10x
/// less host RAM while remaining lossless for `getDynamicRules` / `getSessionRules`.
#[derive(Default)]
struct CompressedRuleStore {
    deflated: Box<[u8]>,
    count: usize,
}

impl CompressedRuleStore {
    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn resident_bytes(&self) -> usize {
        self.deflated.len()
    }

    fn decode_map(&self) -> BTreeMap<u32, DnrRule> {
        if self.deflated.is_empty() {
            return BTreeMap::new();
        }
        let mut decoder = DeflateDecoder::new(self.deflated.as_ref());
        let mut raw = Vec::new();
        if decoder.read_to_end(&mut raw).is_err() {
            return BTreeMap::new();
        }
        let rules: Vec<DnrRule> = serde_json::from_slice(&raw).unwrap_or_default();
        rules.into_iter().map(|r| (r.id, r)).collect()
    }

    fn decode_vec(&self) -> Vec<DnrRule> {
        if self.deflated.is_empty() {
            return Vec::new();
        }
        let mut decoder = DeflateDecoder::new(self.deflated.as_ref());
        let mut raw = Vec::new();
        if decoder.read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        serde_json::from_slice(&raw).unwrap_or_default()
    }

    fn replace_from_map(&mut self, map: &BTreeMap<u32, DnrRule>) -> Result<(), String> {
        self.count = map.len();
        if map.is_empty() {
            self.deflated = Box::new([]);
            return Ok(());
        }
        let list: Vec<&DnrRule> = map.values().collect();
        let json = serde_json::to_vec(&list).map_err(|e| e.to_string())?;
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&json).map_err(|e| e.to_string())?;
        let out = enc.finish().map_err(|e| e.to_string())?;
        self.deflated = out.into_boxed_slice();
        Ok(())
    }
}

#[derive(Default)]
struct ExtensionRulesets {
    enabled: bool,
    static_sets: BTreeMap<String, StaticRulesetEntry>,
    dynamic_rules: CompressedRuleStore,
    session_rules: CompressedRuleStore,
    matched: Vec<MatchedRuleInfo>,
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
    index: Arc<DnrIndex>,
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

    /// Registers an extension's pre-parsed static rulesets loaded from its manifest.
    pub fn register_extension(
        &self,
        extension_id: ExtensionId,
        enabled: bool,
        static_sets: Vec<(String, bool, Vec<DnrRule>)>,
    ) -> Result<(), String> {
        let specs = static_sets
            .into_iter()
            .map(|(id, on, rules)| StaticRulesetSpec::loaded(id, on, rules))
            .collect();
        self.register_extension_specs(extension_id, enabled, specs)
    }

    /// Registers an extension's static rulesets, supporting lazy loading for disabled rulesets.
    pub fn register_extension_specs(
        &self,
        extension_id: ExtensionId,
        enabled: bool,
        specs: Vec<StaticRulesetSpec>,
    ) -> Result<(), String> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.by_ext.entry(extension_id.clone()).or_default();
        let mut prev_sets = std::mem::take(&mut entry.static_sets);
        let prev_enabled = entry.enabled;
        entry.enabled = enabled;
        for spec in specs {
            if let StaticRulesetSource::Loaded(ref rules) = spec.source {
                for r in rules {
                    if let Err(err) = validate_rule(r) {
                        entry.enabled = prev_enabled;
                        entry.static_sets = prev_sets;
                        return Err(err);
                    }
                }
            }
            entry.static_sets.insert(
                spec.id,
                StaticRulesetEntry {
                    enabled: spec.enabled,
                    source: spec.source,
                },
            );
        }
        if let Err(err) = rebuild_index(&mut guard) {
            if let Some(e) = guard.by_ext.get_mut(&extension_id) {
                e.enabled = prev_enabled;
                std::mem::swap(&mut e.static_sets, &mut prev_sets);
            }
            let _ = rebuild_index(&mut guard);
            return Err(err);
        }
        Ok(())
    }

    /// Enables or disables all DNR rules belonging to `extension_id`.
    pub fn set_extension_enabled(&self, extension_id: &ExtensionId, enabled: bool) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.by_ext.get_mut(extension_id) {
            entry.enabled = enabled;
            let _ = rebuild_index(&mut guard);
        }
    }

    /// Removes all DNR rules for an uninstalled extension.
    pub fn unregister_extension(&self, extension_id: &ExtensionId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.by_ext.remove(extension_id).is_some() {
            let _ = rebuild_index(&mut guard);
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
        let mut next = bucket.decode_map();
        for id in remove_ids {
            next.remove(id);
        }
        for rule in add_rules {
            next.insert(rule.id, rule);
        }
        if next.len() > limit {
            return Err(format!("Rule limit of {limit} exceeded."));
        }
        bucket.replace_from_map(&next)?;
        rebuild_index(&mut guard)?;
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
            .map(|e| e.dynamic_rules.decode_vec())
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
            .map(|e| e.session_rules.decode_vec())
            .unwrap_or_default()
    }

    /// Enables/disables static rulesets by ID (`updateEnabledRulesets`), lazily parsing newly
    /// enabled rulesets from the extension VFS on first activation.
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
            let Some(set) = entry.static_sets.get_mut(id) else {
                return Err(format!("Unknown static ruleset '{id}'."));
            };
            set.enabled = false;
        }
        for id in enable_ids {
            let Some(set) = entry.static_sets.get_mut(id) else {
                return Err(format!("Unknown static ruleset '{id}'."));
            };
            set.enabled = true;
        }
        rebuild_index(&mut guard)?;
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
                    .filter(|(_, set)| set.enabled)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns remaining static rule budget for `extension_id` (`getAvailableStaticRuleCount`).
    pub fn available_static_rule_count(&self, extension_id: &ExtensionId) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let used: usize = guard
            .by_ext
            .values()
            .filter(|e| e.enabled)
            .flat_map(|e| e.static_sets.values())
            .filter(|s| s.enabled)
            .map(StaticRulesetEntry::rule_count)
            .sum();
        let own_used: usize = guard
            .by_ext
            .get(extension_id)
            .map(|e| {
                e.static_sets
                    .values()
                    .filter(|s| s.enabled)
                    .map(StaticRulesetEntry::rule_count)
                    .sum()
            })
            .unwrap_or(0);
        let global_left = GLOBAL_STATIC_RULE_BUDGET.saturating_sub(used);
        let own_guaranteed_left = GUARANTEED_MINIMUM_STATIC_RULES.saturating_sub(own_used);
        global_left.max(own_guaranteed_left)
    }

    /// Returns total currently compiled active rules across all enabled extensions.
    pub fn compiled_rule_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index
            .rules
            .len()
    }

    /// Returns the number of unique interned domains stored across the active DNR index.
    pub fn unique_domain_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index
            .unique_domain_count()
    }

    /// Estimates resident host heap bytes attributable to `extension_id`'s DNR rules (both the
    /// compressed CSR index and any dynamic/session/matched rule metadata).
    pub fn estimated_bytes_for_extension(&self, extension_id: &ExtensionId) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let compiled = guard.index.estimated_bytes_for_extension(extension_id);
        let resident = guard.by_ext.get(extension_id).map_or(0, |e| {
            let static_ast: usize = e
                .static_sets
                .values()
                .map(StaticRulesetEntry::resident_ast_bytes)
                .sum();
            let dyn_bytes = e.dynamic_rules.resident_bytes();
            let sess_bytes = e.session_rules.resident_bytes();
            let matched = e.matched.len() * (size_of::<MatchedRuleInfo>() + 16);
            static_ast + dyn_bytes + sess_bytes + matched
        });
        compiled + resident
    }

    /// Estimates total resident host heap bytes across all extensions in this [`DnrEngine`].
    pub fn total_estimated_bytes(&self) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let compiled = guard.index.total_estimated_bytes();
        let resident: usize = guard
            .by_ext
            .values()
            .map(|e| {
                e.static_sets
                    .values()
                    .map(StaticRulesetEntry::resident_ast_bytes)
                    .sum::<usize>()
                    + e.dynamic_rules.resident_bytes()
                    + e.session_rules.resident_bytes()
                    + e.matched.len() * (size_of::<MatchedRuleInfo>() + 16)
            })
            .sum();
        compiled + resident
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

    /// Evaluates all enabled rules against a GET request and returns the highest-priority decision.
    pub fn evaluate(
        &self,
        url: &Url,
        initiator: Option<&Url>,
        resource_type: ResourceType,
        tab_id: i64,
    ) -> Option<DnrDecision> {
        self.evaluate_with_method(url, "GET", initiator, resource_type, tab_id)
    }

    /// Evaluates all enabled rules against an HTTP request with explicit `method`.
    pub fn evaluate_with_method(
        &self,
        url: &Url,
        method: &str,
        initiator: Option<&Url>,
        resource_type: ResourceType,
        tab_id: i64,
    ) -> Option<DnrDecision> {
        let index = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if guard.index.is_empty() {
                return None;
            }
            Arc::clone(&guard.index)
        };
        let outcome = index.evaluate(url, method, initiator, resource_type, tab_id)?;
        if let Some((ext_id, rule_id, ruleset_id)) = outcome.matched {
            self.record_match(&ext_id, rule_id, &ruleset_id, tab_id);
        }
        Some(outcome.decision)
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
    validate_condition(&rule.condition)?;
    if let Some(ref rx) = rule.condition.regex_filter {
        let cs = rule.condition.is_url_filter_case_sensitive.unwrap_or(true);
        DnrEngine::is_regex_supported(rx, cs)?;
    }
    Ok(())
}

fn rebuild_index(state: &mut DnrState) -> Result<(), String> {
    let mut builder = DnrIndexBuilder::default();
    let dyn_ruleset = builder.intern_ruleset("_dynamic");
    let sess_ruleset = builder.intern_ruleset("_session");
    for (ext_id, sets) in &mut state.by_ext {
        if !sets.enabled {
            continue;
        }
        let ext_idx = builder.intern_extension(ext_id);
        for (set_id, set) in &mut sets.static_sets {
            if set.enabled {
                let rs_idx = builder.intern_ruleset(set_id);
                set.compile_into(&mut builder, ext_idx, rs_idx)?;
            }
        }
        if !sets.dynamic_rules.is_empty() {
            for rule in sets.dynamic_rules.decode_vec() {
                builder.push_rule(ext_idx, dyn_ruleset, &rule);
            }
        }
        if !sets.session_rules.is_empty() {
            for rule in sets.session_rules.decode_vec() {
                builder.push_rule(ext_idx, sess_ruleset, &rule);
            }
        }
    }
    state.index = Arc::new(builder.build());
    Ok(())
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

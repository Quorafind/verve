//! Chrome extension `manifest.json` parser, normalizer, and validator.
//!
//! Supports Manifest V3 as primary format alongside common Manifest V2 compatibility fields
//! (`background.scripts`, `background.page`, `browser_action`, `page_action`, host patterns inside
//! `permissions`, MV2 string `content_security_policy`, and MV2 string-array
//! `web_accessible_resources`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::match_pattern::{MatchPattern, MatchPatternSet, glob_matches};

/// Supported Chrome manifest versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManifestVersion {
    /// Legacy Manifest V2 (normalized onto MV3 internals where possible).
    V2 = 2,
    /// Modern Manifest V3.
    V3 = 3,
}

/// Content-script injection timing (`run_at`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAt {
    DocumentStart,
    DocumentEnd,
    #[default]
    DocumentIdle,
}

/// Execution world for content scripts and `chrome.scripting.executeScript`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ExecutionWorld {
    /// Isolated world with separate JS prototypes/globals over the shared DOM.
    #[default]
    Isolated,
    /// Page's main JS world (receives no `chrome.*` privileged extension APIs).
    Main,
}

/// Normalized background execution definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackgroundConfig {
    /// MV3 service worker script (`background.service_worker`).
    ServiceWorker {
        path: String,
        #[serde(default)]
        is_module: bool,
    },
    /// MV2 compatibility script list (`background.scripts`).
    Scripts {
        scripts: Vec<String>,
        #[serde(default)]
        persistent: bool,
    },
    /// MV2 compatibility background page (`background.page`).
    Page {
        page: String,
        #[serde(default)]
        persistent: bool,
    },
}

/// Normalized action (`action`, `browser_action`, or `page_action`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionConfig {
    pub default_title: Option<String>,
    pub default_popup: Option<String>,
    pub default_icon: BTreeMap<String, String>,
}

/// One declared content script rule from `content_scripts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentScriptRule {
    pub matches: MatchPatternSet,
    pub exclude_matches: MatchPatternSet,
    pub include_globs: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub js: Vec<String>,
    pub css: Vec<String>,
    pub run_at: RunAt,
    pub all_frames: bool,
    pub match_about_blank: bool,
    pub world: ExecutionWorld,
}

impl ContentScriptRule {
    /// Returns whether this rule matches `url` (checking `matches`, `exclude_matches`,
    /// `include_globs`, and `exclude_globs`).
    pub fn matches_url(&self, url: &url::Url) -> bool {
        if !self.matches.matches(url) {
            return false;
        }
        if self.exclude_matches.matches(url) {
            return false;
        }
        let raw = url.as_str();
        if !self.include_globs.is_empty()
            && !self.include_globs.iter().any(|g| glob_matches(g, raw))
        {
            return false;
        }
        if self.exclude_globs.iter().any(|g| glob_matches(g, raw)) {
            return false;
        }
        true
    }
}

/// One static `declarative_net_request.rule_resources` entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesetResource {
    pub id: String,
    pub enabled: bool,
    pub path: String,
}

/// One `web_accessible_resources` rule normalized to MV3 shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAccessibleRule {
    pub resources: Vec<String>,
    pub matches: MatchPatternSet,
    pub extension_ids: Vec<String>,
    pub use_dynamic_url: bool,
}

/// Normalized Content Security Policy strings declared by the manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestCsp {
    pub extension_pages: Option<String>,
    pub sandbox: Option<String>,
}

/// `externally_connectable` declaration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternallyConnectable {
    pub ids: Vec<String>,
    pub matches: MatchPatternSet,
    pub accepts_tls_channel_id: bool,
}

/// `options_ui` / `options_page` declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionsUi {
    pub page: String,
    pub open_in_tab: bool,
}

/// Validated and normalized Chrome extension manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub manifest_version: ManifestVersion,
    pub name: String,
    pub version: String,
    pub version_name: Option<String>,
    pub description: Option<String>,
    pub default_locale: Option<String>,
    pub homepage_url: Option<String>,
    pub minimum_chrome_version: Option<String>,
    pub key: Option<String>,
    pub icons: BTreeMap<String, String>,
    pub permissions: BTreeSet<String>,
    pub optional_permissions: BTreeSet<String>,
    pub host_permissions: MatchPatternSet,
    pub optional_host_permissions: MatchPatternSet,
    pub background: Option<BackgroundConfig>,
    pub action: Option<ActionConfig>,
    pub content_scripts: Vec<ContentScriptRule>,
    pub dnr_rulesets: Vec<RulesetResource>,
    pub web_accessible_resources: Vec<WebAccessibleRule>,
    pub content_security_policy: ManifestCsp,
    pub externally_connectable: Option<ExternallyConnectable>,
    pub options_ui: Option<OptionsUi>,
    pub sandbox_pages: Vec<String>,
    /// Original parsed JSON preserved for `chrome.runtime.getManifest()`.
    pub raw: Value,
}

#[derive(Deserialize)]
struct RawManifest {
    manifest_version: u32,
    name: String,
    version: String,
    #[serde(default)]
    version_name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    default_locale: Option<String>,
    #[serde(default)]
    homepage_url: Option<String>,
    #[serde(default)]
    minimum_chrome_version: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    icons: BTreeMap<String, String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    optional_permissions: Vec<String>,
    #[serde(default)]
    host_permissions: Vec<String>,
    #[serde(default)]
    optional_host_permissions: Vec<String>,
    #[serde(default)]
    background: Option<RawBackground>,
    #[serde(default)]
    action: Option<RawAction>,
    #[serde(default)]
    browser_action: Option<RawAction>,
    #[serde(default)]
    page_action: Option<RawAction>,
    #[serde(default)]
    content_scripts: Vec<RawContentScript>,
    #[serde(default)]
    declarative_net_request: Option<RawDnr>,
    #[serde(default)]
    web_accessible_resources: Vec<Value>,
    #[serde(default)]
    content_security_policy: Option<Value>,
    #[serde(default)]
    externally_connectable: Option<RawExternallyConnectable>,
    #[serde(default)]
    options_ui: Option<RawOptionsUi>,
    #[serde(default)]
    options_page: Option<String>,
    #[serde(default)]
    sandbox: Option<RawSandbox>,
}

#[derive(Deserialize)]
struct RawBackground {
    service_worker: Option<String>,
    #[serde(rename = "type")]
    worker_type: Option<String>,
    scripts: Option<Vec<String>>,
    page: Option<String>,
    persistent: Option<bool>,
}

#[derive(Deserialize)]
struct RawAction {
    default_title: Option<String>,
    default_popup: Option<String>,
    default_icon: Option<Value>,
}

#[derive(Deserialize)]
struct RawContentScript {
    matches: Vec<String>,
    #[serde(default)]
    exclude_matches: Vec<String>,
    #[serde(default)]
    include_globs: Vec<String>,
    #[serde(default)]
    exclude_globs: Vec<String>,
    #[serde(default)]
    js: Vec<String>,
    #[serde(default)]
    css: Vec<String>,
    #[serde(default)]
    run_at: Option<RunAt>,
    #[serde(default)]
    all_frames: bool,
    #[serde(default)]
    match_about_blank: bool,
    #[serde(default)]
    world: Option<ExecutionWorld>,
}

#[derive(Deserialize)]
struct RawDnr {
    #[serde(default)]
    rule_resources: Vec<RulesetResource>,
}

#[derive(Deserialize)]
struct RawExternallyConnectable {
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    matches: Vec<String>,
    #[serde(default)]
    accepts_tls_channel_id: bool,
}

#[derive(Deserialize)]
struct RawOptionsUi {
    page: String,
    #[serde(default)]
    open_in_tab: bool,
}

#[derive(Deserialize)]
struct RawSandbox {
    #[serde(default)]
    pages: Vec<String>,
}

impl Manifest {
    /// Parses and validates a `manifest.json` UTF-8 document.
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim_start_matches('\u{feff}');
        let raw: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("Invalid manifest JSON: {e}"))?;
        if !raw.is_object() {
            return Err("Manifest root must be a JSON object.".to_owned());
        }
        let parsed: RawManifest =
            serde_json::from_value(raw.clone()).map_err(|e| format!("Invalid manifest: {e}"))?;
        Self::normalize(parsed, raw)
    }

    fn normalize(m: RawManifest, raw: Value) -> Result<Self, String> {
        let manifest_version = match m.manifest_version {
            2 => ManifestVersion::V2,
            3 => ManifestVersion::V3,
            other => {
                return Err(format!(
                    "Unsupported manifest_version {other}: expected 2 or 3."
                ));
            }
        };
        validate_identity(&m.name, &m.version)?;
        let (permissions, mut host_list) = split_permissions(manifest_version, m.permissions)?;
        host_list.extend(m.host_permissions);
        let (optional_permissions, mut opt_hosts) =
            split_permissions(manifest_version, m.optional_permissions)?;
        opt_hosts.extend(m.optional_host_permissions);

        let host_permissions = MatchPatternSet::parse_all(&host_list)?;
        let optional_host_permissions = MatchPatternSet::parse_all(&opt_hosts)?;
        let background = normalize_background(manifest_version, m.background)?;
        let action = m
            .action
            .or(m.browser_action)
            .or(m.page_action)
            .map(normalize_action)
            .transpose()?;
        let content_scripts = m
            .content_scripts
            .into_iter()
            .map(normalize_content_script)
            .collect::<Result<Vec<_>, _>>()?;
        let dnr_rulesets = normalize_dnr(m.declarative_net_request)?;
        let web_accessible_resources = normalize_war(manifest_version, m.web_accessible_resources)?;
        let content_security_policy = normalize_csp(manifest_version, m.content_security_policy)?;
        let externally_connectable = normalize_ext_connectable(m.externally_connectable)?;
        let options_ui = normalize_options(m.options_ui, m.options_page)?;
        let sandbox_pages = m.sandbox.map(|s| s.pages).unwrap_or_default();
        for page in &sandbox_pages {
            validate_rel_path(page, "sandbox.pages")?;
        }
        Ok(Self {
            manifest_version,
            name: m.name.trim().to_owned(),
            version: m.version.trim().to_owned(),
            version_name: m.version_name,
            description: m.description,
            default_locale: m.default_locale,
            homepage_url: m.homepage_url,
            minimum_chrome_version: m.minimum_chrome_version,
            key: m.key,
            icons: m.icons,
            permissions,
            optional_permissions,
            host_permissions,
            optional_host_permissions,
            background,
            action,
            content_scripts,
            dnr_rulesets,
            web_accessible_resources,
            content_security_policy,
            externally_connectable,
            options_ui,
            sandbox_pages,
            raw,
        })
    }
}

fn validate_identity(name: &str, version: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > 128 {
        return Err("Manifest 'name' must contain 1–128 characters.".to_owned());
    }
    let version = version.trim();
    if version.is_empty() || version.len() > 64 {
        return Err("Manifest 'version' must be non-empty.".to_owned());
    }
    let parts: Vec<&str> = version.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return Err(format!(
            "Manifest 'version' '{version}' must have 1–4 dot-separated numeric parts."
        ));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "Manifest 'version' '{version}' contains invalid numeric component '{part}'."
            ));
        }
    }
    Ok(())
}

fn is_host_pattern_token(token: &str) -> bool {
    token == "<all_urls>" || token.contains("://")
}

fn split_permissions(
    mv: ManifestVersion,
    entries: Vec<String>,
) -> Result<(BTreeSet<String>, Vec<String>), String> {
    let mut apis = BTreeSet::new();
    let mut hosts = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_host_pattern_token(trimmed) {
            if mv == ManifestVersion::V3 {
                // Accept gently for real-world compatibility while validating the pattern.
                MatchPattern::parse(trimmed)?;
            }
            hosts.push(trimmed.to_owned());
        } else {
            apis.insert(trimmed.to_owned());
        }
    }
    Ok((apis, hosts))
}

fn normalize_background(
    mv: ManifestVersion,
    raw: Option<RawBackground>,
) -> Result<Option<BackgroundConfig>, String> {
    let Some(bg) = raw else {
        return Ok(None);
    };
    if let Some(sw) = bg.service_worker {
        validate_rel_path(&sw, "background.service_worker")?;
        let is_module = bg
            .worker_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("module"));
        return Ok(Some(BackgroundConfig::ServiceWorker {
            path: sw,
            is_module,
        }));
    }
    if let Some(scripts) = bg.scripts {
        if mv == ManifestVersion::V3 && scripts.is_empty() {
            return Ok(None);
        }
        for script in &scripts {
            validate_rel_path(script, "background.scripts")?;
        }
        return Ok(Some(BackgroundConfig::Scripts {
            scripts,
            persistent: bg.persistent.unwrap_or(false),
        }));
    }
    if let Some(page) = bg.page {
        validate_rel_path(&page, "background.page")?;
        return Ok(Some(BackgroundConfig::Page {
            page,
            persistent: bg.persistent.unwrap_or(false),
        }));
    }
    Ok(None)
}

fn normalize_action(raw: RawAction) -> Result<ActionConfig, String> {
    if let Some(popup) = &raw.default_popup {
        validate_rel_path(popup, "action.default_popup")?;
    }
    let mut icons = BTreeMap::new();
    match raw.default_icon {
        Some(Value::String(single)) => {
            validate_rel_path(&single, "action.default_icon")?;
            icons.insert("default".to_owned(), single);
        }
        Some(Value::Object(map)) => {
            for (k, v) in map {
                if let Some(path) = v.as_str() {
                    validate_rel_path(path, "action.default_icon")?;
                    icons.insert(k, path.to_owned());
                }
            }
        }
        Some(_) => return Err("action.default_icon must be a string or size map.".to_owned()),
        None => {}
    }
    Ok(ActionConfig {
        default_title: raw.default_title,
        default_popup: raw.default_popup,
        default_icon: icons,
    })
}

fn normalize_content_script(raw: RawContentScript) -> Result<ContentScriptRule, String> {
    if raw.matches.is_empty() {
        return Err(
            "content_scripts entry must declare at least one 'matches' pattern.".to_owned(),
        );
    }
    for js in &raw.js {
        validate_rel_path(js, "content_scripts.js")?;
    }
    for css in &raw.css {
        validate_rel_path(css, "content_scripts.css")?;
    }
    Ok(ContentScriptRule {
        matches: MatchPatternSet::parse_all(&raw.matches)?,
        exclude_matches: MatchPatternSet::parse_all(&raw.exclude_matches)?,
        include_globs: raw.include_globs,
        exclude_globs: raw.exclude_globs,
        js: raw.js,
        css: raw.css,
        run_at: raw.run_at.unwrap_or_default(),
        all_frames: raw.all_frames,
        match_about_blank: raw.match_about_blank,
        world: raw.world.unwrap_or_default(),
    })
}

fn normalize_dnr(raw: Option<RawDnr>) -> Result<Vec<RulesetResource>, String> {
    let Some(dnr) = raw else {
        return Ok(Vec::new());
    };
    let mut seen = BTreeSet::new();
    for res in &dnr.rule_resources {
        if res.id.is_empty() || !seen.insert(res.id.as_str()) {
            return Err(format!("Invalid or duplicate DNR ruleset id '{}'.", res.id));
        }
        validate_rel_path(&res.path, "declarative_net_request.rule_resources.path")?;
    }
    Ok(dnr.rule_resources)
}

fn normalize_war(mv: ManifestVersion, raw: Vec<Value>) -> Result<Vec<WebAccessibleRule>, String> {
    let mut out = Vec::new();
    let mut mv2_resources = Vec::new();
    for entry in raw {
        match entry {
            Value::String(path) => {
                if mv == ManifestVersion::V3 {
                    return Err(
                        "MV3 web_accessible_resources entries must be objects with 'resources'."
                            .to_owned(),
                    );
                }
                mv2_resources.push(path);
            }
            Value::Object(map) => {
                let resources = map
                    .get("resources")
                    .and_then(Value::as_array)
                    .ok_or("web_accessible_resources entry missing 'resources' array.")?
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                let matches_raw: Vec<String> = map
                    .get("matches")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let extension_ids: Vec<String> = map
                    .get("extension_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let use_dynamic_url = map
                    .get("use_dynamic_url")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                out.push(WebAccessibleRule {
                    resources,
                    matches: MatchPatternSet::parse_all(&matches_raw)?,
                    extension_ids,
                    use_dynamic_url,
                });
            }
            _ => return Err("Invalid web_accessible_resources entry.".to_owned()),
        }
    }
    if !mv2_resources.is_empty() {
        out.push(WebAccessibleRule {
            resources: mv2_resources,
            matches: MatchPatternSet::parse_all(&["<all_urls>"])?,
            extension_ids: Vec::new(),
            use_dynamic_url: false,
        });
    }
    Ok(out)
}

fn normalize_csp(mv: ManifestVersion, raw: Option<Value>) -> Result<ManifestCsp, String> {
    let Some(val) = raw else {
        return Ok(ManifestCsp::default());
    };
    match val {
        Value::String(policy) => {
            if mv == ManifestVersion::V3 {
                return Err("MV3 content_security_policy must be an object.".to_owned());
            }
            Ok(ManifestCsp {
                extension_pages: Some(policy),
                sandbox: None,
            })
        }
        Value::Object(map) => Ok(ManifestCsp {
            extension_pages: map
                .get("extension_pages")
                .and_then(Value::as_str)
                .map(str::to_owned),
            sandbox: map
                .get("sandbox")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        _ => Err("Invalid content_security_policy field.".to_owned()),
    }
}

fn normalize_ext_connectable(
    raw: Option<RawExternallyConnectable>,
) -> Result<Option<ExternallyConnectable>, String> {
    let Some(ec) = raw else {
        return Ok(None);
    };
    Ok(Some(ExternallyConnectable {
        ids: ec.ids,
        matches: MatchPatternSet::parse_all(&ec.matches)?,
        accepts_tls_channel_id: ec.accepts_tls_channel_id,
    }))
}

fn normalize_options(
    ui: Option<RawOptionsUi>,
    legacy_page: Option<String>,
) -> Result<Option<OptionsUi>, String> {
    if let Some(ui) = ui {
        validate_rel_path(&ui.page, "options_ui.page")?;
        return Ok(Some(OptionsUi {
            page: ui.page,
            open_in_tab: ui.open_in_tab,
        }));
    }
    if let Some(page) = legacy_page {
        validate_rel_path(&page, "options_page")?;
        return Ok(Some(OptionsUi {
            page,
            open_in_tab: true,
        }));
    }
    Ok(None)
}

fn validate_rel_path(path: &str, field: &str) -> Result<(), String> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.split('/').any(|seg| seg == "..")
    {
        return Err(format!("Unsafe relative path '{path}' in '{field}'."));
    }
    Ok(())
}

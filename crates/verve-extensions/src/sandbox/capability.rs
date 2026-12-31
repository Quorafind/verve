//! Default-deny capability gate for extension APIs, host permissions, `activeTab` grants,
//! `web_accessible_resources`, and `externally_connectable` checks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::id::ExtensionId;
use crate::manifest::{ExternallyConnectable, Manifest, WebAccessibleRule};
use crate::match_pattern::{MatchPattern, MatchPatternSet, glob_matches};
use crate::sandbox::SandboxError;

/// Known Chrome extension API permissions.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ApiPermission {
    Storage,
    UnlimitedStorage,
    Tabs,
    ActiveTab,
    Scripting,
    DeclarativeNetRequest,
    DeclarativeNetRequestWithHostAccess,
    DeclarativeNetRequestFeedback,
    Alarms,
    Cookies,
    ContextMenus,
    WebRequest,
    WebRequestBlocking,
    Notifications,
    SidePanel,
    Offscreen,
    Bookmarks,
    History,
    Downloads,
    ClipboardRead,
    ClipboardWrite,
    FontSettings,
    Custom(String),
}

impl ApiPermission {
    /// Parses a Chrome manifest permission name.
    pub fn parse(name: &str) -> Self {
        match name {
            "storage" => Self::Storage,
            "unlimitedStorage" => Self::UnlimitedStorage,
            "tabs" => Self::Tabs,
            "activeTab" => Self::ActiveTab,
            "scripting" => Self::Scripting,
            "declarativeNetRequest" => Self::DeclarativeNetRequest,
            "declarativeNetRequestWithHostAccess" => Self::DeclarativeNetRequestWithHostAccess,
            "declarativeNetRequestFeedback" => Self::DeclarativeNetRequestFeedback,
            "alarms" => Self::Alarms,
            "cookies" => Self::Cookies,
            "contextMenus" => Self::ContextMenus,
            "webRequest" => Self::WebRequest,
            "webRequestBlocking" => Self::WebRequestBlocking,
            "notifications" => Self::Notifications,
            "sidePanel" => Self::SidePanel,
            "offscreen" => Self::Offscreen,
            "bookmarks" => Self::Bookmarks,
            "history" => Self::History,
            "downloads" => Self::Downloads,
            "clipboardRead" => Self::ClipboardRead,
            "clipboardWrite" => Self::ClipboardWrite,
            "fontSettings" => Self::FontSettings,
            other => Self::Custom(other.to_owned()),
        }
    }

    /// Returns the Chrome manifest string name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Storage => "storage",
            Self::UnlimitedStorage => "unlimitedStorage",
            Self::Tabs => "tabs",
            Self::ActiveTab => "activeTab",
            Self::Scripting => "scripting",
            Self::DeclarativeNetRequest => "declarativeNetRequest",
            Self::DeclarativeNetRequestWithHostAccess => "declarativeNetRequestWithHostAccess",
            Self::DeclarativeNetRequestFeedback => "declarativeNetRequestFeedback",
            Self::Alarms => "alarms",
            Self::Cookies => "cookies",
            Self::ContextMenus => "contextMenus",
            Self::WebRequest => "webRequest",
            Self::WebRequestBlocking => "webRequestBlocking",
            Self::Notifications => "notifications",
            Self::SidePanel => "sidePanel",
            Self::Offscreen => "offscreen",
            Self::Bookmarks => "bookmarks",
            Self::History => "history",
            Self::Downloads => "downloads",
            Self::ClipboardRead => "clipboardRead",
            Self::ClipboardWrite => "clipboardWrite",
            Self::FontSettings => "fontSettings",
            Self::Custom(name) => name.as_str(),
        }
    }
}

/// Snapshot of currently granted API and origin permissions (`chrome.permissions.getAll`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantedPermissions {
    pub permissions: Vec<String>,
    pub origins: Vec<String>,
}

#[derive(Clone, Debug)]
struct GateState {
    required_apis: BTreeSet<ApiPermission>,
    granted_apis: BTreeSet<ApiPermission>,
    optional_apis: BTreeSet<ApiPermission>,
    required_hosts: MatchPatternSet,
    granted_hosts: MatchPatternSet,
    optional_hosts: MatchPatternSet,
    /// Temporary `activeTab` grants keyed by `tab_id -> committed_origin`.
    active_tabs: BTreeMap<u64, String>,
    web_accessible: Vec<WebAccessibleRule>,
    externally_connectable: Option<ExternallyConnectable>,
}

/// Shared, thread-safe permission and origin enforcer for a single extension.
#[derive(Clone, Debug)]
pub struct CapabilityGate {
    extension_id: ExtensionId,
    state: Arc<RwLock<GateState>>,
}

impl CapabilityGate {
    /// Initializes a capability gate from a validated [`Manifest`].
    pub fn from_manifest(extension_id: ExtensionId, manifest: &Manifest) -> Self {
        let required_apis: BTreeSet<ApiPermission> = manifest
            .permissions
            .iter()
            .map(|p| ApiPermission::parse(p))
            .collect();
        let optional_apis: BTreeSet<ApiPermission> = manifest
            .optional_permissions
            .iter()
            .map(|p| ApiPermission::parse(p))
            .collect();
        let state = GateState {
            granted_apis: required_apis.clone(),
            required_apis,
            optional_apis,
            granted_hosts: manifest.host_permissions.clone(),
            required_hosts: manifest.host_permissions.clone(),
            optional_hosts: manifest.optional_host_permissions.clone(),
            active_tabs: BTreeMap::new(),
            web_accessible: manifest.web_accessible_resources.clone(),
            externally_connectable: manifest.externally_connectable.clone(),
        };
        Self {
            extension_id,
            state: Arc::new(RwLock::new(state)),
        }
    }

    /// Owning extension ID.
    pub fn extension_id(&self) -> &ExtensionId {
        &self.extension_id
    }

    /// Returns whether `perm` is currently granted.
    pub fn has_api(&self, perm: &ApiPermission) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .granted_apis
            .contains(perm)
    }

    /// Enforces that `perm` is granted or returns [`SandboxError::PermissionDenied`].
    pub fn require_api(&self, perm: ApiPermission) -> Result<(), SandboxError> {
        if self.has_api(&perm) {
            Ok(())
        } else {
            Err(SandboxError::PermissionDenied {
                extension_id: self.extension_id.clone(),
                permission: perm.as_str().to_owned(),
            })
        }
    }

    /// Returns whether the extension has any DNR permission (`declarativeNetRequest` or
    /// `declarativeNetRequestWithHostAccess`).
    pub fn has_dnr_api(&self) -> bool {
        self.has_api(&ApiPermission::DeclarativeNetRequest)
            || self.has_api(&ApiPermission::DeclarativeNetRequestWithHostAccess)
    }

    /// Grants temporary `activeTab` access for `tab_id` at `origin` (invoked when the user clicks
    /// the extension action icon or triggers a command on that tab).
    pub fn grant_active_tab(&self, tab_id: u64, origin: String) {
        if !self.has_api(&ApiPermission::ActiveTab) {
            return;
        }
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .active_tabs
            .insert(tab_id, origin);
    }

    /// Revokes `activeTab` grant for `tab_id` (called on cross-origin navigation or tab close).
    pub fn revoke_active_tab(&self, tab_id: u64) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .active_tabs
            .remove(&tab_id);
    }

    /// Returns whether the extension may access `url` (optionally considering an `activeTab` grant
    /// for `tab_id`). Restricted browser schemes (`verve:`, `chrome:`, `about:`, `file:`) are
    /// always denied unless explicitly matched by a permitted `file:` pattern.
    pub fn allows_host(&self, url: &Url, tab_id: Option<u64>) -> bool {
        if is_restricted_browser_url(url) {
            return false;
        }
        if url.scheme() == "chrome-extension" {
            return url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(self.extension_id.as_str()));
        }
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        if guard.granted_hosts.matches(url) {
            return true;
        }
        if let Some(tid) = tab_id
            && let Some(granted_origin) = guard.active_tabs.get(&tid)
            && matches!(url.scheme(), "http" | "https")
        {
            return url.origin().ascii_serialization() == *granted_origin;
        }
        false
    }

    /// Enforces host permission on `url` (or `activeTab` on `tab_id`).
    pub fn require_host(&self, url: &Url, tab_id: Option<u64>) -> Result<(), SandboxError> {
        if self.allows_host(url, tab_id) {
            Ok(())
        } else {
            Err(SandboxError::HostPermissionDenied {
                extension_id: self.extension_id.clone(),
                url: url.to_string(),
            })
        }
    }

    /// Returns whether the extension may read sensitive tab metadata (`url`, `title`, `favIconUrl`)
    /// for a tab at `url`.
    pub fn can_read_tab_metadata(&self, url: &Url, tab_id: Option<u64>) -> bool {
        self.has_api(&ApiPermission::Tabs) || self.allows_host(url, tab_id)
    }

    /// Returns whether `chrome.permissions.contains(permissions, origins)` is satisfied.
    pub fn contains(&self, permissions: &[String], origins: &[String]) -> Result<bool, String> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        for name in permissions {
            if !guard.granted_apis.contains(&ApiPermission::parse(name)) {
                return Ok(false);
            }
        }
        for raw in origins {
            let pat = MatchPattern::parse(raw)?;
            let matched = guard
                .granted_hosts
                .patterns()
                .iter()
                .any(|granted| granted == &pat || granted.matches_all_urls());
            if !matched {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns all currently granted API and origin permissions (`chrome.permissions.getAll`).
    pub fn snapshot(&self) -> GrantedPermissions {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        GrantedPermissions {
            permissions: guard
                .granted_apis
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
            origins: guard
                .granted_hosts
                .patterns()
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
        }
    }

    /// Grants optional permissions (`chrome.permissions.request`), verifying that every requested
    /// item was declared in `optional_permissions` / `optional_host_permissions`.
    pub fn grant_optional(
        &self,
        permissions: &[String],
        origins: &[String],
    ) -> Result<GrantedPermissions, String> {
        let mut parsed_apis = Vec::with_capacity(permissions.len());
        for name in permissions {
            parsed_apis.push(ApiPermission::parse(name));
        }
        let mut parsed_origins = Vec::with_capacity(origins.len());
        for raw in origins {
            parsed_origins.push(MatchPattern::parse(raw)?);
        }
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        for api in &parsed_apis {
            if !guard.required_apis.contains(api) && !guard.optional_apis.contains(api) {
                return Err(format!(
                    "Permission '{}' is not declared in optional_permissions.",
                    api.as_str()
                ));
            }
        }
        for pat in &parsed_origins {
            let declared = guard.required_hosts.patterns().contains(pat)
                || guard.optional_hosts.patterns().contains(pat)
                || guard
                    .optional_hosts
                    .patterns()
                    .iter()
                    .any(MatchPattern::matches_all_urls);
            if !declared {
                return Err(format!(
                    "Origin '{}' is not declared in optional_host_permissions.",
                    pat.as_str()
                ));
            }
        }
        let mut added = GrantedPermissions::default();
        for api in parsed_apis {
            if guard.granted_apis.insert(api.clone()) {
                added.permissions.push(api.as_str().to_owned());
            }
        }
        for pat in parsed_origins {
            if !guard.granted_hosts.patterns().contains(&pat) {
                added.origins.push(pat.as_str().to_owned());
                guard.granted_hosts.insert(pat);
            }
        }
        Ok(added)
    }

    /// Revokes previously granted optional permissions (`chrome.permissions.remove`). Required
    /// manifest permissions cannot be removed.
    pub fn remove_optional(
        &self,
        permissions: &[String],
        origins: &[String],
    ) -> Result<GrantedPermissions, String> {
        let mut parsed_apis = Vec::with_capacity(permissions.len());
        for name in permissions {
            parsed_apis.push(ApiPermission::parse(name));
        }
        let mut parsed_origins = Vec::with_capacity(origins.len());
        for raw in origins {
            parsed_origins.push(MatchPattern::parse(raw)?);
        }
        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
        for api in &parsed_apis {
            if guard.required_apis.contains(api) {
                return Err(format!(
                    "Cannot remove required permission '{}'.",
                    api.as_str()
                ));
            }
        }
        for pat in &parsed_origins {
            if guard.required_hosts.patterns().contains(pat) {
                return Err(format!(
                    "Cannot remove required host permission '{}'.",
                    pat.as_str()
                ));
            }
        }
        let mut removed = GrantedPermissions::default();
        for api in parsed_apis {
            if guard.granted_apis.remove(&api) {
                removed.permissions.push(api.as_str().to_owned());
            }
        }
        for pat in parsed_origins {
            if guard.granted_hosts.remove(&pat) {
                removed.origins.push(pat.as_str().to_owned());
            }
        }
        Ok(removed)
    }

    /// Returns whether `initiator` (a web page or another extension) may load `rel_path` from this
    /// extension via `chrome-extension://<id>/<rel_path>`.
    pub fn is_web_accessible(
        &self,
        rel_path: &str,
        initiator_url: Option<&Url>,
        initiator_ext: Option<&ExtensionId>,
    ) -> bool {
        if initiator_ext.is_some_and(|id| id == &self.extension_id) {
            return true;
        }
        if let Some(url) = initiator_url
            && url.scheme() == "chrome-extension"
            && url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(self.extension_id.as_str()))
        {
            return true;
        }
        let clean = rel_path.trim_start_matches('/');
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        for rule in &guard.web_accessible {
            let path_ok = rule
                .resources
                .iter()
                .any(|pat| glob_matches(pat.trim_start_matches('/'), clean));
            if !path_ok {
                continue;
            }
            if let Some(other_id) = initiator_ext
                && rule
                    .extension_ids
                    .iter()
                    .any(|id| id == "*" || id.eq_ignore_ascii_case(other_id.as_str()))
            {
                return true;
            }
            if let Some(url) = initiator_url
                && rule.matches.matches(url)
            {
                return true;
            }
        }
        false
    }

    /// Returns whether an external page or extension may connect via `runtime.sendMessage` /
    /// `runtime.connect` according to `externally_connectable`.
    pub fn allows_external_sender(
        &self,
        sender_url: Option<&Url>,
        sender_ext: Option<&ExtensionId>,
    ) -> bool {
        if sender_ext.is_some_and(|id| id == &self.extension_id) {
            return true;
        }
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(ec) = &guard.externally_connectable else {
            return false;
        };
        if let Some(ext) = sender_ext {
            return ec
                .ids
                .iter()
                .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(ext.as_str()));
        }
        sender_url.is_some_and(|u| ec.matches.matches(u))
    }

    /// Returns whether an extension runtime may issue an outbound network request to `url`.
    pub fn allows_outbound_url(&self, url: &Url) -> bool {
        if is_restricted_browser_url(url) {
            return false;
        }
        match url.scheme() {
            "chrome-extension" => url
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(self.extension_id.as_str())),
            "http" | "https" | "ws" | "wss" => true,
            "data" | "blob" => true,
            _ => false,
        }
    }
}

/// Schemes strictly off-limits to extensions (browser internals and privileged settings).
pub fn is_restricted_browser_url(url: &Url) -> bool {
    matches!(
        url.scheme(),
        "verve" | "chrome" | "chrome-untrusted" | "edge" | "about" | "javascript" | "view-source"
    )
}

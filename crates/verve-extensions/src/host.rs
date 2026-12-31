//! Abstract host-browser capability trait ([`ExtensionHost`]) and an in-memory reference
//! implementation ([`InMemoryExtensionHost`]) for standalone testing and headless automation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use url::Url;

use crate::id::ExtensionId;
use crate::ipc::{
    ActionState, ContextMenuItem, CookieFilter, CookieRecord, CookieSetDetails, CssInjection,
    DynamicScriptInjection, ExtensionMessage, TabCreateProps, TabQuery, TabSnapshot,
    TabUpdateProps,
};
use crate::match_pattern::MatchPattern;

/// Host browser operations invoked by extensions (after [`crate::sandbox::CapabilityGate`]
/// authorization succeeds).
pub trait ExtensionHost: Send + Sync {
    /// Returns tabs matching `query`.
    fn query_tabs(&self, query: &TabQuery) -> Vec<TabSnapshot>;

    /// Looks up a single tab by ID.
    fn tab_by_id(&self, tab_id: u64) -> Option<TabSnapshot>;

    /// Opens a new tab.
    fn create_tab(&self, props: TabCreateProps) -> Result<TabSnapshot, String>;

    /// Updates properties of an existing tab.
    fn update_tab(&self, tab_id: u64, props: TabUpdateProps) -> Result<TabSnapshot, String>;

    /// Closes one or more tabs.
    fn remove_tabs(&self, tab_ids: &[u64]) -> Result<(), String>;

    /// Reloads a tab.
    fn reload_tab(&self, tab_id: u64, bypass_cache: bool) -> Result<(), String>;

    /// Duplicates an existing tab.
    fn duplicate_tab(&self, tab_id: u64) -> Result<TabSnapshot, String>;

    /// Executes scripts inside `tab_id` (`chrome.scripting.executeScript`).
    fn execute_script_in_tab(
        &self,
        tab_id: u64,
        injection: DynamicScriptInjection,
    ) -> Result<Vec<Value>, String>;

    /// Injects CSS into `tab_id` (`chrome.scripting.insertCSS`).
    fn insert_css_in_tab(&self, tab_id: u64, injection: CssInjection) -> Result<(), String>;

    /// Removes previously injected CSS from `tab_id` (`chrome.scripting.removeCSS`).
    fn remove_css_in_tab(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        key: &str,
    ) -> Result<(), String>;

    /// Routes a `chrome.tabs.sendMessage` call into the target tab's content-script world.
    fn send_message_to_tab(&self, tab_id: u64, message: ExtensionMessage) -> Result<Value, String>;

    /// Queries cookies visible to the active profile.
    fn cookies_query(&self, filter: &CookieFilter) -> Result<Vec<CookieRecord>, String>;

    /// Sets a cookie in the active profile.
    fn cookies_set(&self, details: CookieSetDetails) -> Result<CookieRecord, String>;

    /// Removes a cookie by URL and name.
    fn cookies_remove(&self, url: &str, name: &str) -> Result<Option<(String, String)>, String>;

    /// Notifies the UI that an extension's toolbar action state changed.
    fn on_action_changed(
        &self,
        _extension_id: &ExtensionId,
        _tab_id: Option<u64>,
        _state: &ActionState,
    ) {
    }

    /// Notifies the UI that an extension's context menu items changed.
    fn on_context_menus_changed(&self, _extension_id: &ExtensionId, _items: &[ContextMenuItem]) {}

    /// Opens an extension's options page URL.
    fn open_options_page(&self, _extension_id: &ExtensionId, url: &str) -> Result<(), String> {
        self.create_tab(TabCreateProps {
            url: Some(url.to_owned()),
            active: Some(true),
            ..Default::default()
        })
        .map(|_| ())
    }

    /// Preferred browser UI locale (e.g. `"en-US"`).
    fn ui_locale(&self) -> String {
        "en-US".to_owned()
    }

    /// Returns `true` when this host proxies operations over an out-of-process IPC boundary so
    /// tab-targeting calls (`scripting.*`) should run off the worker JS thread.
    fn is_remote(&self) -> bool {
        false
    }

    /// Browser accept-languages list (`chrome.i18n.getAcceptLanguages`).
    fn accept_languages(&self) -> Vec<String> {
        vec!["en-US".to_owned(), "en".to_owned()]
    }
}

/// Filters a slice of [`TabSnapshot`]s against a Chrome [`TabQuery`].
pub fn filter_tabs(tabs: &[TabSnapshot], query: &TabQuery) -> Vec<TabSnapshot> {
    let patterns: Vec<MatchPattern> = query
        .url
        .iter()
        .filter_map(|p| MatchPattern::parse(p).ok())
        .collect();
    tabs.iter()
        .filter(|tab| {
            if query.active.is_some_and(|a| tab.active != a) {
                return false;
            }
            if query.pinned.is_some_and(|p| tab.pinned != p) {
                return false;
            }
            if query.audible.is_some_and(|a| tab.audible != a) {
                return false;
            }
            if query.discarded.is_some_and(|d| tab.discarded != d) {
                return false;
            }
            if query.window_id.is_some_and(|w| tab.window_id != w) {
                return false;
            }
            if query.index.is_some_and(|i| tab.index != i) {
                return false;
            }
            if let Some(ref status) = query.status
                && !tab.status.eq_ignore_ascii_case(status)
            {
                return false;
            }
            if let Some(ref title) = query.title
                && tab.title.as_deref() != Some(title.as_str())
            {
                return false;
            }
            if !patterns.is_empty() {
                let Some(ref raw_url) = tab.url else {
                    return false;
                };
                if !patterns.iter().any(|p| p.matches_str(raw_url)) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

/// Callback type used by [`InMemoryExtensionHost`] to intercept tab script execution in tests.
pub type ScriptExecutor =
    Arc<dyn Fn(u64, DynamicScriptInjection) -> Result<Vec<Value>, String> + Send + Sync>;
/// Callback type used by [`InMemoryExtensionHost`] to intercept tab messages in tests.
pub type TabMessageHandler =
    Arc<dyn Fn(u64, ExtensionMessage) -> Result<Value, String> + Send + Sync>;

#[derive(Default)]
struct InMemoryState {
    next_tab_id: u64,
    tabs: Vec<TabSnapshot>,
    cookies: Vec<CookieRecord>,
    injected_css: BTreeMap<(u64, ExtensionId, String), String>,
    actions: BTreeMap<(ExtensionId, Option<u64>), ActionState>,
    menus: BTreeMap<ExtensionId, Vec<ContextMenuItem>>,
    reloads: Vec<(u64, bool)>,
    script_executor: Option<ScriptExecutor>,
    tab_message_handler: Option<TabMessageHandler>,
}

/// Fully functional in-memory [`ExtensionHost`] for unit/integration testing and headless runs.
#[derive(Clone, Default)]
pub struct InMemoryExtensionHost {
    state: Arc<Mutex<InMemoryState>>,
}

impl InMemoryExtensionHost {
    /// Creates an empty in-memory host starting tab IDs at 1.
    pub fn new() -> Self {
        let host = Self::default();
        host.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_tab_id = 1;
        host
    }

    /// Registers a custom script executor hook (for wiring real `verve-dom` pages in tests).
    pub fn set_script_executor(&self, executor: ScriptExecutor) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .script_executor = Some(executor);
    }

    /// Registers a custom tab message delivery hook.
    pub fn set_tab_message_handler(&self, handler: TabMessageHandler) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tab_message_handler = Some(handler);
    }

    /// Returns a snapshot of currently injected CSS for `(tab_id, extension_id, key)`.
    pub fn injected_css(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        key: &str,
    ) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .injected_css
            .get(&(tab_id, extension_id.clone(), key.to_owned()))
            .cloned()
    }

    /// Returns the last recorded [`ActionState`] for `(extension_id, tab_id)`.
    pub fn action_state(
        &self,
        extension_id: &ExtensionId,
        tab_id: Option<u64>,
    ) -> Option<ActionState> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actions
            .get(&(extension_id.clone(), tab_id))
            .cloned()
    }

    /// Returns registered context menus for `extension_id`.
    pub fn context_menus(&self, extension_id: &ExtensionId) -> Vec<ContextMenuItem> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .menus
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }
}

impl ExtensionHost for InMemoryExtensionHost {
    fn query_tabs(&self, query: &TabQuery) -> Vec<TabSnapshot> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        filter_tabs(&guard.tabs, query)
    }

    fn tab_by_id(&self, tab_id: u64) -> Option<TabSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .cloned()
    }

    fn create_tab(&self, props: TabCreateProps) -> Result<TabSnapshot, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = guard.next_tab_id.max(1);
        guard.next_tab_id = id + 1;
        let active = props.active.unwrap_or(true);
        if active {
            for t in &mut guard.tabs {
                t.active = false;
            }
        }
        let idx = props
            .index
            .unwrap_or(guard.tabs.len())
            .min(guard.tabs.len());
        let tab = TabSnapshot {
            id,
            window_id: props.window_id.unwrap_or(1),
            index: idx,
            active,
            pinned: props.pinned.unwrap_or(false),
            status: "complete".to_owned(),
            url: props.url.or_else(|| Some("about:blank".to_owned())),
            title: Some("New Tab".to_owned()),
            width: 1280,
            height: 800,
            ..Default::default()
        };
        guard.tabs.insert(idx, tab.clone());
        for (i, t) in guard.tabs.iter_mut().enumerate() {
            t.index = i;
        }
        Ok(tab)
    }

    fn update_tab(&self, tab_id: u64, props: TabUpdateProps) -> Result<TabSnapshot, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if props.active == Some(true) {
            for t in &mut guard.tabs {
                t.active = t.id == tab_id;
            }
        }
        let tab = guard
            .tabs
            .iter_mut()
            .find(|t| t.id == tab_id)
            .ok_or_else(|| format!("No tab with id {tab_id}."))?;
        if let Some(url) = props.url {
            tab.url = Some(url);
        }
        if let Some(pinned) = props.pinned {
            tab.pinned = pinned;
        }
        Ok(tab.clone())
    }

    fn remove_tabs(&self, tab_ids: &[u64]) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.tabs.len();
        guard.tabs.retain(|t| !tab_ids.contains(&t.id));
        if guard.tabs.len() == before && !tab_ids.is_empty() {
            return Err("No matching tab to remove.".to_owned());
        }
        for (i, t) in guard.tabs.iter_mut().enumerate() {
            t.index = i;
        }
        Ok(())
    }

    fn reload_tab(&self, tab_id: u64, bypass_cache: bool) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.tabs.iter().any(|t| t.id == tab_id) {
            return Err(format!("No tab with id {tab_id}."));
        }
        guard.reloads.push((tab_id, bypass_cache));
        Ok(())
    }

    fn duplicate_tab(&self, tab_id: u64) -> Result<TabSnapshot, String> {
        let src = self
            .tab_by_id(tab_id)
            .ok_or_else(|| format!("No tab with id {tab_id}."))?;
        self.create_tab(TabCreateProps {
            url: src.url,
            active: Some(true),
            pinned: Some(src.pinned),
            index: Some(src.index + 1),
            window_id: Some(src.window_id),
        })
    }

    fn execute_script_in_tab(
        &self,
        tab_id: u64,
        injection: DynamicScriptInjection,
    ) -> Result<Vec<Value>, String> {
        let exec = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .script_executor
            .clone();
        if let Some(cb) = exec {
            return cb(tab_id, injection);
        }
        if self.tab_by_id(tab_id).is_none() {
            return Err(format!("No tab with id {tab_id}."));
        }
        Ok(vec![Value::Null])
    }

    fn insert_css_in_tab(&self, tab_id: u64, injection: CssInjection) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.tabs.iter().any(|t| t.id == tab_id) {
            return Err(format!("No tab with id {tab_id}."));
        }
        guard.injected_css.insert(
            (tab_id, injection.extension_id, injection.key),
            injection.css,
        );
        Ok(())
    }

    fn remove_css_in_tab(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        key: &str,
    ) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .injected_css
            .remove(&(tab_id, extension_id.clone(), key.to_owned()));
        Ok(())
    }

    fn send_message_to_tab(&self, tab_id: u64, message: ExtensionMessage) -> Result<Value, String> {
        let handler = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tab_message_handler
            .clone();
        match handler {
            Some(cb) => cb(tab_id, message),
            None => Err(format!(
                "Could not establish connection. Receiving end does not exist in tab {tab_id}."
            )),
        }
    }

    fn cookies_query(&self, filter: &CookieFilter) -> Result<Vec<CookieRecord>, String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let filter_url = filter.url.as_deref().and_then(|u| Url::parse(u).ok());
        Ok(guard
            .cookies
            .iter()
            .filter(|c| {
                if let Some(ref name) = filter.name
                    && c.name != *name
                {
                    return false;
                }
                if let Some(ref dom) = filter.domain
                    && !c.domain.eq_ignore_ascii_case(dom)
                {
                    return false;
                }
                if let Some(ref path) = filter.path
                    && c.path != *path
                {
                    return false;
                }
                if let Some(sec) = filter.secure
                    && c.secure != sec
                {
                    return false;
                }
                if let Some(ref u) = filter_url {
                    let host = u.host_str().unwrap_or("");
                    let d = c.domain.trim_start_matches('.');
                    let host_ok = host.eq_ignore_ascii_case(d) || host.ends_with(&format!(".{d}"));
                    if !host_ok || !u.path().starts_with(&c.path) {
                        return false;
                    }
                    if c.secure && u.scheme() != "https" {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect())
    }

    fn cookies_set(&self, details: CookieSetDetails) -> Result<CookieRecord, String> {
        let parsed = Url::parse(&details.url).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or("Cookie URL must include a host.")?
            .to_owned();
        let domain = details.domain.unwrap_or_else(|| host.clone());
        let host_only = !domain.starts_with('.');
        let record = CookieRecord {
            name: details.name.unwrap_or_default(),
            value: details.value.unwrap_or_default(),
            domain,
            host_only,
            path: details.path.unwrap_or_else(|| "/".to_owned()),
            secure: details.secure.unwrap_or(parsed.scheme() == "https"),
            http_only: details.http_only.unwrap_or(false),
            same_site: details
                .same_site
                .unwrap_or_else(|| "unspecified".to_owned()),
            session: details.expiration_date.is_none(),
            expiration_date: details.expiration_date,
            store_id: details.store_id.unwrap_or_else(|| "0".to_owned()),
        };
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.cookies.retain(|c| {
            !(c.name == record.name && c.domain == record.domain && c.path == record.path)
        });
        guard.cookies.push(record.clone());
        Ok(record)
    }

    fn cookies_remove(&self, url: &str, name: &str) -> Result<Option<(String, String)>, String> {
        let parsed = Url::parse(url).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        let host = parsed.host_str().unwrap_or("");
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.cookies.len();
        guard.cookies.retain(|c| {
            let d = c.domain.trim_start_matches('.');
            let host_ok = host.eq_ignore_ascii_case(d) || host.ends_with(&format!(".{d}"));
            !(c.name == name && host_ok)
        });
        Ok((guard.cookies.len() != before).then(|| (url.to_owned(), name.to_owned())))
    }

    fn on_action_changed(
        &self,
        extension_id: &ExtensionId,
        tab_id: Option<u64>,
        state: &ActionState,
    ) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actions
            .insert((extension_id.clone(), tab_id), state.clone());
    }

    fn on_context_menus_changed(&self, extension_id: &ExtensionId, items: &[ContextMenuItem]) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .menus
            .insert(extension_id.clone(), items.to_vec());
    }
}

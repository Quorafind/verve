//! Browser-level Chrome extension host integration, per-profile manager handle,
//! `chrome-extension://` DOM loader, and settings actions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use verve_dom::{LoadError, LoadRequest, LoadResult, Loader};
use verve_extensions::{
    ActionState, ContentScriptBundle, ContextMenuItem, CookieFilter, CookieRecord,
    CookieSetDetails, CssInjection, DnrEngine, DynamicScriptInjection, ExtensionHost, ExtensionId,
    ExtensionManager, ExtensionMessage, ExtensionSummary, HostToRenderer, RemoteVfsClient,
    RendererReply, ResourceQuota, SerializedI18nMessage, StorageChangedEvent, TabCreateProps,
    TabQuery, TabSnapshot, TabUpdateProps,
};

use crate::cookies::BrowserCookies;

/// Per-tab synchronous callback invoked when an extension sends a script/CSS/message command to a
/// live tab.
pub type TabExtensionDispatch =
    Arc<dyn Fn(HostToRenderer) -> Result<RendererReply, String> + Send + Sync>;

/// Per-tab asynchronous push callback for host -> renderer notifications (`Port`, `StorageChanged`).
pub type TabPushSink = Arc<dyn Fn(HostToRenderer) + Send + Sync>;

/// Startup metadata for an isolated `chrome-extension://<id>/...` page running inside an
/// extension-scoped renderer subprocess.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtensionPageStart {
    pub extension_id: ExtensionId,
    pub manifest_raw: Value,
    pub ui_locale: String,
    pub i18n_messages: BTreeMap<String, SerializedI18nMessage>,
    pub is_sandboxed: bool,
}

/// Pre-matched extension payload carried inside `ToPage::Start` so content scripts execute at the
/// true `document_start` hook before HTML parsing begins (zero commit-race).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InitialExtensions {
    pub url: String,
    pub bundles: Vec<ContentScriptBundle>,
    pub extension_page: Option<ExtensionPageStart>,
    #[serde(default)]
    pub has_active_dnr: bool,
}

/// Pending browser-UI command requested by an extension (e.g. `chrome.tabs.create`).
#[derive(Clone, Debug)]
pub enum ExtensionHostCommand {
    CreateTab(TabCreateProps),
    UpdateTab { tab_id: u64, props: TabUpdateProps },
    RemoveTabs(Vec<u64>),
    ReloadTab { tab_id: u64, bypass_cache: bool },
}

#[derive(Default)]
struct HostState {
    tabs: BTreeMap<u64, TabSnapshot>,
    dispatchers: BTreeMap<u64, TabExtensionDispatch>,
    push_sinks: BTreeMap<u64, TabPushSink>,
    next_synthetic_tab_id: u64,
    commands: Vec<ExtensionHostCommand>,
    actions: BTreeMap<(ExtensionId, Option<u64>), ActionState>,
    menus: BTreeMap<ExtensionId, Vec<ContextMenuItem>>,
    cookies: Option<BrowserCookies>,
}

/// [`ExtensionHost`] implementation backed by a profile's live tabs and [`BrowserCookies`].
#[derive(Clone, Default)]
pub struct BrowserExtensionHost {
    state: Arc<Mutex<HostState>>,
}

impl BrowserExtensionHost {
    fn new() -> Self {
        let host = Self::default();
        host.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_synthetic_tab_id = 10_000;
        host
    }

    pub(crate) fn bind_cookies(&self, cookies: BrowserCookies) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).cookies = Some(cookies);
    }

    /// Registers or updates a live tab snapshot and its renderer dispatcher.
    pub fn upsert_tab(&self, snapshot: TabSnapshot, dispatch: Option<TabExtensionDispatch>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = snapshot.id;
        guard.tabs.insert(id, snapshot);
        if let Some(cb) = dispatch {
            guard.dispatchers.insert(id, cb);
        }
    }

    /// Registers an asynchronous host -> renderer push sink (`Port`, `StorageChanged`) for `tab_id`.
    pub fn register_tab_push_sink(&self, tab_id: u64, sink: TabPushSink) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_sinks
            .insert(tab_id, sink);
    }

    /// Pushes an asynchronous extension command (`Port`, `StorageChanged`) to `tab_id`.
    pub fn push_to_tab(&self, tab_id: u64, cmd: HostToRenderer) {
        let sink = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_sinks
            .get(&tab_id)
            .cloned();
        if let Some(sink) = sink {
            sink(cmd);
        }
    }

    /// Broadcasts a `chrome.storage.onChanged` event to all live tabs.
    pub fn broadcast_storage_changed(&self, event: StorageChangedEvent) {
        let sinks: Vec<TabPushSink> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_sinks
            .values()
            .cloned()
            .collect();
        if sinks.is_empty() {
            return;
        }
        let cmd = HostToRenderer::StorageChanged(event);
        for sink in sinks {
            sink(cmd.clone());
        }
    }

    /// Removes a closed tab from the extension host view.
    pub fn remove_tab_entry(&self, tab_id: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tabs.remove(&tab_id);
        guard.dispatchers.remove(&tab_id);
        guard.push_sinks.remove(&tab_id);
    }

    /// Drains queued UI commands emitted by extension `chrome.tabs.*` calls.
    pub fn take_commands(&self) -> Vec<ExtensionHostCommand> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.commands)
    }
}

impl ExtensionHost for BrowserExtensionHost {
    fn query_tabs(&self, query: &TabQuery) -> Vec<TabSnapshot> {
        let tabs: Vec<TabSnapshot> = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tabs
            .values()
            .cloned()
            .collect();
        verve_extensions::host::filter_tabs(&tabs, query)
    }

    fn tab_by_id(&self, tab_id: u64) -> Option<TabSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tabs
            .get(&tab_id)
            .cloned()
    }

    fn create_tab(&self, props: TabCreateProps) -> Result<TabSnapshot, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = guard.next_synthetic_tab_id.max(1);
        guard.next_synthetic_tab_id = id + 1;
        let active = props.active.unwrap_or(true);
        if active {
            for tab in guard.tabs.values_mut() {
                tab.active = false;
            }
        }
        let snap = TabSnapshot {
            id,
            window_id: props.window_id.unwrap_or(1),
            index: props.index.unwrap_or(guard.tabs.len()),
            active,
            pinned: props.pinned.unwrap_or(false),
            status: "loading".to_owned(),
            url: props.url.clone(),
            title: Some("New Tab".to_owned()),
            width: 1280,
            height: 800,
            ..Default::default()
        };
        guard.tabs.insert(id, snap.clone());
        guard.commands.push(ExtensionHostCommand::CreateTab(props));
        Ok(snap)
    }

    fn update_tab(&self, tab_id: u64, props: TabUpdateProps) -> Result<TabSnapshot, String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if props.active == Some(true) {
            for tab in guard.tabs.values_mut() {
                tab.active = tab.id == tab_id;
            }
        }
        let snap = guard
            .tabs
            .get_mut(&tab_id)
            .ok_or_else(|| format!("No tab with id {tab_id}."))?;
        if let Some(ref url) = props.url {
            snap.url = Some(url.clone());
        }
        if let Some(pinned) = props.pinned {
            snap.pinned = pinned;
        }
        let out = snap.clone();
        guard
            .commands
            .push(ExtensionHostCommand::UpdateTab { tab_id, props });
        Ok(out)
    }

    fn remove_tabs(&self, tab_ids: &[u64]) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for id in tab_ids {
            guard.tabs.remove(id);
            guard.dispatchers.remove(id);
        }
        guard
            .commands
            .push(ExtensionHostCommand::RemoveTabs(tab_ids.to_vec()));
        Ok(())
    }

    fn reload_tab(&self, tab_id: u64, bypass_cache: bool) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.tabs.contains_key(&tab_id) {
            return Err(format!("No tab with id {tab_id}."));
        }
        guard.commands.push(ExtensionHostCommand::ReloadTab {
            tab_id,
            bypass_cache,
        });
        Ok(())
    }

    fn duplicate_tab(&self, tab_id: u64) -> Result<TabSnapshot, String> {
        let existing = self
            .tab_by_id(tab_id)
            .ok_or_else(|| format!("No tab with id {tab_id}."))?;
        self.create_tab(TabCreateProps {
            url: existing.url,
            active: Some(true),
            pinned: Some(existing.pinned),
            index: Some(existing.index + 1),
            window_id: Some(existing.window_id),
        })
    }

    fn execute_script_in_tab(
        &self,
        tab_id: u64,
        injection: DynamicScriptInjection,
    ) -> Result<Vec<Value>, String> {
        let dispatch = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dispatchers
            .get(&tab_id)
            .cloned()
            .ok_or_else(|| format!("Tab {tab_id} is not available for script execution."))?;
        match dispatch(HostToRenderer::ExecuteScript(injection))? {
            RendererReply::ScriptResults(res) => res,
            RendererReply::Error(e) => Err(e),
            _ => Ok(vec![Value::Null]),
        }
    }

    fn insert_css_in_tab(&self, tab_id: u64, injection: CssInjection) -> Result<(), String> {
        let dispatch = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dispatchers
            .get(&tab_id)
            .cloned()
            .ok_or_else(|| format!("Tab {tab_id} is not available for CSS injection."))?;
        match dispatch(HostToRenderer::InsertCss(injection))? {
            RendererReply::Error(e) => Err(e),
            _ => Ok(()),
        }
    }

    fn remove_css_in_tab(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        key: &str,
    ) -> Result<(), String> {
        let dispatch = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dispatchers
            .get(&tab_id)
            .cloned()
            .ok_or_else(|| format!("Tab {tab_id} is not available for CSS removal."))?;
        match dispatch(HostToRenderer::RemoveCss {
            extension_id: extension_id.clone(),
            key: key.to_owned(),
        })? {
            RendererReply::Error(e) => Err(e),
            _ => Ok(()),
        }
    }

    fn send_message_to_tab(&self, tab_id: u64, message: ExtensionMessage) -> Result<Value, String> {
        let (push, dispatch) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.push_sinks.get(&tab_id).cloned(),
                guard.dispatchers.get(&tab_id).cloned(),
            )
        };
        // Prefer the non-blocking `ToPage::Extension(0, ...)` push channel so bidirectional
        // `runtime.sendMessage` <-> `tabs.sendMessage` handshakes (such as Dark Reader's
        // `DOCUMENT_CONNECT` -> `ADD_DYNAMIC_THEME`) can never deadlock the background worker
        // against a renderer thread waiting on a runtime message reply.
        if let Some(sink) = push {
            sink(HostToRenderer::DeliverMessage(message));
            return Ok(Value::Null);
        }
        let dispatch = dispatch.ok_or_else(|| format!("Tab {tab_id} has no receiving end."))?;
        match dispatch(HostToRenderer::DeliverMessage(message))? {
            RendererReply::MessageReply(res) => res,
            RendererReply::Error(e) => Err(e),
            _ => Ok(Value::Null),
        }
    }

    fn cookies_query(&self, filter: &CookieFilter) -> Result<Vec<CookieRecord>, String> {
        let cookies = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cookies
            .clone();
        Ok(cookies
            .map(|jar| jar.query_extension_cookies(filter))
            .unwrap_or_default())
    }

    fn cookies_set(&self, details: CookieSetDetails) -> Result<CookieRecord, String> {
        let cookies = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cookies
            .clone()
            .ok_or("Profile cookie store unavailable.")?;
        cookies.set_extension_cookie(details)
    }

    fn cookies_remove(&self, url: &str, name: &str) -> Result<Option<(String, String)>, String> {
        let cookies = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cookies
            .clone()
            .ok_or("Profile cookie store unavailable.")?;
        cookies.remove_extension_cookie(url, name)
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

/// 两个前端在已有的页面唤醒中检查扩展预算。没有扩展时不启动线程，
/// 多窗口共享一个执行中的任务，上一轮失败或退出后仍可再次调度。
pub fn poll_extension_memory<'a>(
    due: &mut Instant,
    profiles: impl Iterator<Item = &'a BrowserCookies>,
) {
    static TASK: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
    let now = Instant::now();
    if now < *due {
        return;
    }
    let mut task = TASK.lock().unwrap_or_else(|e| e.into_inner());
    if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
        *due = now + Duration::from_secs(1);
        return;
    }
    *due = now + Duration::from_secs(5);
    let mut seen = std::collections::HashSet::new();
    let managers: Vec<_> = profiles
        .map(BrowserCookies::extensions)
        .filter(|ext| seen.insert(Arc::as_ptr(&ext.manager)) && !ext.is_empty())
        .map(BrowserExtensions::manager)
        .collect();
    if !managers.is_empty() {
        *task = std::thread::Builder::new()
            .name("verve-ext-mem-sweep".to_owned())
            .spawn(move || {
                for manager in managers {
                    let _ = manager.enforce_memory_limits();
                }
            })
            .ok();
    }
}

/// Per-profile Chrome extensions handle stored inside [`BrowserCookies`].
#[derive(Clone)]
pub struct BrowserExtensions {
    host: BrowserExtensionHost,
    manager: Arc<RwLock<ExtensionManager>>,
}

impl Default for BrowserExtensions {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserExtensions {
    /// Creates an in-memory per-profile extensions subsystem.
    pub fn new() -> Self {
        let host = BrowserExtensionHost::new();
        let manager =
            ExtensionManager::new(Arc::new(host.clone()), None, ResourceQuota::default(), None);
        let ext = Self {
            host,
            manager: Arc::new(RwLock::new(manager)),
        };
        ext.wire_manager(&ext.manager());
        ext
    }

    /// Opens persistent extension storage and loads saved extensions for `profile_dir`.
    pub fn open(&self, profile_dir: &Path, cookies: &BrowserCookies) -> Vec<String> {
        self.host.bind_cookies(cookies.clone());
        let manager = ExtensionManager::new(
            Arc::new(self.host.clone()),
            Some(profile_dir.to_path_buf()),
            ResourceQuota::default(),
            None,
        );
        self.wire_manager(&manager);
        let warnings = manager.load_persisted();
        *self.manager.write().unwrap_or_else(|e| e.into_inner()) = manager;
        warnings
    }

    fn wire_manager(&self, manager: &ExtensionManager) {
        #[cfg(feature = "renderer-process")]
        if let Some(exe) = crate::page_guest::process::executable() {
            manager.set_worker_executable(exe);
        }
        let host_ports = self.host.clone();
        manager.set_tab_port_sink(Arc::new(move |tab_id, _ext_id, packet| {
            host_ports.push_to_tab(tab_id, HostToRenderer::Port(packet));
        }));
        let host_storage = self.host.clone();
        manager.storage().subscribe(Arc::new(move |event| {
            host_storage.broadcast_storage_changed(event);
        }));
    }

    fn sync_worker_executable(&self, manager: &ExtensionManager) {
        #[cfg(feature = "renderer-process")]
        if let Some(exe) = crate::page_guest::process::executable() {
            manager.set_worker_executable(exe);
        }
        #[cfg(not(feature = "renderer-process"))]
        let _ = manager;
    }

    /// Binds live [`BrowserCookies`] for in-memory profiles.
    pub fn bind_cookies(&self, cookies: &BrowserCookies) {
        self.host.bind_cookies(cookies.clone());
    }

    /// Returns a clone of the active [`ExtensionManager`].
    pub fn manager(&self) -> ExtensionManager {
        self.manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the live [`BrowserExtensionHost`].
    pub fn host(&self) -> &BrowserExtensionHost {
        &self.host
    }

    /// Returns whether no Chrome extensions are currently installed (zero-overhead fast path).
    pub fn is_empty(&self) -> bool {
        self.manager().is_empty()
    }

    /// Lists installed Chrome extension summaries for Settings UI.
    pub fn summaries(&self) -> Vec<ExtensionSummary> {
        self.manager().list()
    }

    /// Returns the shared [`DnrEngine`] for request filtering.
    pub fn dnr(&self) -> DnrEngine {
        self.manager().dnr().clone()
    }

    /// Installs an extension from an unpacked directory, `.zip`, or `.crx` package.
    pub fn install_from_path(&self, path: &Path) -> Result<ExtensionSummary, String> {
        let mgr = self.manager();
        self.sync_worker_executable(&mgr);
        mgr.install_from_path(path)
    }

    /// Builds the pre-matched [`InitialExtensions`] payload sent in `ToPage::Start` before the
    /// renderer begins parsing HTML.
    pub fn initial_for_url(&self, raw_url: &str) -> InitialExtensions {
        self.initial_for_frame(raw_url, false, verve_dom::SandboxFlags::NONE)
    }

    /// Frame-aware variant of [`Self::initial_for_url`]. Subframes never receive privileged
    /// `chrome-extension://` page APIs or `all_frames: false` content scripts, and opaque-origin
    /// sandboxed subframes receive no content-script injection.
    pub fn initial_for_frame(
        &self,
        raw_url: &str,
        is_subframe: bool,
        sandbox: verve_dom::SandboxFlags,
    ) -> InitialExtensions {
        let has_active_dnr = !self.is_empty() && self.dnr().compiled_rule_count() > 0;
        let Ok(parsed) = Url::parse(raw_url) else {
            return InitialExtensions {
                has_active_dnr,
                ..Default::default()
            };
        };
        if parsed.scheme() == "chrome-extension" {
            if is_subframe {
                // Subframes MUST NOT receive privileged `extension_page` handles or unrestricted
                // VFS access; `web_accessible_resources` subframes go through the host net gateway.
                return InitialExtensions {
                    url: raw_url.to_owned(),
                    bundles: Vec::new(),
                    extension_page: None,
                    has_active_dnr,
                };
            }
            let page = parsed
                .host_str()
                .and_then(|h| ExtensionId::parse(h).ok())
                .and_then(|id| self.manager().context_of(&id))
                .map(|ctx| {
                    let rel = parsed.path().trim_start_matches('/');
                    let is_sandboxed = ctx
                        .manifest
                        .sandbox_pages
                        .iter()
                        .any(|p| p.trim_start_matches('/') == rel);
                    ExtensionPageStart {
                        extension_id: ctx.id.clone(),
                        manifest_raw: ctx.manifest.raw.clone(),
                        ui_locale: ctx.i18n.ui_language().to_owned(),
                        i18n_messages: ctx.i18n.resolved_messages(),
                        is_sandboxed,
                    }
                });
            return InitialExtensions {
                url: raw_url.to_owned(),
                bundles: Vec::new(),
                extension_page: page,
                has_active_dnr,
            };
        }
        if self.is_empty() || (is_subframe && !sandbox.allows_same_origin()) {
            return InitialExtensions {
                url: raw_url.to_owned(),
                bundles: Vec::new(),
                extension_page: None,
                has_active_dnr,
            };
        }
        let bundles = self
            .content_scripts_for_frame(&parsed, is_subframe)
            .into_iter()
            .map(|(b, _)| b)
            .collect();
        InitialExtensions {
            url: raw_url.to_owned(),
            bundles,
            extension_page: None,
            has_active_dnr,
        }
    }

    /// Creates a [`verve_dom::Loader`] backed by a remote host VFS RPC client strictly scoped to
    /// one extension ID (used inside isolated `chrome-extension://` renderer subprocesses).
    pub fn remote_dom_loader(
        extension_id: ExtensionId,
        client: Arc<dyn RemoteVfsClient>,
    ) -> Box<dyn Loader> {
        Box::new(RemoteExtensionDomLoader {
            extension_id,
            client,
        })
    }

    /// Enables or disables an installed extension.
    pub fn set_enabled(&self, id: &ExtensionId, enabled: bool) -> Result<(), String> {
        self.manager().set_enabled(id, enabled)
    }

    /// Uninstalls an extension.
    pub fn uninstall(&self, id: &ExtensionId) -> Result<(), String> {
        self.manager().uninstall(id)
    }

    /// Returns matching content-script bundles and live contexts for a top-level `url`.
    pub fn content_scripts_for_url(
        &self,
        url: &Url,
    ) -> Vec<(
        ContentScriptBundle,
        Arc<verve_extensions::api::bridge::ExtensionContext>,
    )> {
        self.content_scripts_for_frame(url, false)
    }

    /// Returns matching content-script bundles for `url`, filtering to `all_frames: true` when
    /// `is_subframe` is set.
    pub fn content_scripts_for_frame(
        &self,
        url: &Url,
        is_subframe: bool,
    ) -> Vec<(
        ContentScriptBundle,
        Arc<verve_extensions::api::bridge::ExtensionContext>,
    )> {
        let mgr = self.manager();
        if mgr.is_empty() {
            return Vec::new();
        }
        mgr.content_scripts_for_frame(url, is_subframe)
    }

    /// Returns whether `url` points to an installed, enabled extension.
    pub fn is_enabled_extension_url(&self, raw_url: &str) -> bool {
        let Ok(parsed) = Url::parse(raw_url) else {
            return false;
        };
        if parsed.scheme() != "chrome-extension" {
            return false;
        }
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let Ok(id) = ExtensionId::parse(host) else {
            return false;
        };
        self.manager().context_of(&id).is_some()
    }

    /// Creates a [`verve_dom::Loader`] serving `chrome-extension://` resources with
    /// `web_accessible_resources` enforcement.
    pub fn dom_loader(&self) -> Box<dyn Loader> {
        Box::new(ExtensionDomLoader {
            extensions: self.clone(),
        })
    }
}

struct RemoteExtensionDomLoader {
    extension_id: ExtensionId,
    client: Arc<dyn RemoteVfsClient>,
}

impl Loader for RemoteExtensionDomLoader {
    fn handles(&self, scheme: &str) -> bool {
        scheme == "chrome-extension"
    }

    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let host = request.url.host_str().unwrap_or("");
        if !host.eq_ignore_ascii_case(self.extension_id.as_str()) {
            done(LoadResult {
                status: 403,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -10,
                    description: "ERR_ACCESS_DENIED".to_owned(),
                }),
            });
            return;
        }
        let rel = request.url.path().trim_start_matches('/');
        let result = match self.client.read_bytes(rel) {
            Ok(bytes) => {
                let mime = verve_browser_components::mime::of_path(Path::new(rel));
                LoadResult {
                    status: 200,
                    url: request.url,
                    mime: Some(mime.to_owned()),
                    headers: vec![("content-type".to_owned(), mime.to_owned())],
                    body: Ok(bytes),
                }
            }
            Err(_) => LoadResult {
                status: 404,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".to_owned(),
                }),
            },
        };
        done(result);
    }
}

struct ExtensionDomLoader {
    extensions: BrowserExtensions,
}

impl Loader for ExtensionDomLoader {
    fn handles(&self, scheme: &str) -> bool {
        scheme == "chrome-extension"
    }

    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let mgr = self.extensions.manager();
        let outcome = mgr.serve_extension_url(&request.url, request.initiator.as_ref(), None);
        let result = match outcome {
            Ok(served) => LoadResult {
                status: served.status,
                url: request.url,
                mime: Some(served.mime.to_owned()),
                headers: vec![("content-type".to_owned(), served.mime.to_owned())],
                body: Ok(served.bytes),
            },
            Err(verve_extensions::SandboxError::PermissionDenied { .. }) => LoadResult {
                status: 403,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -10,
                    description: "ERR_ACCESS_DENIED".to_owned(),
                }),
            },
            Err(_) => LoadResult {
                status: 404,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".to_owned(),
                }),
            },
        };
        done(result);
    }
}

/// Settings UI mutation for Chrome extensions (`verve://settings/extensions`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionChange {
    LoadUnpacked(PathBuf),
    LoadPackage(PathBuf),
    Toggle(ExtensionId, bool),
    Remove(ExtensionId),
}

impl ExtensionChange {
    /// Applies the change on a background worker thread and returns a user-facing status note.
    pub fn apply(self, extensions: &BrowserExtensions) -> Result<&'static str, String> {
        match self {
            Self::LoadUnpacked(path) => {
                extensions.install_from_path(&path)?;
                Ok("Chrome extension loaded. Reload matching pages to inject content scripts.")
            }
            Self::LoadPackage(path) => {
                extensions.install_from_path(&path)?;
                Ok("Chrome extension package installed. Reload matching pages to apply.")
            }
            Self::Toggle(id, enabled) => {
                extensions.set_enabled(&id, enabled)?;
                Ok(if enabled {
                    "Extension enabled."
                } else {
                    "Extension disabled."
                })
            }
            Self::Remove(id) => {
                extensions.uninstall(&id)?;
                Ok("Extension removed.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use verve::isolate::Guest;
    use verve_layout::HeadlessMeasurer;

    use super::*;
    use crate::page_guest::{PageConfig, WebPageGuest};
    use crate::protection::Settings as Rules;
    use crate::shell::default_browser::DefaultBrowser;
    use crate::shell::preferences::{Action, Change, Preferences, controls};
    use crate::url_bar::InternalPage;
    use crate::workspace::Workspace;

    fn make_guest(cookies: &BrowserCookies) -> WebPageGuest {
        WebPageGuest::new(PageConfig {
            viewport: (800., 600.),
            scale: 1.,
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: cookies.clone(),
            remote_fonts: false,
            frame_waker: None,
            live_videos: None,
        })
    }

    fn write_sample_extension(dir: &Path) {
        fs::write(
            dir.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "Browser Integration Ext",
                "version": "1.0.0",
                "description": "Tests Verve browser integration",
                "permissions": ["storage", "cookies", "declarativeNetRequest", "scripting"],
                "host_permissions": ["https://site.test/*"],
                "background": { "service_worker": "sw.js" },
                "options_ui": { "page": "options.html", "open_in_tab": true },
                "content_scripts": [{
                    "matches": ["https://site.test/*"],
                    "js": ["content.js"],
                    "css": ["content.css"],
                    "run_at": "document_end"
                }],
                "declarative_net_request": {
                    "rule_resources": [{
                        "id": "main_rules",
                        "enabled": true,
                        "path": "rules.json"
                    }]
                }
            }"#,
        )
        .unwrap();
        fs::write(
            dir.join("sw.js"),
            r#"
            chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
                if (msg && msg.ask === "ping") sendResponse({ ok: true, id: chrome.runtime.id });
            });
            "#,
        )
        .unwrap();
        fs::write(
            dir.join("content.js"),
            r#"
            window.extPrivate = "hidden";
            chrome.runtime.sendMessage({ ask: "ping" }, (resp) => {
                const el = document.getElementById("status");
                if (el && resp && resp.ok) el.textContent = "ext:" + resp.id;
            });
            "#,
        )
        .unwrap();
        fs::write(dir.join("content.css"), "#ad { display: none !important; }").unwrap();
        fs::write(
            dir.join("options.html"),
            r#"<!doctype html><html><body><p id="opt">init</p><script>
                let evalBlocked = false;
                try { eval("1+1"); } catch (e) { evalBlocked = true; }
                document.getElementById("opt").textContent = chrome.runtime.id + ":" + evalBlocked;
            </script></body></html>"#,
        )
        .unwrap();
        fs::write(
            dir.join("rules.json"),
            r#"[{"id": 1, "priority": 1, "action": {"type": "block"}, "condition": {"urlFilter": "||blocked-by-ext.test^"}}]"#,
        )
        .unwrap();
    }

    #[test]
    fn browser_guest_injects_isolated_content_scripts_loads_extension_pages_and_bridges_cookies() {
        let ext_dir = tempfile::tempdir().unwrap();
        write_sample_extension(ext_dir.path());

        let cookies = BrowserCookies::new();
        cookies.extensions().bind_cookies(&cookies);
        let summary = cookies
            .extensions()
            .install_from_path(ext_dir.path())
            .unwrap();

        // 1. Web page gets content script CSS + isolated world JS + background messaging.
        let mut guest = make_guest(&cookies);
        guest.load_test_html(
            "https://site.test/article",
            r#"<!doctype html><div id="ad" style="display:block">ad</div><p id="status">plain</p>"#,
        );
        guest.tick();
        assert_eq!(
            guest
                .eval_string("getComputedStyle(document.getElementById('ad')).display")
                .as_deref(),
            Ok("none")
        );
        assert_eq!(
            guest
                .eval_string("document.getElementById('status').textContent")
                .as_deref(),
            Ok(format!("ext:{}", summary.id).as_str())
        );
        // Page main world must not see extension globals or `chrome`.
        assert_eq!(
            guest
                .eval_string("typeof window.extPrivate + ':' + typeof window.chrome")
                .as_deref(),
            Ok("undefined:undefined")
        );

        // 2. chrome-extension:// options page loads via ExtensionDomLoader with MV3 CSP + chrome.*.
        let mut opt_guest = make_guest(&cookies);
        opt_guest.load_url(&summary.id.url_for("options.html"));
        opt_guest.tick();
        assert_eq!(
            opt_guest
                .eval_string("document.getElementById('opt').textContent")
                .as_deref(),
            Ok(format!("{}:true", summary.id).as_str())
        );

        // 3. chrome.cookies directly reads/writes BrowserCookies for the profile.
        let cookie_val = cookies
            .extensions()
            .manager()
            .eval_background(
                &summary.id,
                "cookie-bridge",
                r#"(() => {
                    let read = null;
                    chrome.cookies.set({ url: "https://site.test/", name: "verve_ext", value: "v1" }, () => {
                        chrome.cookies.get({ url: "https://site.test/", name: "verve_ext" }, (c) => { read = c && c.value; });
                    });
                    return read;
                })()"#,
            )
            .unwrap();
        assert_eq!(cookie_val, serde_json::json!("v1"));
        assert!(
            verve_dom::CookieBackend::get(&cookies, "https://site.test/").contains("verve_ext=v1")
        );

        // 4. DNR filter from Chrome extension blocks matching URLs.
        let dnr_filter = cookies.extensions().dnr().as_request_filter();
        assert!(dnr_filter.blocks(
            &Url::parse("https://blocked-by-ext.test/track.js").unwrap(),
            verve::browser_net::ResourceType::Script
        ));
    }

    #[test]
    fn settings_extensions_rows_preserve_rule_pack_indices_and_manage_chrome_extensions() {
        let ext_dir = tempfile::tempdir().unwrap();
        write_sample_extension(ext_dir.path());

        let cookies = BrowserCookies::new();
        let workspace = Workspace::default();
        let mut rules = Rules::default();
        rules
            .plugins
            .push(crate::protection::Plugin::parse("First", "||first.test^").unwrap());

        ExtensionChange::LoadUnpacked(ext_dir.path().to_path_buf())
            .apply(cookies.extensions())
            .unwrap();
        let summaries = cookies.extensions().summaries();
        assert_eq!(summaries.len(), 1);
        let id = summaries[0].id.clone();

        let prefs = Preferences {
            workspace: &workspace,
            writable: true,
            locations: None,
            rules: Some(&rules),
            extensions: summaries,
            counts: Default::default(),
            site: None,
            exceptions_page: 0,
            confirm: None,
            default_browser: DefaultBrowser::Unavailable,
        };
        let rows = prefs.rows(InternalPage::Extensions);
        let actions: Vec<&Action> = controls(&rows).map(|(_, a)| a).collect();
        // Existing rule-pack control indices stay untouched!
        assert_eq!(actions[0], &Action::Import);
        assert_eq!(actions[1], &Action::Rule(Change::Remove(0)));
        assert_eq!(actions[2], &Action::Rule(Change::Toggle(0)));
        // Chrome extension controls follow cleanly below.
        assert!(actions.contains(&&Action::LoadUnpackedExtension));
        assert!(actions.contains(&&Action::LoadExtensionPackage));
        assert!(actions.contains(&&Action::Extension(ExtensionChange::Remove(id.clone()))));

        ExtensionChange::Toggle(id.clone(), false)
            .apply(cookies.extensions())
            .unwrap();
        assert!(!cookies.extensions().summaries()[0].enabled);

        ExtensionChange::Remove(id)
            .apply(cookies.extensions())
            .unwrap();
        assert!(cookies.extensions().is_empty());
    }

    #[test]
    fn live_tab_session_binds_real_extension_dispatcher_for_scripting() {
        let ext_dir = tempfile::tempdir().unwrap();
        write_sample_extension(ext_dir.path());
        let cookies = BrowserCookies::new();
        cookies.extensions().bind_cookies(&cookies);
        let summary = cookies
            .extensions()
            .install_from_path(ext_dir.path())
            .unwrap();

        let tab = crate::page_guest::TabSession::new(crate::page_guest::TabInit {
            id: 55,
            url: "https://site.test/page".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: cookies.clone(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        });
        assert!(cookies.extensions().host().tab_by_id(55).is_some());

        let result = cookies
            .extensions()
            .manager()
            .eval_background(
                &summary.id,
                "exec-live-tab",
                r#"(() => {
                    let out = null;
                    chrome.scripting.executeScript(
                        { target: { tabId: 55 }, func: () => 20 + 22 },
                        (res) => { out = res; }
                    );
                    return out;
                })()"#,
            )
            .unwrap();
        assert_eq!(result[0]["result"], serde_json::json!(42));

        drop(tab);
    }

    #[test]
    fn tabs_opened_before_first_extension_install_still_receive_extension_commands() {
        let ext_dir = tempfile::tempdir().unwrap();
        write_sample_extension(ext_dir.path());
        let cookies = BrowserCookies::new();
        cookies.extensions().bind_cookies(&cookies);
        assert!(cookies.extensions().is_empty());

        // Open tab BEFORE any extension is installed.
        let tab = crate::page_guest::TabSession::new(crate::page_guest::TabInit {
            id: 77,
            url: "https://site.test/preexisting".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: cookies.clone(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        });
        assert!(cookies.extensions().host().tab_by_id(77).is_some());

        // Now install the first extension — the existing tab must immediately be visible and scriptable.
        let summary = cookies
            .extensions()
            .install_from_path(ext_dir.path())
            .unwrap();
        let result = cookies
            .extensions()
            .manager()
            .eval_background(
                &summary.id,
                "exec-preexisting-tab",
                r#"(() => {
                    let out = null;
                    chrome.tabs.query({}, (tabs) => {
                        if (tabs.some((t) => t.id === 77)) {
                            chrome.scripting.executeScript(
                                { target: { tabId: 77 }, func: () => 100 + 23 },
                                (res) => { out = res; }
                            );
                        }
                    });
                    return out;
                })()"#,
            )
            .unwrap();
        assert_eq!(result[0]["result"], serde_json::json!(123));

        drop(tab);
        assert!(cookies.extensions().host().tab_by_id(77).is_none());
    }
}

//! Per-profile extension lifecycle manager ([`ExtensionManager`]).
//!
//! Coordinates installed extensions, persistent profile registry (`extensions.json`),
//! background isolate spawning/reloading/watchdog sweeps, content-script matching and bundle
//! preparation, cross-context message & port routing, `chrome-extension://` URL serving,
//! declarativeNetRequest rulesets, and `webRequest` event dispatching.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use verve::browser_net::ResourceType;

use crate::api::bridge::{ActionStore, ExtensionContext, MessageRouter};
use crate::dnr::{DnrDecision, DnrEngine, StaticRulesetSpec};
use crate::host::{ExtensionHost, InMemoryExtensionHost};
use crate::i18n::I18nCatalog;
use crate::id::ExtensionId;
use crate::ipc::{
    ActionState, ContentScriptBundle, ContextMenuClickInfo, ContextMenuItem, ExtensionMessage,
    MessageSender, PortDescriptor, PortPacket, TabSnapshot, WebRequestBlockingResponse,
    WebRequestDetails,
};
use crate::manifest::{Manifest, ManifestVersion};
use crate::match_pattern::MatchPattern;
use crate::memory::{ExtensionMemoryState, build_content_bundle, build_extension_summary};
use crate::package::{LoadedPackage, PackageFormat, load_package};
use crate::sandbox::background::{BackgroundEvent, BackgroundIsolate};
use crate::sandbox::worker_process::ExtensionWorkerProcess;
use crate::sandbox::{
    ExtensionVfs, ResourceQuota, SandboxContextKind, SandboxError, SandboxMetrics,
    SandboxMetricsSnapshot, SandboxPolicy, ServedResource,
};
use crate::storage::{ExtensionStorage, StorageChangedEvent};

/// Summary record suitable for browser Settings UI (`verve://settings/extensions`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionSummary {
    pub id: ExtensionId,
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: ManifestVersion,
    pub enabled: bool,
    pub permissions: Vec<String>,
    pub host_permissions: Vec<String>,
    pub has_background: bool,
    pub has_popup: bool,
    pub options_url: Option<String>,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub memory_limit_bytes: u64,
    #[serde(default)]
    pub worker_suspended: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedEntry {
    id: ExtensionId,
    root: PathBuf,
    enabled: bool,
    format: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedRegistry {
    version: u32,
    extensions: Vec<PersistedEntry>,
}

pub(crate) enum BackgroundRuntime {
    InProcess(BackgroundIsolate),
    OutOfProcess(ExtensionWorkerProcess),
}

impl BackgroundRuntime {
    pub(crate) fn is_out_of_process(&self) -> bool {
        matches!(self, Self::OutOfProcess(_))
    }

    pub(crate) fn worker_memory_bytes(&self) -> (u64, u64) {
        match self {
            Self::InProcess(iso) => {
                let h = iso.heap_live_bytes();
                (h, h)
            }
            Self::OutOfProcess(proc) => (proc.memory_bytes().unwrap_or(0), 0),
        }
    }

    pub(crate) fn compact_memory(
        &self,
        aggressive: bool,
    ) -> Result<(u64, Option<u64>), SandboxError> {
        match self {
            Self::InProcess(iso) => {
                let (_, after) = iso.compact_memory(aggressive)?;
                Ok((after, None))
            }
            Self::OutOfProcess(proc) => proc.compact_memory(aggressive),
        }
    }

    fn pid(&self) -> Option<u32> {
        match self {
            Self::InProcess(_) => None,
            Self::OutOfProcess(proc) => Some(proc.pid()),
        }
    }

    fn eval_with_timeout(
        &self,
        label: &str,
        source: &str,
        timeout: std::time::Duration,
    ) -> Result<Value, SandboxError> {
        match self {
            Self::InProcess(iso) => iso.eval_with_timeout(label, source, timeout),
            Self::OutOfProcess(proc) => proc.eval_with_timeout(label, source, timeout),
        }
    }

    fn deliver_message(&self, msg: ExtensionMessage) -> Result<Value, String> {
        match self {
            Self::InProcess(iso) => iso.deliver_message(msg),
            Self::OutOfProcess(proc) => proc.deliver_message(msg),
        }
    }

    fn take_events(&self) -> Vec<BackgroundEvent> {
        match self {
            Self::InProcess(iso) => iso.take_events(),
            Self::OutOfProcess(_) => Vec::new(),
        }
    }

    fn deliver_port(&self, packet: PortPacket) {
        match self {
            Self::InProcess(iso) => iso.deliver_port(packet),
            Self::OutOfProcess(proc) => proc.deliver_port(packet),
        }
    }

    fn emit_event(&self, event_name: &str, args: Vec<Value>) {
        match self {
            Self::InProcess(iso) => iso.emit_event(event_name, args),
            Self::OutOfProcess(proc) => proc.emit_event(event_name, args),
        }
    }

    fn emit_storage_changed(&self, event: StorageChangedEvent) {
        match self {
            Self::InProcess(iso) => iso.emit_storage_changed(event),
            Self::OutOfProcess(proc) => proc.emit_storage_changed(event),
        }
    }

    fn emit_action_clicked(&self, tab: TabSnapshot) {
        match self {
            Self::InProcess(iso) => iso.emit_action_clicked(tab),
            Self::OutOfProcess(proc) => proc.emit_action_clicked(tab),
        }
    }

    fn emit_context_menu_clicked(&self, info: ContextMenuClickInfo, tab: Option<TabSnapshot>) {
        match self {
            Self::InProcess(iso) => iso.emit_context_menu_clicked(info, tab),
            Self::OutOfProcess(proc) => proc.emit_context_menu_clicked(info, tab),
        }
    }

    fn dispatch_web_request(
        &self,
        event_name: &str,
        details: WebRequestDetails,
        blocking: bool,
    ) -> WebRequestBlockingResponse {
        match self {
            Self::InProcess(iso) => iso.dispatch_web_request(event_name, details, blocking),
            Self::OutOfProcess(proc) => proc.dispatch_web_request(event_name, details, blocking),
        }
    }

    fn check_watchdog(&self) -> bool {
        match self {
            Self::InProcess(iso) => iso.check_watchdog(),
            Self::OutOfProcess(proc) => !proc.is_alive(),
        }
    }

    pub(crate) fn terminate(&self) {
        match self {
            Self::InProcess(iso) => iso.interrupt_and_stop(),
            Self::OutOfProcess(proc) => proc.terminate(),
        }
    }
}

pub(crate) struct ManagedExtension {
    pub(crate) id: ExtensionId,
    pub(crate) root: PathBuf,
    pub(crate) format: PackageFormat,
    pub(crate) enabled: bool,
    pub(crate) context: Arc<ExtensionContext>,
    pub(crate) background: Option<Arc<BackgroundRuntime>>,
    pub(crate) memory: ExtensionMemoryState,
}

struct RegistrationSpec {
    id: ExtensionId,
    root: PathBuf,
    format: PackageFormat,
    manifest: Manifest,
    vfs: ExtensionVfs,
    i18n: Arc<I18nCatalog>,
    enabled: bool,
}

/// Callback invoked when a port packet targets a browser tab (delivered over IPC to renderer).
pub type TabPortSink = Arc<dyn Fn(u64, ExtensionId, PortPacket) + Send + Sync>;

struct PortRoute {
    extension_id: ExtensionId,
    /// `Some(tab_id)` if the port connects to a tab's content script.
    tab_id: Option<u64>,
}

pub(crate) struct ManagerInner {
    profile_dir: Option<PathBuf>,
    pub(crate) quota: ResourceQuota,
    host: Arc<dyn ExtensionHost>,
    pub(crate) storage: ExtensionStorage,
    pub(crate) dnr: DnrEngine,
    transport: Option<Arc<dyn verve::transport::Transport>>,
    worker_executable: RwLock<Option<(PathBuf, Vec<String>)>>,
    pub(crate) extensions: RwLock<BTreeMap<ExtensionId, ManagedExtension>>,
    ports: Mutex<HashMap<u64, PortRoute>>,
    tab_port_sink: RwLock<Option<TabPortSink>>,
    next_request_id: AtomicU64,
    next_port_id: Arc<AtomicU64>,
}

/// Top-level extension subsystem handle (cheaply cloneable via `Arc`).
#[derive(Clone)]
pub struct ExtensionManager {
    pub(crate) inner: Arc<ManagerInner>,
}

struct ManagerRouter {
    weak: Weak<ManagerInner>,
}

impl MessageRouter for ManagerRouter {
    fn send_runtime_message(
        &self,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        let Some(inner) = self.weak.upgrade() else {
            return Err("Extension manager has been shut down.".to_owned());
        };
        let mgr = ExtensionManager { inner };
        mgr.route_runtime_message(target, sender, payload)
    }

    fn send_tab_message(
        &self,
        extension_id: &ExtensionId,
        tab_id: u64,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        let Some(inner) = self.weak.upgrade() else {
            return Err("Extension manager has been shut down.".to_owned());
        };
        let request_id = inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        let msg = ExtensionMessage {
            request_id,
            extension_id: extension_id.clone(),
            sender,
            payload,
        };
        inner.host.send_message_to_tab(tab_id, msg)
    }

    fn open_port(&self, target_tab: Option<u64>, descriptor: PortDescriptor) -> Result<(), String> {
        let Some(inner) = self.weak.upgrade() else {
            return Err("Extension manager has been shut down.".to_owned());
        };
        let port_id = descriptor.port_id;
        let ext_id = descriptor.extension_id.clone();
        inner
            .ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                port_id,
                PortRoute {
                    extension_id: ext_id.clone(),
                    tab_id: target_tab,
                },
            );
        let packet = PortPacket::Connect(Box::new(descriptor));
        if let Some(tab_id) = target_tab {
            if let Some(sink) = inner
                .tab_port_sink
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                sink(tab_id, ext_id, packet);
            }
            return Ok(());
        }
        let exts = inner.extensions.read().unwrap_or_else(|e| e.into_inner());
        let Some(ext) = exts.get(&ext_id).filter(|e| e.enabled) else {
            return Err(format!("Extension '{ext_id}' is not enabled."));
        };
        if let Some(bg) = &ext.background {
            bg.deliver_port(packet);
        }
        Ok(())
    }

    fn post_port_message(&self, packet: PortPacket) -> Result<(), String> {
        let Some(inner) = self.weak.upgrade() else {
            return Err("Extension manager has been shut down.".to_owned());
        };
        let port_id = match &packet {
            PortPacket::Connect(d) => d.port_id,
            PortPacket::Message { port_id, .. } | PortPacket::Disconnect { port_id } => *port_id,
        };
        let route = {
            let mut ports = inner.ports.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(packet, PortPacket::Disconnect { .. }) {
                ports.remove(&port_id)
            } else {
                ports.get(&port_id).map(|r| PortRoute {
                    extension_id: r.extension_id.clone(),
                    tab_id: r.tab_id,
                })
            }
        };
        let Some(route) = route else {
            return Ok(());
        };
        if let Some(tab_id) = route.tab_id {
            if let Some(sink) = inner
                .tab_port_sink
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                sink(tab_id, route.extension_id, packet);
            }
            return Ok(());
        }
        let exts = inner.extensions.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = exts.get(&route.extension_id).filter(|e| e.enabled)
            && let Some(bg) = &ext.background
        {
            bg.deliver_port(packet);
        }
        Ok(())
    }

    fn reload_extension(&self, extension_id: &ExtensionId) {
        if let Some(inner) = self.weak.upgrade() {
            let mgr = ExtensionManager { inner };
            let _ = mgr.reload(extension_id);
        }
    }
}

impl ExtensionManager {
    /// Creates a new extension manager backed by `host` and optional persistent `profile_dir`.
    pub fn new(
        host: Arc<dyn ExtensionHost>,
        profile_dir: Option<PathBuf>,
        quota: ResourceQuota,
        transport: Option<Arc<dyn verve::transport::Transport>>,
    ) -> Self {
        let storage = match &profile_dir {
            Some(dir) => ExtensionStorage::persistent(dir.join("extensions").join("storage")),
            None => ExtensionStorage::in_memory(),
        };
        storage.set_hard_memory_cap(quota.max_extension_memory_bytes);
        let inner = Arc::new(ManagerInner {
            profile_dir,
            quota,
            host,
            storage: storage.clone(),
            dnr: DnrEngine::new(),
            transport,
            worker_executable: RwLock::default(),
            extensions: RwLock::default(),
            ports: Mutex::default(),
            tab_port_sink: RwLock::default(),
            next_request_id: AtomicU64::new(0),
            next_port_id: Arc::new(AtomicU64::new(0)),
        });
        let weak = Arc::downgrade(&inner);
        storage.subscribe(Arc::new(move |event: StorageChangedEvent| {
            if let Some(inner) = weak.upgrade() {
                let exts = inner.extensions.read().unwrap_or_else(|e| e.into_inner());
                if let Some(ext) = exts.get(&event.extension_id).filter(|e| e.enabled)
                    && let Some(bg) = &ext.background
                {
                    bg.emit_storage_changed(event);
                }
            }
        }));
        Self { inner }
    }

    /// Creates an in-memory manager with [`InMemoryExtensionHost`] for tests.
    pub fn in_memory() -> (Self, InMemoryExtensionHost) {
        let host = InMemoryExtensionHost::new();
        let mgr = Self::new(Arc::new(host.clone()), None, ResourceQuota::default(), None);
        (mgr, host)
    }

    /// Registers a sink used to forward port packets destined for a specific browser tab.
    pub fn set_tab_port_sink(&self, sink: TabPortSink) {
        *self
            .inner
            .tab_port_sink
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Configures the executable used to spawn OS-sandboxed `--verve-extension` background worker
    /// subprocesses. When unset, extensions run in in-process isolated threads.
    pub fn set_worker_executable(&self, executable: PathBuf) {
        *self
            .inner
            .worker_executable
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((executable, Vec::new()));
    }

    /// Configures a worker executable with leading CLI arguments (for harness-based subprocess
    /// tests).
    pub fn set_worker_executable_with_args(&self, executable: PathBuf, prefix_args: Vec<String>) {
        *self
            .inner
            .worker_executable
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((executable, prefix_args));
    }

    /// Returns the OS PID of an extension's out-of-process background worker, if running remotely.
    pub fn background_pid(&self, id: &ExtensionId) -> Option<u32> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id)?.background.as_ref()?.pid()
    }

    pub(crate) fn spawn_background(
        &self,
        context: Arc<ExtensionContext>,
        reason: Option<&str>,
    ) -> Result<Arc<BackgroundRuntime>, String> {
        let worker_cfg = self
            .inner
            .worker_executable
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((exe, prefix)) = worker_cfg {
            let refs: Vec<&str> = prefix.iter().map(String::as_str).collect();
            let proc = ExtensionWorkerProcess::spawn_with_prefix_args(&exe, &refs, context, reason)
                .map_err(|e| e.to_string())?;
            return Ok(Arc::new(BackgroundRuntime::OutOfProcess(proc)));
        }
        let iso = BackgroundIsolate::spawn(context, self.inner.transport.clone(), reason)
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(BackgroundRuntime::InProcess(iso)))
    }

    /// Returns the shared [`DnrEngine`] (can be bridged into Verve's [`verve::browser_net::RequestFilter`]).
    pub fn dnr(&self) -> &DnrEngine {
        &self.inner.dnr
    }

    /// Returns the shared [`ExtensionStorage`].
    pub fn storage(&self) -> &ExtensionStorage {
        &self.inner.storage
    }

    /// Returns whether no extensions are currently installed (fast-path check for hot loops).
    pub fn is_empty(&self) -> bool {
        self.inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Loads previously installed extensions from `<profile_dir>/extensions/registry.json`.
    pub fn load_persisted(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let Some(dir) = &self.inner.profile_dir else {
            return warnings;
        };
        let path = dir.join("extensions").join("registry.json");
        let Ok(text) = fs::read_to_string(&path) else {
            return warnings;
        };
        let reg: PersistedRegistry = match serde_json::from_str(&text) {
            Ok(r) => r,
            Err(e) => {
                warnings.push(format!("Could not read extension registry: {e}"));
                return warnings;
            }
        };
        for entry in reg.extensions {
            if !entry.root.is_dir() {
                warnings.push(format!("Missing extension folder for {}", entry.id));
                continue;
            }
            match self.install_from_loaded(
                LoadedPackage {
                    id: entry.id.clone(),
                    manifest: match fs::read_to_string(entry.root.join("manifest.json"))
                        .map_err(|e| e.to_string())
                        .and_then(|s| Manifest::parse(&s))
                    {
                        Ok(m) => m,
                        Err(e) => {
                            warnings.push(format!("Extension {} invalid: {e}", entry.id));
                            continue;
                        }
                    },
                    root: entry.root,
                    format: PackageFormat::from_tag(&entry.format),
                },
                entry.enabled,
                None,
                false,
            ) {
                Ok(_) => {}
                Err(e) => warnings.push(format!("Failed to load extension {}: {e}", entry.id)),
            }
        }
        warnings
    }

    /// Installs and starts an extension from an unpacked directory, `.zip`, or `.crx` package.
    pub fn install_from_path(&self, source: &Path) -> Result<ExtensionSummary, String> {
        let install_base = match &self.inner.profile_dir {
            Some(dir) => Some(dir.join("extensions").join("packages")),
            None if source.is_file() => Some(crate::package::ephemeral_package_root()?),
            None => None,
        };
        let loaded = load_package(source, install_base.as_deref())?;
        self.install_from_loaded(loaded, true, Some("install"), true)
    }

    /// Installs an extension directly from an in-memory file map (ideal for unit tests).
    pub fn install_in_memory(
        &self,
        id: Option<ExtensionId>,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Result<ExtensionSummary, String> {
        let manifest_bytes = files
            .get("manifest.json")
            .ok_or("In-memory extension missing manifest.json")?;
        let manifest_text =
            std::str::from_utf8(manifest_bytes).map_err(|_| "manifest.json is not valid UTF-8")?;
        let manifest = Manifest::parse(manifest_text)?;
        let ext_id = match id {
            Some(explicit) => explicit,
            None => match &manifest.key {
                Some(k) => ExtensionId::from_manifest_key(k)?,
                None => ExtensionId::from_bytes(manifest_bytes),
            },
        };
        let vfs =
            ExtensionVfs::from_memory(ext_id.clone(), files, self.inner.quota.max_vfs_file_bytes)
                .map_err(|e| e.to_string())?;
        let i18n = Arc::new(I18nCatalog::empty(
            ext_id.clone(),
            self.inner.host.ui_locale(),
        ));
        self.register_extension(
            RegistrationSpec {
                id: ext_id,
                root: PathBuf::new(),
                format: PackageFormat::Unpacked,
                manifest,
                vfs,
                i18n,
                enabled: true,
            },
            Some("install"),
            false,
        )
    }

    fn install_from_loaded(
        &self,
        loaded: LoadedPackage,
        enabled: bool,
        reason: Option<&str>,
        persist: bool,
    ) -> Result<ExtensionSummary, String> {
        let vfs = ExtensionVfs::from_dir(
            loaded.id.clone(),
            &loaded.root,
            self.inner.quota.max_vfs_file_bytes,
        )
        .map_err(|e| e.to_string())?;
        let i18n = Arc::new(I18nCatalog::load(
            loaded.id.clone(),
            &loaded.root,
            loaded.manifest.default_locale.clone(),
            self.inner.host.ui_locale(),
        )?);
        self.register_extension(
            RegistrationSpec {
                id: loaded.id,
                root: loaded.root,
                format: loaded.format,
                manifest: loaded.manifest,
                vfs,
                i18n,
                enabled,
            },
            reason,
            persist,
        )
    }

    fn register_extension(
        &self,
        spec: RegistrationSpec,
        reason: Option<&str>,
        persist: bool,
    ) -> Result<ExtensionSummary, String> {
        let RegistrationSpec {
            id,
            root,
            format,
            manifest,
            vfs,
            i18n,
            enabled,
        } = spec;
        let policy = SandboxPolicy::from_manifest(
            id.clone(),
            &manifest,
            SandboxContextKind::BackgroundWorker,
            self.inner.quota.clone(),
        )?;
        self.load_static_dnr(&id, &manifest, &vfs, enabled)?;
        let context = self.build_extension_context(id.clone(), manifest.clone(), policy, vfs, i18n);
        let background = if enabled && manifest.background.is_some() {
            Some(self.spawn_background(Arc::clone(&context), reason)?)
        } else {
            None
        };
        let memory = ExtensionMemoryState::new(
            self.inner.quota.max_extension_memory_bytes,
            background.is_some(),
        );
        let managed = ManagedExtension {
            id: id.clone(),
            root,
            format,
            enabled,
            context,
            background,
            memory,
        };
        let snap = self.snapshot_for(&managed);
        let summary = build_extension_summary(
            &id,
            &manifest,
            &managed.context.i18n,
            enabled,
            Some(&snap),
            self.inner.quota.max_extension_memory_bytes,
        );
        self.inner
            .extensions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, managed);
        if persist {
            self.save_registry()?;
        }
        Ok(summary)
    }

    fn load_static_dnr(
        &self,
        id: &ExtensionId,
        manifest: &Manifest,
        vfs: &ExtensionVfs,
        enabled: bool,
    ) -> Result<(), String> {
        let mut specs = Vec::with_capacity(manifest.dnr_rulesets.len());
        for res in &manifest.dnr_rulesets {
            specs.push(StaticRulesetSpec::lazy(
                res.id.clone(),
                res.enabled,
                res.path.clone(),
                vfs.clone(),
            ));
        }
        self.inner
            .dnr
            .register_extension_specs(id.clone(), enabled, specs)?;
        Ok(())
    }

    fn build_extension_context(
        &self,
        id: ExtensionId,
        manifest: Manifest,
        policy: SandboxPolicy,
        vfs: ExtensionVfs,
        i18n: Arc<I18nCatalog>,
    ) -> Arc<ExtensionContext> {
        let router: Arc<dyn MessageRouter> = Arc::new(ManagerRouter {
            weak: Arc::downgrade(&self.inner),
        });
        let sender = MessageSender {
            id: Some(id.as_str().to_owned()),
            url: Some(id.url_for("_generated_background_page")),
            origin: Some(id.origin()),
            ..Default::default()
        };
        Arc::new(ExtensionContext {
            id,
            actions: Arc::new(Mutex::new(ActionStore::from_manifest(&manifest))),
            manifest,
            policy,
            metrics: Arc::default(),
            vfs,
            i18n,
            storage: self.inner.storage.clone(),
            dnr: self.inner.dnr.clone(),
            host: Arc::clone(&self.inner.host),
            router,
            alarms: Arc::default(),
            context_menus: Arc::default(),
            dynamic_scripts: Arc::default(),
            web_request: Arc::default(),
            sender,
            is_content_script: false,
            next_port_id: Arc::clone(&self.inner.next_port_id),
        })
    }

    /// Lists all installed extensions as UI summaries.
    pub fn list(&self) -> Vec<ExtensionSummary> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .map(|e| {
                let snap = self.snapshot_for(e);
                build_extension_summary(
                    &e.id,
                    &e.context.manifest,
                    &e.context.i18n,
                    e.enabled,
                    Some(&snap),
                    self.inner.quota.max_extension_memory_bytes,
                )
            })
            .collect()
    }

    /// Enables or disables an extension by ID.
    pub fn set_enabled(&self, id: &ExtensionId, enabled: bool) -> Result<(), String> {
        {
            let mut map = self
                .inner
                .extensions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let Some(ext) = map.get_mut(id) else {
                return Err(format!("Unknown extension '{id}'."));
            };
            if ext.enabled == enabled {
                return Ok(());
            }
            ext.enabled = enabled;
            self.inner.dnr.set_extension_enabled(id, enabled);
            if enabled {
                if ext.context.manifest.background.is_some() {
                    ext.background = Some(self.spawn_background(Arc::clone(&ext.context), None)?);
                    ext.memory.worker_suspended = false;
                    ext.memory.touch();
                }
            } else if let Some(bg) = ext.background.take() {
                bg.terminate();
                ext.memory.worker_suspended = true;
                ext.memory.record_js_heap(0);
            }
        }
        self.save_registry()
    }

    /// Reloads an enabled extension's background isolate.
    pub fn reload(&self, id: &ExtensionId) -> Result<(), String> {
        let mut map = self
            .inner
            .extensions
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let Some(ext) = map.get_mut(id) else {
            return Err(format!("Unknown extension '{id}'."));
        };
        if let Some(bg) = ext.background.take() {
            bg.terminate();
        }
        if ext.enabled && ext.context.manifest.background.is_some() {
            ext.background = Some(self.spawn_background(Arc::clone(&ext.context), Some("update"))?);
            ext.memory.worker_suspended = false;
            ext.memory.touch();
        }
        Ok(())
    }

    /// Uninstalls an extension, terminates its background isolate, removes DNR rules & storage,
    /// and deletes its copied package directory if installed inside the profile folder.
    pub fn uninstall(&self, id: &ExtensionId) -> Result<(), String> {
        let removed = {
            let mut map = self
                .inner
                .extensions
                .write()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(id)
        };
        let Some(mut ext) = removed else {
            return Err(format!("Unknown extension '{id}'."));
        };
        if let Some(bg) = ext.background.take() {
            bg.terminate();
        }
        self.inner.dnr.unregister_extension(id);
        self.inner.storage.purge_extension(id);
        if let Some(profile_dir) = &self.inner.profile_dir {
            let managed_pkg = profile_dir
                .join("extensions")
                .join("packages")
                .join(id.as_str());
            if ext.root == managed_pkg && managed_pkg.is_dir() {
                let _ = fs::remove_dir_all(&managed_pkg);
            }
        }
        self.save_registry()
    }

    /// Returns the shared [`ExtensionContext`] for an enabled extension.
    pub fn context_of(&self, id: &ExtensionId) -> Option<Arc<ExtensionContext>> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id)
            .filter(|e| e.enabled)
            .map(|e| Arc::clone(&e.context))
    }

    /// Evaluates JS directly inside an extension's background isolate (for tests / DevTools).
    pub fn eval_background(
        &self,
        id: &ExtensionId,
        label: &str,
        source: &str,
    ) -> Result<Value, SandboxError> {
        self.ensure_background_awake(id)
            .map_err(SandboxError::Terminated)?;
        let (bg, timeout) = {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let ext = map
                .get(id)
                .ok_or_else(|| SandboxError::Terminated(format!("Unknown extension '{id}'.")))?;
            let bg = ext.background.as_ref().map(Arc::clone).ok_or_else(|| {
                SandboxError::Terminated(format!(
                    "Extension '{id}' has no running background isolate."
                ))
            })?;
            (bg, ext.context.policy.quota.max_turn_duration)
        };
        bg.eval_with_timeout(label, source, timeout)
    }

    /// Drains buffered console/error events from `id`'s in-process background isolate.
    pub fn background_events(&self, id: &ExtensionId) -> Vec<BackgroundEvent> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id)
            .and_then(|ext| ext.background.as_deref())
            .map(BackgroundRuntime::take_events)
            .unwrap_or_default()
    }

    /// Returns a metrics snapshot for `id`.
    pub fn metrics_of(&self, id: &ExtensionId) -> Option<SandboxMetricsSnapshot> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|e| e.context.metrics.snapshot())
    }

    /// Returns the underlying live [`SandboxMetrics`] for `id`.
    pub fn live_metrics_of(&self, id: &ExtensionId) -> Option<Arc<SandboxMetrics>> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|e| Arc::clone(&e.context.metrics))
    }

    /// Serves a `chrome-extension://<id>/<path>` resource, verifying `web_accessible_resources`.
    pub fn serve_extension_url(
        &self,
        url: &Url,
        initiator_url: Option<&Url>,
        initiator_ext: Option<&ExtensionId>,
    ) -> Result<ServedResource, SandboxError> {
        let host = url.host_str().unwrap_or("");
        let id = ExtensionId::parse(host)
            .map_err(|_| SandboxError::VfsViolation(format!("Invalid extension host '{host}'.")))?;
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let ext = map.get(&id).filter(|e| e.enabled).ok_or_else(|| {
            SandboxError::VfsViolation(format!("Extension '{id}' is unavailable."))
        })?;
        ext.context.vfs.serve_url(
            url,
            initiator_url,
            initiator_ext,
            &ext.context.policy.capabilities,
        )
    }

    /// Collects all content script bundles (manifest + dynamic `chrome.scripting`) matching `url`
    /// for a top-level document.
    pub fn content_scripts_for_url(
        &self,
        url: &Url,
    ) -> Vec<(ContentScriptBundle, Arc<ExtensionContext>)> {
        self.content_scripts_for_frame(url, false)
    }

    /// Collects matching content script bundles for `url`. When `is_subframe` is `true`, only
    /// rules declaring `all_frames: true` are returned so top-frame-only scripts cannot leak into
    /// cross-origin `<iframe>` processes.
    pub fn content_scripts_for_frame(
        &self,
        url: &Url,
        is_subframe: bool,
    ) -> Vec<(ContentScriptBundle, Arc<ExtensionContext>)> {
        if crate::sandbox::capability::is_restricted_browser_url(url) {
            return Vec::new();
        }
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for ext in map.values().filter(|e| e.enabled) {
            let ui_locale = ext.context.i18n.ui_language().to_owned();
            let perms: Vec<String> = ext.context.policy.capabilities.snapshot().permissions;
            for rule in &ext.context.manifest.content_scripts {
                if (is_subframe && !rule.all_frames) || !rule.matches_url(url) {
                    continue;
                }
                if let Some(bundle) = build_content_bundle(
                    &ext.context,
                    rule.run_at,
                    rule.world,
                    &rule.css,
                    &rule.js,
                    &perms,
                    &ui_locale,
                ) {
                    out.push((bundle, Arc::clone(&ext.context)));
                }
            }
            let dynamic = ext
                .context
                .dynamic_scripts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for dyn_rule in dynamic {
                if is_subframe && !dyn_rule.all_frames {
                    continue;
                }
                let matched = dyn_rule
                    .matches
                    .iter()
                    .any(|p| MatchPattern::parse(p).is_ok_and(|mp| mp.matches(url)));
                let excluded = dyn_rule
                    .exclude_matches
                    .iter()
                    .any(|p| MatchPattern::parse(p).is_ok_and(|mp| mp.matches(url)));
                if matched
                    && !excluded
                    && let Some(bundle) = build_content_bundle(
                        &ext.context,
                        dyn_rule.run_at,
                        dyn_rule.world,
                        &dyn_rule.css,
                        &dyn_rule.js,
                        &perms,
                        &ui_locale,
                    )
                {
                    out.push((bundle, Arc::clone(&ext.context)));
                }
            }
        }
        out
    }

    /// Registers a port opened by a content script on `tab_id` and forwards `Connect` to the
    /// target extension's background worker.
    pub fn open_port_from_tab(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        mut descriptor: PortDescriptor,
    ) -> Result<(), String> {
        descriptor.extension_id = extension_id.clone();
        let port_id = descriptor.port_id;
        self.inner
            .ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                port_id,
                PortRoute {
                    extension_id: extension_id.clone(),
                    tab_id: Some(tab_id),
                },
            );
        self.ensure_background_awake(extension_id)?;
        let exts = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(ext) = exts.get(extension_id).filter(|e| e.enabled) else {
            return Err(format!("Extension '{extension_id}' is not enabled."));
        };
        if let Some(bg) = &ext.background {
            bg.deliver_port(PortPacket::Connect(Box::new(descriptor)));
        }
        Ok(())
    }

    /// Routes a `PortPacket::Message` or `PortPacket::Disconnect` originating from `tab_id` to the
    /// owning extension's background worker, rejecting cross-tab or cross-extension port spoofing.
    pub fn route_port_packet_from_tab(
        &self,
        tab_id: u64,
        extension_id: &ExtensionId,
        packet: PortPacket,
    ) -> Result<(), String> {
        let port_id = match &packet {
            PortPacket::Connect(d) => d.port_id,
            PortPacket::Message { port_id, .. } | PortPacket::Disconnect { port_id } => *port_id,
        };
        let route = {
            let mut ports = self.inner.ports.lock().unwrap_or_else(|e| e.into_inner());
            let Some(existing) = ports.get(&port_id) else {
                return Err(format!("Unknown port {port_id}."));
            };
            if existing.tab_id != Some(tab_id) || &existing.extension_id != extension_id {
                return Err(format!("Port {port_id} does not belong to tab {tab_id}."));
            }
            if matches!(packet, PortPacket::Disconnect { .. }) {
                ports.remove(&port_id)
            } else {
                Some(PortRoute {
                    extension_id: existing.extension_id.clone(),
                    tab_id: existing.tab_id,
                })
            }
        };
        let Some(route) = route else {
            return Ok(());
        };
        let _ = self.ensure_background_awake(&route.extension_id);
        let exts = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = exts.get(&route.extension_id).filter(|e| e.enabled)
            && let Some(bg) = &ext.background
        {
            bg.deliver_port(packet);
        }
        Ok(())
    }

    /// Routes a `runtime.sendMessage` payload into `target`'s background isolate (enforcing
    /// `externally_connectable` when the sender is a different extension or web page).
    pub fn route_runtime_message(
        &self,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        self.ensure_background_awake(target)?;
        let bg = {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let ext = map
                .get(target)
                .filter(|e| e.enabled)
                .ok_or_else(|| format!("Extension '{target}' is not installed or disabled."))?;
            let sender_ext = sender
                .id
                .as_deref()
                .and_then(|s| ExtensionId::parse(s).ok());
            let sender_url = sender.url.as_deref().and_then(|u| Url::parse(u).ok());
            if !ext
                .context
                .policy
                .capabilities
                .allows_external_sender(sender_url.as_ref(), sender_ext.as_ref())
            {
                return Err(format!(
                    "Extension '{target}' does not accept messages from this sender."
                ));
            }
            let max_bytes = ext.context.policy.quota.max_message_bytes;
            if serde_json::to_vec(&payload).is_ok_and(|v| v.len() > max_bytes) {
                return Err(format!("Message exceeds {max_bytes} byte sandbox limit."));
            }
            ext.background.as_ref().map(Arc::clone).ok_or_else(|| {
                format!(
                    "Could not establish connection. Extension '{target}' has no background receiver."
                )
            })?
        };
        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        bg.deliver_message(ExtensionMessage {
            request_id,
            extension_id: target.clone(),
            sender,
            payload,
        })
    }

    /// Broadcasts `chrome.tabs.onCreated` to all enabled extensions.
    pub fn notify_tab_created(&self, tab: &TabSnapshot) {
        self.broadcast_tab_event("tabs.onCreated", tab, None);
    }

    /// Broadcasts `chrome.tabs.onUpdated` to all enabled extensions.
    pub fn notify_tab_updated(&self, tab: &TabSnapshot, change_info: Value) {
        self.broadcast_tab_event("tabs.onUpdated", tab, Some(change_info));
    }

    /// Broadcasts `chrome.tabs.onRemoved` and revokes any `activeTab` grants for `tab_id`.
    pub fn notify_tab_removed(&self, tab_id: u64, window_id: u64) {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let remove_info = serde_json::json!({
            "windowId": window_id,
            "isWindowClosing": false
        });
        for ext in map.values().filter(|e| e.enabled) {
            ext.context.policy.capabilities.revoke_active_tab(tab_id);
            if let Some(bg) = &ext.background {
                bg.emit_event(
                    "tabs.onRemoved",
                    vec![Value::from(tab_id), remove_info.clone()],
                );
            }
        }
    }

    /// Broadcasts `chrome.tabs.onActivated`.
    pub fn notify_tab_activated(&self, tab_id: u64, window_id: u64) {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let info = serde_json::json!({
            "tabId": tab_id,
            "windowId": window_id
        });
        for ext in map.values().filter(|e| e.enabled) {
            if let Some(bg) = &ext.background {
                bg.emit_event("tabs.onActivated", vec![info.clone()]);
            }
        }
    }

    /// Grants `activeTab` on `tab` and fires `chrome.action.onClicked` for `id`.
    pub fn trigger_action_click(&self, id: &ExtensionId, tab: TabSnapshot) {
        let _ = self.ensure_background_awake(id);
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let Some(ext) = map.get(id).filter(|e| e.enabled) else {
            return;
        };
        if let Some(ref raw_url) = tab.url
            && let Ok(parsed) = Url::parse(raw_url)
        {
            ext.context
                .policy
                .capabilities
                .grant_active_tab(tab.id, parsed.origin().ascii_serialization());
        }
        if let Some(bg) = &ext.background {
            bg.emit_action_clicked(tab);
        }
    }

    /// Dispatches `chrome.contextMenus.onClicked` to `id`.
    pub fn trigger_context_menu_click(
        &self,
        id: &ExtensionId,
        info: ContextMenuClickInfo,
        tab: Option<TabSnapshot>,
    ) {
        let _ = self.ensure_background_awake(id);
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ext) = map.get(id).filter(|e| e.enabled)
            && let Some(bg) = &ext.background
        {
            bg.emit_context_menu_clicked(info, tab);
        }
    }

    /// Returns the current toolbar [`ActionState`] for `id` (optionally scoped to `tab_id`).
    pub fn action_state(&self, id: &ExtensionId, tab_id: Option<u64>) -> Option<ActionState> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let ext = map.get(id)?;
        Some(
            ext.context
                .actions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .effective(tab_id),
        )
    }

    /// Returns all currently registered context menu items across enabled extensions.
    pub fn all_context_menus(&self) -> Vec<(ExtensionId, Vec<ContextMenuItem>)> {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|e| e.enabled)
            .map(|e| {
                let items = e
                    .context
                    .context_menus
                    .lock()
                    .unwrap_or_else(|x| x.into_inner())
                    .clone();
                (e.id.clone(), items)
            })
            .filter(|(_, items)| !items.is_empty())
            .collect()
    }

    /// Evaluates DNR + `chrome.webRequest` rules for a network request.
    pub fn inspect_request(
        &self,
        event_name: &'static str,
        details: &WebRequestDetails,
        resource_type: ResourceType,
    ) -> WebRequestBlockingResponse {
        let Ok(url) = Url::parse(&details.url) else {
            return WebRequestBlockingResponse::default();
        };
        let initiator = details
            .initiator
            .as_deref()
            .and_then(|s| Url::parse(s).ok());
        if event_name == "webRequest.onBeforeRequest"
            && let Some(dnr_decision) =
                self.inner
                    .dnr
                    .evaluate(&url, initiator.as_ref(), resource_type, details.tab_id)
        {
            match dnr_decision {
                DnrDecision::Block { .. } => {
                    return WebRequestBlockingResponse {
                        cancel: true,
                        ..Default::default()
                    };
                }
                DnrDecision::Redirect { target, .. } => {
                    return WebRequestBlockingResponse {
                        redirect_url: Some(target),
                        ..Default::default()
                    };
                }
                DnrDecision::Allow | DnrDecision::ModifyHeaders { .. } => {}
            }
        }
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for ext in map.values().filter(|e| e.enabled) {
            if !ext.context.policy.capabilities.allows_host(&url, None) {
                continue;
            }
            let subs = ext
                .context
                .web_request
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let matching = subs.iter().find(|s| {
                s.event_name == event_name
                    && s.urls.matches(&url)
                    && (s.types.is_empty() || s.types.iter().any(|t| t == &details.resource_type))
            });
            let Some(sub) = matching else {
                continue;
            };
            if let Some(bg) = &ext.background {
                let blocking = sub.blocking
                    && ext
                        .context
                        .policy
                        .capabilities
                        .has_api(&crate::sandbox::ApiPermission::WebRequestBlocking);
                let resp = bg.dispatch_web_request(event_name, details.clone(), blocking);
                if resp.cancel
                    || resp.redirect_url.is_some()
                    || resp.request_headers.is_some()
                    || resp.response_headers.is_some()
                {
                    return resp;
                }
            }
        }
        WebRequestBlockingResponse::default()
    }

    /// Runs a watchdog sweep across all live background isolates, interrupting any that exceed
    /// their configured turn duration quota.
    pub fn sweep_watchdogs(&self) -> usize {
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter_map(|e| e.background.as_ref())
            .filter(|bg| bg.check_watchdog())
            .count()
    }

    fn broadcast_tab_event(
        &self,
        event_name: &'static str,
        tab: &TabSnapshot,
        change_info: Option<Value>,
    ) {
        let parsed_url = tab.url.as_deref().and_then(|u| Url::parse(u).ok());
        let map = self
            .inner
            .extensions
            .read()
            .unwrap_or_else(|e| e.into_inner());
        for ext in map.values().filter(|e| e.enabled) {
            let Some(bg) = &ext.background else {
                continue;
            };
            let visible = parsed_url.as_ref().is_some_and(|u| {
                ext.context
                    .policy
                    .capabilities
                    .can_read_tab_metadata(u, Some(tab.id))
            });
            let snap = if visible { tab.clone() } else { tab.redacted() };
            let tab_val = serde_json::to_value(&snap).unwrap_or(Value::Null);
            let args = match &change_info {
                Some(info) => vec![Value::from(tab.id), info.clone(), tab_val],
                None => vec![tab_val],
            };
            bg.emit_event(event_name, args);
        }
    }

    fn save_registry(&self) -> Result<(), String> {
        let Some(profile_dir) = &self.inner.profile_dir else {
            return Ok(());
        };
        let ext_dir = profile_dir.join("extensions");
        fs::create_dir_all(&ext_dir).map_err(|e| e.to_string())?;
        let entries: Vec<PersistedEntry> = {
            let map = self
                .inner
                .extensions
                .read()
                .unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter(|e| !e.root.as_os_str().is_empty())
                .map(|e| PersistedEntry {
                    id: e.id.clone(),
                    root: e.root.clone(),
                    enabled: e.enabled,
                    format: e.format.as_str().to_owned(),
                })
                .collect()
        };
        let reg = PersistedRegistry {
            version: 1,
            extensions: entries,
        };
        let path = ext_dir.join("registry.json");
        let tmp = ext_dir.join(format!("registry.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(&reg).map_err(|e| e.to_string())?;
        fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })
    }
}

#[cfg(test)]
mod subframe_content_script_tests {
    use super::*;
    use crate::host::InMemoryExtensionHost;
    use std::collections::BTreeMap;

    #[test]
    fn content_scripts_for_frame_withholds_non_all_frames_from_subframes() {
        let mgr = ExtensionManager::new(
            Arc::new(InMemoryExtensionHost::default()),
            None,
            ResourceQuota::default(),
            None,
        );
        let files = BTreeMap::from([
            (
                "manifest.json".into(),
                br#"{
                    "manifest_version": 3,
                    "name": "Frame Filter Test",
                    "version": "1.0.0",
                    "content_scripts": [
                        {
                            "matches": ["https://embed.test/*"],
                            "js": ["top_only.js"]
                        },
                        {
                            "matches": ["https://embed.test/*"],
                            "js": ["all_frames.js"],
                            "all_frames": true
                        }
                    ]
                }"#
                .to_vec(),
            ),
            ("top_only.js".into(), b"window.__top = 1;".to_vec()),
            ("all_frames.js".into(), b"window.__all = 1;".to_vec()),
        ]);
        mgr.install_in_memory(None, files).expect("install");

        let url = Url::parse("https://embed.test/widget").expect("url");
        let top = mgr.content_scripts_for_frame(&url, false);
        assert_eq!(top.len(), 2);

        let sub = mgr.content_scripts_for_frame(&url, true);
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].0.js.len(), 1);
        assert_eq!(sub[0].0.js[0].0, "all_frames.js");
    }
}

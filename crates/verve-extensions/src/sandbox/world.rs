//! Content script isolated-world sandbox over a [`verve_dom::Document`].
//!
//! Each extension injecting into a page receives its own isolated [`WorldId`] created via
//! [`verve_dom::create_world`], with:
//! - Independent JS built-ins and DOM node wrappers (page prototype tampering cannot pollute it,
//!   and extension globals/prototypes never leak into the page's `MAIN_WORLD`).
//! - Zero Node globals and [`verve::ModuleRules::Web`].
//! - Content-script-scoped `chrome` / `browser` APIs (never privileged APIs like `tabs` or
//!   `cookies`).
//! - Optional `ExecutionWorld::Main` execution (for `world: "MAIN"` scripts) without installing
//!   any extension APIs into the page's main world.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use verve::boa_engine::Source;
use verve::{MAIN_WORLD, ModuleRules, Runtime, WorldId};

use crate::api::bridge::{
    ExtensionContext, MessageRouter, dispatch_event, dispatch_port_packet,
    dispatch_runtime_message, js_to_json, json_to_js,
};
use crate::api::install_chrome_api;
use crate::i18n::{I18nCatalog, SerializedI18nMessage};
use crate::id::ExtensionId;
use crate::ipc::{
    ContentIpcClient, ContentScriptBundle, CssInjection, DynamicScriptInjection, ExtensionMessage,
    IpcMessageRouter, IpcStorageClient, MessageReply, MessageSender, PortPacket,
};
use crate::manifest::{ExecutionWorld, RunAt};
use crate::sandbox::runtime::{enforce_csp_no_eval, strip_node_globals};
use crate::sandbox::{
    ExtensionSandbox, ExtensionVfs, ResourceQuota, SandboxContextKind, SandboxError,
    SandboxMetrics, SandboxPolicy,
};
use crate::storage::{ExtensionStorage, StorageChangedEvent};

/// Per-document coordinator managing isolated worlds and scheduled content scripts for all
/// extensions active on one page.
pub struct ContentScriptHost {
    tab_id: u64,
    doc_generation: u64,
    url: String,
    /// Dedicated isolated `WorldId` allocated lazily per extension on this document.
    worlds: HashMap<ExtensionId, WorldId>,
    /// Context objects backing installed isolated worlds.
    contexts: HashMap<ExtensionId, Arc<ExtensionContext>>,
    /// Scheduled bundles waiting for `document_start`, `document_end`, or `document_idle`.
    pending: Vec<(ContentScriptBundle, Option<Arc<ExtensionContext>>, bool)>,
    /// Stylesheet keys inserted per extension so they can be removed cleanly.
    stylesheets: HashMap<(ExtensionId, String), String>,
    /// Optional out-of-process IPC proxy wiring `runtime.sendMessage`, `Port`, and `storage`.
    ipc_client: Option<Arc<dyn ContentIpcClient>>,
    /// Maps active `port_id` -> owning `ExtensionId` for bidirectional `Port` routing.
    port_owners: Arc<Mutex<HashMap<u64, ExtensionId>>>,
    metrics: Arc<SandboxMetrics>,
}

impl ContentScriptHost {
    /// Creates an empty content-script host bound to `(tab_id, url)`.
    pub fn new(tab_id: u64, url: impl Into<String>) -> Self {
        Self {
            tab_id,
            doc_generation: 1,
            url: url.into(),
            worlds: HashMap::new(),
            contexts: HashMap::new(),
            pending: Vec::new(),
            stylesheets: HashMap::new(),
            ipc_client: None,
            port_owners: Arc::default(),
            metrics: Arc::default(),
        }
    }

    /// Attaches an out-of-process [`ContentIpcClient`] so detached content scripts transparently
    /// proxy `chrome.runtime.sendMessage`, `chrome.runtime.connect`, and `chrome.storage.*` to the
    /// browser host process.
    pub fn set_ipc_client(&mut self, client: Arc<dyn ContentIpcClient>) {
        self.ipc_client = Some(client);
    }

    /// Updates the committed URL and clears world/pending state for a fresh document.
    pub fn reset_for_document(&mut self, runtime: &mut Runtime, url: impl Into<String>) {
        self.doc_generation = self.doc_generation.saturating_add(1);
        self.url = url.into();
        for (_, world) in self.worlds.drain() {
            verve::discard_world(runtime.context(), world);
        }
        self.contexts.clear();
        self.pending.clear();
        self.stylesheets.clear();
        self.port_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Returns the isolated [`WorldId`] allocated for `extension_id` on this document, if any.
    pub fn world_of(&self, extension_id: &ExtensionId) -> Option<WorldId> {
        self.worlds.get(extension_id).copied()
    }

    /// Queues a [`ContentScriptBundle`] for execution at its declared [`RunAt`] stage.
    pub fn schedule_bundle(
        &mut self,
        bundle: ContentScriptBundle,
        live_context: Option<Arc<ExtensionContext>>,
    ) {
        self.pending.push((bundle, live_context, false));
    }

    /// Runs all queued bundles scheduled for `stage` (`DocumentStart`, `DocumentEnd`, or
    /// `DocumentIdle`).
    pub fn run_stage(
        &mut self,
        runtime: &mut Runtime,
        stage: RunAt,
    ) -> Vec<Result<(), SandboxError>> {
        let mut results = Vec::new();
        let indices: Vec<usize> = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, (b, _, ran))| !*ran && b.run_at == stage)
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            self.pending[idx].2 = true;
            let (bundle, live_ctx) = {
                let entry = &self.pending[idx];
                (entry.0.clone(), entry.1.clone())
            };
            results.push(self.execute_bundle(runtime, &bundle, live_ctx));
        }
        results
    }

    fn execute_bundle(
        &mut self,
        runtime: &mut Runtime,
        bundle: &ContentScriptBundle,
        live_context: Option<Arc<ExtensionContext>>,
    ) -> Result<(), SandboxError> {
        for (path, css) in &bundle.css {
            let key = format!("ext-{}-{path}", bundle.extension_id);
            verve_dom::insert_stylesheet(runtime.context(), &key, css, false);
            self.stylesheets
                .insert((bundle.extension_id.clone(), path.clone()), key);
        }
        if bundle.js.is_empty() {
            return Ok(());
        }
        let world = match bundle.world {
            ExecutionWorld::Main => MAIN_WORLD,
            ExecutionWorld::Isolated => self.ensure_isolated_world(
                runtime,
                &bundle.extension_id,
                &bundle.manifest_raw,
                &bundle.ui_locale,
                &bundle.i18n_messages,
                live_context,
            )?,
        };
        for (path, source) in &bundle.js {
            eval_in_world(runtime, world, path, source, &self.metrics)?;
        }
        Ok(())
    }

    /// Executes a programmatic injection (`chrome.scripting.executeScript`).
    pub fn execute_dynamic(
        &mut self,
        runtime: &mut Runtime,
        injection: &DynamicScriptInjection,
        live_context: Option<Arc<ExtensionContext>>,
    ) -> Result<Vec<Value>, SandboxError> {
        let world = match injection.world {
            ExecutionWorld::Main => MAIN_WORLD,
            ExecutionWorld::Isolated => self.ensure_isolated_world(
                runtime,
                &injection.extension_id,
                &injection.manifest_raw,
                &injection.ui_locale,
                &injection.i18n_messages,
                live_context,
            )?,
        };
        let mut out = Vec::new();
        for (path, source) in &injection.files {
            out.push(eval_in_world(runtime, world, path, source, &self.metrics)?);
        }
        if let Some(func_src) = &injection.func_source {
            let args_json =
                serde_json::to_string(&injection.args).unwrap_or_else(|_| "[]".to_owned());
            let call_src = format!("({func_src}).apply(globalThis, {args_json})");
            out.push(eval_in_world(
                runtime,
                world,
                "scripting:func",
                &call_src,
                &self.metrics,
            )?);
        }
        Ok(out)
    }

    /// Injects a stylesheet (`chrome.scripting.insertCSS`).
    pub fn insert_css(&mut self, runtime: &mut Runtime, injection: &CssInjection) {
        let sheet_name = format!("ext-css-{}-{}", injection.extension_id, injection.key);
        verve_dom::insert_stylesheet(
            runtime.context(),
            &sheet_name,
            &injection.css,
            injection.user_origin,
        );
        self.stylesheets.insert(
            (injection.extension_id.clone(), injection.key.clone()),
            sheet_name,
        );
    }

    /// Removes a previously injected stylesheet (`chrome.scripting.removeCSS`).
    pub fn remove_css(&mut self, runtime: &mut Runtime, extension_id: &ExtensionId, key: &str) {
        let sheet_name = self
            .stylesheets
            .remove(&(extension_id.clone(), key.to_owned()))
            .unwrap_or_else(|| format!("ext-css-{extension_id}-{key}"));
        verve_dom::remove_stylesheet(runtime.context(), &sheet_name);
    }

    /// Delivers a `chrome.tabs.sendMessage` payload into the matching isolated world.
    pub fn deliver_message(
        &self,
        runtime: &mut Runtime,
        message: &ExtensionMessage,
    ) -> Result<Value, String> {
        let Some(&world) = self.worlds.get(&message.extension_id) else {
            return Err(format!(
                "No content script world active for extension '{}' on this tab.",
                message.extension_id
            ));
        };
        verve::in_world(runtime.context(), world, |cx| {
            dispatch_runtime_message(cx, message)
        })
    }

    /// Delivers a [`PortPacket`] into the matching extension's isolated world.
    pub fn deliver_port(
        &self,
        runtime: &mut Runtime,
        extension_id: &ExtensionId,
        packet: &PortPacket,
    ) {
        match packet {
            PortPacket::Connect(desc) => {
                self.port_owners
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(desc.port_id, extension_id.clone());
            }
            PortPacket::Disconnect { port_id } => {
                self.port_owners
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(port_id);
            }
            PortPacket::Message { .. } => {}
        }
        let Some(&world) = self.worlds.get(extension_id) else {
            return;
        };
        verve::in_world(runtime.context(), world, |cx| {
            dispatch_port_packet(cx, packet);
        });
    }

    /// Routes any [`PortPacket`] (`Connect`, `Message`, or `Disconnect`) to its owning isolated
    /// world without requiring the caller to pass `extension_id` separately.
    pub fn deliver_port_routed(&self, runtime: &mut Runtime, packet: &PortPacket) {
        let owner = match packet {
            PortPacket::Connect(desc) => Some(desc.extension_id.clone()),
            PortPacket::Message { port_id, .. } | PortPacket::Disconnect { port_id } => self
                .port_owners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(port_id)
                .cloned(),
        };
        if let Some(ext_id) = owner {
            self.deliver_port(runtime, &ext_id, packet);
            return;
        }
        // Fallback when a port was opened outside `IpcMessageRouter`: let the matching realm handle it.
        for &world in self.worlds.values() {
            verve::in_world(runtime.context(), world, |cx| {
                dispatch_port_packet(cx, packet);
            });
        }
    }

    /// Handles an asynchronous [`MessageReply`] delivered from the host.
    pub fn deliver_message_response(&self, _runtime: &mut Runtime, _reply: &MessageReply) {
        // Synchronous `ContentIpcClient::send_runtime_message` replies return inline on the RPC
        // channel; this hook remains ready for future asynchronous continuation IDs.
    }

    /// Broadcasts a `chrome.storage.onChanged` event to the extension's isolated world (if loaded).
    pub fn deliver_storage_changed(&self, runtime: &mut Runtime, event: &StorageChangedEvent) {
        let Some(&world) = self.worlds.get(&event.extension_id) else {
            return;
        };
        let changes_json = serde_json::to_value(&event.changes).unwrap_or(Value::Null);
        let area_name = event.area.as_str().to_owned();
        verve::in_world(runtime.context(), world, |cx| {
            if let Ok(js_changes) = json_to_js(&changes_json, cx) {
                let js_area = verve::native::js_text(&area_name);
                dispatch_event(cx, "storage.onChanged", &[js_changes, js_area]);
            }
        });
    }

    fn ensure_isolated_world(
        &mut self,
        runtime: &mut Runtime,
        extension_id: &ExtensionId,
        manifest_raw: &Value,
        ui_locale: &str,
        i18n_messages: &BTreeMap<String, SerializedI18nMessage>,
        live_context: Option<Arc<ExtensionContext>>,
    ) -> Result<WorldId, SandboxError> {
        if let Some(&existing) = self.worlds.get(extension_id) {
            return Ok(existing);
        }
        let world = verve_dom::create_world(runtime.context())
            .map_err(|e| SandboxError::ExecutionFailed(format!("create_world failed: {e}")))?;
        verve::set_world_modules(runtime.context(), world, ModuleRules::Web);

        let sender = MessageSender {
            id: Some(extension_id.as_str().to_owned()),
            tab: Some(crate::ipc::TabSnapshot {
                id: self.tab_id,
                url: Some(self.url.clone()),
                status: "complete".to_owned(),
                ..Default::default()
            }),
            frame_id: Some(0),
            document_id: Some(format!("doc-{}-{}", self.tab_id, self.doc_generation)),
            url: Some(self.url.clone()),
            origin: url::Url::parse(&self.url)
                .ok()
                .map(|u| u.origin().ascii_serialization()),
        };

        let ext_ctx = match live_context {
            Some(ctx) => {
                let cs_policy = ctx
                    .policy
                    .for_context(SandboxContextKind::ContentScript, &ctx.manifest)
                    .map_err(SandboxError::CspViolation)?;
                ctx.for_content_script(cs_policy, sender)
            }
            None => build_detached_content_context(
                extension_id,
                manifest_raw,
                ui_locale,
                i18n_messages,
                sender,
                self.ipc_client.as_ref(),
                &self.port_owners,
            )?,
        };
        let allow_eval = ext_ctx.policy.csp.allows_eval();
        let install_res = verve::in_world(runtime.context(), world, |cx| {
            strip_node_globals(cx);
            if !allow_eval {
                enforce_csp_no_eval(cx);
            }
            install_chrome_api(cx, Arc::clone(&ext_ctx))
        });
        if let Err(err) = install_res {
            verve::discard_world(runtime.context(), world);
            return Err(SandboxError::ExecutionFailed(format!(
                "Failed to install chrome APIs in isolated world: {err}"
            )));
        }
        self.worlds.insert(extension_id.clone(), world);
        self.contexts.insert(extension_id.clone(), ext_ctx);
        Ok(world)
    }
}

fn eval_in_world(
    runtime: &mut Runtime,
    world: WorldId,
    label: &str,
    source: &str,
    metrics: &SandboxMetrics,
) -> Result<Value, SandboxError> {
    metrics.scripts_evaluated.fetch_add(1, Ordering::Relaxed);
    verve::in_world(runtime.context(), world, |cx| {
        let val = cx
            .eval(Source::from_bytes(source.as_bytes()))
            .map_err(|err| {
                SandboxError::ExecutionFailed(format!("{label}: {}", verve::describe(cx, &err)))
            })?;
        let _ = cx.run_jobs();
        js_to_json(&val, cx).map_err(|e| SandboxError::ExecutionFailed(e.to_string()))
    })
}

fn build_detached_content_context(
    extension_id: &ExtensionId,
    manifest_raw: &Value,
    ui_locale: &str,
    i18n_messages: &BTreeMap<String, SerializedI18nMessage>,
    sender: MessageSender,
    ipc_client: Option<&Arc<dyn ContentIpcClient>>,
    port_owners: &Arc<Mutex<HashMap<u64, ExtensionId>>>,
) -> Result<Arc<ExtensionContext>, SandboxError> {
    let manifest_text = serde_json::to_string(manifest_raw)
        .map_err(|e| SandboxError::ExecutionFailed(e.to_string()))?;
    let manifest =
        crate::manifest::Manifest::parse(&manifest_text).map_err(SandboxError::ExecutionFailed)?;
    let policy = SandboxPolicy::from_manifest(
        extension_id.clone(),
        &manifest,
        SandboxContextKind::ContentScript,
        ResourceQuota::default(),
    )
    .map_err(SandboxError::CspViolation)?;
    let vfs = ExtensionVfs::from_memory(
        extension_id.clone(),
        BTreeMap::new(),
        policy.quota.max_vfs_file_bytes,
    )?;
    let (storage, router): (ExtensionStorage, Arc<dyn MessageRouter>) = match ipc_client {
        Some(client) => (
            ExtensionStorage::remote(Arc::new(IpcStorageClient::new(Arc::clone(client)))),
            Arc::new(IpcMessageRouter::new(
                extension_id.clone(),
                Arc::clone(client),
                Arc::clone(port_owners),
            )),
        ),
        None => (
            ExtensionStorage::in_memory(),
            Arc::new(crate::api::bridge::NullMessageRouter),
        ),
    };
    let i18n = Arc::new(I18nCatalog::from_resolved(
        extension_id.clone(),
        ui_locale.to_owned(),
        i18n_messages.clone(),
    ));
    Ok(Arc::new(ExtensionContext {
        id: extension_id.clone(),
        manifest: manifest.clone(),
        policy,
        metrics: Arc::default(),
        vfs,
        i18n,
        storage,
        dnr: crate::dnr::DnrEngine::new(),
        host: Arc::new(crate::host::InMemoryExtensionHost::new()),
        router,
        alarms: Arc::default(),
        actions: Arc::new(Mutex::new(crate::api::bridge::ActionStore::from_manifest(
            &manifest,
        ))),
        context_menus: Arc::default(),
        dynamic_scripts: Arc::default(),
        web_request: Arc::default(),
        sender,
        is_content_script: true,
        next_port_id: Arc::default(),
    }))
}

/// Standalone [`ExtensionSandbox`] adapter around a single isolated world inside a [`Runtime`].
pub struct IsolatedWorldSandbox<'a> {
    runtime: &'a mut Runtime,
    world: WorldId,
    policy: SandboxPolicy,
    metrics: Arc<SandboxMetrics>,
    alive: bool,
}

impl<'a> IsolatedWorldSandbox<'a> {
    /// Creates a new isolated world inside `runtime` (which must already have `verve-dom`
    /// installed) and installs content-script Chrome APIs for `ext`.
    pub fn create(
        runtime: &'a mut Runtime,
        ext: Arc<ExtensionContext>,
    ) -> Result<Self, SandboxError> {
        let world =
            verve_dom::create_world(runtime.context()).map_err(SandboxError::ExecutionFailed)?;
        verve::set_world_modules(runtime.context(), world, ModuleRules::Web);
        let policy = ext.policy.clone();
        let metrics = Arc::clone(&ext.metrics);
        let allow_eval = policy.csp.allows_eval();
        verve::in_world(runtime.context(), world, |cx| {
            strip_node_globals(cx);
            if !allow_eval {
                enforce_csp_no_eval(cx);
            }
            install_chrome_api(cx, ext)
        })
        .map_err(|e| SandboxError::ExecutionFailed(e.to_string()))?;
        Ok(Self {
            runtime,
            world,
            policy,
            metrics,
            alive: true,
        })
    }

    /// Underlying [`WorldId`].
    pub fn world_id(&self) -> WorldId {
        self.world
    }
}

impl ExtensionSandbox for IsolatedWorldSandbox<'_> {
    fn extension_id(&self) -> &ExtensionId {
        &self.policy.extension_id
    }

    fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    fn metrics(&self) -> Arc<SandboxMetrics> {
        Arc::clone(&self.metrics)
    }

    fn eval_script(&mut self, label: &str, source: &str) -> Result<Value, SandboxError> {
        if !self.alive {
            return Err(SandboxError::Terminated(
                "Isolated world sandbox has been terminated.".to_owned(),
            ));
        }
        eval_in_world(self.runtime, self.world, label, source, &self.metrics)
    }

    fn interrupt(&self) -> bool {
        false
    }

    fn is_alive(&self) -> bool {
        self.alive
    }

    fn terminate(&mut self) {
        if self.alive {
            self.alive = false;
            verve::discard_world(self.runtime.context(), self.world);
        }
    }
}

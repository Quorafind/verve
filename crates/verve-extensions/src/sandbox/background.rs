//! Dedicated background isolate sandbox ([`BackgroundIsolate`]) for MV3 service workers and MV2
//! background scripts.
//!
//! Each extension's background runtime executes on its own [`verve::isolate::Isolate`] thread
//! with:
//! - Zero Node globals, zero host filesystem access, web-only module resolution.
//! - Memory & JIT budgets from [`crate::sandbox::ResourceQuota`].
//! - Execution-timeout watchdog using [`verve::isolate::Isolate::interrupt`].
//! - Native alarm ticks (`chrome.alarms.onAlarm`), runtime messages, port routing, and lifecycle
//!   events (`onInstalled`, `onStartup`, `onSuspend`, `tabs.*`, `storage.onChanged`,
//!   `action.onClicked`, `contextMenus.onClicked`, `webRequest.*`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;
use verve::Runtime;
use verve::boa_engine::builtins::promise::PromiseState;
use verve::boa_engine::{JsError, Source};
use verve::isolate::{Guest, Health, InterruptHandle, Isolate, Options as IsolateOptions, Outbox};

use crate::api::bridge::{
    ExtensionContext, dispatch_event, dispatch_port_packet, dispatch_runtime_message_async,
    js_to_json, json_to_js,
};
use crate::api::install_chrome_api;
use crate::id::ExtensionId;
use crate::ipc::{
    ContextMenuClickInfo, ExtensionMessage, PortPacket, TabSnapshot, WebRequestBlockingResponse,
    WebRequestDetails,
};
use crate::manifest::BackgroundConfig;
#[cfg(feature = "dom")]
use crate::sandbox::runtime::install_vfs_module_source;
use crate::sandbox::runtime::{build_sandboxed_runtime, install_worker_scope_globals_at};
use crate::sandbox::{ExtensionSandbox, SandboxError, SandboxMetrics, SandboxPolicy};
use crate::storage::StorageChangedEvent;

/// Events emitted from a background isolate back to its manager.
#[derive(Clone, Debug)]
pub enum BackgroundEvent {
    Console { level: String, message: String },
    Error(String),
}

struct BackgroundGuest {
    runtime: Runtime,
    #[cfg(feature = "dom")]
    dom: Option<verve_dom::Document>,
    ext: Arc<ExtensionContext>,
    events: Arc<Mutex<Vec<BackgroundEvent>>>,
    live_heap_bytes: Arc<AtomicU64>,
}

fn background_entry_path(manifest: &crate::manifest::Manifest) -> &str {
    match &manifest.background {
        Some(BackgroundConfig::ServiceWorker { path, .. }) => path.as_str(),
        Some(BackgroundConfig::Page { page, .. }) => page.as_str(),
        Some(BackgroundConfig::Scripts { scripts, .. }) => {
            scripts.first().map(String::as_str).unwrap_or("")
        }
        None => "",
    }
}

fn attach_background_console(runtime: &mut Runtime, events: Arc<Mutex<Vec<BackgroundEvent>>>) {
    runtime.set_console_sink(Some(Box::new(move |level, text, pos| {
        let level = format!("{level:?}").to_ascii_lowercase();
        let message = match pos {
            Some(p) => format!("{text} ({}:{}:{})", p.file, p.line, p.column),
            None => text.to_owned(),
        };
        events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(BackgroundEvent::Console { level, message });
    })));
}

#[cfg(feature = "dom")]
fn install_background_page_dom(
    runtime: &mut Runtime,
    ext: &ExtensionContext,
    events: &Arc<Mutex<Vec<BackgroundEvent>>>,
) -> Option<verve_dom::Document> {
    let Some(BackgroundConfig::Page { page, .. }) = &ext.manifest.background else {
        return None;
    };
    let page_url = ext.id.url_for(page);
    let options = verve_dom::Options {
        url: page_url.clone(),
        loader: Some(Box::new(BackgroundVfsLoader {
            extension_id: ext.id.clone(),
            vfs: ext.vfs.clone(),
            capabilities: ext.policy.capabilities.clone(),
        })),
        ..Default::default()
    };
    match verve_dom::install(runtime, options) {
        Ok(doc) => {
            doc.load_html(
                runtime,
                &page_url,
                "<!doctype html><html><head></head><body></body></html>",
            );
            install_vfs_module_source(runtime, &ext.id, ext.vfs.clone());
            install_worker_scope_globals_at(runtime.context(), &ext.id, page);
            Some(doc)
        }
        Err(err) => {
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(BackgroundEvent::Error(format!(
                    "Failed to install background page DOM: {err}"
                )));
            None
        }
    }
}

impl BackgroundGuest {
    fn new(
        ext: Arc<ExtensionContext>,
        transport: Option<Arc<dyn verve::transport::Transport>>,
        live_heap_bytes: Arc<AtomicU64>,
    ) -> Self {
        let mut runtime = build_sandboxed_runtime(&ext.policy, ext.vfs.clone(), transport);
        let entry_path = background_entry_path(&ext.manifest);
        if !entry_path.is_empty() {
            install_worker_scope_globals_at(runtime.context(), &ext.id, entry_path);
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        attach_background_console(&mut runtime, Arc::clone(&events));
        #[cfg(feature = "dom")]
        let dom = install_background_page_dom(&mut runtime, &ext, &events);
        if let Err(err) = install_chrome_api(runtime.context(), Arc::clone(&ext)) {
            events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(BackgroundEvent::Error(format!(
                    "Failed to install Chrome APIs: {err}"
                )));
        }
        let mut guest = Self {
            runtime,
            #[cfg(feature = "dom")]
            dom,
            ext,
            events,
            live_heap_bytes,
        };
        guest.sync_heap_bytes();
        guest
    }

    fn sync_heap_bytes(&mut self) -> u64 {
        let stats = self.runtime.context().heap().stats();
        let bytes = stats
            .live_bytes
            .saturating_add(stats.perm_bytes)
            .saturating_add(boa_heap::thread_external_bytes()) as u64;
        self.live_heap_bytes.store(bytes, Ordering::Relaxed);
        bytes
    }

    /// Runs full GC + drains free Immix blocks back to the OS allocator; when `aggressive` is
    /// true, also flushes JIT code, inline caches, and feedback vectors while keeping JS state.
    fn compact_memory(&mut self, aggressive: bool) -> (u64, u64) {
        let before = self.sync_heap_bytes();
        self.runtime.trim_idle_memory();
        if aggressive {
            self.runtime.release_idle_caches();
            self.runtime.trim_idle_memory();
        }
        let after = self.sync_heap_bytes();
        (before, after)
    }

    /// Proactively trims the JS heap when live bytes approach the configured per-extension cap.
    fn enforce_heap_pressure(&mut self) {
        let limit = self.ext.policy.quota.max_extension_memory_bytes;
        if limit == 0 {
            return;
        }
        let live = self.sync_heap_bytes();
        let pct = u64::from(
            self.ext
                .policy
                .quota
                .compact_threshold_percent
                .clamp(10, 99),
        );
        let soft = limit.saturating_mul(pct) / 100;
        if live >= limit {
            self.compact_memory(true);
        } else if live >= soft {
            self.compact_memory(false);
        }
    }

    fn push_error(&self, msg: String) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(BackgroundEvent::Error(msg));
    }

    fn eval_script(&mut self, label: &str, source: &str) -> Result<Value, SandboxError> {
        self.ext
            .metrics
            .scripts_evaluated
            .fetch_add(1, Ordering::Relaxed);
        let cx = self.runtime.context();
        let val = cx
            .eval(Source::from_bytes(source.as_bytes()))
            .map_err(|err| {
                SandboxError::ExecutionFailed(format!("{label}: {}", verve::describe(cx, &err)))
            })?;
        self.runtime.run_due();
        self.enforce_heap_pressure();
        js_to_json(&val, self.runtime.context())
            .map_err(|e| SandboxError::ExecutionFailed(e.to_string()))
    }

    fn eval_module(&mut self, rel_path: &str, source: &str) -> Result<(), SandboxError> {
        self.ext
            .metrics
            .scripts_evaluated
            .fetch_add(1, Ordering::Relaxed);
        let entry_url = self.ext.id.url_for(rel_path);
        let promise = self
            .runtime
            .load_esm(Path::new(&entry_url), source)
            .map_err(|err| SandboxError::ExecutionFailed(format!("{rel_path}: {err}")))?;
        self.runtime.run_due();
        self.enforce_heap_pressure();
        if let PromiseState::Rejected(reason) = promise.state() {
            let cx = self.runtime.context();
            let desc = verve::describe(cx, &JsError::from_opaque(reason));
            return Err(SandboxError::ExecutionFailed(format!("{rel_path}: {desc}")));
        }
        Ok(())
    }

    fn boot_manifest_scripts(&mut self) {
        let Some(bg) = self.ext.manifest.background.clone() else {
            return;
        };
        let is_page = matches!(bg, BackgroundConfig::Page { .. });
        let scripts: Vec<(String, bool)> = match bg {
            BackgroundConfig::ServiceWorker { path, is_module } => vec![(path, is_module)],
            BackgroundConfig::Scripts { scripts, .. } => {
                scripts.into_iter().map(|p| (p, false)).collect()
            }
            BackgroundConfig::Page { page, .. } => extract_page_scripts(&self.ext.vfs, &page),
        };
        for (path, is_module) in scripts {
            match self.ext.vfs.read_utf8(&path) {
                Ok(source) => {
                    if is_page && !is_module {
                        self.set_current_script_src(Some(&self.ext.id.url_for(&path)));
                    }
                    let res = if is_module {
                        self.eval_module(&path, &source)
                    } else {
                        self.eval_script(&path, &source).map(|_| ())
                    };
                    if is_page && !is_module {
                        self.set_current_script_src(None);
                    }
                    if let Err(err) = res {
                        self.push_error(err.to_string());
                    }
                }
                Err(err) => {
                    self.push_error(err.to_string());
                }
            }
        }
    }

    fn set_current_script_src(&mut self, src: Option<&str>) {
        let code = match src {
            Some(url) => {
                let escaped = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".to_owned());
                format!(
                    "if (typeof document !== 'undefined') {{ Object.defineProperty(document, 'currentScript', {{ value: {{ src: {escaped} }}, configurable: true }}); }}"
                )
            }
            None => {
                "if (typeof document !== 'undefined') { Object.defineProperty(document, 'currentScript', { value: null, configurable: true }); }".to_owned()
            }
        };
        let _ = self
            .runtime
            .context()
            .eval(Source::from_bytes(code.as_bytes()));
    }

    fn fire_due_alarms(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        {
            let mut alarms = self.ext.alarms.lock().unwrap_or_else(|e| e.into_inner());
            let mut to_remove = Vec::new();
            for (name, entry) in alarms.iter_mut() {
                if entry.next_fire <= now {
                    due.push(entry.info.clone());
                    if let Some(period) = entry.period {
                        entry.next_fire = now + period;
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                        entry.info.scheduled_time = now_ms + period.as_secs_f64() * 1000.0;
                    } else {
                        to_remove.push(name.clone());
                    }
                }
            }
            for name in to_remove {
                alarms.remove(&name);
            }
        }
        for alarm in due {
            let val = serde_json::to_value(&alarm).unwrap_or(Value::Null);
            let cx = self.runtime.context();
            if let Ok(js_alarm) = json_to_js(&val, cx) {
                dispatch_event(cx, "alarms.onAlarm", &[js_alarm]);
            }
        }
    }
}

impl Guest for BackgroundGuest {
    type View = ();
    type Event = BackgroundEvent;

    fn tick(&mut self) {
        #[cfg(feature = "dom")]
        if let Some(doc) = &self.dom {
            doc.pump_loads(&mut self.runtime);
        }
        self.runtime.run_due();
        self.fire_due_alarms();
        self.enforce_heap_pressure();
    }

    fn next_due(&self) -> Option<Duration> {
        let js_due = self
            .runtime
            .next_due()
            .map(|ms| Duration::from_millis(ms.max(0.0) as u64));
        let now = Instant::now();
        let alarm_due = self
            .ext
            .alarms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|a| a.next_fire.saturating_duration_since(now))
            .min();
        match (js_due, alarm_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn needs_idle_poll(&self) -> bool {
        true
    }

    fn drain(&mut self, out: &mut Outbox<Self::Event>) {
        let drained: Vec<BackgroundEvent> = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for ev in drained {
            out.push(ev);
        }
    }

    fn publish(&mut self, _applied: u64, _ran: bool) -> Option<Self::View> {
        None
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn shutdown(&mut self) {
        dispatch_event(self.runtime.context(), "runtime.onSuspend", &[]);
    }
}

/// Handle to one extension's running background [`Isolate`].
pub struct BackgroundIsolate {
    ext: Arc<ExtensionContext>,
    isolate: Mutex<Isolate<BackgroundGuest>>,
    live_heap_bytes: Arc<AtomicU64>,
    terminated: AtomicBool,
}

impl BackgroundIsolate {
    /// Spawns a fresh sandboxed background isolate thread for `ext`, loads its manifest background
    /// scripts, and fires `chrome.runtime.onInstalled` (`reason: "install"` or `"update"`).
    pub fn spawn(
        ext: Arc<ExtensionContext>,
        transport: Option<Arc<dyn verve::transport::Transport>>,
        install_reason: Option<&str>,
    ) -> Result<Self, SandboxError> {
        let thread_name = format!("ext-bg-{}", &ext.id.as_str()[..8]);
        let options = IsolateOptions {
            name: thread_name,
            stack_size: 8 * 1024 * 1024,
            idle: Duration::from_millis(250),
        };
        let ext_for_thread = Arc::clone(&ext);
        let live_heap_bytes = Arc::new(AtomicU64::new(0));
        let heap_for_thread = Arc::clone(&live_heap_bytes);
        let reason = install_reason.map(str::to_owned);
        let isolate = Isolate::spawn(
            options,
            move || {
                let mut guest = BackgroundGuest::new(ext_for_thread, transport, heap_for_thread);
                guest.boot_manifest_scripts();
                if let Some(reason_str) = reason {
                    let details = serde_json::json!({ "reason": reason_str });
                    let cx = guest.runtime.context();
                    if let Ok(js_details) = json_to_js(&details, cx) {
                        dispatch_event(cx, "runtime.onInstalled", &[js_details]);
                    }
                }
                guest.sync_heap_bytes();
                guest
            },
            || {},
        )
        .map_err(|e| SandboxError::ExecutionFailed(format!("Failed to spawn isolate: {e}")))?;

        let poker = isolate.poker();
        isolate.send(move |guest, _| {
            guest.runtime.set_waker(Some(poker));
        });

        Ok(Self {
            ext,
            isolate: Mutex::new(isolate),
            live_heap_bytes,
            terminated: AtomicBool::new(false),
        })
    }

    /// Returns the most recently sampled live JS GC heap + external off-heap size in bytes.
    /// Synchronizes once on the first query if the isolate is still finishing initial boot.
    pub fn heap_live_bytes(&self) -> u64 {
        let cached = self.live_heap_bytes.load(Ordering::Relaxed);
        if cached > 0 || self.terminated.load(Ordering::Acquire) || !self.is_alive() {
            return cached;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                let _ = tx.send(guest.sync_heap_bytes());
            });
        rx.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| self.live_heap_bytes.load(Ordering::Relaxed))
    }

    /// Forces full GC compaction and allocator pool trimming on the background isolate thread,
    /// returning `(before_heap_bytes, after_heap_bytes)`.
    pub fn compact_memory(&self, aggressive: bool) -> Result<(u64, u64), SandboxError> {
        if self.terminated.load(Ordering::Acquire) || !self.is_alive() {
            return Err(SandboxError::Terminated(
                "Background isolate is not running.".to_owned(),
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                let _ = tx.send(guest.compact_memory(aggressive));
            });
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| SandboxError::QuotaExceeded("GC compaction timed out.".to_owned()))
    }

    /// Evaluates JS synchronously with watchdog timeout enforcement.
    pub fn eval_with_timeout(
        &self,
        label: &str,
        source: &str,
        timeout: Duration,
    ) -> Result<Value, SandboxError> {
        if self.terminated.load(Ordering::Acquire) || !self.is_alive() {
            return Err(SandboxError::Terminated(
                "Background isolate is not running.".to_owned(),
            ));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let label_owned = label.to_owned();
        let src_owned = source.to_owned();
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                let _ = tx.send(guest.eval_script(&label_owned, &src_owned));
            });
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.ext
                    .metrics
                    .watchdog_interrupts
                    .fetch_add(1, Ordering::Relaxed);
                self.isolate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .interrupt();
                Err(SandboxError::QuotaExceeded(format!(
                    "Background script '{label}' exceeded {:?} execution limit and was interrupted.",
                    timeout
                )))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(SandboxError::Terminated(
                "Background isolate disconnected during execution.".to_owned(),
            )),
        }
    }

    /// Delivers a `chrome.runtime.sendMessage` request and awaits the response (bounded by quota).
    pub fn deliver_message(&self, message: ExtensionMessage) -> Result<Value, String> {
        let timeout = self.ext.policy.quota.max_turn_duration;
        let (tx, rx) = mpsc::sync_channel(1);
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                dispatch_runtime_message_async(guest.runtime.context(), &message, tx);
                guest.runtime.run_due();
            });
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let iso = self.isolate.lock().unwrap_or_else(|e| e.into_inner());
                if iso.busy_for().is_some_and(|d| d >= timeout) {
                    self.ext
                        .metrics
                        .watchdog_interrupts
                        .fetch_add(1, Ordering::Relaxed);
                    iso.interrupt();
                }
                Err("Extension background message handler timed out.".to_owned())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("Extension background isolate terminated.".to_owned())
            }
        }
    }

    /// Delivers a port packet asynchronously to the background isolate.
    pub fn deliver_port(&self, packet: PortPacket) {
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                dispatch_port_packet(guest.runtime.context(), &packet);
            });
    }

    /// Broadcasts a named JSON-argument event asynchronously to the background isolate.
    pub fn emit_event(&self, event_name: &str, json_args: Vec<Value>) {
        let name = event_name.to_owned();
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                let cx = guest.runtime.context();
                let mut js_args = Vec::with_capacity(json_args.len());
                for v in &json_args {
                    match json_to_js(v, cx) {
                        Ok(js) => js_args.push(js),
                        Err(_) => return,
                    }
                }
                dispatch_event(cx, &name, &js_args);
            });
    }

    /// Emits `chrome.storage.onChanged` in the background isolate.
    pub fn emit_storage_changed(&self, event: StorageChangedEvent) {
        let changes = serde_json::to_value(&event.changes).unwrap_or(Value::Null);
        let area = Value::String(event.area.as_str().to_owned());
        self.emit_event("storage.onChanged", vec![changes, area]);
    }

    /// Emits `chrome.action.onClicked` for `tab`.
    pub fn emit_action_clicked(&self, tab: TabSnapshot) {
        let val = serde_json::to_value(&tab).unwrap_or(Value::Null);
        self.emit_event("action.onClicked", vec![val]);
    }

    /// Emits `chrome.contextMenus.onClicked`.
    pub fn emit_context_menu_clicked(&self, info: ContextMenuClickInfo, tab: Option<TabSnapshot>) {
        let js_info = serde_json::to_value(&info).unwrap_or(Value::Null);
        let js_tab = tab
            .and_then(|t| serde_json::to_value(&t).ok())
            .unwrap_or(Value::Null);
        self.emit_event("contextMenus.onClicked", vec![js_info, js_tab]);
    }

    /// Evaluates `chrome.webRequest` listeners for a stage (e.g. `"webRequest.onBeforeRequest"`).
    pub fn dispatch_web_request(
        &self,
        event_name: &str,
        details: WebRequestDetails,
        blocking: bool,
    ) -> WebRequestBlockingResponse {
        if !blocking {
            let val = serde_json::to_value(&details).unwrap_or(Value::Null);
            self.emit_event(event_name, vec![val]);
            return WebRequestBlockingResponse::default();
        }
        let event_owned = event_name.to_owned();
        let (tx, rx) = mpsc::sync_channel(1);
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(move |guest, _| {
                let cx = guest.runtime.context();
                let val = serde_json::to_value(&details).unwrap_or(Value::Null);
                let mut decision = WebRequestBlockingResponse::default();
                if let Ok(js_details) = json_to_js(&val, cx) {
                    for ret in dispatch_event(cx, &event_owned, &[js_details]) {
                        if let Ok(json) = js_to_json(&ret, cx)
                            && let Some(obj) = json.as_object()
                        {
                            if obj.get("cancel").and_then(Value::as_bool) == Some(true) {
                                decision.cancel = true;
                                break;
                            }
                            if let Some(redir) = obj.get("redirectUrl").and_then(Value::as_str) {
                                decision.redirect_url = Some(redir.to_owned());
                                break;
                            }
                            if let Some(hdrs) = parse_http_headers(obj.get("requestHeaders")) {
                                decision.request_headers = Some(hdrs);
                            }
                            if let Some(hdrs) = parse_http_headers(obj.get("responseHeaders")) {
                                decision.response_headers = Some(hdrs);
                            }
                        }
                    }
                }
                let _ = tx.send(decision);
            });
        rx.recv_timeout(Duration::from_millis(500))
            .unwrap_or_default()
    }

    /// Interrupts and retires the background isolate from a shared reference.
    pub fn interrupt_and_stop(&self) {
        self.terminated.store(true, Ordering::Release);
        let iso = self.isolate.lock().unwrap_or_else(|e| e.into_inner());
        iso.interrupt();
        iso.retire();
    }

    /// Checks whether the isolate has exceeded its per-turn time budget and interrupts it if so.
    pub fn check_watchdog(&self) -> bool {
        let limit = self.ext.policy.quota.max_turn_duration;
        let iso = self.isolate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(busy) = iso.busy_for()
            && busy > limit
        {
            self.ext
                .metrics
                .watchdog_interrupts
                .fetch_add(1, Ordering::Relaxed);
            return iso.interrupt();
        }
        false
    }

    /// Drains any pending diagnostic/error events emitted by the isolate.
    pub fn take_events(&self) -> Vec<BackgroundEvent> {
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_events()
    }
}

impl ExtensionSandbox for BackgroundIsolate {
    fn extension_id(&self) -> &ExtensionId {
        &self.ext.id
    }

    fn policy(&self) -> &SandboxPolicy {
        &self.ext.policy
    }

    fn metrics(&self) -> Arc<SandboxMetrics> {
        Arc::clone(&self.ext.metrics)
    }

    fn eval_script(&mut self, label: &str, source: &str) -> Result<Value, SandboxError> {
        let timeout = self.ext.policy.quota.max_turn_duration;
        self.eval_with_timeout(label, source, timeout)
    }

    fn interrupt(&self) -> bool {
        self.isolate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .interrupt()
    }

    fn is_alive(&self) -> bool {
        !self.terminated.load(Ordering::Acquire)
            && matches!(
                self.isolate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .health(),
                Health::Alive
            )
    }

    fn terminate(&mut self) {
        if !self.terminated.swap(true, Ordering::AcqRel) {
            self.isolate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retire();
        }
    }
}

impl Drop for BackgroundIsolate {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(feature = "dom")]
struct BackgroundVfsLoader {
    extension_id: ExtensionId,
    vfs: crate::sandbox::ExtensionVfs,
    capabilities: crate::sandbox::CapabilityGate,
}

#[cfg(feature = "dom")]
impl verve_dom::Loader for BackgroundVfsLoader {
    fn handles(&self, scheme: &str) -> bool {
        scheme == "chrome-extension"
    }

    fn fetch(&self, request: verve_dom::LoadRequest, done: Box<dyn FnOnce(verve_dom::LoadResult)>) {
        let result = match self.vfs.serve_url(
            &request.url,
            None,
            Some(&self.extension_id),
            &self.capabilities,
        ) {
            Ok(served) => verve_dom::LoadResult {
                status: served.status,
                url: request.url,
                mime: Some(served.mime.to_owned()),
                headers: vec![("content-type".to_owned(), served.mime.to_owned())],
                body: Ok(served.bytes),
            },
            Err(_) => verve_dom::LoadResult {
                status: 404,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(verve_dom::LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".to_owned(),
                }),
            },
        };
        done(result);
    }
}

/// Extracts `(src, is_module)` pairs from `<script src="...">` tags in a legacy MV2
/// `background.page` HTML file.
fn extract_page_scripts(vfs: &crate::sandbox::ExtensionVfs, page: &str) -> Vec<(String, bool)> {
    let Ok(html) = vfs.read_utf8(page) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find("<script") {
        let start = pos + idx;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + end_rel];
        if let Some(src) = extract_attr(tag, "src") {
            let trimmed = src.trim().trim_start_matches('/');
            if !trimmed.is_empty() && !trimmed.contains("://") {
                let is_module = extract_attr(tag, "type")
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("module"));
                out.push((trimmed.to_owned(), is_module));
            }
        }
        pos = start + end_rel + 1;
    }
    out
}

fn parse_http_headers(raw: Option<&Value>) -> Option<Vec<(String, String)>> {
    let arr = raw?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let value = entry
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push((name.to_owned(), value.to_owned()));
    }
    Some(out)
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let at = lower.find(&needle)?;
    let rest = &tag[at + needle.len()..];
    let quote = rest.as_bytes().first().copied()?;
    if quote == b'"' || quote == b'\'' {
        let inner = &rest[1..];
        let end = inner.find(quote as char)?;
        Some(&inner[..end])
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        Some(&rest[..end])
    }
}

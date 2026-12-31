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

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;
use verve::Runtime;
use verve::boa_engine::Source;
use verve::isolate::{Guest, Health, InterruptHandle, Isolate, Options as IsolateOptions, Outbox};

use crate::api::bridge::{
    ExtensionContext, dispatch_event, dispatch_port_packet, dispatch_runtime_message, js_to_json,
    json_to_js,
};
use crate::api::install_chrome_api;
use crate::id::ExtensionId;
use crate::ipc::{
    ContextMenuClickInfo, ExtensionMessage, PortPacket, TabSnapshot, WebRequestBlockingResponse,
    WebRequestDetails,
};
use crate::manifest::BackgroundConfig;
use crate::sandbox::runtime::build_sandboxed_runtime;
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
    ext: Arc<ExtensionContext>,
    events: Vec<BackgroundEvent>,
}

impl BackgroundGuest {
    fn new(
        ext: Arc<ExtensionContext>,
        transport: Option<Arc<dyn verve::transport::Transport>>,
    ) -> Self {
        let mut runtime = build_sandboxed_runtime(&ext.policy, ext.vfs.clone(), transport);
        let mut events = Vec::new();
        if let Err(err) = install_chrome_api(runtime.context(), Arc::clone(&ext)) {
            events.push(BackgroundEvent::Error(format!(
                "Failed to install Chrome APIs: {err}"
            )));
        }
        Self {
            runtime,
            ext,
            events,
        }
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
        js_to_json(&val, self.runtime.context())
            .map_err(|e| SandboxError::ExecutionFailed(e.to_string()))
    }

    fn boot_manifest_scripts(&mut self) {
        let Some(bg) = self.ext.manifest.background.clone() else {
            return;
        };
        let scripts = match bg {
            BackgroundConfig::ServiceWorker { path, .. } => vec![path],
            BackgroundConfig::Scripts { scripts, .. } => scripts,
            BackgroundConfig::Page { page, .. } => extract_page_scripts(&self.ext.vfs, &page),
        };
        for path in scripts {
            match self.ext.vfs.read_utf8(&path) {
                Ok(source) => {
                    if let Err(err) = self.eval_script(&path, &source) {
                        self.events.push(BackgroundEvent::Error(err.to_string()));
                    }
                }
                Err(err) => {
                    self.events.push(BackgroundEvent::Error(err.to_string()));
                }
            }
        }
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
        self.runtime.run_due();
        self.fire_due_alarms();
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
        for ev in self.events.drain(..) {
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
    terminated: bool,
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
        let reason = install_reason.map(str::to_owned);
        let isolate = Isolate::spawn(
            options,
            move || {
                let mut guest = BackgroundGuest::new(ext_for_thread, transport);
                guest.boot_manifest_scripts();
                if let Some(reason_str) = reason {
                    let details = serde_json::json!({ "reason": reason_str });
                    let cx = guest.runtime.context();
                    if let Ok(js_details) = json_to_js(&details, cx) {
                        dispatch_event(cx, "runtime.onInstalled", &[js_details]);
                    }
                }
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
            terminated: false,
        })
    }

    /// Evaluates JS synchronously with watchdog timeout enforcement.
    pub fn eval_with_timeout(
        &self,
        label: &str,
        source: &str,
        timeout: Duration,
    ) -> Result<Value, SandboxError> {
        if self.terminated || !self.is_alive() {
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
                let res = dispatch_runtime_message(guest.runtime.context(), &message);
                let _ = tx.send(res);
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
        !self.terminated
            && matches!(
                self.isolate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .health(),
                Health::Alive
            )
    }

    fn terminate(&mut self) {
        if !self.terminated {
            self.terminated = true;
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

/// Extracts `<script src="...">` relative paths from a legacy MV2 `background.page` HTML file.
fn extract_page_scripts(vfs: &crate::sandbox::ExtensionVfs, page: &str) -> Vec<String> {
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
                out.push(trimmed.to_owned());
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

//! Host-side controller for an OS-sandboxed out-of-process extension background worker
//! (`--verve-extension --ext-id=<id>`).

mod child;
pub mod protocol;

pub use child::{run_extension_worker, worker_entry_from_args};
pub use protocol::{EXTENSION_WORKER_ROLE, WorkerRpcReply, WorkerToHost};

use std::collections::HashMap;
use std::io::BufReader;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use self::protocol::{
    HostFrame, HostToWorker, HostToWorkerNotify, WorkerCommandReply, WorkerFrame, WorkerInit,
    read_frame, write_frame,
};
use crate::api::bridge::ExtensionContext;
use crate::ipc::{
    ContextMenuClickInfo, ExtensionMessage, PortPacket, TabSnapshot, WebRequestBlockingResponse,
    WebRequestDetails,
};
use crate::sandbox::os::{
    ChildSandboxGuard, OsSandbox, PlatformOsSandbox, extension_os_policy_with_limit,
};
use crate::sandbox::{ApiPermission, SandboxError};

struct ProcessState {
    ext: Arc<ExtensionContext>,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    /// Retains host-side OS sandbox handles (e.g. Win32 Job Object with `KILL_ON_JOB_CLOSE`) for
    /// the entire lifetime of the worker subprocess.
    sandbox_guard: Mutex<Option<ChildSandboxGuard>>,
    stopped: AtomicBool,
    next_request: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<WorkerCommandReply>>>,
}

/// Host handle to one extension's dedicated OS-sandboxed worker subprocess.
pub struct ExtensionWorkerProcess {
    pid: u32,
    state: Arc<ProcessState>,
}

impl ExtensionWorkerProcess {
    /// Spawns `<executable> --verve-extension --ext-id=<id>` under `verve-sandbox`, completes
    /// the startup handshake, and starts the host-authoritative RPC dispatcher thread.
    pub fn spawn(
        executable: &Path,
        ext: Arc<ExtensionContext>,
        install_reason: Option<&str>,
    ) -> Result<Self, SandboxError> {
        Self::spawn_with_prefix_args(executable, &[], ext, install_reason)
    }

    /// Spawns a sandboxed extension worker with optional extra leading CLI arguments (useful for
    /// integration tests running inside a test harness binary).
    pub fn spawn_with_prefix_args(
        executable: &Path,
        prefix_args: &[&str],
        ext: Arc<ExtensionContext>,
        install_reason: Option<&str>,
    ) -> Result<Self, SandboxError> {
        let os_sandbox = PlatformOsSandbox::new(extension_os_policy_with_limit(
            &ext.id,
            false,
            ext.policy.quota.max_extension_memory_bytes,
        ));
        let mut cmd = Command::new(executable);
        cmd.args(prefix_args);
        if prefix_args.is_empty() {
            cmd.arg(EXTENSION_WORKER_ROLE)
                .arg(format!("--ext-id={}", ext.id));
        } else {
            cmd.env("VERVE_EXTENSION_WORKER_ID", ext.id.as_str());
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        os_sandbox.prepare_command(&mut cmd)?;

        let mut child = cmd.spawn().map_err(|e| {
            SandboxError::ExecutionFailed(format!("Failed to spawn extension worker: {e}"))
        })?;
        let sandbox_guard = os_sandbox.attach_child(&child)?;
        let pid = child.id();
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SandboxError::ExecutionFailed("Missing worker stdin pipe.".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SandboxError::ExecutionFailed("Missing worker stdout pipe.".into()))?;

        let init = WorkerInit {
            extension_id: ext.id.clone(),
            manifest_raw: ext.manifest.raw.clone(),
            quota: ext.policy.quota.clone(),
            ui_locale: ext.i18n.ui_language().to_owned(),
            i18n_messages: ext.i18n.resolved_messages(),
            install_reason: install_reason.map(str::to_owned),
        };
        write_frame(&mut stdin, &HostFrame::Init(Box::new(init)))
            .map_err(|e| SandboxError::ExecutionFailed(format!("Worker init write failed: {e}")))?;

        let state = Arc::new(ProcessState {
            ext: Arc::clone(&ext),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            sandbox_guard: Mutex::new(Some(sandbox_guard)),
            stopped: AtomicBool::new(false),
            next_request: AtomicU64::new(0),
            pending: Mutex::default(),
        });

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let reader_state = Arc::clone(&state);
        thread::Builder::new()
            .name(format!("ext-proc-{}", &ext.id.as_str()[..8]))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                reader_loop(reader_state, BufReader::new(stdout), ready_tx);
            })
            .map_err(|e| SandboxError::ExecutionFailed(format!("Worker reader thread: {e}")))?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(child_pid)) if child_pid == pid => Ok(Self { pid, state }),
            Ok(Ok(_)) => {
                state.stop();
                Err(SandboxError::ExecutionFailed(
                    "Extension worker PID mismatch.".into(),
                ))
            }
            Ok(Err(err)) => {
                state.stop();
                Err(SandboxError::ExecutionFailed(err))
            }
            Err(_) => {
                state.stop();
                Err(SandboxError::QuotaExceeded(
                    "Extension worker timed out during startup.".into(),
                ))
            }
        }
    }

    /// OS process ID of the isolated extension worker subprocess.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Queries the live OS physical/committed memory footprint in bytes of this worker process
    /// (macOS `ri_phys_footprint`, Linux `/proc/<pid>/statm` RSS, Windows Job committed bytes).
    pub fn memory_bytes(&self) -> Option<u64> {
        if self.state.stopped.load(Ordering::Acquire) {
            return None;
        }
        self.state
            .sandbox_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|guard| guard.memory_bytes(self.pid))
    }

    /// Requests synchronous GC compaction and free-pool trimming inside the worker subprocess,
    /// returning `(js_heap_bytes, process_rss_bytes)`.
    pub fn compact_memory(&self, aggressive: bool) -> Result<(u64, Option<u64>), SandboxError> {
        let reply = self.request(
            HostToWorker::CompactMemory { aggressive },
            Duration::from_secs(3),
        )?;
        match reply {
            WorkerCommandReply::MemoryStats {
                js_heap_bytes,
                process_rss_bytes,
            } => Ok((js_heap_bytes, process_rss_bytes)),
            _ => Err(SandboxError::ExecutionFailed(
                "Unexpected worker compact_memory reply.".into(),
            )),
        }
    }

    /// Sends a non-blocking GC compaction hint to the worker subprocess.
    pub fn notify_compact_memory(&self, aggressive: bool) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::CompactMemory {
                aggressive,
            }));
    }

    /// Evaluates JS synchronously inside the worker subprocess with timeout enforcement.
    pub fn eval_with_timeout(
        &self,
        label: &str,
        source: &str,
        timeout: Duration,
    ) -> Result<Value, SandboxError> {
        let reply = self.request(
            HostToWorker::Eval {
                label: label.to_owned(),
                source: source.to_owned(),
                timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
            },
            timeout + Duration::from_secs(1),
        )?;
        match reply {
            WorkerCommandReply::Eval(Ok(v)) => Ok(v),
            WorkerCommandReply::Eval(Err(e)) => Err(SandboxError::ExecutionFailed(e)),
            _ => Err(SandboxError::ExecutionFailed(
                "Unexpected worker eval reply.".into(),
            )),
        }
    }

    /// Delivers a `chrome.runtime.onMessage` payload to the worker subprocess.
    pub fn deliver_message(&self, message: ExtensionMessage) -> Result<Value, String> {
        let reply = self
            .request(
                HostToWorker::DeliverMessage(message),
                self.state.ext.policy.quota.max_turn_duration + Duration::from_secs(1),
            )
            .map_err(|e| e.to_string())?;
        match reply {
            WorkerCommandReply::Message(res) => res,
            _ => Err("Unexpected worker message reply.".to_owned()),
        }
    }

    /// Delivers a port packet to the worker subprocess.
    pub fn deliver_port(&self, packet: PortPacket) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::DeliverPort(packet)));
    }

    /// Emits a Chrome event inside the worker subprocess.
    pub fn emit_event(&self, event_name: &str, args: Vec<Value>) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::EmitEvent {
                event_name: event_name.to_owned(),
                args,
            }));
    }

    /// Broadcasts `chrome.storage.onChanged` to the worker subprocess.
    pub fn emit_storage_changed(&self, event: crate::storage::StorageChangedEvent) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::StorageChanged(
                event,
            )));
    }

    /// Dispatches `chrome.action.onClicked` to the worker subprocess.
    pub fn emit_action_clicked(&self, tab: TabSnapshot) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::ActionClicked(tab)));
    }

    /// Dispatches `chrome.contextMenus.onClicked` to the worker subprocess.
    pub fn emit_context_menu_clicked(&self, info: ContextMenuClickInfo, tab: Option<TabSnapshot>) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::ContextMenuClicked {
                info,
                tab,
            }));
    }

    /// Invokes `chrome.webRequest` listeners in the worker subprocess.
    pub fn dispatch_web_request(
        &self,
        event_name: &str,
        details: WebRequestDetails,
        blocking: bool,
    ) -> WebRequestBlockingResponse {
        let reply = self.request(
            HostToWorker::InspectWebRequest {
                event_name: event_name.to_owned(),
                details,
                blocking,
            },
            Duration::from_secs(2),
        );
        match reply {
            Ok(WorkerCommandReply::WebRequest(resp)) => resp,
            _ => WebRequestBlockingResponse::default(),
        }
    }

    /// Checks worker health (returns false if the child process has exited).
    pub fn is_alive(&self) -> bool {
        !self.state.stopped.load(Ordering::Acquire)
    }

    /// Terminates the worker subprocess cleanly.
    pub fn terminate(&self) {
        self.state
            .send_frame(&HostFrame::Notify(HostToWorkerNotify::Shutdown));
        self.state.stop();
    }

    fn request(
        &self,
        cmd: HostToWorker,
        timeout: Duration,
    ) -> Result<WorkerCommandReply, SandboxError> {
        if self.state.stopped.load(Ordering::Acquire) {
            return Err(SandboxError::Terminated(
                "Extension worker process has exited.".into(),
            ));
        }
        let id = self.state.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        self.state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if !self.state.send_frame(&HostFrame::Request { id, cmd }) {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(SandboxError::Terminated(
                "Extension worker pipe closed.".into(),
            ));
        }
        rx.recv_timeout(timeout).map_err(|_| {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            SandboxError::QuotaExceeded("Extension worker request timed out.".into())
        })
    }
}

impl Drop for ExtensionWorkerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl ProcessState {
    fn send_frame(&self, frame: &HostFrame) -> bool {
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stdin) = guard.as_mut() else {
            return false;
        };
        if write_frame(stdin, frame).is_err() {
            *guard = None;
            return false;
        }
        true
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.sandbox_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

fn reader_loop(
    state: Arc<ProcessState>,
    mut stdout: impl std::io::Read,
    ready_tx: mpsc::SyncSender<Result<u32, String>>,
) {
    let mut signaled_ready = false;
    while !state.stopped.load(Ordering::Acquire) {
        let frame = match read_frame::<WorkerFrame>(&mut stdout) {
            Ok(f) => f,
            Err(err) => {
                if !signaled_ready {
                    let _ = ready_tx.send(Err(format!("Worker exited before Ready: {err}")));
                }
                break;
            }
        };
        match frame {
            WorkerFrame::Ready { pid } => {
                signaled_ready = true;
                let _ = ready_tx.send(Ok(pid));
            }
            WorkerFrame::Reply { id, reply } => {
                if let Some(tx) = state
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id)
                {
                    let _ = tx.send(reply);
                }
            }
            WorkerFrame::Rpc { id, req } => {
                let rpc_state = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name(format!("ext-rpc-{id}"))
                    .spawn(move || {
                        let reply = dispatch_worker_rpc(&rpc_state.ext, *req);
                        rpc_state.send_frame(&HostFrame::RpcReply { id, reply });
                    });
            }
        }
    }
    state.stop();
}

/// Executes a worker or privileged extension-page RPC against the host's authoritative
/// [`ExtensionContext`], re-verifying every capability, VFS boundary, and host permission on the
/// trusted host side.
pub fn dispatch_worker_rpc(ext: &ExtensionContext, req: WorkerToHost) -> WorkerRpcReply {
    match req {
        WorkerToHost::VfsRead { path } => match ext.vfs.read_bytes(&path) {
            Ok(bytes) => WorkerRpcReply::Bytes(bytes),
            Err(err) => WorkerRpcReply::Err(err.to_string()),
        },
        WorkerToHost::StorageOp { area, op } => {
            if let Err(err) = ext.require_api(ApiPermission::Storage) {
                return WorkerRpcReply::Err(err);
            }
            let unlimited = ext
                .policy
                .capabilities
                .has_api(&ApiPermission::UnlimitedStorage);
            match ext.storage.execute_op(&ext.id, area, op, unlimited, false) {
                Ok(reply) => WorkerRpcReply::Storage(reply),
                Err(err) => WorkerRpcReply::Err(err),
            }
        }
        WorkerToHost::StorageSetAccessLevel(level) => {
            if let Err(err) = ext.require_api(ApiPermission::Storage) {
                return WorkerRpcReply::Err(err);
            }
            ext.storage.set_session_access_level(&ext.id, level);
            WorkerRpcReply::Ok
        }
        WorkerToHost::RouteRuntimeMessage {
            target,
            mut sender,
            payload,
        } => {
            // Host stamps authoritative sender identity so a compromised worker cannot spoof ID.
            sender.id = Some(ext.id.as_str().to_owned());
            sender.origin = Some(ext.id.origin());
            match ext.router.send_runtime_message(&target, sender, payload) {
                Ok(v) => WorkerRpcReply::Json(v),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::SendTabMessage {
            tab_id,
            mut sender,
            payload,
        } => {
            sender.id = Some(ext.id.as_str().to_owned());
            sender.origin = Some(ext.id.origin());
            match ext
                .router
                .send_tab_message(&ext.id, tab_id, sender, payload)
            {
                Ok(v) => WorkerRpcReply::Json(v),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::OpenPort {
            target_tab,
            mut descriptor,
        } => {
            descriptor.extension_id = ext.id.clone();
            descriptor.sender.id = Some(ext.id.as_str().to_owned());
            ok_or_err(ext.router.open_port(target_tab, *descriptor))
        }
        WorkerToHost::PostPort(packet) => ok_or_err(ext.router.post_port_message(packet)),
        WorkerToHost::ReloadSelf => {
            ext.router.reload_extension(&ext.id);
            WorkerRpcReply::Ok
        }
        other => dispatch_host_and_dnr_rpc(ext, other),
    }
}

fn dispatch_host_and_dnr_rpc(ext: &ExtensionContext, req: WorkerToHost) -> WorkerRpcReply {
    match req {
        WorkerToHost::QueryTabs(query) => {
            let tabs = ext
                .host
                .query_tabs(&query)
                .into_iter()
                .map(|t| redact_if_needed(ext, t))
                .collect();
            WorkerRpcReply::Tabs(tabs)
        }
        WorkerToHost::TabById(tab_id) => {
            WorkerRpcReply::OptTab(ext.host.tab_by_id(tab_id).map(|t| redact_if_needed(ext, t)))
        }
        WorkerToHost::CreateTab(props) => match ext.host.create_tab(props) {
            Ok(t) => WorkerRpcReply::Tab(redact_if_needed(ext, t)),
            Err(e) => WorkerRpcReply::Err(e),
        },
        WorkerToHost::UpdateTab { tab_id, props } => match ext.host.update_tab(tab_id, props) {
            Ok(t) => WorkerRpcReply::Tab(redact_if_needed(ext, t)),
            Err(e) => WorkerRpcReply::Err(e),
        },
        WorkerToHost::RemoveTabs(ids) => ok_or_err(ext.host.remove_tabs(&ids)),
        WorkerToHost::ReloadTab {
            tab_id,
            bypass_cache,
        } => ok_or_err(ext.host.reload_tab(tab_id, bypass_cache)),
        WorkerToHost::DuplicateTab(tab_id) => match ext.host.duplicate_tab(tab_id) {
            Ok(t) => WorkerRpcReply::Tab(redact_if_needed(ext, t)),
            Err(e) => WorkerRpcReply::Err(e),
        },
        WorkerToHost::ExecuteScript {
            tab_id,
            mut injection,
        } => {
            if let Err(err) = ext.require_api(ApiPermission::Scripting) {
                return WorkerRpcReply::Err(err);
            }
            if let Err(err) = require_tab_host(ext, tab_id) {
                return WorkerRpcReply::Err(err);
            }
            injection.extension_id = ext.id.clone();
            match ext.host.execute_script_in_tab(tab_id, injection) {
                Ok(r) => WorkerRpcReply::ScriptResults(r),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::InsertCss {
            tab_id,
            mut injection,
        } => {
            if let Err(err) = ext.require_api(ApiPermission::Scripting) {
                return WorkerRpcReply::Err(err);
            }
            if let Err(err) = require_tab_host(ext, tab_id) {
                return WorkerRpcReply::Err(err);
            }
            injection.extension_id = ext.id.clone();
            ok_or_err(ext.host.insert_css_in_tab(tab_id, injection))
        }
        WorkerToHost::RemoveCss { tab_id, key } => {
            if let Err(err) = ext.require_api(ApiPermission::Scripting) {
                return WorkerRpcReply::Err(err);
            }
            ok_or_err(ext.host.remove_css_in_tab(tab_id, &ext.id, &key))
        }
        other => dispatch_cookies_action_dnr_rpc(ext, other),
    }
}

fn dispatch_cookies_action_dnr_rpc(ext: &ExtensionContext, req: WorkerToHost) -> WorkerRpcReply {
    match req {
        WorkerToHost::CookiesQuery(filter) => {
            if let Err(err) = ext.require_api(ApiPermission::Cookies) {
                return WorkerRpcReply::Err(err);
            }
            match ext.host.cookies_query(&filter) {
                Ok(c) => WorkerRpcReply::Cookies(c),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::CookiesSet(details) => {
            if let Err(err) = ext.require_api(ApiPermission::Cookies) {
                return WorkerRpcReply::Err(err);
            }
            if let Ok(parsed) = url::Url::parse(&details.url)
                && let Err(err) = ext.require_host(&parsed, None)
            {
                return WorkerRpcReply::Err(err);
            }
            match ext.host.cookies_set(details) {
                Ok(c) => WorkerRpcReply::Cookie(c),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::CookiesRemove { url, name } => {
            if let Err(err) = ext.require_api(ApiPermission::Cookies) {
                return WorkerRpcReply::Err(err);
            }
            if let Ok(parsed) = url::Url::parse(&url)
                && let Err(err) = ext.require_host(&parsed, None)
            {
                return WorkerRpcReply::Err(err);
            }
            match ext.host.cookies_remove(&url, &name) {
                Ok(r) => WorkerRpcReply::OptCookieRemoved(r),
                Err(e) => WorkerRpcReply::Err(e),
            }
        }
        WorkerToHost::ActionChanged { tab_id, state } => {
            ext.actions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .update(tab_id, |s| *s = state.clone());
            ext.host.on_action_changed(&ext.id, tab_id, &state);
            WorkerRpcReply::Ok
        }
        WorkerToHost::ContextMenusChanged(items) => {
            if let Err(err) = ext.require_api(ApiPermission::ContextMenus) {
                return WorkerRpcReply::Err(err);
            }
            *ext.context_menus.lock().unwrap_or_else(|e| e.into_inner()) = items.clone();
            ext.host.on_context_menus_changed(&ext.id, &items);
            WorkerRpcReply::Ok
        }
        other => dispatch_dnr_rpc(ext, other),
    }
}

fn dispatch_dnr_rpc(ext: &ExtensionContext, req: WorkerToHost) -> WorkerRpcReply {
    match req {
        WorkerToHost::DnrUpdateDynamic {
            remove_ids,
            add_rules,
        } => {
            if !ext.policy.capabilities.has_dnr_api() {
                return WorkerRpcReply::Err("Missing declarativeNetRequest permission.".into());
            }
            ok_or_err(
                ext.dnr
                    .update_dynamic_rules(&ext.id, &remove_ids, add_rules),
            )
        }
        WorkerToHost::DnrUpdateSession {
            remove_ids,
            add_rules,
        } => {
            if !ext.policy.capabilities.has_dnr_api() {
                return WorkerRpcReply::Err("Missing declarativeNetRequest permission.".into());
            }
            ok_or_err(
                ext.dnr
                    .update_session_rules(&ext.id, &remove_ids, add_rules),
            )
        }
        WorkerToHost::DnrGetDynamic => WorkerRpcReply::DnrRules(ext.dnr.dynamic_rules(&ext.id)),
        WorkerToHost::DnrGetSession => WorkerRpcReply::DnrRules(ext.dnr.session_rules(&ext.id)),
        WorkerToHost::DnrUpdateEnabledRulesets {
            enable_ids,
            disable_ids,
        } => {
            if !ext.policy.capabilities.has_dnr_api() {
                return WorkerRpcReply::Err("Missing declarativeNetRequest permission.".into());
            }
            ok_or_err(
                ext.dnr
                    .update_enabled_rulesets(&ext.id, &enable_ids, &disable_ids),
            )
        }
        WorkerToHost::DnrGetEnabledRulesets => {
            WorkerRpcReply::Strings(ext.dnr.enabled_rulesets(&ext.id))
        }
        WorkerToHost::DnrGetMatched => WorkerRpcReply::MatchedRules(ext.dnr.matched_rules(&ext.id)),
        _ => WorkerRpcReply::Err("Unhandled worker RPC.".to_owned()),
    }
}

fn require_tab_host(ext: &ExtensionContext, tab_id: u64) -> Result<(), String> {
    let tab = ext
        .host
        .tab_by_id(tab_id)
        .ok_or_else(|| format!("No tab with id {tab_id}."))?;
    let Some(raw) = tab.url.as_deref() else {
        return Err(format!("Tab {tab_id} has no URL."));
    };
    let parsed = url::Url::parse(raw).map_err(|e| format!("Invalid tab URL: {e}"))?;
    if parsed.scheme() == "chrome-extension" {
        return Err("Cannot access a chrome-extension:// URL.".to_owned());
    }
    ext.require_host(&parsed, Some(tab_id))
}

fn redact_if_needed(ext: &ExtensionContext, tab: TabSnapshot) -> TabSnapshot {
    let has_tabs = ext.policy.capabilities.has_api(&ApiPermission::Tabs);
    let has_host = tab
        .url
        .as_deref()
        .and_then(|u| url::Url::parse(u).ok())
        .is_some_and(|u| ext.policy.capabilities.allows_host(&u, Some(tab.id)));
    if has_tabs || has_host {
        tab
    } else {
        tab.redacted()
    }
}

fn ok_or_err(res: Result<(), String>) -> WorkerRpcReply {
    match res {
        Ok(()) => WorkerRpcReply::Ok,
        Err(e) => WorkerRpcReply::Err(e),
    }
}

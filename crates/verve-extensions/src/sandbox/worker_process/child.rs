//! Child-process entrypoint (`--verve-extension --ext-id=<id>`) running one extension's
//! background worker inside the unified OS sandbox ([`verve_sandbox`]).

use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::protocol::{
    EXTENSION_WORKER_ROLE, HostFrame, HostToWorker, HostToWorkerNotify, WorkerCommandReply,
    WorkerFrame, WorkerInit, WorkerRpcReply, WorkerToHost, read_frame, write_frame,
};
use crate::api::bridge::{ActionStore, ExtensionContext, MessageRouter};
use crate::dnr::{DnrEngine, DnrRule, MatchedRuleInfo, RemoteDnrClient};
use crate::host::ExtensionHost;
use crate::i18n::I18nCatalog;
use crate::id::ExtensionId;
use crate::ipc::{
    ActionState, ContextMenuItem, CookieFilter, CookieRecord, CookieSetDetails, CssInjection,
    DynamicScriptInjection, ExtensionMessage, MessageSender, PortDescriptor, PortPacket, StorageOp,
    StorageReply, TabCreateProps, TabQuery, TabSnapshot, TabUpdateProps,
};
use crate::manifest::Manifest;
use crate::sandbox::background::BackgroundIsolate;
use crate::sandbox::os::{
    OsSandbox, PlatformOsSandbox, current_process_memory_bytes, extension_os_policy,
};
use crate::sandbox::vfs::{ExtensionVfs, RemoteVfsClient};
use crate::sandbox::{SandboxContextKind, SandboxError, SandboxMetrics, SandboxPolicy};
use crate::storage::{ExtensionStorage, RemoteStorageClient, StorageAccessLevel, StorageAreaKind};

/// Inspects process CLI arguments and, if launched as `--verve-extension --ext-id=<id>`,
/// enforces the OS sandbox and runs the isolated extension worker until host shutdown.
pub fn worker_entry_from_args() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(EXTENSION_WORKER_ROLE.as_ref()) {
        return None;
    }
    let id_str = args
        .next()
        .and_then(|a| a.into_string().ok())
        .and_then(|s| s.strip_prefix("--ext-id=").map(str::to_owned));
    let Some(id) = id_str.and_then(|s| ExtensionId::parse(&s).ok()) else {
        eprintln!("verve-extension: invalid or missing --ext-id");
        return Some(ExitCode::FAILURE);
    };
    if args.next().is_some() {
        eprintln!("verve-extension: unexpected trailing arguments");
        return Some(ExitCode::FAILURE);
    }
    Some(match run_extension_worker(id) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("verve-extension worker error: {err}");
            ExitCode::FAILURE
        }
    })
}

/// Hardens the current process with `verve-sandbox` (`ExtensionWorker`, zero host FS writes,
/// zero direct network) and drives the extension worker event loop over stdin/stdout pipes.
pub fn run_extension_worker(expected_id: ExtensionId) -> io::Result<()> {
    #[cfg(unix)]
    verve_sandbox::memory::prime_memory_monitor();
    let os_policy = extension_os_policy(&expected_id, false);
    PlatformOsSandbox::new(os_policy)
        .harden_current_process()
        .map_err(io::Error::from)?;

    let mut stdin = BufReader::new(io::stdin());
    let HostFrame::Init(init) = read_frame(&mut stdin)? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected extension worker Init frame",
        ));
    };
    if init.extension_id != expected_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "extension worker identity mismatch",
        ));
    }

    let bridge = Arc::new(ChildBridge::new(init.ui_locale.clone()));
    let ctx = build_worker_context(&init, Arc::clone(&bridge))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<Arc<BackgroundIsolate>, String>>(1);
    let boot_ctx = Arc::clone(&ctx);
    let reason = init.install_reason.clone();
    // Spawn isolate initialization on a helper thread so the stdin reader loop can immediately
    // answer `VfsRead` / `StorageOp` RPCs emitted while the background script boots!
    thread::Builder::new()
        .name("ext-worker-boot".into())
        .spawn(move || {
            let res = BackgroundIsolate::spawn(boot_ctx, None, reason.as_deref())
                .map(Arc::new)
                .map_err(|e| e.to_string());
            let _ = ready_tx.send(res);
        })?;

    let bridge_for_ready = Arc::clone(&bridge);
    let isolate_slot: Arc<Mutex<Option<Arc<BackgroundIsolate>>>> = Arc::default();
    let slot_for_ready = Arc::clone(&isolate_slot);
    thread::Builder::new()
        .name("ext-worker-ready".into())
        .spawn(move || match ready_rx.recv() {
            Ok(Ok(iso)) => {
                *slot_for_ready.lock().unwrap_or_else(|e| e.into_inner()) = Some(iso);
                let _ = bridge_for_ready.send_frame(&WorkerFrame::Ready {
                    pid: std::process::id(),
                });
            }
            Ok(Err(err)) => {
                eprintln!("verve-extension boot failed: {err}");
                std::process::exit(1);
            }
            Err(_) => std::process::exit(1),
        })?;

    read_host_loop(stdin, bridge, isolate_slot)
}

fn read_host_loop(
    mut stdin: impl io::Read,
    bridge: Arc<ChildBridge>,
    isolate_slot: Arc<Mutex<Option<Arc<BackgroundIsolate>>>>,
) -> io::Result<()> {
    loop {
        let frame = match read_frame::<HostFrame>(&mut stdin) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        match frame {
            HostFrame::Init(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate Init frame",
                ));
            }
            HostFrame::RpcReply { id, reply } => bridge.complete_rpc(id, reply),
            HostFrame::Notify(HostToWorkerNotify::Shutdown) => {
                if let Some(iso) = isolate_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    iso.interrupt_and_stop();
                }
                return Ok(());
            }
            HostFrame::Notify(notify) => {
                if let Some(iso) = isolate_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    apply_notify(&iso, notify);
                }
            }
            HostFrame::Request { id, cmd } => {
                let iso = isolate_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let tx = Arc::clone(&bridge);
                thread::Builder::new()
                    .name(format!("ext-req-{id}"))
                    .spawn(move || {
                        let reply = match iso {
                            Some(iso) => execute_command(&iso, cmd),
                            None => WorkerCommandReply::Eval(Err(
                                "Extension worker isolate not ready.".to_owned(),
                            )),
                        };
                        let _ = tx.send_frame(&WorkerFrame::Reply { id, reply });
                    })?;
            }
        }
    }
}

fn apply_notify(iso: &BackgroundIsolate, notify: HostToWorkerNotify) {
    match notify {
        HostToWorkerNotify::EmitEvent { event_name, args } => iso.emit_event(&event_name, args),
        HostToWorkerNotify::DeliverPort(packet) => iso.deliver_port(packet),
        HostToWorkerNotify::StorageChanged(event) => iso.emit_storage_changed(event),
        HostToWorkerNotify::ActionClicked(tab) => iso.emit_action_clicked(tab),
        HostToWorkerNotify::ContextMenuClicked { info, tab } => {
            iso.emit_context_menu_clicked(info, tab);
        }
        HostToWorkerNotify::CompactMemory { aggressive } => {
            let _ = iso.compact_memory(aggressive);
        }
        HostToWorkerNotify::Shutdown => {}
    }
}

fn execute_command(iso: &BackgroundIsolate, cmd: HostToWorker) -> WorkerCommandReply {
    match cmd {
        HostToWorker::Eval {
            label,
            source,
            timeout_ms,
        } => WorkerCommandReply::Eval(
            iso.eval_with_timeout(&label, &source, Duration::from_millis(timeout_ms))
                .map_err(|e| e.to_string()),
        ),
        HostToWorker::DeliverMessage(msg) => WorkerCommandReply::Message(iso.deliver_message(msg)),
        HostToWorker::InspectWebRequest {
            event_name,
            details,
            blocking,
        } => {
            WorkerCommandReply::WebRequest(iso.dispatch_web_request(&event_name, details, blocking))
        }
        HostToWorker::CompactMemory { aggressive } => {
            let js_heap_bytes = iso
                .compact_memory(aggressive)
                .map_or_else(|_| iso.heap_live_bytes(), |(_, after)| after);
            WorkerCommandReply::MemoryStats {
                js_heap_bytes,
                process_rss_bytes: current_process_memory_bytes(),
            }
        }
    }
}

fn build_worker_context(
    init: &WorkerInit,
    bridge: Arc<ChildBridge>,
) -> Result<Arc<ExtensionContext>, String> {
    let manifest_text = serde_json::to_string(&init.manifest_raw).map_err(|e| e.to_string())?;
    let manifest = Manifest::parse(&manifest_text)?;
    let mut policy = SandboxPolicy::from_manifest(
        init.extension_id.clone(),
        &manifest,
        SandboxContextKind::BackgroundWorker,
        init.quota.clone(),
    )?;
    policy.block_direct_network = true;
    let vfs = ExtensionVfs::from_remote(
        init.extension_id.clone(),
        Arc::clone(&bridge) as Arc<dyn RemoteVfsClient>,
        policy.quota.max_vfs_file_bytes,
    );
    let i18n = Arc::new(I18nCatalog::from_resolved(
        init.extension_id.clone(),
        init.ui_locale.clone(),
        init.i18n_messages.clone(),
    ));
    let storage = ExtensionStorage::remote(Arc::clone(&bridge) as Arc<dyn RemoteStorageClient>);
    let dnr = DnrEngine::remote(Arc::clone(&bridge) as Arc<dyn RemoteDnrClient>);
    let sender = MessageSender {
        id: Some(init.extension_id.as_str().to_owned()),
        url: Some(init.extension_id.url_for("_generated_background_page")),
        origin: Some(init.extension_id.origin()),
        ..Default::default()
    };
    Ok(Arc::new(ExtensionContext {
        id: init.extension_id.clone(),
        actions: Arc::new(Mutex::new(ActionStore::from_manifest(&manifest))),
        manifest,
        policy,
        metrics: Arc::new(SandboxMetrics::default()),
        vfs,
        i18n,
        storage,
        dnr,
        host: Arc::clone(&bridge) as Arc<dyn ExtensionHost>,
        router: bridge as Arc<dyn MessageRouter>,
        alarms: Arc::default(),
        context_menus: Arc::default(),
        dynamic_scripts: Arc::default(),
        web_request: Arc::default(),
        sender,
        is_content_script: false,
        next_port_id: Arc::new(AtomicU64::new(1_000_000)),
    }))
}

#[derive(Debug)]
struct ChildBridge {
    ui_locale: String,
    write_lock: Mutex<()>,
    next_rpc: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<WorkerRpcReply>>>,
}

impl ChildBridge {
    fn new(ui_locale: String) -> Self {
        Self {
            ui_locale,
            write_lock: Mutex::new(()),
            next_rpc: AtomicU64::new(0),
            pending: Mutex::default(),
        }
    }

    fn send_frame(&self, frame: &WorkerFrame) -> io::Result<()> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = io::stdout().lock();
        write_frame(&mut out, frame)?;
        out.flush()
    }

    fn call(&self, req: WorkerToHost) -> Result<WorkerRpcReply, String> {
        let id = self.next_rpc.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(err) = self.send_frame(&WorkerFrame::Rpc {
            id,
            req: Box::new(req),
        }) {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(format!("Host IPC write failed: {err}"));
        }
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| "Extension host RPC timed out.".to_owned())
    }

    fn complete_rpc(&self, id: u64, reply: WorkerRpcReply) {
        if let Some(tx) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            let _ = tx.send(reply);
        }
    }
}

impl RemoteVfsClient for ChildBridge {
    fn read_bytes(&self, rel_path: &str) -> Result<Vec<u8>, SandboxError> {
        match self.call(WorkerToHost::VfsRead {
            path: rel_path.to_owned(),
        }) {
            Ok(WorkerRpcReply::Bytes(b)) => Ok(b),
            Ok(WorkerRpcReply::Err(e)) | Err(e) => Err(SandboxError::VfsViolation(e)),
            Ok(_) => Err(SandboxError::VfsViolation(
                "Unexpected VFS RPC reply.".into(),
            )),
        }
    }
}

impl RemoteStorageClient for ChildBridge {
    fn execute(
        &self,
        _extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String> {
        match self.call(WorkerToHost::StorageOp { area, op })? {
            WorkerRpcReply::Storage(reply) => Ok(reply),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected storage RPC reply.".to_owned()),
        }
    }

    fn set_session_access_level(
        &self,
        _extension_id: &ExtensionId,
        level: StorageAccessLevel,
    ) -> Result<(), String> {
        match self.call(WorkerToHost::StorageSetAccessLevel(level))? {
            WorkerRpcReply::Ok => Ok(()),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected storage RPC reply.".to_owned()),
        }
    }
}

impl RemoteDnrClient for ChildBridge {
    fn update_dynamic_rules(
        &self,
        _: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::DnrUpdateDynamic {
            remove_ids: remove_ids.to_vec(),
            add_rules,
        })?)
    }

    fn update_session_rules(
        &self,
        _: &ExtensionId,
        remove_ids: &[u32],
        add_rules: Vec<DnrRule>,
    ) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::DnrUpdateSession {
            remove_ids: remove_ids.to_vec(),
            add_rules,
        })?)
    }

    fn dynamic_rules(&self, _: &ExtensionId) -> Vec<DnrRule> {
        match self.call(WorkerToHost::DnrGetDynamic) {
            Ok(WorkerRpcReply::DnrRules(r)) => r,
            _ => Vec::new(),
        }
    }

    fn session_rules(&self, _: &ExtensionId) -> Vec<DnrRule> {
        match self.call(WorkerToHost::DnrGetSession) {
            Ok(WorkerRpcReply::DnrRules(r)) => r,
            _ => Vec::new(),
        }
    }

    fn update_enabled_rulesets(
        &self,
        _: &ExtensionId,
        enable_ids: &[String],
        disable_ids: &[String],
    ) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::DnrUpdateEnabledRulesets {
            enable_ids: enable_ids.to_vec(),
            disable_ids: disable_ids.to_vec(),
        })?)
    }

    fn enabled_rulesets(&self, _: &ExtensionId) -> Vec<String> {
        match self.call(WorkerToHost::DnrGetEnabledRulesets) {
            Ok(WorkerRpcReply::Strings(s)) => s,
            _ => Vec::new(),
        }
    }

    fn matched_rules(&self, _: &ExtensionId) -> Vec<MatchedRuleInfo> {
        match self.call(WorkerToHost::DnrGetMatched) {
            Ok(WorkerRpcReply::MatchedRules(m)) => m,
            _ => Vec::new(),
        }
    }
}

impl MessageRouter for ChildBridge {
    fn is_remote(&self) -> bool {
        true
    }

    fn send_runtime_message(
        &self,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        match self.call(WorkerToHost::RouteRuntimeMessage {
            target: target.clone(),
            sender,
            payload,
        })? {
            WorkerRpcReply::Json(v) => Ok(v),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected message RPC reply.".to_owned()),
        }
    }

    fn send_tab_message(
        &self,
        _extension_id: &ExtensionId,
        tab_id: u64,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        match self.call(WorkerToHost::SendTabMessage {
            tab_id,
            sender,
            payload,
        })? {
            WorkerRpcReply::Json(v) => Ok(v),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected tab message RPC reply.".to_owned()),
        }
    }

    fn open_port(&self, target_tab: Option<u64>, descriptor: PortDescriptor) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::OpenPort {
            target_tab,
            descriptor: Box::new(descriptor),
        })?)
    }

    fn post_port_message(&self, packet: PortPacket) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::PostPort(packet))?)
    }

    fn reload_extension(&self, _extension_id: &ExtensionId) {
        let _ = self.call(WorkerToHost::ReloadSelf);
    }
}

impl ExtensionHost for ChildBridge {
    fn is_remote(&self) -> bool {
        true
    }

    fn query_tabs(&self, query: &TabQuery) -> Vec<TabSnapshot> {
        match self.call(WorkerToHost::QueryTabs(query.clone())) {
            Ok(WorkerRpcReply::Tabs(t)) => t,
            _ => Vec::new(),
        }
    }

    fn tab_by_id(&self, tab_id: u64) -> Option<TabSnapshot> {
        match self.call(WorkerToHost::TabById(tab_id)) {
            Ok(WorkerRpcReply::OptTab(t)) => t,
            _ => None,
        }
    }

    fn create_tab(&self, props: TabCreateProps) -> Result<TabSnapshot, String> {
        match self.call(WorkerToHost::CreateTab(props))? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected createTab RPC reply.".to_owned()),
        }
    }

    fn update_tab(&self, tab_id: u64, props: TabUpdateProps) -> Result<TabSnapshot, String> {
        match self.call(WorkerToHost::UpdateTab { tab_id, props })? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected updateTab RPC reply.".to_owned()),
        }
    }

    fn remove_tabs(&self, tab_ids: &[u64]) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::RemoveTabs(tab_ids.to_vec()))?)
    }

    fn reload_tab(&self, tab_id: u64, bypass_cache: bool) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::ReloadTab {
            tab_id,
            bypass_cache,
        })?)
    }

    fn duplicate_tab(&self, tab_id: u64) -> Result<TabSnapshot, String> {
        match self.call(WorkerToHost::DuplicateTab(tab_id))? {
            WorkerRpcReply::Tab(t) => Ok(t),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected duplicateTab RPC reply.".to_owned()),
        }
    }

    fn execute_script_in_tab(
        &self,
        tab_id: u64,
        injection: DynamicScriptInjection,
    ) -> Result<Vec<Value>, String> {
        match self.call(WorkerToHost::ExecuteScript { tab_id, injection })? {
            WorkerRpcReply::ScriptResults(r) => Ok(r),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected executeScript RPC reply.".to_owned()),
        }
    }

    fn insert_css_in_tab(&self, tab_id: u64, injection: CssInjection) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::InsertCss { tab_id, injection })?)
    }

    fn remove_css_in_tab(
        &self,
        tab_id: u64,
        _extension_id: &ExtensionId,
        key: &str,
    ) -> Result<(), String> {
        expect_ok(self.call(WorkerToHost::RemoveCss {
            tab_id,
            key: key.to_owned(),
        })?)
    }

    fn send_message_to_tab(&self, tab_id: u64, message: ExtensionMessage) -> Result<Value, String> {
        self.send_tab_message(
            &message.extension_id,
            tab_id,
            message.sender,
            message.payload,
        )
    }

    fn cookies_query(&self, filter: &CookieFilter) -> Result<Vec<CookieRecord>, String> {
        match self.call(WorkerToHost::CookiesQuery(filter.clone()))? {
            WorkerRpcReply::Cookies(c) => Ok(c),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookies RPC reply.".to_owned()),
        }
    }

    fn cookies_set(&self, details: CookieSetDetails) -> Result<CookieRecord, String> {
        match self.call(WorkerToHost::CookiesSet(details))? {
            WorkerRpcReply::Cookie(c) => Ok(c),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookies RPC reply.".to_owned()),
        }
    }

    fn cookies_remove(&self, url: &str, name: &str) -> Result<Option<(String, String)>, String> {
        match self.call(WorkerToHost::CookiesRemove {
            url: url.to_owned(),
            name: name.to_owned(),
        })? {
            WorkerRpcReply::OptCookieRemoved(r) => Ok(r),
            WorkerRpcReply::Err(e) => Err(e),
            _ => Err("Unexpected cookies RPC reply.".to_owned()),
        }
    }

    fn on_action_changed(&self, _: &ExtensionId, tab_id: Option<u64>, state: &ActionState) {
        let _ = self.call(WorkerToHost::ActionChanged {
            tab_id,
            state: state.clone(),
        });
    }

    fn on_context_menus_changed(&self, _: &ExtensionId, items: &[ContextMenuItem]) {
        let _ = self.call(WorkerToHost::ContextMenusChanged(items.to_vec()));
    }

    fn ui_locale(&self) -> String {
        self.ui_locale.clone()
    }
}

fn expect_ok(reply: WorkerRpcReply) -> Result<(), String> {
    match reply {
        WorkerRpcReply::Ok => Ok(()),
        WorkerRpcReply::Err(e) => Err(e),
        _ => Err("Unexpected host RPC reply.".to_owned()),
    }
}

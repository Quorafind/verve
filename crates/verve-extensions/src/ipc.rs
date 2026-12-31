//! Pure serializable IPC boundary messages between the browser host process, background
//! extension isolates, and sandboxed page renderer processes.
//!
//! No closures, raw pointers, or OS handles ever cross this module.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::i18n::SerializedI18nMessage;
use crate::id::ExtensionId;
use crate::manifest::{ExecutionWorld, RunAt};
use crate::storage::{
    RemoteStorageClient, StorageAccessLevel, StorageAreaKind, StorageChangedEvent,
};

/// Hard maximum byte size of one serialized extension IPC envelope (4 MiB).
pub const MAX_EXTENSION_IPC_BYTES: usize = 4 * 1024 * 1024;
/// Maximum content-script bundles permitted in a single IPC message.
pub const MAX_EXTENSION_BUNDLES: usize = 256;
/// Maximum concurrent in-flight synchronous extension RPCs from one child process.
pub const MAX_INFLIGHT_EXTENSION_CALLS: usize = 64;

/// Encodes an IPC payload while enforcing [`MAX_EXTENSION_IPC_BYTES`].
pub fn encode_bounded_ipc<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| format!("IPC encode failed: {e}"))?;
    if bytes.is_empty() || bytes.len() > MAX_EXTENSION_IPC_BYTES {
        return Err(format!(
            "Extension IPC payload exceeds {MAX_EXTENSION_IPC_BYTES} byte limit ({} bytes).",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Decodes an IPC payload only after verifying it does not exceed [`MAX_EXTENSION_IPC_BYTES`].
pub fn decode_bounded_ipc<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    if bytes.is_empty() || bytes.len() > MAX_EXTENSION_IPC_BYTES {
        return Err(format!(
            "Extension IPC payload out of bounds ({} bytes; max {MAX_EXTENSION_IPC_BYTES}).",
            bytes.len()
        ));
    }
    serde_json::from_slice(bytes).map_err(|e| format!("IPC decode failed: {e}"))
}

/// Snapshot of a browser tab exposed to `chrome.tabs` and `MessageSender.tab`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabSnapshot {
    pub id: u64,
    pub window_id: u64,
    pub index: usize,
    pub active: bool,
    pub pinned: bool,
    pub discarded: bool,
    pub audible: bool,
    pub incognito: bool,
    /// `"loading"` or `"complete"`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fav_icon_url: Option<String>,
    pub width: u32,
    pub height: u32,
}

impl TabSnapshot {
    /// Returns a redacted copy stripping sensitive metadata (`url`, `title`, `favIconUrl`) when
    /// an extension lacks `tabs` and host permissions for this tab.
    pub fn redacted(&self) -> Self {
        Self {
            url: None,
            title: None,
            fav_icon_url: None,
            ..self.clone()
        }
    }
}

/// Filter passed to `chrome.tabs.query(queryInfo)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabQuery {
    pub active: Option<bool>,
    pub pinned: Option<bool>,
    pub audible: Option<bool>,
    pub discarded: Option<bool>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub url: Vec<String>,
    pub window_id: Option<u64>,
    pub current_window: Option<bool>,
    pub index: Option<usize>,
}

/// Arguments to `chrome.tabs.create(createProperties)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabCreateProps {
    pub url: Option<String>,
    pub active: Option<bool>,
    pub pinned: Option<bool>,
    pub index: Option<usize>,
    pub window_id: Option<u64>,
}

/// Arguments to `chrome.tabs.update(tabId, updateProperties)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabUpdateProps {
    pub url: Option<String>,
    pub active: Option<bool>,
    pub pinned: Option<bool>,
    pub muted: Option<bool>,
}

/// Chrome `runtime.MessageSender`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSender {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab: Option<TabSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// One-shot message dispatched via `chrome.runtime.sendMessage` or `chrome.tabs.sendMessage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensionMessage {
    pub request_id: u64,
    pub extension_id: ExtensionId,
    pub sender: MessageSender,
    pub payload: Value,
}

/// Response to an [`ExtensionMessage`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageReply {
    pub request_id: u64,
    pub result: Result<Value, String>,
}

/// Long-lived port connection metadata (`chrome.runtime.connect` / `chrome.tabs.connect`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortDescriptor {
    pub port_id: u64,
    pub extension_id: ExtensionId,
    pub name: String,
    pub sender: MessageSender,
}

/// Packet exchanged over an open extension port.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PortPacket {
    Connect(Box<PortDescriptor>),
    Message { port_id: u64, payload: Value },
    Disconnect { port_id: u64 },
}

/// Pre-resolved content script bundle sent from host to a page renderer for a matching URL.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContentScriptBundle {
    pub extension_id: ExtensionId,
    pub manifest_raw: Value,
    pub permissions: Vec<String>,
    pub run_at: RunAt,
    pub world: ExecutionWorld,
    pub css: Vec<(String, String)>,
    pub js: Vec<(String, String)>,
    pub ui_locale: String,
    #[serde(default)]
    pub i18n_messages: BTreeMap<String, SerializedI18nMessage>,
}

/// Programmatic script injection (`chrome.scripting.executeScript` / MV2 `chrome.tabs.executeScript`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DynamicScriptInjection {
    pub extension_id: ExtensionId,
    pub manifest_raw: Value,
    pub permissions: Vec<String>,
    pub world: ExecutionWorld,
    pub files: Vec<(String, String)>,
    pub func_source: Option<String>,
    pub args: Vec<Value>,
    pub ui_locale: String,
    #[serde(default)]
    pub i18n_messages: BTreeMap<String, SerializedI18nMessage>,
}

/// Programmatic stylesheet injection (`chrome.scripting.insertCSS`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CssInjection {
    pub extension_id: ExtensionId,
    pub key: String,
    pub css: String,
    pub user_origin: bool,
}

/// Dynamic registered content script (`chrome.scripting.registerContentScripts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredContentScript {
    pub id: String,
    pub matches: Vec<String>,
    #[serde(default)]
    pub exclude_matches: Vec<String>,
    #[serde(default)]
    pub js: Vec<String>,
    #[serde(default)]
    pub css: Vec<String>,
    #[serde(default)]
    pub all_frames: bool,
    #[serde(default)]
    pub run_at: RunAt,
    #[serde(default)]
    pub world: ExecutionWorld,
    #[serde(default = "default_true")]
    pub persist_across_sessions: bool,
}

fn default_true() -> bool {
    true
}

/// Current state of `chrome.action` (global or tab-specific).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionState {
    pub title: String,
    pub badge_text: String,
    pub badge_background_color: String,
    pub badge_text_color: String,
    pub popup: String,
    pub enabled: bool,
}

impl Default for ActionState {
    fn default() -> Self {
        Self {
            title: String::new(),
            badge_text: String::new(),
            badge_background_color: "#4688F1".to_owned(),
            badge_text_color: "#FFFFFF".to_owned(),
            popup: String::new(),
            enabled: true,
        }
    }
}

/// Scheduled alarm entry (`chrome.alarms.Alarm`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlarmInfo {
    pub name: String,
    pub scheduled_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_in_minutes: Option<f64>,
}

/// Cookie record returned by `chrome.cookies`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieRecord {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: String,
    pub session: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration_date: Option<f64>,
    pub store_id: String,
}

/// Filter passed to `chrome.cookies.get` / `chrome.cookies.getAll`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieFilter {
    pub url: Option<String>,
    pub name: Option<String>,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: Option<bool>,
    pub session: Option<bool>,
    pub store_id: Option<String>,
}

/// Arguments to `chrome.cookies.set`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieSetDetails {
    pub url: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: Option<bool>,
    pub http_only: Option<bool>,
    pub same_site: Option<String>,
    pub expiration_date: Option<f64>,
    pub store_id: Option<String>,
}

/// Context menu item registered via `chrome.contextMenus.create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMenuItem {
    pub id: String,
    pub title: String,
    pub contexts: Vec<String>,
    pub enabled: bool,
    pub visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub document_url_patterns: Vec<String>,
}

/// Info passed to `chrome.contextMenus.onClicked`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextMenuClickInfo {
    pub menu_item_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection_text: Option<String>,
}

/// Request details exposed to `chrome.webRequest` listeners.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRequestDetails {
    pub request_id: String,
    pub url: String,
    pub method: String,
    pub frame_id: i64,
    pub parent_frame_id: i64,
    pub tab_id: i64,
    pub resource_type: String,
    pub time_stamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initiator: Option<String>,
    #[serde(default)]
    pub request_headers: Vec<(String, String)>,
    #[serde(default)]
    pub response_headers: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Blocking response returned by a `chrome.webRequest` listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebRequestBlockingResponse {
    pub cancel: bool,
    pub redirect_url: Option<String>,
    pub request_headers: Option<Vec<(String, String)>>,
    pub response_headers: Option<Vec<(String, String)>>,
}

/// Serializable storage RPC operation (for out-of-process content scripts and workers).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StorageOp {
    Get(Option<BTreeMap<String, Option<Value>>>),
    GetBytesInUse(Option<Vec<String>>),
    Set(BTreeMap<String, Value>),
    Remove(Vec<String>),
    Clear,
}

/// Reply returned for a [`StorageOp`] RPC.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StorageReply {
    Items(BTreeMap<String, Value>),
    Bytes(usize),
    Ok,
}

/// Commands sent from browser host to a page renderer process for extensions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostToRenderer {
    /// Schedules content scripts for the committed document URL.
    SetContentScripts {
        tab_id: u64,
        url: String,
        bundles: Vec<ContentScriptBundle>,
    },
    /// Runs programmatic script injection (`chrome.scripting.executeScript`).
    ExecuteScript(DynamicScriptInjection),
    /// Inserts a stylesheet (`chrome.scripting.insertCSS`).
    InsertCss(CssInjection),
    /// Removes a stylesheet (`chrome.scripting.removeCSS`).
    RemoveCss {
        extension_id: ExtensionId,
        key: String,
    },
    /// Delivers a `chrome.tabs.sendMessage` payload into the matching isolated world.
    DeliverMessage(ExtensionMessage),
    /// Delivers the reply to a content script's `chrome.runtime.sendMessage`.
    MessageResponse(MessageReply),
    /// Delivers a port packet to a content script.
    Port(PortPacket),
    /// Broadcasts a `chrome.storage.onChanged` event to content scripts.
    StorageChanged(StorageChangedEvent),
}

/// Reply returned synchronously from a renderer job for an extension command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RendererReply {
    Ok,
    ScriptResults(Result<Vec<Value>, String>),
    MessageReply(Result<Value, String>),
    Error(String),
}

/// Requests and events emitted from a page renderer back to the browser host.
///
/// The host MUST validate `extension_id` against its per-`(tab_id, generation)` whitelist and
/// overwrite `sender` with host-authoritative tab/URL/origin metadata before routing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RendererToHost {
    SendMessage {
        extension_id: ExtensionId,
        target: ExtensionId,
        payload: Value,
    },
    MessageResponse(MessageReply),
    PortOpen {
        extension_id: ExtensionId,
        target_tab: Option<u64>,
        descriptor: Box<PortDescriptor>,
    },
    PortPacket {
        extension_id: ExtensionId,
        packet: PortPacket,
    },
    StorageRequest {
        extension_id: ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    },
    VfsRead {
        extension_id: ExtensionId,
        path: String,
    },
    /// Privileged host/DNR RPC permitted ONLY for isolated non-sandboxed `chrome-extension://`
    /// top-level pages (`popup.html`, `options.html`, extension tabs).
    PrivilegedRpc {
        extension_id: ExtensionId,
        req: Box<crate::sandbox::WorkerToHost>,
    },
}

/// Synchronous reply sent by the browser host in response to a [`RendererToHost`] RPC.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostRpcReply {
    Ok,
    Message(Result<Value, String>),
    Storage(Result<StorageReply, String>),
    Vfs(Result<(String, Vec<u8>), String>),
    Privileged(Box<crate::sandbox::WorkerRpcReply>),
    Error(String),
}

/// Transport hook implemented by a child renderer process to proxy content-script `runtime`,
/// `Port`, and `storage` calls back to the authoritative browser host process.
pub trait ContentIpcClient: Send + Sync {
    /// Proxies `chrome.runtime.sendMessage` to the host.
    fn send_runtime_message(
        &self,
        extension_id: &ExtensionId,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String>;

    /// Proxies `chrome.runtime.connect` to the host.
    fn open_port(
        &self,
        extension_id: &ExtensionId,
        target_tab: Option<u64>,
        descriptor: PortDescriptor,
    ) -> Result<(), String>;

    /// Proxies `Port.postMessage` / `Port.disconnect` to the host.
    fn post_port_message(
        &self,
        extension_id: &ExtensionId,
        packet: PortPacket,
    ) -> Result<(), String>;

    /// Proxies a `chrome.storage.*` operation to the host's authoritative [`crate::ExtensionStorage`].
    fn storage_op(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String>;
}

/// [`crate::api::bridge::MessageRouter`] backed by a [`ContentIpcClient`] for out-of-process
/// content scripts.
pub struct IpcMessageRouter {
    extension_id: ExtensionId,
    client: Arc<dyn ContentIpcClient>,
    port_owners: Arc<Mutex<HashMap<u64, ExtensionId>>>,
}

impl IpcMessageRouter {
    /// Creates a router scoped to `extension_id` that records opened ports in `port_owners`.
    pub fn new(
        extension_id: ExtensionId,
        client: Arc<dyn ContentIpcClient>,
        port_owners: Arc<Mutex<HashMap<u64, ExtensionId>>>,
    ) -> Self {
        Self {
            extension_id,
            client,
            port_owners,
        }
    }
}

impl crate::api::bridge::MessageRouter for IpcMessageRouter {
    fn is_remote(&self) -> bool {
        true
    }

    fn send_runtime_message(
        &self,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        self.client
            .send_runtime_message(&self.extension_id, target, sender, payload)
    }

    fn send_tab_message(
        &self,
        _extension_id: &ExtensionId,
        tab_id: u64,
        _sender: MessageSender,
        _payload: Value,
    ) -> Result<Value, String> {
        Err(format!(
            "Content scripts cannot call chrome.tabs.sendMessage (tab {tab_id})."
        ))
    }

    fn open_port(&self, target_tab: Option<u64>, descriptor: PortDescriptor) -> Result<(), String> {
        self.port_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(descriptor.port_id, self.extension_id.clone());
        self.client
            .open_port(&self.extension_id, target_tab, descriptor)
    }

    fn post_port_message(&self, packet: PortPacket) -> Result<(), String> {
        if let PortPacket::Disconnect { port_id } = &packet {
            self.port_owners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(port_id);
        }
        self.client.post_port_message(&self.extension_id, packet)
    }

    fn reload_extension(&self, _extension_id: &ExtensionId) {}
}

/// [`RemoteStorageClient`] adapter delegating storage calls through a [`ContentIpcClient`].
pub struct IpcStorageClient {
    client: Arc<dyn ContentIpcClient>,
}

impl IpcStorageClient {
    /// Wraps `client` as a remote storage backend.
    pub fn new(client: Arc<dyn ContentIpcClient>) -> Self {
        Self { client }
    }
}

impl RemoteStorageClient for IpcStorageClient {
    fn execute(
        &self,
        extension_id: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String> {
        self.client.storage_op(extension_id, area, op)
    }

    fn set_session_access_level(
        &self,
        _extension_id: &ExtensionId,
        _level: StorageAccessLevel,
    ) -> Result<(), String> {
        Err("Content scripts cannot modify chrome.storage.session access level.".to_owned())
    }
}

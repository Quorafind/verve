//! Bounded framed IPC protocol between the browser host and an isolated `--verve-extension`
//! worker subprocess.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::dnr::{DnrRule, MatchedRuleInfo};
use crate::i18n::SerializedI18nMessage;
use crate::id::ExtensionId;
use crate::ipc::{
    ActionState, ContextMenuClickInfo, ContextMenuItem, CookieFilter, CookieRecord,
    CookieSetDetails, CssInjection, DynamicScriptInjection, ExtensionMessage,
    MAX_EXTENSION_IPC_BYTES, MessageSender, PortDescriptor, PortPacket, StorageOp, StorageReply,
    TabCreateProps, TabQuery, TabSnapshot, TabUpdateProps, WebRequestBlockingResponse,
    WebRequestDetails, decode_bounded_ipc, encode_bounded_ipc,
};
use crate::sandbox::ResourceQuota;
use crate::storage::{StorageAccessLevel, StorageAreaKind, StorageChangedEvent};

/// CLI flag selecting the sandboxed extension worker child-process role.
pub const EXTENSION_WORKER_ROLE: &str = "--verve-extension";

const MAGIC: [u8; 4] = *b"VEX\x01";

/// Startup configuration sent once by the host before the worker boots its background scripts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerInit {
    pub extension_id: ExtensionId,
    pub manifest_raw: Value,
    pub quota: ResourceQuota,
    pub ui_locale: String,
    pub i18n_messages: BTreeMap<String, SerializedI18nMessage>,
    pub install_reason: Option<String>,
}

/// Frames sent from the browser host to the extension worker child process.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HostFrame {
    Init(Box<WorkerInit>),
    Request { id: u64, cmd: HostToWorker },
    Notify(HostToWorkerNotify),
    RpcReply { id: u64, reply: WorkerRpcReply },
}

/// Synchronous host -> worker commands expecting a [`WorkerFrame::Reply`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HostToWorker {
    Eval {
        label: String,
        source: String,
        timeout_ms: u64,
    },
    DeliverMessage(ExtensionMessage),
    InspectWebRequest {
        event_name: String,
        details: WebRequestDetails,
        blocking: bool,
    },
    CompactMemory {
        aggressive: bool,
    },
}

/// Fire-and-forget host -> worker notifications.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HostToWorkerNotify {
    EmitEvent {
        event_name: String,
        args: Vec<Value>,
    },
    DeliverPort(PortPacket),
    StorageChanged(StorageChangedEvent),
    ActionClicked(TabSnapshot),
    ContextMenuClicked {
        info: ContextMenuClickInfo,
        tab: Option<TabSnapshot>,
    },
    CompactMemory {
        aggressive: bool,
    },
    Shutdown,
}

/// Frames sent from the extension worker child process back to the browser host.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkerFrame {
    Ready { pid: u32 },
    Reply { id: u64, reply: WorkerCommandReply },
    Rpc { id: u64, req: Box<WorkerToHost> },
}

/// Replies to [`HostToWorker`] requests.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkerCommandReply {
    Eval(Result<Value, String>),
    Message(Result<Value, String>),
    WebRequest(WebRequestBlockingResponse),
    MemoryStats {
        js_heap_bytes: u64,
        process_rss_bytes: Option<u64>,
    },
}

/// Synchronous worker -> host RPCs executed against the host's authoritative control plane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WorkerToHost {
    VfsRead {
        path: String,
    },
    StorageOp {
        area: StorageAreaKind,
        op: StorageOp,
    },
    StorageSetAccessLevel(StorageAccessLevel),
    RouteRuntimeMessage {
        target: ExtensionId,
        sender: MessageSender,
        payload: Value,
    },
    SendTabMessage {
        tab_id: u64,
        sender: MessageSender,
        payload: Value,
    },
    OpenPort {
        target_tab: Option<u64>,
        descriptor: Box<PortDescriptor>,
    },
    PostPort(PortPacket),
    ReloadSelf,
    QueryTabs(TabQuery),
    TabById(u64),
    CreateTab(TabCreateProps),
    UpdateTab {
        tab_id: u64,
        props: TabUpdateProps,
    },
    RemoveTabs(Vec<u64>),
    ReloadTab {
        tab_id: u64,
        bypass_cache: bool,
    },
    DuplicateTab(u64),
    ExecuteScript {
        tab_id: u64,
        injection: DynamicScriptInjection,
    },
    InsertCss {
        tab_id: u64,
        injection: CssInjection,
    },
    RemoveCss {
        tab_id: u64,
        key: String,
    },
    CookiesQuery(CookieFilter),
    CookiesSet(CookieSetDetails),
    CookiesRemove {
        url: String,
        name: String,
    },
    ActionChanged {
        tab_id: Option<u64>,
        state: ActionState,
    },
    ContextMenusChanged(Vec<ContextMenuItem>),
    DnrUpdateDynamic {
        remove_ids: Vec<u32>,
        add_rules: Vec<DnrRule>,
    },
    DnrUpdateSession {
        remove_ids: Vec<u32>,
        add_rules: Vec<DnrRule>,
    },
    DnrGetDynamic,
    DnrGetSession,
    DnrUpdateEnabledRulesets {
        enable_ids: Vec<String>,
        disable_ids: Vec<String>,
    },
    DnrGetEnabledRulesets,
    DnrGetMatched,
}

/// Host reply to a [`WorkerToHost`] RPC.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WorkerRpcReply {
    Ok,
    Err(String),
    Bytes(Vec<u8>),
    Storage(StorageReply),
    Json(Value),
    Tabs(Vec<TabSnapshot>),
    OptTab(Option<TabSnapshot>),
    Tab(TabSnapshot),
    ScriptResults(Vec<Value>),
    Cookies(Vec<CookieRecord>),
    Cookie(CookieRecord),
    OptCookieRemoved(Option<(String, String)>),
    DnrRules(Vec<DnrRule>),
    Strings(Vec<String>),
    MatchedRules(Vec<MatchedRuleInfo>),
}

/// Writes one length-prefixed bounded frame to `writer`.
pub fn write_frame<T: Serialize>(writer: &mut impl Write, frame: &T) -> io::Result<()> {
    let payload =
        encode_bounded_ipc(frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(&MAGIC)?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// Reads one length-prefixed bounded frame from `reader`.
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "extension worker protocol mismatch",
        ));
    }
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_EXTENSION_IPC_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "extension worker frame length out of bounds",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    decode_bounded_ipc(&payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

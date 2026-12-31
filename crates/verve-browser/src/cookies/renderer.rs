//! Profile 由宿主持有，管道绑定本次导航所属的标签。网页只能使用脚本接口，
//! HTTP 的 Cookie/Set-Cookie 由宿主的网络服务处理，HttpOnly 值不进入此协议。

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};
use verve::origin::OriginValue;
use verve::{BroadcastRelay, IdbBackend};
use verve_dom::{
    CookieBackend, RemoteWindowBridge, StorageBackend, StorageDelta, StorageOperation, StorageRead,
    StorageReply, WebStorageArea,
};

use super::brokers::{
    BroadcastNotice, MAX_IDB_DB_BYTES, MAX_IDB_NAME_BYTES, StorageNotice, Subscription,
};
use super::windows::{MAX_WINDOW_MESSAGE_BYTES, WindowAttachment, WindowEvent};
use super::{BrowserCookies, DocumentStorage};
use crate::protection::{BlockedBy, PageSite, Protection, RuleListener, Rules};

/// `BroadcastChannel` 频道名长度上限（4 KiB）。
pub(crate) const MAX_BROADCAST_NAME: usize = 4 * 1024;
/// `BroadcastChannel` 单条序列化消息长度上限（4 MiB）。
pub(crate) const MAX_BROADCAST_PAYLOAD: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) enum IdbRequest {
    Load {
        origin: String,
        name: String,
    },
    Save {
        origin: String,
        name: String,
        data: Vec<u8>,
    },
    Delete {
        origin: String,
        name: String,
    },
    List {
        origin: String,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum IdbResponse {
    Data(Option<Vec<u8>>),
    Saved(bool),
    Done,
    List(Vec<(String, u64)>),
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    ReadCookie(String),
    WriteCookie {
        url: String,
        line: String,
    },
    Storage {
        origin: String,
        session: bool,
        op: StorageOperation,
    },
    Blocked(BlockedBy),
    Broadcast {
        name: String,
        payload: Vec<u8>,
    },
    Idb(IdbRequest),
    WindowOpenAlloc,
    WindowPostMessage {
        target: u64,
        target_origin: Option<String>,
        payload: Vec<u8>,
    },
    WindowClose {
        target: u64,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Response {
    Cookie(String),
    Storage(StorageReply),
    Rules(Rules),
    Done,
    StorageEvent {
        origin: String,
        delta: StorageDelta,
        url: String,
    },
    Broadcast {
        origin: String,
        name: String,
        payload: Vec<u8>,
    },
    Idb(IdbResponse),
    WindowHandle(u64),
    WindowMessage {
        source: u64,
        source_origin: String,
        target_origin: Option<String>,
        payload: Vec<u8>,
    },
    WindowClosed(u64),
}

struct CommittedSite {
    url: String,
    origin: Option<OriginValue>,
}

pub(crate) struct Server {
    cookies: BrowserCookies,
    window_id: u64,
    storage: DocumentStorage,
    committed: Arc<Mutex<CommittedSite>>,
    sandbox: verve_dom::SandboxFlags,
    third_party: bool,
    listener: Arc<RuleListener>,
    _storage_sub: Subscription<StorageNotice>,
    broadcast_sub: Subscription<BroadcastNotice>,
    _window_att: WindowAttachment,
}

impl Server {
    #[cfg(test)]
    pub(crate) fn new(
        cookies: BrowserCookies,
        window_id: u64,
        committed_url: &str,
        update: Arc<dyn Fn(Response) + Send + Sync>,
    ) -> Self {
        Self::new_with_security(
            cookies,
            window_id,
            committed_url,
            verve_dom::SandboxFlags::NONE,
            false,
            update,
        )
    }

    pub(crate) fn new_with_security(
        cookies: BrowserCookies,
        window_id: u64,
        committed_url: &str,
        sandbox: verve_dom::SandboxFlags,
        third_party: bool,
        update: Arc<dyn Fn(Response) + Send + Sync>,
    ) -> Self {
        let initial_origin = if sandbox.allows_same_origin() {
            origin_of(committed_url)
        } else {
            None
        };
        let committed = Arc::new(Mutex::new(CommittedSite {
            url: committed_url.to_owned(),
            origin: initial_origin,
        }));
        let rules_tx = Arc::clone(&update);
        let listener: Arc<RuleListener> = Arc::new(move |rules| rules_tx(Response::Rules(rules)));
        let storage_sub = subscribe_storage_locked(&cookies, &committed, &update);
        let broadcast_sub = subscribe_broadcast_locked(&cookies, &committed, &update);
        let window_tx = Arc::clone(&update);
        let window_att = cookies.windows().attach(
            window_id,
            Arc::new(move |event| match event {
                WindowEvent::Message(msg) => window_tx(Response::WindowMessage {
                    source: msg.source,
                    source_origin: msg.source_origin.serialize(),
                    target_origin: msg.target_origin,
                    payload: msg.payload,
                }),
                WindowEvent::Closed(id) => window_tx(Response::WindowClosed(id)),
            }),
        );
        let storage = cookies.storage(storage_sub.id());
        Self {
            cookies,
            window_id,
            storage,
            committed,
            sandbox,
            third_party,
            listener,
            _storage_sub: storage_sub,
            broadcast_sub,
            _window_att: window_att,
        }
    }

    /// Updates the authoritative Site Lock URL & origin after the host verifies a `Committed` or
    /// same-origin `InPageUrl` navigation.
    pub(crate) fn set_committed_url(&mut self, url: &str) {
        let mut site = self
            .committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        site.url.clear();
        site.url.push_str(url);
        site.origin = if self.sandbox.allows_same_origin() {
            origin_of(url)
        } else {
            None
        };
    }

    fn allows_origin(&self, target: &OriginValue) -> bool {
        self.committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin
            .as_ref()
            .is_some_and(|allowed| allowed == target)
    }

    fn committed_snapshot(&self) -> (String, Option<OriginValue>) {
        let site = self
            .committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (site.url.clone(), site.origin.clone())
    }

    pub(crate) fn subscribe(&mut self) -> Response {
        Response::Rules(self.cookies.protection().subscribe(&self.listener))
    }

    pub(crate) fn receive(&mut self, request: Request) -> io::Result<Response> {
        Ok(match request {
            Request::ReadCookie(raw) => {
                let url = web_url(&raw)?;
                if !self.allows_origin(&OriginValue::from_url(&url)) {
                    return Ok(Response::Cookie(String::new()));
                }
                let ctx = if self.third_party {
                    crate::cookies::SameSiteContext::CrossSite
                } else {
                    crate::cookies::SameSiteContext::SameSite
                };
                Response::Cookie(self.cookies.pairs_for_context(&url, true, ctx))
            }
            Request::WriteCookie { url, line } => {
                let target = web_url(&url)?;
                if !self.allows_origin(&OriginValue::from_url(&target)) {
                    return Ok(Response::Done);
                }
                self.cookies.take(&target, &line, true);
                Response::Done
            }
            Request::Storage {
                origin,
                session,
                op,
            } => self.handle_storage(origin, session, op)?,
            Request::Blocked(reason) => {
                self.cookies.protection().record(reason);
                Response::Done
            }
            Request::Broadcast { name, payload } => self.handle_broadcast(name, payload)?,
            Request::Idb(req) => self.handle_idb(req)?,
            Request::WindowOpenAlloc => {
                if !self.sandbox.allows_popups() {
                    return Ok(Response::WindowHandle(0));
                }
                let handle = self
                    .cookies
                    .windows()
                    .allocate_child(self.window_id)
                    .unwrap_or(0);
                Response::WindowHandle(handle)
            }
            Request::WindowPostMessage {
                target,
                target_origin,
                payload,
            } => self.handle_window_post_message(target, target_origin, payload)?,
            Request::WindowClose { target } => {
                let _ = self.cookies.windows().request_close(self.window_id, target);
                Response::Done
            }
        })
    }

    fn handle_window_post_message(
        &self,
        target: u64,
        target_origin: Option<String>,
        payload: Vec<u8>,
    ) -> io::Result<Response> {
        if payload.len() > MAX_WINDOW_MESSAGE_BYTES {
            return Err(invalid("window postMessage payload exceeds limit"));
        }
        // 发送方源由宿主按已提交主帧权威签发，绝不信任渲染进程。
        let (_, Some(source_origin)) = self.committed_snapshot() else {
            return Ok(Response::Done);
        };
        let _ = self.cookies.windows().post_message(
            self.window_id,
            target,
            source_origin,
            target_origin,
            payload,
        );
        Ok(Response::Done)
    }

    fn handle_storage(
        &self,
        origin: String,
        session: bool,
        op: StorageOperation,
    ) -> io::Result<Response> {
        let site = canonical_origin(&origin)?;
        if !self.allows_origin(&site) {
            return Ok(Response::Storage(denied_storage_reply(&op)));
        }
        let (url, _) = self.committed_snapshot();
        let reply = self
            .storage
            .access_with_url(site, session, &url, op)
            .map_err(|_| invalid("missing profile storage"))?;
        Ok(Response::Storage(reply))
    }

    fn handle_broadcast(&self, name: String, payload: Vec<u8>) -> io::Result<Response> {
        if name.len() > MAX_BROADCAST_NAME || payload.len() > MAX_BROADCAST_PAYLOAD {
            return Err(invalid("broadcast message exceeds limit"));
        }
        // 源地址由宿主按已提交主帧权威签发，绝不信任渲染进程自报。
        let (_, Some(origin)) = self.committed_snapshot() else {
            return Ok(Response::Done);
        };
        self.cookies.publish_broadcast(
            self.broadcast_sub.id(),
            BroadcastNotice {
                origin,
                name,
                payload,
            },
        );
        Ok(Response::Done)
    }

    fn handle_idb(&self, req: IdbRequest) -> io::Result<Response> {
        let backend = self.cookies.idb_backend();
        Ok(Response::Idb(match req {
            IdbRequest::Load { origin, name } => {
                let site = canonical_origin(&origin)?;
                if name.len() > MAX_IDB_NAME_BYTES {
                    return Err(invalid("idb database name too long"));
                }
                if !self.allows_origin(&site) {
                    return Ok(Response::Idb(IdbResponse::Data(None)));
                }
                IdbResponse::Data(backend.load(&site, &name))
            }
            IdbRequest::Save { origin, name, data } => {
                let site = canonical_origin(&origin)?;
                if name.len() > MAX_IDB_NAME_BYTES || data.len() > MAX_IDB_DB_BYTES {
                    return Ok(Response::Idb(IdbResponse::Saved(false)));
                }
                if !self.allows_origin(&site) {
                    return Ok(Response::Idb(IdbResponse::Saved(false)));
                }
                IdbResponse::Saved(backend.save(&site, &name, data))
            }
            IdbRequest::Delete { origin, name } => {
                let site = canonical_origin(&origin)?;
                if name.len() > MAX_IDB_NAME_BYTES {
                    return Err(invalid("idb database name too long"));
                }
                if self.allows_origin(&site) {
                    backend.delete(&site, &name);
                }
                IdbResponse::Done
            }
            IdbRequest::List { origin } => {
                let site = canonical_origin(&origin)?;
                if !self.allows_origin(&site) {
                    return Ok(Response::Idb(IdbResponse::List(Vec::new())));
                }
                IdbResponse::List(backend.list(&site))
            }
        }))
    }
}

fn subscribe_storage_locked(
    cookies: &BrowserCookies,
    committed: &Arc<Mutex<CommittedSite>>,
    update: &Arc<dyn Fn(Response) + Send + Sync>,
) -> Subscription<StorageNotice> {
    let committed = Arc::clone(committed);
    let tx = Arc::clone(update);
    cookies.subscribe_storage(Arc::new(move |notice| {
        let allowed = committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin
            .as_ref()
            .is_some_and(|origin| *origin == notice.origin);
        if allowed {
            tx(Response::StorageEvent {
                origin: notice.origin.serialize(),
                delta: notice.delta,
                url: notice.url,
            });
        }
    }))
}

fn subscribe_broadcast_locked(
    cookies: &BrowserCookies,
    committed: &Arc<Mutex<CommittedSite>>,
    update: &Arc<dyn Fn(Response) + Send + Sync>,
) -> Subscription<BroadcastNotice> {
    let committed = Arc::clone(committed);
    let tx = Arc::clone(update);
    cookies.subscribe_broadcast(Arc::new(move |notice| {
        let allowed = committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin
            .as_ref()
            .is_some_and(|origin| *origin == notice.origin);
        if allowed {
            tx(Response::Broadcast {
                origin: notice.origin.serialize(),
                name: notice.name,
                payload: notice.payload,
            });
        }
    }))
}

fn canonical_origin(origin: &str) -> io::Result<OriginValue> {
    let site = OriginValue::from_url(&web_url(origin)?);
    if site.serialize() != origin {
        return Err(invalid("non-canonical storage origin"));
    }
    Ok(site)
}

fn origin_of(raw: &str) -> Option<OriginValue> {
    web_url(raw).ok().map(|url| OriginValue::from_url(&url))
}

fn denied_storage_reply(op: &StorageOperation) -> StorageReply {
    match op {
        StorageOperation::Read(StorageRead::Get(_) | StorageRead::Key(_)) => {
            StorageReply::Value(None)
        }
        StorageOperation::Read(StorageRead::Has(_)) => StorageReply::Flag(false),
        StorageOperation::Read(StorageRead::Length) => StorageReply::Length(0),
        StorageOperation::Read(StorageRead::Keys) => StorageReply::Keys(Vec::new()),
        StorageOperation::Change(_) => StorageReply::Flag(false),
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn web_url(raw: &str) -> io::Result<Url> {
    Url::parse(raw)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or_else(|| invalid("invalid web origin"))
}

fn is_web_origin(origin: &OriginValue) -> bool {
    matches!(origin, OriginValue::Tuple { scheme, .. } if matches!(scheme.as_str(), "https" | "http"))
}

/// Cookie 只按站点与路径匹配，查询、片段和 URL 中的用户信息不进入请求。
fn cookie_target(raw: &str) -> Option<String> {
    let url = web_url(raw).ok()?;
    Some(format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path()
    ))
}

type LocalAreas = Arc<Mutex<HashMap<(OriginValue, bool), WebStorageArea>>>;
type StorageSink = Arc<dyn Fn(OriginValue, StorageDelta, String) + Send + Sync>;
type BroadcastSink = Arc<dyn Fn(OriginValue, String, Vec<u8>) + Send + Sync>;
type WindowSink = Arc<dyn Fn(WindowEvent) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Client {
    call: Arc<dyn Fn(Request) -> Option<Response> + Send + Sync>,
    notify: Arc<dyn Fn(Request) + Send + Sync>,
    protection: Protection,
    site: PageSite,
    local: LocalAreas,
    storage_sink: Arc<Mutex<Option<StorageSink>>>,
    broadcast_sink: Arc<Mutex<Option<BroadcastSink>>>,
    window_sink: Arc<Mutex<Option<WindowSink>>>,
}

impl Client {
    pub(crate) fn new(
        call: Arc<dyn Fn(Request) -> Option<Response> + Send + Sync>,
        notify: Arc<dyn Fn(Request) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            call,
            notify,
            protection: Protection::default(),
            site: PageSite::default(),
            local: Arc::default(),
            storage_sink: Arc::default(),
            broadcast_sink: Arc::default(),
            window_sink: Arc::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_storage_sink(&self, sink: Option<StorageSink>) {
        *self
            .storage_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sink;
    }

    #[cfg(test)]
    pub(crate) fn set_broadcast_sink(&self, sink: Option<BroadcastSink>) {
        *self
            .broadcast_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sink;
    }

    #[cfg(test)]
    pub(crate) fn set_window_sink(&self, sink: Option<WindowSink>) {
        *self
            .window_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sink;
    }

    pub(crate) fn receive(&self, update: Response) -> io::Result<()> {
        match update {
            Response::Rules(rules) => self.protection.install_renderer_rules(rules),
            Response::StorageEvent { origin, delta, url } => {
                if let Ok(site) = canonical_origin(&origin)
                    && let Some(sink) = self
                        .storage_sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                {
                    sink(site, delta, url);
                }
                Ok(())
            }
            Response::Broadcast {
                origin,
                name,
                payload,
            } => {
                if let Ok(site) = canonical_origin(&origin)
                    && let Some(sink) = self
                        .broadcast_sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                {
                    sink(site, name, payload);
                }
                Ok(())
            }
            Response::WindowMessage {
                source,
                source_origin,
                target_origin,
                payload,
            } => {
                if let Ok(origin) = canonical_origin(&source_origin)
                    && let Some(sink) = self
                        .window_sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                {
                    sink(WindowEvent::Message(super::windows::WindowMessage {
                        source,
                        source_origin: origin,
                        target_origin,
                        payload,
                    }));
                }
                Ok(())
            }
            Response::WindowClosed(id) => {
                if let Some(sink) = self
                    .window_sink
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
                {
                    sink(WindowEvent::Closed(id));
                }
                Ok(())
            }
            _ => Err(invalid("unexpected profile update")),
        }
    }
}

impl CookieBackend for Client {
    fn get(&self, url: &str) -> String {
        if let Some(target) = cookie_target(url)
            && let Some(Response::Cookie(value)) = (self.call)(Request::ReadCookie(target))
        {
            return value;
        }
        String::new()
    }

    fn set(&self, url: &str, line: &str) {
        if let Some(url) = cookie_target(url) {
            let _ = (self.call)(Request::WriteCookie {
                url,
                line: line.into(),
            });
        }
    }
}

impl StorageBackend for Client {
    fn load(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn save(&self, _: &BTreeMap<String, String>) {}

    fn access(
        &self,
        origin: OriginValue,
        session: bool,
        op: StorageOperation,
    ) -> Result<StorageReply, StorageOperation> {
        if let Some(reply) = op.over_quota_reply() {
            return Ok(reply);
        }
        // 不透明源 ID 只在本进程有意义。保留它和区域类型，绝不跨进程发送 "null"。
        if !is_web_origin(&origin) {
            let mut areas = self.local.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(areas.entry((origin, session)).or_default().access(op));
        }
        let request = Request::Storage {
            origin: origin.serialize(),
            session,
            op,
        };
        // 断连时拒绝写入，不能退回没有按源隔离的文档存储。
        Ok(match (self.call)(request) {
            Some(Response::Storage(reply)) => reply,
            _ => StorageReply::Flag(false),
        })
    }
}

impl BroadcastRelay for Client {
    fn post(&self, origin: &OriginValue, name: &str, payload: Vec<u8>) {
        if !is_web_origin(origin)
            || name.len() > MAX_BROADCAST_NAME
            || payload.len() > MAX_BROADCAST_PAYLOAD
        {
            return;
        }
        (self.notify)(Request::Broadcast {
            name: name.to_owned(),
            payload,
        });
    }
}

impl IdbBackend for Client {
    fn load(&self, origin: &OriginValue, name: &str) -> Option<Vec<u8>> {
        if !is_web_origin(origin) || name.len() > MAX_IDB_NAME_BYTES {
            return None;
        }
        match (self.call)(Request::Idb(IdbRequest::Load {
            origin: origin.serialize(),
            name: name.to_owned(),
        })) {
            Some(Response::Idb(IdbResponse::Data(data))) => data,
            _ => None,
        }
    }

    fn save(&self, origin: &OriginValue, name: &str, data: Vec<u8>) -> bool {
        if !is_web_origin(origin)
            || name.len() > MAX_IDB_NAME_BYTES
            || data.len() > MAX_IDB_DB_BYTES
        {
            return false;
        }
        matches!(
            (self.call)(Request::Idb(IdbRequest::Save {
                origin: origin.serialize(),
                name: name.to_owned(),
                data,
            })),
            Some(Response::Idb(IdbResponse::Saved(true)))
        )
    }

    fn delete(&self, origin: &OriginValue, name: &str) {
        if !is_web_origin(origin) || name.len() > MAX_IDB_NAME_BYTES {
            return;
        }
        let _ = (self.call)(Request::Idb(IdbRequest::Delete {
            origin: origin.serialize(),
            name: name.to_owned(),
        }));
    }

    fn list(&self, origin: &OriginValue) -> Vec<(String, u64)> {
        if !is_web_origin(origin) {
            return Vec::new();
        }
        match (self.call)(Request::Idb(IdbRequest::List {
            origin: origin.serialize(),
        })) {
            Some(Response::Idb(IdbResponse::List(list))) => list,
            _ => Vec::new(),
        }
    }
}

impl RemoteWindowBridge for Client {
    fn allocate_child(&self) -> Option<u64> {
        match (self.call)(Request::WindowOpenAlloc) {
            Some(Response::WindowHandle(handle)) if handle != 0 => Some(handle),
            _ => None,
        }
    }

    fn post_message(&self, target: u64, target_origin: Option<String>, payload: Vec<u8>) {
        if payload.len() > MAX_WINDOW_MESSAGE_BYTES {
            return;
        }
        (self.notify)(Request::WindowPostMessage {
            target,
            target_origin,
            payload,
        });
    }

    fn close_window(&self, target: u64) {
        (self.notify)(Request::WindowClose { target });
    }
}

impl RequestFilter for Client {
    fn for_document(&self, url: &Url) -> Arc<dyn RequestFilter> {
        Arc::new(Self {
            site: PageSite::from_url(url),
            ..self.clone()
        })
    }

    fn blocks(&self, url: &Url, kind: ResourceType) -> bool {
        let Some(reason) = self.protection.reason(&self.site, url, kind) else {
            return false;
        };
        // 仅异步通知分类，不回传请求 URL、查询参数或脚本内容。
        (self.notify)(Request::Blocked(reason));
        true
    }

    fn blocks_hint(&self, url: &Url) -> bool {
        self.protection.blocks_hint(&self.site, url)
    }
}

#[cfg(test)]
mod tests;

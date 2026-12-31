//! 每份文档独占一条双向管道，各 Worker 仍用该文档的 Transport。
//! 只传一跳 HTTP 请求，Profile、连接池、代理路由和 HTTP Cookie 都由宿主决定。

mod intercept;
pub(crate) mod security;
mod server;
mod websocket;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::ResourceType;
use verve::transport::{
    CacheMode, ConnectionHint, Transport, TransportReply, TransportRequest, TransportRoute,
    WsOpenRequest, WsReply,
};

pub(crate) use server::Server;
use verve_net::RequestClass;
use websocket::{MAX_WEBSOCKETS, MAX_WS_PROTOCOLS, MAX_WS_WRITE_PIECE, WsHop};

const MAX_REQUESTS: usize = 512;
/// 页面能读到的单个文件最大 256 MB，另留出表单字段的余量。
const MAX_BODY: usize = 272 * 1024 * 1024;
/// 更长的内容按块先行发送，单条报文不超过管道的上限。
const BODY_PIECE: usize = 4 * 1024 * 1024;
const MAX_HEAD: usize = 256 * 1024;
const MAX_HEADERS: usize = 1024;

type Headers = Vec<(String, String)>;

#[derive(Serialize, Deserialize)]
#[serde(remote = "CacheMode")]
enum WireCache {
    Default,
    NoStore,
    Reload,
    NoCache,
    ForceCache,
    OnlyIfCached,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RequestClass")]
enum WireClass {
    Other,
    Stylesheet,
    Asset,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ResourceType")]
enum WireResourceType {
    MainFrame,
    SubFrame,
    Stylesheet,
    Script,
    Image,
    Font,
    Object,
    Xhr,
    Ping,
    CspReport,
    Media,
    WebSocket,
    Other,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Hop {
    // 仅携带连接调度提示，不能由页面指定分区、路由或请求权限。
    #[serde(with = "WireClass")]
    class: RequestClass,
    #[serde(with = "WireResourceType")]
    resource_type: ResourceType,
    id: u64,
    method: String,
    url: String,
    #[serde(deserialize_with = "read_headers")]
    headers: Headers,
    #[serde(with = "serde_bytes")]
    body: Option<Vec<u8>>,
    lenient: bool,
    credentials: bool,
    #[serde(with = "WireCache")]
    cache: CacheMode,
}

impl Hop {
    fn size(&self) -> Option<usize> {
        let body = self.body.as_ref().map_or(0, Vec::len);
        let head = self.method.len()
            + self.url.len()
            + self
                .headers
                .iter()
                .map(|(n, v)| n.len() + v.len() + 4)
                .sum::<usize>();
        (body <= MAX_BODY && head <= MAX_HEAD && self.headers.len() <= MAX_HEADERS)
            .then_some(head + body)
    }
}

// 先读元素数，避免子端用很短的空字符串序列诱使宿主分配巨大的 Vec。
fn read_headers<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Headers, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Headers;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded HTTP headers")
        }

        fn visit_seq<S: serde::de::SeqAccess<'de>>(self, mut seq: S) -> Result<Headers, S::Error> {
            let count = seq.size_hint().unwrap_or_default();
            if count > MAX_HEADERS {
                return Err(serde::de::Error::invalid_length(count, &self));
            }
            let mut headers = Vec::with_capacity(count);
            while let Some(pair) = seq.next_element()? {
                if headers.len() == MAX_HEADERS {
                    return Err(serde::de::Error::invalid_length(MAX_HEADERS + 1, &self));
                }
                headers.push(pair);
            }
            Ok(headers)
        }
    }
    de.deserialize_seq(Visitor)
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    /// 随后 `Start` 的请求内容的一块。
    Body(u64, #[serde(with = "serde_bytes")] Vec<u8>),
    Start(Hop),
    Pull(u64),
    Cancel(u64),
    Connect {
        origin: String,
        credentials: bool,
    },
    WsOpen(WsHop),
    WsWrite(u64, #[serde(with = "serde_bytes")] Vec<u8>),
    WsClose(u64),
    WsCancel(u64),
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Response {
    Head(u64, u16, String, Headers),
    Chunk(u64, #[serde(with = "serde_bytes")] Vec<u8>),
    End(u64),
    Fail(u64, String, String),
    WsOpen(u64, String),
    WsData(u64, #[serde(with = "serde_bytes")] Vec<u8>),
    WsClosed(u64),
    WsFail(u64),
}

pub(crate) struct Client {
    send: Arc<dyn Fn(Request) + Send + Sync>,
    pending: Mutex<HashMap<u64, TransportReply>>,
    websockets: Mutex<HashMap<u64, WsReply>>,
}

impl Client {
    pub(crate) fn new(send: Arc<dyn Fn(Request) + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            send,
            pending: Mutex::default(),
            websockets: Mutex::default(),
        })
    }

    pub(crate) fn receive(&self, response: Response) {
        // 取消和已写入管道的响应可以交叉。后者不能再唤醒已释放的文档。
        match response {
            Response::Head(id, status, reason, headers) => {
                if let Some(reply) = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    reply.head(status, reason, headers);
                }
            }
            Response::Chunk(id, data) => {
                if let Some(reply) = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                {
                    reply.chunk(data);
                }
            }
            Response::End(id) => {
                if let Some(reply) = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id)
                {
                    reply.end();
                }
            }
            Response::Fail(id, code, message) => {
                if let Some(reply) = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id)
                {
                    reply.fail(&code, message);
                }
            }
            other => self.receive_ws(other),
        }
    }

    fn receive_ws(&self, response: Response) {
        let mut websockets = self
            .websockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match response {
            Response::WsOpen(id, protocol) => {
                if let Some(reply) = websockets.get(&id) {
                    reply.open(protocol);
                }
            }
            Response::WsData(id, data) => {
                if let Some(reply) = websockets.get(&id) {
                    reply.data(data);
                }
            }
            Response::WsClosed(id) => {
                if let Some(reply) = websockets.remove(&id) {
                    reply.closed();
                }
            }
            Response::WsFail(id) => {
                if let Some(reply) = websockets.remove(&id) {
                    reply.fail();
                }
            }
            _ => {}
        }
    }

    fn connect(&self, url: &Url, credentials: bool) {
        if matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| host.len() <= MAX_HEAD)
        {
            (self.send)(Request::Connect {
                origin: url.origin().ascii_serialization(),
                credentials,
            });
        }
    }
}

impl Transport for Client {
    fn resolves_proxy(&self) -> bool {
        // Hop 不携带路由，HTTP 和预连接都由 Server 按宿主配置重新决策。
        true
    }

    fn start(&self, request: TransportRequest, reply: TransportReply) {
        let resource_type = reply.resource_type();
        let mut hop = Hop {
            class: super::request_class(resource_type),
            resource_type,
            id: request.id,
            method: request.method,
            url: request.url.into(),
            headers: request.headers,
            body: request.body,
            lenient: request.lenient,
            credentials: request.credentials,
            cache: request.cache,
        };
        let fits = hop.size().is_some();
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if !fits || pending.len() >= MAX_REQUESTS {
            drop(pending);
            reply.fail("ENOBUFS", "renderer HTTP request limit exceeded".into());
            return;
        }
        pending.insert(hop.id, reply);
        drop(pending);
        if let Some(body) = hop.body.take_if(|body| body.len() > BODY_PIECE) {
            for piece in body.chunks(BODY_PIECE) {
                (self.send)(Request::Body(hop.id, piece.to_vec()));
            }
        }
        (self.send)(Request::Start(hop));
    }

    fn pull(&self, id: u64) {
        if self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
        {
            (self.send)(Request::Pull(id));
        }
    }

    fn cancel(&self, id: u64) {
        let reply = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if reply.is_some() {
            (self.send)(Request::Cancel(id));
        }
    }

    fn preconnect(&self, url: &Url, with_tls: bool) {
        if with_tls {
            self.connect(url, true);
        }
    }

    fn connection_hint(&self, url: &Url, hint: ConnectionHint, _: TransportRoute) {
        if let ConnectionHint::Connect { credentials } = hint {
            self.connect(url, credentials);
        }
    }

    fn supports_websocket(&self) -> bool {
        true
    }

    fn ws_open(&self, request: WsOpenRequest, reply: WsReply) {
        let url: String = request.url.into();
        let fits = url.len() <= MAX_HEAD && request.protocols.len() <= MAX_WS_PROTOCOLS;
        let mut websockets = self
            .websockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !fits || websockets.len() >= MAX_WEBSOCKETS {
            drop(websockets);
            reply.fail();
            return;
        }
        websockets.insert(request.id, reply);
        drop(websockets);
        (self.send)(Request::WsOpen(WsHop {
            id: request.id,
            url,
            protocols: request.protocols,
        }));
    }

    fn ws_write(&self, id: u64, bytes: Vec<u8>) {
        if !self
            .websockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
        {
            return;
        }
        if bytes.len() <= MAX_WS_WRITE_PIECE {
            (self.send)(Request::WsWrite(id, bytes));
        } else {
            for piece in bytes.chunks(MAX_WS_WRITE_PIECE) {
                (self.send)(Request::WsWrite(id, piece.to_vec()));
            }
        }
    }

    fn ws_close(&self, id: u64) {
        if self
            .websockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
        {
            (self.send)(Request::WsClose(id));
        }
    }

    fn ws_cancel(&self, id: u64) {
        let reply = self
            .websockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if reply.is_some() {
            (self.send)(Request::WsCancel(id));
        }
    }
}

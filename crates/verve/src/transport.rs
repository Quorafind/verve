//! The transport seam: what carries a realm's HTTP hops when the embedder would rather open the
//! connections itself. With a [`Transport`] set ([`crate::Runtime::set_transport`]), `fetch`
//! sends every `http:` and `https:` hop through it in place of `http.request`; what comes before
//! the hop (CORS, cookies, the host's gates, permissions) and after the response head
//! (redirects, content decoding, the body's stream) is the realm's own, as it is without one.
//!
//! The transport answers through a [`TransportReply`], from any thread. What it says is queued on
//! the realm's inbox ([`crate::browser_net`]) and heard on the host's beat, the way a
//! [`crate::browser_net::Responder`]'s is, and a synchronous `XMLHttpRequest` hears it in its
//! [`crate::Focus`]. The body is pulled: the transport sends one chunk for each
//! [`Transport::pull`], so a reader that stops reading stops the connection.

use std::sync::Arc;

use crate::browser_net::{Inbound, Inbox, ResourceType, ResponseHead};

pub use crate::fetch::CacheMode;

/// DNS-only hints never open sockets. A connection uses the same pool key as a later fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionHint {
    Dns,
    Connect { credentials: bool },
}

/// Carries a realm's HTTP hops in place of its own sockets.
///
/// A page's realm and each of its workers' realms call it from threads of their own, so it can be
/// called from several threads at once.
///
/// What a transport says of a request, through its [`TransportReply`]:
/// 1. A head, then the body: a chunk for each [`pull`](Self::pull), and any it sends unasked
///    before (as a network service fills a page's data pipe), which the realm queues in the body's
///    stream.
/// 2. An end after the last chunk, and a failure at any time. Neither waits for a pull: a response
///    whose body its head completes (`Content-Length: 0`, `HEAD`, `204`, `304`) ends right after
///    the head, and so may one whose last chunk has just gone. The realm keeps an end or a failure
///    that comes before the response is in its reader's hands, the host's decision about the head
///    being one reason it may not be, and hears it then.
/// 3. A failure with no head, when the request got no answer. An end with no head is a hang-up,
///    which fails the request as `ECONNRESET`.
pub trait Transport: Send + Sync {
    /// True only for a broker that routes every HTTP hop and connection hint itself.
    /// It must ignore the placeholder direct route, enforce its proxy policy (including
    /// errors), and never use a renderer-supplied route to establish a connection.
    fn resolves_proxy(&self) -> bool {
        false
    }

    /// Sends `request`. The answer comes through `reply`, from any thread.
    fn start(&self, request: TransportRequest, reply: TransportReply);

    /// The reader of `id`'s body wants one more chunk: one chunk for each pull, as
    /// [`crate::browser_net::BrowserNet::pull`] has it.
    fn pull(&self, id: u64);

    /// Nobody wants `id` any more: stop it, and free or close its connection. Said of a request
    /// whose answer was not read to its end, or not at all, and of each request still out when
    /// the realm that sent it goes away. It can cross the end of a request the realm has not
    /// heard yet, so a transport ignores a cancel for an id it has finished.
    fn cancel(&self, id: u64);

    /// Speculatively warms DNS (and TCP + TLS/H2 when `with_tls` is true) for `url`'s origin.
    /// Transports without connection prewarming ignore this hint.
    fn preconnect(&self, _url: &url::Url, _with_tls: bool) {}

    /// A routed hint. Older transports can continue to implement only [`Self::preconnect`].
    fn connection_hint(&self, url: &url::Url, hint: ConnectionHint, route: TransportRoute) {
        if route == TransportRoute::Direct {
            self.preconnect(url, matches!(hint, ConnectionHint::Connect { .. }));
        }
    }

    /// True when this transport carries `ws:` / `wss:` WebSocket streams on behalf of the realm,
    /// avoiding direct socket creation inside the realm or renderer process.
    fn supports_websocket(&self) -> bool {
        false
    }

    /// Opens a host-proxied WebSocket connection for `request`, answering asynchronously through
    /// `reply`.
    fn ws_open(&self, _request: WsOpenRequest, _reply: WsReply) {}

    /// Sends raw RFC 6455 wire bytes over an open host-proxied WebSocket stream.
    fn ws_write(&self, _id: u64, _bytes: Vec<u8>) {}

    /// Half-closes the outbound side of an open host-proxied WebSocket stream after flushing
    /// queued frames.
    fn ws_close(&self, _id: u64) {}

    /// Immediately aborts a connecting or open host-proxied WebSocket stream.
    fn ws_cancel(&self, _id: u64) {}
}

/// A WebSocket handshake initiated by a realm and carried by its [`Transport`].
#[derive(Clone, Debug)]
pub struct WsOpenRequest {
    pub id: u64,
    pub url: url::Url,
    pub protocols: Vec<String>,
    pub route: TransportRoute,
}

/// Events delivered from a [`Transport`] back into a realm's WebSocket via [`WsReply`].
#[derive(Clone, Debug)]
pub(crate) enum WsEvent {
    Open { protocol: String },
    Data(Vec<u8>),
    Closed,
    Fail,
}

/// Thread-safe handle through which a [`Transport`] reports WebSocket lifecycle events and raw
/// received bytes to the realm's inbox.
pub struct WsReply {
    ticket: u64,
    inbox: Arc<Inbox>,
    finished: bool,
}

impl WsReply {
    #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
    pub(crate) fn new(ticket: u64, inbox: Arc<Inbox>) -> Self {
        Self {
            ticket,
            inbox,
            finished: false,
        }
    }

    /// Signals that the `101 Switching Protocols` handshake succeeded with `protocol` selected.
    pub fn open(&self, protocol: String) {
        self.inbox
            .push(self.ticket, Inbound::Ws(WsEvent::Open { protocol }));
    }

    /// Delivers raw RFC 6455 bytes received after the `101` response head.
    pub fn data(&self, bytes: Vec<u8>) {
        self.inbox
            .push(self.ticket, Inbound::Ws(WsEvent::Data(bytes)));
    }

    /// Signals clean EOF on the underlying connection.
    pub fn closed(mut self) {
        self.finished = true;
        self.inbox.push(self.ticket, Inbound::Ws(WsEvent::Closed));
    }

    /// Signals handshake rejection, network failure, or I/O error.
    pub fn fail(mut self) {
        self.finished = true;
        self.inbox.push(self.ticket, Inbound::Ws(WsEvent::Fail));
    }
}

impl Drop for WsReply {
    fn drop(&mut self) {
        if !self.finished {
            self.inbox.push(self.ticket, Inbound::Ws(WsEvent::Fail));
        }
    }
}

/// Generates a fresh RFC 6455 `(Sec-WebSocket-Key, expected Sec-WebSocket-Accept)` pair.
#[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
pub fn websocket_key_pair() -> (String, String) {
    let key = tungstenite::handshake::client::generate_key();
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    (key, accept)
}

/// One hop of a fetch, as it would have gone on a socket.
#[derive(Clone, Debug)]
pub struct TransportRequest {
    /// A number nothing else in the process has, taken for this hop (a redirect's next hop and
    /// a preflight each have their own): the one [`Transport::pull`] and [`Transport::cancel`]
    /// name it by.
    pub id: u64,
    /// The request's method as `Request` has normalised it: a standard one in upper case, any
    /// other as given.
    pub method: String,
    /// The address, without its fragment and without credentials.
    pub url: url::Url,
    /// The headers as `fetch` finished them, in order and spelled as sent (a `host` is there
    /// only when the caller set one). The transport adds `Host` (or `:authority`), `Connection`
    /// and the framing, nothing else.
    pub headers: Vec<(String, String)>,
    /// Read whole.
    pub body: Option<Vec<u8>>,
    /// How the hop reaches its server.
    pub route: TransportRoute,
    /// A web page's realm: responses are read as browsers read them.
    pub lenient: bool,
    /// Whether the hop carries credentials, which a pool keeps apart from those that do not.
    pub credentials: bool,
    /// The `Request`'s `cache` mode.
    pub cache: CacheMode,
}

/// How a hop reaches its server, as the realm resolved it: what the host chose for it
/// ([`crate::browser_net::BrowserNet::proxy`]), else the realm's proxy configuration
/// ([`crate::Runtime::set_proxy_env`], with `NO_PROXY` and `fetch`'s fallback to `HTTP_PROXY`
/// for `https:`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportRoute {
    /// Straight to the server.
    Direct,
    /// Through the `http:` proxy at `host`:`port`: a `CONNECT` tunnel for an `https:` address,
    /// the request in absolute form for an `http:` one.
    Proxy {
        /// The proxy's host.
        host: String,
        /// The proxy's port.
        port: u16,
        /// The `Proxy-Authorization` value (`Basic …`) the proxy's URL gave, if it did.
        authorization: Option<String>,
    },
}

/// The answer to one [`TransportRequest`]: a head, chunks as they are pulled or before, then an
/// end, or a failure. Dropped without an end or a failure, the request fails with `ECONNRESET`.
pub struct TransportReply {
    ticket: u64,
    inbox: Arc<Inbox>,
    resource_type: ResourceType,
    finished: bool,
}

impl TransportReply {
    pub(crate) fn new(ticket: u64, inbox: Arc<Inbox>, resource_type: ResourceType) -> Self {
        Self {
            ticket,
            inbox,
            resource_type,
            finished: false,
        }
    }

    /// The initiating resource for this hop. Transports can use it to schedule the
    /// request without guessing from a URL or putting a synthetic header on the wire.
    pub fn resource_type(&self) -> ResourceType {
        self.resource_type
    }

    /// The one final head. Informational responses (1xx) are not passed on.
    pub fn head(&self, status: u16, reason: String, headers: Vec<(String, String)>) {
        let head = ResponseHead {
            status,
            status_text: reason,
            headers,
        };
        self.inbox.push(self.ticket, Inbound::Head(head));
    }

    /// A piece of the body.
    pub fn chunk(&self, bytes: Vec<u8>) {
        self.inbox.push(self.ticket, Inbound::Chunk(bytes));
    }

    /// The body is complete.
    pub fn end(mut self) {
        self.finished = true;
        self.inbox.push(self.ticket, Inbound::End);
    }

    /// The request failed. `code` is the Node-style code the realm's own path gives
    /// (`ECONNREFUSED`, `ENOTFOUND`, `ECONNRESET`, `ETIMEDOUT`, a TLS one...), which becomes the
    /// `cause` of `fetch`'s failure, and `message` its text.
    pub fn fail(mut self, code: &str, message: String) {
        self.finished = true;
        let code = code.to_owned();
        self.inbox
            .push(self.ticket, Inbound::Broke { code, message });
    }
}

impl Drop for TransportReply {
    fn drop(&mut self) {
        if !self.finished {
            let (code, message) = ("ECONNRESET".to_owned(), "socket hang up".to_owned());
            self.inbox
                .push(self.ticket, Inbound::Broke { code, message });
        }
    }
}

impl crate::Runtime {
    /// Sends this realm's `http:` and `https:` hops through `transport` from now on, as the
    /// module documentation describes; `None` takes it away, and `fetch` uses the realm's own
    /// client again. Hops already out finish as they began. The realm's workers are given the
    /// realm's transport as they start.
    pub fn set_transport(&mut self, transport: Option<Arc<dyn Transport>>) {
        crate::shared(&self.context).browser.borrow_mut().transport = transport;
    }
}

/// Asks the realm's [`Transport`] (if one is set) to speculatively warm DNS (and TCP + TLS/H2
/// when `with_tls` is true) for an `http:` or `https:` URL.
pub fn preconnect(context: &boa_engine::Context, url: &url::Url, with_tls: bool) {
    let hint = if with_tls {
        ConnectionHint::Connect { credentials: true }
    } else {
        ConnectionHint::Dns
    };
    connection_hint(context, url, hint);
}

/// Choose a speculative route before a realm exists. Invalid proxies never fall back to direct.
pub fn preconnect_route(url: &url::Url, env: Option<&crate::ProxyEnv>) -> Option<TransportRoute> {
    let config = env.map(crate::network::proxy::Config::parse);
    hint_route(url, config.as_ref())
}

fn hint_route(
    url: &url::Url,
    config: Option<&crate::network::proxy::Config>,
) -> Option<TransportRoute> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.trim_matches(['[', ']']);
    let port = url.port_or_known_default()?;
    match config.and_then(|c| c.route(url.scheme() == "https", true, host, port)) {
        None => Some(TransportRoute::Direct),
        Some(Ok(proxy)) => Some(TransportRoute::Proxy {
            host: proxy.host,
            port: proxy.port,
            authorization: proxy.authorization,
        }),
        Some(Err(_)) => None,
    }
}

/// Use the page's permissions, filter and configured route before warming either pool.
pub fn connection_hint(context: &boa_engine::Context, url: &url::Url, hint: ConnectionHint) {
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return;
    };
    let shared = crate::shared(context);
    if !shared
        .network
        .borrow()
        .permissions
        .allows_outbound(host.trim_matches(['[', ']']), port)
    {
        return;
    }
    let transport = {
        let state = shared.browser.borrow();
        // 宿主拦截或另行选择代理时，不能猜测它会放行或使用哪个出口。
        if state.net.is_some() || state.filter.as_ref().is_some_and(|f| f.blocks_hint(url)) {
            return;
        }
        state.transport.clone()
    };
    let Some(transport) = transport else {
        return;
    };
    if transport.resolves_proxy() {
        // 代理可能负责 DNS。只转发建连提示，禁止本地提前解析目的地址。
        if matches!(hint, ConnectionHint::Connect { .. })
            && matches!(url.scheme(), "http" | "https")
        {
            transport.connection_hint(url, hint, TransportRoute::Direct);
        }
        return;
    }
    if let Some(route) = hint_route(url, crate::network::proxy_config(context).as_deref())
        && (hint != ConnectionHint::Dns || route == TransportRoute::Direct)
    {
        transport.connection_hint(url, hint, route);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preconnect_routes_respect_bypass_and_reject_invalid_proxies() {
        let url = url::Url::parse("https://cdn.test/").expect("url");
        let mut env = crate::ProxyEnv {
            http_proxy: Some("http://proxy.test:3128".into()),
            ..Default::default()
        };
        assert!(
            matches!(preconnect_route(&url, Some(&env)), Some(TransportRoute::Proxy { host, port: 3128, .. }) if host == "proxy.test")
        );
        env.no_proxy = Some("cdn.test".into());
        assert_eq!(
            preconnect_route(&url, Some(&env)),
            Some(TransportRoute::Direct)
        );
        env.no_proxy = None;
        env.https_proxy = Some("http://[".into());
        assert_eq!(preconnect_route(&url, Some(&env)), None);
        let file = url::Url::parse("file:///test").expect("url");
        assert_eq!(preconnect_route(&file, None), None);
    }
}

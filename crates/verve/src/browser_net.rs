//! The browser's network: a hook that lets an embedder answer, watch and change what the
//! WHATWG `fetch` sends, and nothing else. Chromium keeps a page's network apart from Node's, and
//! so does this: `http`, `https` and `net` never consult a [`BrowserNet`], only `fetch` (and what is
//! built on it, a page's `XMLHttpRequest` and subresources) does.
//!
//! A realm with no `BrowserNet` fetches exactly as it always has. With one, a request is first
//! asked of [`BrowserNet::custom`]: an address the host answers itself (a scheme registered with
//! `protocol.handle`, or an intercepted `https:`) goes to [`BrowserNet::handle`], and the answer
//! comes back through a [`Responder`], head first and then the body a chunk at a time. The body is
//! pulled, not pushed: the response's `ReadableStream` calls [`BrowserNet::pull`] when its reader
//! wants a chunk, and the host sends the next one only then, so a reader that stops reading stops
//! the host's producer. Any other `http(s)` request is offered to [`BrowserNet::before_send`] before it goes
//! out and [`BrowserNet::headers_received`] when its head is back, each answering through a
//! [`Decider`] that may change, cancel or (before sending) redirect it, and the host is told how it
//! ended with [`BrowserNet::notify`].
//!
//! Nothing here waits. A [`Responder`] or [`Decider`] may be used from any thread, at any time
//! after it was handed over, even inside the call that handed it; what it says is queued for the
//! realm and heard on the host's next beat ([`crate::Runtime::run_due`]), which the realm's waker
//! asks for. The answers of a [`crate::transport::Transport`] go through the same inbox.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use boa_engine::{Context, JsValue};

use crate::WakeSlot;
use crate::native::get;
use crate::network::fetch::flight::{self, Flight};
use crate::transport::Transport;

mod custom;
pub(crate) mod gate;

pub use crate::network::fetch::referrer::{PageReferrer, policy_named, policy_of_headers};
pub use crate::network::fetch::{InternalFetch, PageClient, fetch_internal};
pub(crate) use custom::begin as begin_custom;
pub(crate) use gate::Gate;

/// 请求发起方的安全源和该次导航的用户激活，独立于 CORS 授权和媒体播放许可。
/// 不透明来源用 "null"。只有明确来自浏览器 UI 的导航才同时没有源且有激活。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestSource {
    pub origin: Option<String>,
    pub user_activated: bool,
    /// 发起文档的地址与来源策略，决定 `Referer`。没有时不发送。
    pub referrer: Option<PageReferrer>,
}

/// 宿主创建的单次请求。资源的请求模式与是否执行同源检查相互独立。
#[derive(Clone)]
pub(crate) struct HostOptions {
    pub user_activated: bool,
    pub cors: bool,
    pub referrer: Option<PageReferrer>,
}

/// What a request is for, by the names of Electron's `webRequest` `resourceType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceType {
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

impl ResourceType {
    /// The name `details.resourceType` carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::MainFrame => "mainFrame",
            Self::SubFrame => "subFrame",
            Self::Stylesheet => "stylesheet",
            Self::Script => "script",
            Self::Image => "image",
            Self::Font => "font",
            Self::Object => "object",
            Self::Xhr => "xhr",
            Self::Ping => "ping",
            Self::CspReport => "cspReport",
            Self::Media => "media",
            Self::WebSocket => "webSocket",
            Self::Other => "other",
        }
    }
}

/// Synchronous, header-free policy for network hops, including worker traffic.
/// Methods are called with the realm borrowed, so they must not run script or wait for IO.
pub trait RequestFilter: Send + Sync {
    /// Bind an immutable scope to the top-level document before any of its subresources start.
    fn for_document(&self, url: &url::Url) -> Arc<dyn RequestFilter>;

    /// Reject a request before cookies, preflight, proxy resolution or sockets.
    fn blocks(&self, url: &url::Url, kind: ResourceType) -> bool;

    /// Suppress speculative DNS and preconnect hints without counting an actual blocked load.
    fn blocks_hint(&self, url: &url::Url) -> bool {
        self.blocks(url, ResourceType::Other)
    }
}

/// A request as the host sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestHead {
    /// Names the request for its whole life, redirects included; unique in the process.
    pub id: u64,
    pub method: String,
    pub url: String,
    /// The headers the request is sent with, in order: those the caller set, and for a request
    /// that goes to the network the ones `fetch` adds (`accept`, `user-agent`, ...).
    pub headers: Vec<(String, String)>,
    pub resource_type: ResourceType,
    /// The address of the page that made the request; empty when the kernel does not know it.
    pub referrer: String,
    /// The origin of the page that made the request, when the host said which.
    pub initiator: Option<String>,
    /// Whether the request carries cookies and keeps those its response sets, as its
    /// credentials mode and the same-origin policy decide (`docs/cookies.md`). A host that
    /// attaches cookies itself heeds it.
    pub credentials: bool,
}

/// A response's status line and headers.
#[derive(Clone, Debug, PartialEq)]
pub struct ResponseHead {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
}

/// A Chromium network error: its number (`-6`) and name (`net::ERR_FILE_NOT_FOUND`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetError {
    pub code: i32,
    pub name: String,
}

/// Chromium's net error numbers (`net/base/net_error_list.h`) that a host or fetch has a reason
/// to name; any other number is named `net::ERR_UNKNOWN`.
const ERRORS: &[(i32, &str)] = &[
    (-2, "ERR_FAILED"),
    (-3, "ERR_ABORTED"),
    (-4, "ERR_INVALID_ARGUMENT"),
    (-6, "ERR_FILE_NOT_FOUND"),
    (-9, "ERR_UNEXPECTED"),
    (-10, "ERR_ACCESS_DENIED"),
    (-11, "ERR_NOT_IMPLEMENTED"),
    (-20, "ERR_BLOCKED_BY_CLIENT"),
    (-21, "ERR_NETWORK_CHANGED"),
    (-100, "ERR_CONNECTION_CLOSED"),
    (-101, "ERR_CONNECTION_RESET"),
    (-102, "ERR_CONNECTION_REFUSED"),
    (-103, "ERR_CONNECTION_ABORTED"),
    (-105, "ERR_NAME_NOT_RESOLVED"),
    (-106, "ERR_INTERNET_DISCONNECTED"),
    (-107, "ERR_SSL_PROTOCOL_ERROR"),
    (-109, "ERR_ADDRESS_UNREACHABLE"),
    (-111, "ERR_TUNNEL_CONNECTION_FAILED"),
    (-118, "ERR_CONNECTION_TIMED_OUT"),
    (-130, "ERR_PROXY_CONNECTION_FAILED"),
    (-200, "ERR_CERT_COMMON_NAME_INVALID"),
    (-201, "ERR_CERT_DATE_INVALID"),
    (-202, "ERR_CERT_AUTHORITY_INVALID"),
    (-206, "ERR_CERT_REVOKED"),
    (-207, "ERR_CERT_INVALID"),
    (-300, "ERR_INVALID_URL"),
    (-301, "ERR_DISALLOWED_URL_SCHEME"),
    (-302, "ERR_UNKNOWN_URL_SCHEME"),
    (-310, "ERR_TOO_MANY_REDIRECTS"),
    (-324, "ERR_EMPTY_RESPONSE"),
    (-370, "ERR_INVALID_HTTP_RESPONSE"),
];

impl NetError {
    /// The error numbered `code`, named as Chromium names it.
    pub fn from_code(code: i32) -> Self {
        let name = ERRORS
            .iter()
            .find(|(number, _)| *number == code)
            .map_or("ERR_UNKNOWN", |(_, name)| name);
        Self {
            code,
            name: format!("net::{name}"),
        }
    }

    /// The error a failure Node reports as `code` stands for: a refused connection, a name that
    /// does not resolve, a certificate. A name of Chromium's own is that error, and any other
    /// code is `net::ERR_FAILED`.
    pub fn from_node_code(code: &str) -> Self {
        Self::from_code(match code {
            "ECONNRESET" => -101,
            "ECONNREFUSED" => -102,
            "ECONNABORTED" => -103,
            "ENOTFOUND" | "EAI_AGAIN" => -105,
            "EHOSTUNREACH" | "ENETUNREACH" => -109,
            "ERR_PROXY_TUNNEL" => -111,
            "ETIMEDOUT" => -118,
            "ERR_TLS_CERT_ALTNAME_INVALID" => -200,
            "CERT_HAS_EXPIRED" | "CERT_NOT_YET_VALID" => -201,
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
            | "UNABLE_TO_GET_ISSUER_CERT"
            | "UNABLE_TO_GET_ISSUER_CERT_LOCALLY"
            | "DEPTH_ZERO_SELF_SIGNED_CERT"
            | "SELF_SIGNED_CERT_IN_CHAIN" => -202,
            "CERT_REVOKED" => -206,
            "ERR_TLS_CERT_INVALID" => -207,
            _ if code.starts_with("HPE_") => -370,
            _ => ERRORS
                .iter()
                .find(|(_, name)| *name == code)
                .map_or(-2, |(number, _)| *number),
        })
    }

    /// The error that rejected a request the host made itself, by the `cause` of the rejection.
    pub fn of_rejection(rejection: &JsValue, cx: &mut Context) -> Self {
        let cause = get(rejection, "cause", cx).unwrap_or_default();
        gate::net_error_of(&cause, cx).or_offline()
    }

    /// Without a way to the internet, a server that cannot be found or reached is
    /// `net::ERR_INTERNET_DISCONNECTED`, as Chromium reports it.
    pub fn or_offline(self) -> Self {
        if matches!(self.code, -105 | -109) && !online() {
            return Self::from_code(-106);
        }
        self
    }

    /// The name without its `net::`: the `code` of the `Error` `fetch` fails with.
    pub fn short_name(&self) -> &str {
        self.name.strip_prefix("net::").unwrap_or(&self.name)
    }
}

/// Whether this computer has a way to the internet: a route to a public address. Connecting a UDP
/// socket only asks the system for the route and sends nothing. The addresses are ones reserved
/// for documentation.
pub fn online() -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, UdpSocket};
    let v4 = || UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?.connect("192.0.2.1:9");
    let v6 = || UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))?.connect("[2001:db8::1]:9");
    // A target without sockets cannot tell.
    cfg!(target_arch = "wasm32") || v4().is_ok() || v6().is_ok()
}

/// What the host decides about a request about to be sent.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Send it with these headers (the rest of the head is the kernel's and is ignored).
    Continue(RequestHead),
    /// Fail it with `net::ERR_BLOCKED_BY_CLIENT`.
    Cancel,
    /// Send it to this address instead, as a redirect would.
    Redirect(String),
}

/// What the host decides about a response whose head has arrived.
#[derive(Clone, Debug, PartialEq)]
pub enum ResponseDecision {
    /// Go on with this status line and these headers.
    Continue(ResponseHead),
    /// Fail the request with `net::ERR_BLOCKED_BY_CLIENT`.
    Cancel,
}

/// How a request ended or moved, told to the host without waiting for it.
#[derive(Clone, Debug, PartialEq)]
pub enum NetEvent {
    /// The request is on its way, with the headers it is sent with.
    Sent(RequestHead),
    /// The response head is in and goes on to the caller.
    Started {
        request: RequestHead,
        response: ResponseHead,
    },
    /// The response is a redirect, followed to `to`.
    Redirected {
        request: RequestHead,
        response: ResponseHead,
        to: String,
    },
    /// The body has been read to its end.
    Completed {
        request: RequestHead,
        response: ResponseHead,
    },
    /// The request failed or was given up on.
    Failed {
        request: RequestHead,
        error: NetError,
    },
}

/// How a failed request rejects `fetch`'s promise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FailureStyle {
    /// `TypeError: fetch failed`, its `cause` the error underneath: undici's, and the default.
    #[default]
    Undici,
    /// `TypeError: Failed to fetch`: what a page's `fetch` rejects with in Chromium.
    Chromium,
    /// `Error: net::ERR_FILE_NOT_FOUND`: what Electron's `net.fetch` rejects with.
    Net,
}

/// How a request the host watches reaches the network, as the host says per request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// As the realm's own proxy configuration says ([`crate::Runtime::set_proxy_env`]).
    Realm,
    /// Straight to the server, whatever the realm's configuration is.
    Direct,
    /// Through the `http:` proxy at `host`:`port`: an absolute-URI request for `http:` addresses,
    /// a `CONNECT` tunnel for `https:` ones.
    Via { host: String, port: u16 },
    /// The host's route cannot be taken (a protocol this runtime does not speak): the request
    /// fails with this message.
    Unsupported(String),
}

/// The host's side of the browser's network. See the module documentation. Each method that
/// may run the host's scripts is given the realm's context.
pub trait BrowserNet {
    /// Whether the host answers `url` itself.
    fn custom(&self, url: &url::Url) -> bool;

    /// Answers a request for an address [`BrowserNet::custom`] claimed. `body` is the request's
    /// body, whole. The answer goes through `respond`.
    fn handle(
        &self,
        request: RequestHead,
        body: Option<Vec<u8>>,
        respond: Responder,
        cx: &mut Context,
    );

    /// The reader of request `id`'s response wants a chunk: the host sends the next one. The first
    /// pull comes before any chunk has been sent.
    fn pull(&self, _id: u64, _cx: &mut Context) {}

    /// The reader of request `id`'s response, or the code that made it, gave up: the host may stop.
    fn cancel(&self, _id: u64, _cx: &mut Context) {}

    /// A request is about to go to the network: change it, cancel it or send it elsewhere. `body`
    /// is what it will send. The default sends it unchanged.
    fn before_send(
        &self,
        head: RequestHead,
        _body: Option<&[u8]>,
        decide: Decider<Decision>,
        _cx: &mut Context,
    ) {
        decide.decide(Decision::Continue(head));
    }

    /// A response's head is in: change it or fail the request. The default lets it through.
    fn headers_received(
        &self,
        _request: &RequestHead,
        response: ResponseHead,
        decide: Decider<ResponseDecision>,
        _cx: &mut Context,
    ) {
        decide.decide(ResponseDecision::Continue(response));
    }

    /// The schemes [`BrowserNet::custom`] answers whose answers a page of another origin may
    /// read (Electron's `corsEnabled` privilege). Such a request goes as Electron 39.8.10 sends
    /// it: no `Origin`, no preflight, no `Access-Control-Allow-Origin` asked for. A page's `cors`
    /// request for another custom scheme of another origin is refused before the host is asked
    /// ([`cross_scheme_refusal`]); in `no-cors` mode its answer is opaque. The default is none.
    fn cors_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    /// A request moved or ended. Nothing is awaited.
    fn notify(&self, _event: NetEvent, _cx: &mut Context) {}

    /// How a failure rejects the promise of a request this hook watches.
    fn failure_style(&self) -> FailureStyle {
        FailureStyle::Undici
    }

    /// The route a request for `url` takes. Asked for each request and each redirect hop, so two
    /// hosts' requests in one realm never share a proxy. The default leaves it to the realm.
    fn proxy(&self, _url: &url::Url) -> Route {
        Route::Realm
    }

    /// The `user-agent` a request is sent with when its caller set none; `None` is the runtime's.
    fn user_agent(&self) -> Option<String> {
        None
    }

    /// The realm waits in a nested beat ([`crate::Focus`]) from now on: a synchronous request,
    /// with the realm's tasks held until it ends. What the host says of the requests made in it
    /// (their ids are above `mark`) has to reach the realm by its [`Responder`]s and
    /// [`Decider`]s now, not in a task of the realm's. The default does nothing.
    fn focus_begin(&self, _mark: u64, _context: &mut Context) {}

    /// One beat of that wait: the host sends on what the realm asked of other threads, and hears
    /// what they said of the wait's requests. Answers how many things it heard.
    fn focus_beat(&self, _context: &mut Context) -> usize {
        0
    }

    /// The wait is over: what the host heard for it and has not passed on yet, it passes on now.
    fn focus_end(&self, _context: &mut Context) {}
}

// ─── What a host says back ──────────────────────────────────────────────────────────────────

/// What a host can say about a request, queued for the realm.
pub(crate) enum Inbound {
    Head(ResponseHead),
    Chunk(Vec<u8>),
    End,
    Fail(NetError),
    /// A [`crate::transport::TransportReply`]'s failure: the Node `code` and the message of the
    /// error that becomes the fetch's `cause`.
    Broke {
        code: String,
        message: String,
    },
    /// A [`Decision`]; `None` when the [`Decider`] was dropped, which lets the request pass as it was.
    Request(Option<Decision>),
    Response(Option<ResponseDecision>),
    /// A [`crate::transport::WsReply`] lifecycle or frame-bytes event.
    Ws(crate::transport::WsEvent),
}

/// The realm's mailbox: what other threads say about its requests, and a way to wake it.
pub(crate) struct Inbox {
    queue: Mutex<VecDeque<(u64, Inbound)>>,
    wake: Arc<WakeSlot>,
}

impl Inbox {
    pub(crate) fn push(&self, ticket: u64, what: Inbound) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back((ticket, what));
        }
        self.wake.wake();
    }

    fn pop(&self) -> Option<(u64, Inbound)> {
        self.queue.lock().ok()?.pop_front()
    }

    fn is_empty(&self) -> bool {
        self.queue.lock().is_ok_and(|queue| queue.is_empty())
    }

    /// Puts `held` back in front of what came since, in its order.
    fn requeue(&self, mut held: VecDeque<(u64, Inbound)>) {
        if let Ok(mut queue) = self.queue.lock() {
            held.append(&mut queue);
            *queue = held;
        }
    }
}

/// The answer to one request [`BrowserNet::handle`] was given: a head, chunks, then an end, or a
/// failure. Dropped without either, the request fails with `net::ERR_FAILED`.
pub struct Responder {
    ticket: u64,
    inbox: Arc<Inbox>,
    finished: bool,
}

impl Responder {
    /// The status line and headers. Sent once, first.
    pub fn head(&self, status: u16, status_text: String, headers: Vec<(String, String)>) {
        let head = ResponseHead {
            status,
            status_text,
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

    /// The request failed. Before the head, `fetch` rejects as the host's [`FailureStyle`] says
    /// (by default `TypeError: fetch failed`, its `cause` the error); after it, the body errors
    /// with `TypeError: terminated`.
    pub fn fail(mut self, error: NetError) {
        self.finished = true;
        self.inbox.push(self.ticket, Inbound::Fail(error));
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if !self.finished {
            let error = NetError::from_code(-2);
            self.inbox.push(self.ticket, Inbound::Fail(error));
        }
    }
}

/// The host's decision about a request or response, given once. Dropped without one, the
/// request goes on as it was.
pub struct Decider<T> {
    ticket: u64,
    inbox: Arc<Inbox>,
    wrap: fn(Option<T>) -> Inbound,
    decided: bool,
}

impl<T> Decider<T> {
    /// Says what to do.
    pub fn decide(mut self, decision: T) {
        self.decided = true;
        self.inbox.push(self.ticket, (self.wrap)(Some(decision)));
    }
}

impl<T> Drop for Decider<T> {
    fn drop(&mut self) {
        if !self.decided {
            self.inbox.push(self.ticket, (self.wrap)(None));
        }
    }
}

// ─── What the realm keeps ───────────────────────────────────────────────────────────────────

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A number nothing else in the process has: a request's id, or a ticket for one answer.
pub(crate) fn fresh_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// The cookies a realm's requests carry: the embedder's jar, which `document.cookie` reads too.
/// A request that includes credentials gets its `Cookie` header from [`CookieJar::header`]
/// before the host is asked about it, and each `Set-Cookie` of its response goes to
/// [`CookieJar::store`] once the host has seen the head (`docs/cookies.md`). Shared across the
/// realm and the workers it starts.
pub trait CookieJar: Send + Sync {
    /// The `Cookie` header of a request for `url`: the `name=value` pairs of the cookies it
    /// carries, `HttpOnly` ones included, joined with `; `; empty for none.
    fn header(&self, url: &url::Url) -> String;

    /// The response to a request for `url` said `Set-Cookie: line`: stored if the jar takes it.
    fn store(&self, url: &url::Url, line: &str);
}

/// Why a page's `cors` request for a scheme no page of another origin may read is refused, as
/// the console says it after `has been blocked by CORS policy: `. `cors_schemes` are the custom
/// ones that may be read ([`BrowserNet::cors_schemes`]). Chromium's list also names its own
/// `chrome:` schemes, which Verve has not.
pub fn cross_scheme_refusal(cors_schemes: &[String]) -> String {
    let mut schemes: Vec<&str> = cors_schemes.iter().map(String::as_str).collect();
    schemes.extend(["data", "http", "https"]);
    schemes.sort_unstable();
    schemes.dedup();
    format!(
        "Cross origin requests are only supported for protocol schemes: {}.",
        schemes.join(", ")
    )
}

/// What is waiting for a host's decision.
pub(crate) enum Waiting {
    Request(RequestThen),
    Response(ResponseThen),
}

/// What happens when the host has decided about a request.
pub(crate) type RequestThen = Box<dyn FnOnce(Option<Decision>, &mut Context)>;
/// What happens when the host has decided about a response head.
pub(crate) type ResponseThen = Box<dyn FnOnce(Option<ResponseDecision>, &mut Context)>;

/// A realm's browser network: the hook, and the requests that wait on the host.
#[derive(Default)]
pub(crate) struct State {
    pub net: Option<Rc<dyn BrowserNet>>,
    /// The cookies the realm's requests carry.
    pub jar: Option<Arc<dyn CookieJar>>,
    /// The page whose script or document is calling `fetch` now ([`as_page`]).
    page: Option<PageClient>,
    /// The realm is a web page's: its `Request`s and `Response`s guard their headers
    /// ([`crate::Runtime::set_web_page`]).
    web_page: bool,
    /// The host's own request is being made ([`as_host_resource`]).
    host: Option<(ResourceType, RequestSource, bool)>,
    pub filter: Option<Arc<dyn RequestFilter>>,
    /// The HTTP credentials that worked for the realm's pages.
    pub auth: crate::network::fetch::auth::Cache,
    inbox: Option<Arc<Inbox>>,
    waiting: HashMap<u64, Waiting>,
    pub custom: HashMap<u64, custom::Custom>,
    /// What carries the realm's HTTP hops in place of its own sockets
    /// ([`crate::Runtime::set_transport`]).
    pub transport: Option<Arc<dyn Transport>>,
    /// The hops out on it, by the id they were sent with.
    pub flights: HashMap<u64, Flight>,
    /// Open or connecting host-proxied WebSockets (GC-rooted handles), keyed by transport id.
    #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
    pub websockets: HashMap<u64, (boa_engine::JsObject, Arc<dyn Transport>)>,
}

impl State {
    /// How many requests wait on the host.
    pub fn pending(&self) -> usize {
        #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
        let ws = self.websockets.len();
        #[cfg(not(all(feature = "websocket", not(target_arch = "wasm32"))))]
        let ws = 0;
        self.waiting.len() + self.custom.len() + self.flights.len() + ws
    }
}

/// The realm's mailbox, made the first time it is asked for.
pub(crate) fn inbox(cx: &Context) -> Arc<Inbox> {
    let shared = crate::shared(cx);
    let mut state = shared.browser.borrow_mut();
    let wake = &shared.wake;
    Arc::clone(state.inbox.get_or_insert_with(|| {
        Arc::new(Inbox {
            queue: Mutex::new(VecDeque::new()),
            wake: Arc::clone(wake),
        })
    }))
}

/// Runs `f`, in which the realm's `fetch` sends what it is asked for as a request of the web
/// page whose origin is `origin` (written, `null` for an opaque one), made by `what` (`fetch`,
/// `XMLHttpRequest`, `script`... as the console names it): the same-origin policy holds for it
/// (`docs/cors.md`). A host's DOM calls the page's `fetch` this way, and whatever stands in the
/// global's place (the host's own `fetch`) is still the one called.
pub fn as_page<R>(
    cx: &mut Context,
    origin: &str,
    what: &'static str,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let client = PageClient {
        origin: origin.to_owned(),
        what,
        preflight: false,
        referrer: None,
    };
    as_page_with(cx, client, f)
}

/// [`as_page`], for the page `client` says, with its flags.
pub fn as_page_with<R>(
    cx: &mut Context,
    client: PageClient,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let before = crate::shared(cx).browser.borrow_mut().page.replace(client);
    let result = f(cx);
    crate::shared(cx).browser.borrow_mut().page = before;
    result
}

/// Runs `f`, in which the realm's `fetch` makes the host's own request, a DOM's load: the
/// `Request` it makes keeps the headers the host set, those a page may not set included (a
/// media load's `Accept-Encoding: identity`), as the browser's own requests do in Chromium.
pub fn as_host<R>(cx: &mut Context, f: impl FnOnce(&mut Context) -> R) -> R {
    as_host_resource(cx, ResourceType::Xhr, f)
}

/// Like [`as_host`], retaining the DOM destination even without a network filter.
pub fn as_host_resource<R>(
    cx: &mut Context,
    kind: ResourceType,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    as_host_resource_from(cx, kind, RequestSource::default(), false, f)
}

/// 提供受宿主控制的请求来源。它不授予网页设置浏览器保留头的权限。
pub fn as_host_resource_from<R>(
    cx: &mut Context,
    kind: ResourceType,
    source: RequestSource,
    cors: bool,
    f: impl FnOnce(&mut Context) -> R,
) -> R {
    let before = crate::shared(cx)
        .browser
        .borrow_mut()
        .host
        .replace((kind, source, cors));
    let result = f(cx);
    crate::shared(cx).browser.borrow_mut().host = before;
    result
}

/// Whether a `Request` or `Response` made now guards its headers: in a web page's realm, when
/// the request is not the host's own.
pub(crate) fn guards_headers(cx: &Context) -> bool {
    let shared = crate::shared(cx);
    let state = shared.browser.borrow();
    state.web_page && state.host.is_none()
}

/// Whether the realm is a web page's ([`crate::Runtime::set_web_page`]): its `fetch` reads a
/// response as Chromium does (`http` parser's `insecureHTTPParser`).
pub(crate) fn web_page(cx: &Context) -> bool {
    crate::shared(cx).browser.borrow().web_page
}

/// Take the request context once. A nested fetch from an init getter cannot inherit MainFrame.
pub(crate) fn realm_fetch(cx: &Context) -> (InternalFetch, Option<HostOptions>) {
    let shared = crate::shared(cx);
    let mut state = shared.browser.borrow_mut();
    let (resource_type, initiator, host) = match state.host.take() {
        Some((kind, source, cors)) => (
            kind,
            source.origin,
            Some(HostOptions {
                user_activated: source.user_activated,
                cors,
                referrer: source.referrer,
            }),
        ),
        None => (ResourceType::Xhr, None, None),
    };
    let how = InternalFetch {
        net: state.net.clone(),
        resource_type,
        initiator,
        client: state.page.take(),
    };
    (how, host)
}

/// The realm's cookie jar.
pub(crate) fn cookie_jar(cx: &Context) -> Option<Arc<dyn CookieJar>> {
    crate::shared(cx).browser.borrow().jar.clone()
}

/// Bind the page once per top-level navigation. Workers keep their source page's scope.
pub fn filter_document(cx: &Context, url: &url::Url) {
    let shared = crate::shared(cx);
    let mut state = shared.browser.borrow_mut();
    if let Some(filter) = &state.filter {
        state.filter = Some(filter.for_document(url));
    }
}

pub(crate) fn filtered(cx: &Context, url: &url::Url, kind: ResourceType) -> bool {
    crate::shared(cx)
        .browser
        .borrow()
        .filter
        .as_ref()
        .is_some_and(|filter| filter.blocks(url, kind))
}

/// Whether anything waits on the host or has been said and not yet heard.
pub(crate) fn active(cx: &Context) -> bool {
    let shared = crate::shared(cx);
    let state = shared.browser.borrow();
    state.pending() > 0 || state.inbox.as_ref().is_some_and(|inbox| !inbox.is_empty())
}

/// The most things heard in one beat; the rest wait for the next, which is asked for.
const PER_BEAT: usize = 256;

/// Hears what hosts said since the last beat. Answers how many things it heard.
pub(crate) fn deliver(cx: &mut Context) -> usize {
    let Some(inbox) = crate::shared(cx).browser.borrow().inbox.clone() else {
        return 0;
    };
    let mut heard = 0;
    while heard < PER_BEAT {
        let Some((ticket, what)) = inbox.pop() else {
            return heard;
        };
        heard += 1;
        hear(ticket, what, cx);
    }
    if !inbox.is_empty() {
        crate::shared(cx).wake.wake();
    }
    heard
}

/// [`deliver`] for a nested beat ([`crate::Focus`]): only what is said of tickets after `mark`
/// is heard; the rest goes to `held`, in its order.
pub(crate) fn deliver_after(
    mark: u64,
    held: &mut VecDeque<(u64, Inbound)>,
    cx: &mut Context,
) -> usize {
    let Some(inbox) = crate::shared(cx).browser.borrow().inbox.clone() else {
        return 0;
    };
    let mut heard = 0;
    while heard < PER_BEAT {
        let Some((ticket, what)) = inbox.pop() else {
            break;
        };
        if ticket <= mark {
            held.push_back((ticket, what));
            continue;
        }
        heard += 1;
        hear(ticket, what, cx);
    }
    heard
}

/// Puts what a nested beat held back in front of the inbox, for the next ordinary beat.
pub(crate) fn put_back(held: VecDeque<(u64, Inbound)>, cx: &Context) {
    if held.is_empty() {
        return;
    }
    if let Some(inbox) = crate::shared(cx).browser.borrow().inbox.clone() {
        inbox.requeue(held);
    }
}

/// What a host said of `ticket`, to what waits for it; then the microtasks that queued.
fn hear(ticket: u64, what: Inbound, cx: &mut Context) {
    match what {
        Inbound::Request(decision) => {
            let waiting = crate::shared(cx)
                .browser
                .borrow_mut()
                .waiting
                .remove(&ticket);
            if let Some(Waiting::Request(then)) = waiting {
                then(decision, cx);
            }
        }
        Inbound::Response(decision) => {
            let waiting = crate::shared(cx)
                .browser
                .borrow_mut()
                .waiting
                .remove(&ticket);
            if let Some(Waiting::Response(then)) = waiting {
                then(decision, cx);
            }
        }
        Inbound::Ws(event) => {
            #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
            crate::network::websocket::heard_transport(ticket, event, cx);
            #[cfg(not(all(feature = "websocket", not(target_arch = "wasm32"))))]
            let _ = event;
        }
        reply => match flight::of(ticket, cx) {
            Some(flight) => flight.heard(reply, cx),
            None => custom::heard(ticket, reply, cx),
        },
    }
    // A job that fails reports itself; there is nothing for this beat to do about it.
    let _ = cx.run_jobs();
}

impl crate::Runtime {
    /// Install a local filter inherited by this page's workers. Defaults to no filter.
    pub fn set_request_filter(&mut self, filter: Option<Arc<dyn RequestFilter>>) {
        crate::shared(&self.context).browser.borrow_mut().filter = filter;
    }

    /// Puts the browser's network in the host's hands: from now on this realm's `fetch` asks
    /// `net` about each request, as the module documentation describes. `None` takes the hook
    /// away. Requests already under way finish as they began.
    pub fn set_browser_net(&mut self, net: Option<Rc<dyn BrowserNet>>) {
        crate::shared(&self.context).browser.borrow_mut().net = net;
    }

    /// Says whether this realm is a web page's. A page's `Request` drops the headers only the
    /// browser may set (`Cookie`, `Host`, `Origin`, `Sec-*`...) and its `Response` drops
    /// `Set-Cookie`, as the Fetch standard's guards have it; Node's realm, like undici, forbids
    /// nothing, and that is the default. The host's own requests ([`as_host`]) are not guarded.
    pub fn set_web_page(&mut self, on: bool) {
        crate::shared(&self.context).browser.borrow_mut().web_page = on;
    }

    /// Gives this realm's requests (and its workers') the cookies of `jar`, as [`CookieJar`]
    /// describes; `None` sends them without.
    pub fn set_cookie_jar(&mut self, jar: Option<Arc<dyn CookieJar>>) {
        crate::shared(&self.context).browser.borrow_mut().jar = jar;
    }
}

/// The header names lowercased, as `fetch` keeps them.
pub(crate) fn lowercase(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect()
}

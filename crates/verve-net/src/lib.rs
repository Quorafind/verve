//! `verve-net`: the network service of Verve's browser, one per process, on threads of its own.
//!
//! A page's realm keeps everything the Fetch standard puts above the network (CORS, cookies,
//! redirects, decoding) and hands the service the request it would have written to a socket. The
//! service decides how the bytes travel: one pool of connections per (scheme, host, port, route,
//! credentials), shared by every tab, frame and worker, with late binding (a request takes the
//! first connection of its pool that becomes free, never one opened for it), at most six
//! HTTP/1.1 connections per pool and 256 in all, TLS on one shared rustls configuration so
//! sessions resume, and `CONNECT` or absolute-form requests through an HTTP proxy. A server that
//! chooses `h2` in ALPN gets one HTTP/2 connection for the pool, each request on a stream of it.
//!
//! The API is the shape of the kernel's transport (`docs/http.md`, step 1): [`NetService::start`]
//! takes a [`Request`] and a [`Sink`] to answer through. The first 512 KB of a body reach the sink
//! unasked, as Chromium's network service fills a page's data pipe; the reader calls
//! [`NetService::pull`] for each chunk it wants after that, and [`NetService::cancel`] when it
//! gives up. Every call returns at once; the answer is spoken to the sink from a thread of the
//! service.

mod cache;
mod connect;
mod failure;
mod guarded;
mod http2;
mod pool;
mod request;
mod service;
mod stream;
mod tls;
mod upgrade;
mod wire;

pub use cache::CacheConfig;
pub use service::{NetConfig, NetService, Resolve};
pub use upgrade::{UpgradeRequest, UpgradeSink};

use url::Url;

/// A local scheduling hint for a batch awaiting a new HTTP/2 connection.
/// It does not affect headers, caching, connection keys or authorization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RequestClass {
    /// Navigation, application requests and other traffic that must not wait.
    #[default]
    Other,
    /// External styles, including an explicit style preload.
    Stylesheet,
    /// Scripts, images, fonts and media competing with styles during startup.
    Asset,
}

/// How a request reaches its origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    Direct,
    /// Through an HTTP proxy: a `CONNECT` tunnel for `https:`, the request in absolute form for
    /// `http:`. `authorization` is the whole `Proxy-Authorization` value (`Basic …`).
    Proxy {
        host: String,
        port: u16,
        authorization: Option<String>,
    },
}

/// The Fetch standard's cache modes, which the service's HTTP cache follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMode {
    #[default]
    Default,
    NoStore,
    Reload,
    NoCache,
    ForceCache,
    OnlyIfCached,
}

/// One hop of a page's request, as the realm would have written it to a socket.
pub struct Request {
    /// Names this request in [`NetService::pull`] and [`NetService::cancel`]; unique among the
    /// requests in flight.
    pub id: u64,
    pub method: String,
    /// `http:` or `https:`.
    pub url: Url,
    /// In order and spelled as they are to be sent. The service adds only `Host`, `Connection`,
    /// `Proxy-Authorization` through an `http:` proxy, and `Content-Length`, and only when the
    /// request has not got one of its own.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub route: Route,
    /// A web page's request: the response is read as browsers read it (bare LF line ends, a head
    /// the connection cuts short, a `Content-Length` given twice).
    pub lenient: bool,
    /// Whether the request carries credentials: the pool keeps the two apart, and so does the
    /// cache.
    pub credentials: bool,
    pub cache: CacheMode,
    /// The top-level site of the page that sent it (`https://example.com`): the cache keeps the
    /// responses of each site apart. Empty for one the embedder does not partition.
    pub partition: String,
}

/// Where a request's answer goes. Its calls come from a thread of the service, one after another:
/// `head` once, `chunk` for the first 512 KB and then for each pull answered, then `end` or
/// `fail`, the last call. A request
/// that is cancelled has its sink dropped, and no call starts once `cancel` has returned (one
/// that is running finishes).
pub trait Sink: Send {
    /// The final head of the response. Informational (1xx) heads are not passed on.
    fn head(&mut self, status: u16, reason: String, headers: Vec<(String, String)>);
    /// Up to 64 KB of the body: unasked within the first 512 KB, else for one pull.
    fn chunk(&mut self, bytes: Vec<u8>);
    /// The response is complete.
    fn end(self: Box<Self>);
    /// The request failed, before the head or in the body. `code` is the Node-style code
    /// (`ECONNREFUSED`, `ENOTFOUND`, `ECONNRESET`, `ETIMEDOUT`, a TLS one, `ERR_PROXY_TUNNEL`, or
    /// an `HPE_` parser code).
    fn fail(self: Box<Self>, code: &str, message: String);
}

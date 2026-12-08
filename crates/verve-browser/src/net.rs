//! The browser's network service: one [`NetService`] for the whole process, the transport of
//! every tab's realm, and so of its frames and its workers (`docs/http.md`, step 3). Connections
//! are shared by every tab and kept across navigations; a request takes the first connection of
//! its origin that comes free, and an origin has at most six.
//!
//! `VERVE_NET_SERVICE=0` leaves the tabs on their realm's own client, one pool per page, as
//! before the service: to tell a fault of the service from one of the page.

use std::sync::{Arc, OnceLock};

use verve::transport::{CacheMode, Transport, TransportReply, TransportRequest, TransportRoute};
use verve_net::{NetConfig, NetService, Request, Resolve, Route, Sink};

/// The process's transport, started on first use. `None` when it is turned off, or when its
/// threads could not start: the tabs then use their realm's own client.
pub fn transport() -> Option<Arc<dyn Transport>> {
    static SHARED: OnceLock<Option<Arc<dyn Transport>>> = OnceLock::new();
    SHARED.get_or_init(start).clone()
}

fn start() -> Option<Arc<dyn Transport>> {
    if std::env::var_os("VERVE_NET_SERVICE").is_some_and(|value| value == "0") {
        return None;
    }
    // A name the process pointed somewhere (`verve::map_host`, as `verve-wpt` maps its test
    // hosts) is reached there, as the realm's own client reaches it.
    let resolve: Resolve = Arc::new(verve::mapped_host);
    let config = NetConfig {
        resolve: Some(resolve),
        ..NetConfig::default()
    };
    match NetService::new(config) {
        Ok(service) => Some(Arc::new(Service(service))),
        Err(error) => {
            eprintln!(
                "verve-browser: the network service did not start ({error}); tabs open their own connections"
            );
            None
        }
    }
}

/// The service, as the realms see it.
struct Service(NetService);

impl Transport for Service {
    fn start(&self, request: TransportRequest, reply: TransportReply) {
        self.0.start(request_of(request), Box::new(Reply(reply)));
    }

    fn pull(&self, id: u64) {
        self.0.pull(id);
    }

    fn cancel(&self, id: u64) {
        self.0.cancel(id);
    }
}

/// What the service says of a request, told to the realm that sent it. The service drops a
/// cancelled request's sink without a word: the reply then tells the realm `ECONNRESET`, which
/// the realm, having forgotten the request, does not hear.
struct Reply(TransportReply);

impl Sink for Reply {
    fn head(&mut self, status: u16, reason: String, headers: Vec<(String, String)>) {
        self.0.head(status, reason, headers);
    }

    fn chunk(&mut self, bytes: Vec<u8>) {
        self.0.chunk(bytes);
    }

    fn end(self: Box<Self>) {
        self.0.end();
    }

    fn fail(self: Box<Self>, code: &str, message: String) {
        self.0.fail(code, message);
    }
}

fn request_of(request: TransportRequest) -> Request {
    let route = match request.route {
        TransportRoute::Direct => Route::Direct,
        TransportRoute::Proxy {
            host,
            port,
            authorization,
        } => Route::Proxy {
            host,
            port,
            authorization,
        },
    };
    Request {
        id: request.id,
        method: request.method,
        url: request.url,
        headers: request.headers,
        body: request.body,
        route,
        lenient: request.lenient,
        credentials: request.credentials,
        cache: cache_of(request.cache),
    }
}

fn cache_of(mode: CacheMode) -> verve_net::CacheMode {
    match mode {
        CacheMode::Default => verve_net::CacheMode::Default,
        CacheMode::NoStore => verve_net::CacheMode::NoStore,
        CacheMode::Reload => verve_net::CacheMode::Reload,
        CacheMode::NoCache => verve_net::CacheMode::NoCache,
        CacheMode::ForceCache => verve_net::CacheMode::ForceCache,
        CacheMode::OnlyIfCached => verve_net::CacheMode::OnlyIfCached,
    }
}

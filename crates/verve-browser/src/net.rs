//! The browser's network service: one [`NetService`] for the whole process, the transport of
//! every tab's realm, and so of its frames and its workers (`docs/http.md`, step 3). Connections
//! are shared by every tab and kept across navigations; a request takes the first connection of
//! its origin that comes free, and an origin has at most six.
//!
//! `VERVE_NET_SERVICE=0` leaves the tabs on their realm's own client, one pool per page, as
//! before the service: to tell a fault of the service from one of the page.
//!
//! The service's HTTP cache (step 5) keeps 8 MB in memory, each tab's responses under the site of
//! its top-level document. `VERVE_CACHE_DIR` names a folder for it to keep up to 512 MB on disk
//! too; the browser has no profile folder to put one in. `VERVE_HTTP_CACHE=0` turns it off.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use verve::origin::OriginValue;
use verve::transport::{CacheMode, Transport, TransportReply, TransportRequest, TransportRoute};
use verve_net::{CacheConfig, NetConfig, NetService, Request, Resolve, Route, Sink};

/// 浏览器纯内存 HTTP 缓存上限（8 MiB，单条上限同步收敛至 1 MiB），避免大体积 JS 包与媒体/大图
/// 在无磁盘缓存目录下长期钉死在常驻内存中。
/// In-memory HTTP cache budget shared across tabs in the browser process (4 MiB).
/// Large JS bundles are already persisted via the bytecode `code_cache`, so keeping the raw HTTP
/// memory cache compact avoids duplicating megabytes of script source text in RAM.
const BROWSER_MEMORY_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// The site of a tab's top-level document (`https://example.com`): its requests carry it, those of
/// its frames and workers too, and the cache keeps each site's responses apart, as Chromium's
/// does. The tab sets it as it navigates.
#[derive(Clone, Debug, Default)]
pub struct Partition(Arc<Mutex<String>>);

impl Partition {
    /// Takes the site of `url`, the document the tab loads; none for a URL without one.
    pub fn set(&self, url: &str) {
        let site = url::Url::parse(url)
            .ok()
            .and_then(|url| OriginValue::from_url(&url).site())
            .unwrap_or_default();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = site;
    }

    fn get(&self) -> String {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The transport of a tab, its frames and its workers: the process's service, started on first
/// use, with the tab's `partition`. `None` when the service is turned off, or when its threads
/// could not start: the tabs then use their realm's own client.
pub fn transport(partition: &Partition) -> Option<Arc<dyn Transport>> {
    static SHARED: OnceLock<Option<Arc<NetService>>> = OnceLock::new();
    let service = SHARED.get_or_init(start).clone()?;
    Some(Arc::new(Service {
        service,
        partition: partition.clone(),
    }))
}

fn start() -> Option<Arc<NetService>> {
    if std::env::var_os("VERVE_NET_SERVICE").is_some_and(|value| value == "0") {
        return None;
    }
    // A name the process pointed somewhere (`verve::map_host`, as `verve-wpt` maps its test
    // hosts) is reached there, as the realm's own client reaches it.
    let resolve: Resolve = Arc::new(verve::mapped_host);
    let off = std::env::var_os("VERVE_HTTP_CACHE").is_some_and(|value| value == "0");
    let defaults = CacheConfig::default();
    let cache = CacheConfig {
        memory: if off { 0 } else { BROWSER_MEMORY_CACHE_BYTES },
        folder: std::env::var_os("VERVE_CACHE_DIR").map(PathBuf::from),
        ..defaults
    };
    let config = NetConfig {
        resolve: Some(resolve),
        cache,
        ..NetConfig::default()
    };
    match NetService::new(config) {
        Ok(service) => Some(Arc::new(service)),
        Err(error) => {
            eprintln!(
                "verve-browser: the network service did not start ({error}); tabs open their own connections"
            );
            None
        }
    }
}

/// The service, as a tab's realms see it.
struct Service {
    service: Arc<NetService>,
    partition: Partition,
}

impl Transport for Service {
    fn start(&self, request: TransportRequest, reply: TransportReply) {
        let mut request = request_of(request);
        request.partition = self.partition.get();
        self.service.start(request, Box::new(Reply(reply)));
    }

    fn pull(&self, id: u64) {
        self.service.pull(id);
    }

    fn cancel(&self, id: u64) {
        self.service.cancel(id);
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
        partition: String::new(),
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

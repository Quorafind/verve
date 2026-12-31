//! The browser's network service: one shared service for the whole process, the transport of
//! every tab's realm, and so of its frames and its workers (`docs/http.md`, step 3). Connections
//! are shared by every tab and kept across navigations; a request takes the first connection of
//! its origin that comes free, and an origin has at most six.
//!
//! The service is compiled in with the `net-service` feature. Without it [`transport`] answers
//! `None`, the browser keeps [`Partition`] and its public API, and every tab uses its realm's own
//! client, one pool per page, as before the service. `VERVE_NET_SERVICE=0` selects the same
//! per-page client at runtime, to tell a fault of the service from one of the page.
//!
//! With the service, the HTTP cache partitions responses by profile and top-level site.
//! `VERVE_CACHE_DIR` overrides the platform's disk cache path and `VERVE_HTTP_CACHE=0` disables
//! caching.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use verve::origin::OriginValue;
use verve::transport::Transport;

#[cfg(feature = "net-service")]
use std::path::PathBuf;
#[cfg(feature = "net-service")]
use std::sync::OnceLock;
#[cfg(feature = "net-service")]
use verve::transport::{
    CacheMode, ConnectionHint, TransportReply, TransportRequest, TransportRoute,
};
#[cfg(feature = "net-service")]
use verve_net::{CacheConfig, NetConfig, NetService, Request, Resolve, Route, Sink};

#[cfg(feature = "shell")]
pub(crate) mod host;
#[cfg(all(feature = "renderer-process", feature = "net-service"))]
pub(crate) mod renderer;

/// 内部的本地请求编号由 1 递增。宿主代发的请求（渲染进程和下载）共用高端编号。
#[cfg(all(feature = "shell", feature = "net-service"))]
pub(crate) fn next_host_request() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(u64::MAX);
    NEXT.fetch_sub(1, Ordering::Relaxed)
}

/// 所有标签共用的按需上限。单条最多占八分之一，覆盖到 2 MiB 的样式表和模块，
/// 避免常用大文件在新标签里反复下载或读取磁盘。各 Profile 的缓存键仍独立。
#[cfg(feature = "net-service")]
const BROWSER_MEMORY_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// On-disk HTTP cache budget for static web assets (128 MiB total, <=2 MiB/entry).
#[cfg(feature = "net-service")]
const BROWSER_DISK_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// Profile 的登录态只保留到进程结束。缓存键也带上本次运行的标识，防止重启后串用旧响应。
#[derive(Clone, Debug)]
pub(crate) struct CacheProfile(Arc<str>);

impl Default for CacheProfile {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self(format!("{:x}-{time:x}-{serial:x}", std::process::id()).into())
    }
}

/// 仅在同一标签及其子帧、Worker 之间共享可变站点；Profile 的身份不随导航改变。
#[derive(Clone, Debug, Default)]
pub struct Partition {
    profile: CacheProfile,
    site: Arc<Mutex<String>>,
}

impl Partition {
    #[cfg(feature = "shell")]
    pub(crate) fn for_profile(profile: CacheProfile) -> Self {
        Self {
            profile,
            site: Arc::default(),
        }
    }

    /// Takes the site of `url`, the document the tab loads; none for a URL without one.
    pub fn set(&self, url: &str) {
        let site = url::Url::parse(url)
            .ok()
            .and_then(|url| OriginValue::from_url(&url).site())
            .unwrap_or_default();
        *self.site.lock().unwrap_or_else(PoisonError::into_inner) = site;
    }

    #[cfg_attr(not(feature = "net-service"), allow(dead_code))]
    fn get(&self) -> String {
        let site = self.site.lock().unwrap_or_else(PoisonError::into_inner);
        format!("{}:{site}", self.profile.0)
    }
}

/// The transport of a tab, its frames and its workers: the process's service, started on first
/// use, with the tab's `partition`. `None` when the `net-service` feature is off, when the service
/// is turned off at runtime, or when its threads could not start: the tabs then use their realm's
/// own client.
pub fn transport(partition: &Partition) -> Option<Arc<dyn Transport>> {
    #[cfg(feature = "net-service")]
    {
        let service = shared_service()?;
        Some(Arc::new(Service {
            service,
            partition: partition.clone(),
        }))
    }
    #[cfg(not(feature = "net-service"))]
    {
        let _ = partition;
        None
    }
}

/// Speculatively warms DNS + TCP + TLS/H2 for one URL (no-op for non-HTTP/HTTPS URLs).
pub fn preconnect_url(raw: &str) {
    #[cfg(feature = "net-service")]
    {
        let Ok(url) = url::Url::parse(raw) else {
            return;
        };
        if !matches!(url.scheme(), "http" | "https") {
            return;
        }
        let Some(service) = shared_service() else {
            return;
        };
        if let Some(route) =
            verve::transport::preconnect_route(&url, crate::proxy::detect().as_ref())
        {
            service.preconnect(&url, route_of(route), true);
        }
    }
    #[cfg(not(feature = "net-service"))]
    {
        let _ = raw;
    }
}

/// Starts the shared `NetService` (with background TLS root-certificate loading and disk HTTP
/// cache) immediately at browser startup and speculatively preconnects (DNS + TCP + TLS/H2) to
/// any initial HTTP/HTTPS URLs while GPUI and the JS realm initialize in parallel.
pub fn prewarm(initial_urls: &[String]) {
    #[cfg(feature = "net-service")]
    {
        let _ = shared_service();
        for raw in initial_urls.iter().take(2) {
            preconnect_url(raw);
        }
    }
    #[cfg(not(feature = "net-service"))]
    {
        let _ = initial_urls;
    }
}

#[cfg(feature = "net-service")]
fn shared_service() -> Option<Arc<NetService>> {
    static SHARED: OnceLock<Option<Arc<NetService>>> = OnceLock::new();
    SHARED.get_or_init(start).clone()
}

/// 删除所有 Profile 的网页缓存。会等待磁盘，不能在界面线程调用。
#[cfg(feature = "shell")]
pub(crate) fn clear_cache() -> std::io::Result<()> {
    #[cfg(feature = "net-service")]
    if let Some(service) = shared_service() {
        return service.clear_cache();
    }
    Ok(())
}

#[cfg(feature = "net-service")]
fn browser_http_cache_dir() -> Option<PathBuf> {
    browser_http_cache_dir_from(
        crate::locations::cache_override("VERVE_CACHE_DIR", "http_cache"),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        cfg!(windows),
        cfg!(test),
    )
}

#[cfg(feature = "net-service")]
fn browser_http_cache_dir_from(
    override_env: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    home: Option<PathBuf>,
    windows: bool,
    in_test: bool,
) -> Option<PathBuf> {
    if let Some(val) = override_env {
        let disabled = val.to_str().is_some_and(|s| {
            let t = s.trim();
            t.is_empty()
                || t.eq_ignore_ascii_case("0")
                || t.eq_ignore_ascii_case("off")
                || t.eq_ignore_ascii_case("false")
                || t.eq_ignore_ascii_case("no")
        });
        return (!disabled && val.is_absolute()).then_some(val);
    }
    if in_test {
        return None;
    }
    let abs = |p: Option<PathBuf>| p.filter(|path| path.is_absolute());
    let base = if windows {
        abs(local_app_data)?.join("Verve")
    } else {
        abs(xdg_cache_home)
            .map(|c| c.join("verve"))
            .or_else(|| abs(home).map(|h| h.join(".cache/verve")))?
    };
    Some(base.join("http_cache"))
}

#[cfg(feature = "net-service")]
fn start() -> Option<Arc<NetService>> {
    if std::env::var_os("VERVE_NET_SERVICE").is_some_and(|value| value == "0") {
        return None;
    }
    // A name the process pointed somewhere (`verve::map_host`, as `verve-wpt` maps its test
    // hosts) is reached there, as the realm's own client reaches it.
    let resolve: Resolve = Arc::new(verve::mapped_host);
    let off = std::env::var_os("VERVE_HTTP_CACHE").is_some_and(|value| value == "0");
    let cache = CacheConfig {
        memory: if off { 0 } else { BROWSER_MEMORY_CACHE_BYTES },
        folder: if off { None } else { browser_http_cache_dir() },
        disk: BROWSER_DISK_CACHE_BYTES,
    };
    let config = NetConfig {
        resolve: Some(resolve),
        cache,
        // 轻量版没有布局引擎，也就不需要它在内存紧张时回收缓存。
        #[cfg(feature = "layout")]
        purge: Some(Arc::new(verve_page::allocator::purge)),
        ..NetConfig::default()
    };
    match NetService::new_with_memory_only_vary(
        config,
        &["cookie", "authorization", "proxy-authorization"],
    ) {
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
#[cfg(feature = "net-service")]
struct Service {
    service: Arc<NetService>,
    partition: Partition,
}

/// 同一份资源在本地和独立文档中应有相同的连接调度顺序。
#[cfg(feature = "net-service")]
fn request_class(kind: verve::browser_net::ResourceType) -> verve_net::RequestClass {
    use verve::browser_net::ResourceType;
    use verve_net::RequestClass;
    match kind {
        ResourceType::Stylesheet => RequestClass::Stylesheet,
        ResourceType::Script | ResourceType::Image | ResourceType::Font | ResourceType::Media => {
            RequestClass::Asset
        }
        _ => RequestClass::Other,
    }
}

#[cfg(feature = "net-service")]
impl Transport for Service {
    fn start(&self, request: TransportRequest, reply: TransportReply) {
        let class = request_class(reply.resource_type());
        let mut request = request_of(request);
        request.partition = self.partition.get();
        self.service
            .start_with_class(request, Box::new(Reply(reply)), class);
    }

    fn pull(&self, id: u64) {
        self.service.pull(id);
    }

    fn cancel(&self, id: u64) {
        self.service.cancel(id);
    }

    fn preconnect(&self, url: &url::Url, with_tls: bool) {
        if with_tls
            && let Some(route) =
                verve::transport::preconnect_route(url, crate::proxy::detect().as_ref())
        {
            self.service.preconnect(url, route_of(route), true);
        }
    }

    fn connection_hint(&self, url: &url::Url, hint: ConnectionHint, route: TransportRoute) {
        // 连接池只支持完整建连，不为纯 DNS 提示启动额外解析任务。
        if let ConnectionHint::Connect { credentials } = hint {
            self.service.preconnect(url, route_of(route), credentials);
        }
    }
}

/// What the service says of a request, told to the realm that sent it. The service drops a
/// cancelled request's sink without a word: the reply then tells the realm `ECONNRESET`, which
/// the realm, having forgotten the request, does not hear.
#[cfg(feature = "net-service")]
struct Reply(TransportReply);

#[cfg(feature = "net-service")]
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

#[cfg(feature = "net-service")]
fn route_of(route: TransportRoute) -> Route {
    match route {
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
    }
}

#[cfg(feature = "net-service")]
fn request_of(request: TransportRequest) -> Request {
    let route = route_of(request.route);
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

#[cfg(feature = "net-service")]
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

#[cfg(test)]
mod tests {
    #[cfg(feature = "net-service")]
    use super::*;

    #[test]
    #[cfg(feature = "shell")]
    fn cache_partitions_follow_profile_and_independent_tab_navigation() {
        let work = crate::cookies::BrowserCookies::new();
        let a = work.partition();
        let b = work.clone().partition();
        let other = crate::cookies::BrowserCookies::new().partition();
        assert_ne!(a.get(), other.get());
        for part in [&a, &b, &other] {
            part.set("https://shop.example.net/account");
        }
        assert_eq!(a.get(), b.get());
        assert_ne!(a.get(), other.get());
        let worker = b.clone();
        b.set("https://elsewhere.test");
        assert_eq!(worker.get(), b.get());
        assert_ne!(a.get(), b.get());
    }

    #[test]
    #[cfg(feature = "net-service")]
    fn default_http_cache_dir_uses_platform_cache_and_respects_overrides() {
        let win = browser_http_cache_dir_from(
            None,
            Some(PathBuf::from(if cfg!(windows) {
                r"C:\Users\u\AppData\Local"
            } else {
                "/var/cache"
            })),
            None,
            None,
            true,
            false,
        );
        assert!(win.is_some_and(|p| p.ends_with("http_cache")));
        assert_eq!(
            browser_http_cache_dir_from(None, Some(PathBuf::from("/tmp")), None, None, false, true),
            None
        );
        assert_eq!(
            browser_http_cache_dir_from(
                Some(PathBuf::from("0")),
                Some(PathBuf::from("/tmp")),
                None,
                None,
                false,
                false,
            ),
            None
        );
    }
}

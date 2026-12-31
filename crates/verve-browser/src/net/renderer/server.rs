//! 每个文档持有自己的请求编号表。释放 Server 即撤销该文档全部未完成请求。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use url::Url;
use verve::browser_net::{CookieJar, ResourceType};
use verve::transport::preconnect_route;
use verve_net::{NetService, Sink};

use super::intercept::{
    RequestDecision, ResponseIntercept, intercept_request, intercept_response_head,
    try_serve_web_accessible_extension,
};
use super::security::{
    FrameSecurityContext, check_response_security, cross_origin_redirect_target,
    stamp_sec_fetch_headers,
};
use super::websocket::WsTable;
use super::{Headers, Hop, MAX_BODY, MAX_HEAD, MAX_REQUESTS, Request, Response};
use crate::cookies::BrowserCookies;
use crate::net::{Partition, cache_of, next_host_request, route_of, shared_service};

#[cfg(test)]
mod tests;

type SendResponse = Arc<dyn Fn(Response) + Send + Sync>;
type Jobs = Arc<Mutex<Pending>>;

const MAX_PENDING_BYTES: usize = 512 * 1024 * 1024;
const MAX_PULLS: u16 = 64;

struct Job {
    remote: u64,
    size: usize,
    pulls: u16,
}

#[derive(Default)]
struct Pending {
    jobs: HashMap<u64, Job>,
    bytes: usize,
}

impl Pending {
    fn register(&mut self, id: u64, size: usize) -> io::Result<Option<u64>> {
        if self.jobs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid renderer request id",
            ));
        }
        if self.jobs.len() >= MAX_REQUESTS || self.bytes + size > MAX_PENDING_BYTES {
            return Ok(None);
        }
        // 绝不直接使用子进程传来的编号。
        let remote = next_host_request();
        self.jobs.insert(
            id,
            Job {
                remote,
                size,
                pulls: 0,
            },
        );
        self.bytes += size;
        Ok(Some(remote))
    }

    fn remove(&mut self, id: u64) -> Option<u64> {
        let job = self.jobs.remove(&id)?;
        self.bytes -= job.size;
        Some(job.remote)
    }

    fn pull(&mut self, id: u64) -> Option<u64> {
        // 网络线程可能已送完响应，此时管道里仍有在途的 pull。对于主动推送
        // 的大量小块也只接受有限的预读额度，避免在 NetService 内堆积请求。
        let job = self.jobs.get_mut(&id)?;
        if job.pulls == MAX_PULLS {
            return None;
        }
        job.pulls += 1;
        Some(job.remote)
    }
}

/// 已送达、还没有对应 `Start` 的请求内容。
#[derive(Default)]
struct Uploads {
    bodies: HashMap<u64, Vec<u8>>,
    bytes: usize,
}

impl Uploads {
    /// 超出总量时只放弃这一个请求。留下空内容占位，它的 `Start` 会因此被拒绝。
    fn push(&mut self, id: u64, piece: &[u8]) -> io::Result<()> {
        if piece.is_empty() || !self.bodies.contains_key(&id) && self.bodies.len() >= MAX_REQUESTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid renderer request body",
            ));
        }
        let fits = self.bytes + piece.len() <= MAX_PENDING_BYTES;
        let started = self.bodies.contains_key(&id);
        let body = self.bodies.entry(id).or_default();
        if started && body.is_empty() {
            return Ok(());
        }
        if fits && body.len() + piece.len() <= MAX_BODY {
            body.extend_from_slice(piece);
            self.bytes += piece.len();
        } else {
            self.bytes -= std::mem::take(body).len();
        }
        Ok(())
    }

    fn take(&mut self, id: u64) -> Option<Vec<u8>> {
        let body = self.bodies.remove(&id)?;
        self.bytes -= body.len();
        Some(body)
    }
}

/// 保存宿主核对过的发起源和手势，不将正文或页面地址带入网关状态。
struct FormNavigation {
    origin: Option<Url>,
    target: url::Origin,
    activated: bool,
}

impl FormNavigation {
    fn stamp(&mut self, hop: &mut Hop, url: &Url) {
        let trustworthy = |url: &Url| match url.host() {
            _ if url.scheme() == "https" => true,
            Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        // 跨源重定向后即便返回原站也不再恢复发起源。POST 转 GET 后不能沿用 Origin。
        if url.origin() != self.target {
            self.origin = None;
        }
        hop.headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("origin"));
        if hop.method == "POST" {
            let origin = self
                .origin
                .as_ref()
                .filter(|from| !trustworthy(from) || trustworthy(url))
                .map_or_else(|| "null".into(), |from| from.origin().ascii_serialization());
            hop.headers.push(("Origin".into(), origin));
        }
        if self.activated && trustworthy(url) {
            hop.headers.push(("Sec-Fetch-User".into(), "?1".into()));
        }
    }
}

pub(crate) struct Server {
    tab_id: u64,
    committed_url: String,
    form: Option<FormNavigation>,
    security: FrameSecurityContext,
    on_cross_origin_redirect: Option<Arc<dyn Fn(Url) + Send + Sync>>,
    observed_navigations: Arc<Mutex<HashSet<String>>>,
    service: Option<Arc<NetService>>,
    proxy: Option<verve::ProxyEnv>,
    partition: Partition,
    cookies: BrowserCookies,
    send: SendResponse,
    pending: Jobs,
    uploads: Uploads,
    websockets: WsTable,
    hints: u8,
}

impl Server {
    #[cfg(test)]
    pub(crate) fn new(
        tab_id: u64,
        committed_url: String,
        partition: Partition,
        cookies: BrowserCookies,
        send: SendResponse,
    ) -> Self {
        let security = FrameSecurityContext::top_level(&committed_url);
        Self::new_with_security(
            tab_id,
            committed_url,
            security,
            None,
            partition,
            cookies,
            send,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_security(
        tab_id: u64,
        committed_url: String,
        security: FrameSecurityContext,
        on_cross_origin_redirect: Option<Arc<dyn Fn(Url) + Send + Sync>>,
        partition: Partition,
        cookies: BrowserCookies,
        send: SendResponse,
    ) -> Self {
        let mut observed = HashSet::new();
        if let Some(norm) = normalize_nav_url(&committed_url) {
            observed.insert(norm);
        }
        Self {
            tab_id,
            committed_url,
            form: None,
            security,
            on_cross_origin_redirect,
            observed_navigations: Arc::new(Mutex::new(observed)),
            service: shared_service(),
            proxy: crate::proxy::detect(),
            partition,
            cookies,
            send,
            pending: Jobs::default(),
            uploads: Uploads::default(),
            websockets: WsTable::default(),
            hints: 64,
        }
    }

    pub(crate) fn set_form_source(&mut self, source: &verve::browser_net::RequestSource) {
        let Ok(target) = Url::parse(&self.committed_url) else {
            return;
        };
        let origin = source
            .origin
            .as_deref()
            .and_then(|raw| Url::parse(raw).ok());
        self.form = Some(FormNavigation {
            origin,
            target: target.origin(),
            activated: source.user_activated,
        });
    }

    pub(crate) fn set_committed_url(&mut self, url: &str) {
        self.form = None;
        self.committed_url.clear();
        self.committed_url.push_str(url);
        self.security.update_top_level(url);
        if let Some(norm) = normalize_nav_url(url) {
            self.observed_navigations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(norm);
        }
    }

    /// Returns whether `raw_url` matches the initial load URL or a `MainFrame` navigation/redirect
    /// actually observed by this host network server (preventing a compromised renderer from
    /// fabricating arbitrary `Committed` origins).
    pub(crate) fn is_observed_navigation(&self, raw_url: &str) -> bool {
        if !self.available() {
            return true;
        }
        self.has_observed_navigation(raw_url)
    }

    fn has_observed_navigation(&self, raw_url: &str) -> bool {
        let Some(norm) = normalize_nav_url(raw_url) else {
            return false;
        };
        self.observed_navigations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&norm)
    }

    fn record_observed_navigation(&self, base: Option<&Url>, raw: &str) {
        let resolved = match base {
            Some(b) => b.join(raw).ok().map(|u| u.to_string()),
            None => Some(raw.to_owned()),
        };
        if let Some(url_str) = resolved
            && let Some(norm) = normalize_nav_url(&url_str)
        {
            self.observed_navigations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(norm);
        }
    }

    pub(crate) fn available(&self) -> bool {
        self.service.is_some()
    }

    pub(crate) fn has_proxy(&self) -> bool {
        self.proxy.is_some()
    }

    pub(crate) fn receive(&mut self, request: Request) -> io::Result<()> {
        let service = self.service.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "shared network service unavailable",
            )
        })?;
        // 不跨服务调用持锁。cancel 可能就地释放 Sink，再次访问 pending。
        match request {
            Request::Start(Hop { id: 0, .. })
            | Request::Body(0, _)
            | Request::Pull(0)
            | Request::Cancel(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "zero renderer request id",
                ));
            }
            Request::Body(id, piece) => self.uploads.push(id, &piece)?,
            Request::Start(mut hop) => {
                match self.uploads.take(hop.id) {
                    Some(body) if body.is_empty() => {
                        (self.send)(rejected(hop.id, "ENOBUFS"));
                        return Ok(());
                    }
                    Some(body) => hop.body = Some(body),
                    None => {}
                }
                let service = Arc::clone(service);
                self.start(&service, hop)?;
            }
            Request::Pull(id) => {
                let remote = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pull(id);
                if let Some(remote) = remote {
                    service.pull(remote);
                }
            }
            Request::Cancel(id) => {
                self.uploads.take(id);
                let remote = self
                    .pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(id);
                if let Some(remote) = remote {
                    service.cancel(remote);
                }
            }
            Request::Connect {
                origin,
                credentials,
            } => {
                if self.hints != 0
                    && let Some(url) = http_url(&origin)
                    && let Some(route) = preconnect_route(&url, self.proxy.as_ref())
                {
                    self.hints -= 1;
                    service.preconnect(&url, route_of(route), credentials);
                }
            }
            other => self.receive_ws(service, other)?,
        }
        Ok(())
    }

    fn receive_ws(&self, service: &Arc<NetService>, request: Request) -> io::Result<()> {
        match request {
            Request::WsOpen(hop) => self.websockets.open(
                service,
                self.tab_id,
                &self.committed_url,
                self.proxy.as_ref(),
                &self.cookies,
                &self.send,
                hop,
            ),
            Request::WsWrite(id, bytes) => self.websockets.write(service, &self.send, id, bytes),
            Request::WsClose(id) => self.websockets.close(service, id),
            Request::WsCancel(id) => self.websockets.cancel(service, id),
            _ => Ok(()),
        }
    }

    fn start(&mut self, service: &Arc<NetService>, mut hop: Hop) -> io::Result<()> {
        let id = hop.id;
        let reject = |server: &Self, code: &str| {
            (server.send)(rejected(id, code));
            Ok(())
        };
        // 1. 普通网页请求 `chrome-extension://` 资源时，在宿主侧按 `web_accessible_resources` 授权并直接返回只读字节。
        if let Some(decision) =
            try_serve_web_accessible_extension(&hop.url, &self.committed_url, &self.cookies)
        {
            return self.finish_intercept_decision(id, decision);
        }
        let Some(url) = http_url(&hop.url) else {
            return reject(self, "ERR_INVALID_URL");
        };
        // 绝不把不可信子进程自报的任意 `MainFrame` 地址写入 `observed_navigations`；
        // 仅当本跳 URL 本身已属于宿主授权的导航链（初始地址或服务端/拦截器重定向目标）时，
        // 其后续重定向目标才允许加入观测集合。
        let authorized_main_frame = hop.resource_type == ResourceType::MainFrame
            && self.has_observed_navigation(url.as_str());
        let Some(route) = preconnect_route(&url, self.proxy.as_ref()) else {
            return reject(self, "ERR_PROXY_INVALID_CONFIG");
        };
        let (fetch_mode, size) = match self.prepare_hop(&mut hop, &url, authorized_main_frame) {
            Ok(pair) => pair,
            Err(code) => return reject(self, code),
        };
        // 2. 宿主权威网络拦截：Protection + DNR (Block/Allow/Redirect/ModifyHeaders) + chrome.webRequest。
        let intercept = match intercept_request(
            self.tab_id,
            &self.committed_url,
            &url,
            &hop.method,
            hop.resource_type,
            &mut hop.headers,
            &self.cookies,
        ) {
            RequestDecision::Continue(resp_intercept) => resp_intercept,
            RequestDecision::Redirect(target) => {
                if authorized_main_frame {
                    self.record_observed_navigation(Some(&url), &target);
                }
                return self.finish_intercept_decision(id, RequestDecision::Redirect(target));
            }
            other => return self.finish_intercept_decision(id, other),
        };
        let remote = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .register(id, size)?;
        let Some(remote) = remote else {
            return reject(self, "ENOBUFS");
        };
        let sink = self.build_relay(
            id,
            remote,
            service,
            authorized_main_frame,
            hop.resource_type,
            fetch_mode,
            &url,
            hop.credentials,
            intercept,
        );
        let request = verve_net::Request {
            id: remote,
            method: hop.method,
            url,
            headers: hop.headers,
            body: hop.body,
            route: route_of(route),
            lenient: hop.lenient,
            credentials: hop.credentials,
            cache: cache_of(hop.cache),
            partition: self.partition.get(),
        };
        service.start_with_class(request, Box::new(sink), hop.class);
        Ok(())
    }

    fn prepare_hop(
        &mut self,
        hop: &mut Hop,
        url: &Url,
        authorized_main_frame: bool,
    ) -> Result<(&'static str, usize), &'static str> {
        // 请求里的 Cookie 与 Sec-Fetch-* 不可信：宿主按当前 Profile、SameSite 上下文与真实 Frame 层次权威签发。
        self.apply_host_cookies(hop, url);
        let fetch_mode = stamp_sec_fetch_headers(
            &mut hop.headers,
            &self.committed_url,
            url,
            hop.resource_type,
            &self.security,
        );
        if authorized_main_frame
            && !self.security.is_subframe
            && let Some(form) = &mut self.form
        {
            form.stamp(hop, url);
        }
        let size = hop.size().ok_or("ENOBUFS")?;
        if !valid_head(hop) {
            return Err("ERR_INVALID_HTTP_TOKEN");
        }
        Ok((fetch_mode, size))
    }

    fn apply_host_cookies(&self, hop: &mut Hop, url: &Url) {
        hop.headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
        });
        if hop.credentials {
            let ctx = self
                .security
                .same_site_context(url, &hop.method, hop.resource_type);
            let cookie = self.cookies.pairs_for_context(url, false, ctx);
            if !cookie.is_empty() {
                hop.headers.push(("Cookie".into(), cookie));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_relay(
        &self,
        id: u64,
        remote: u64,
        service: &Arc<NetService>,
        is_main_frame: bool,
        resource_type: ResourceType,
        fetch_mode: &'static str,
        url: &Url,
        credentials: bool,
        intercept: ResponseIntercept,
    ) -> Relay {
        Relay {
            id,
            remote,
            service: Arc::downgrade(service),
            is_main_frame,
            resource_type,
            fetch_mode,
            committed_url: self.committed_url.clone(),
            security: self.security.clone(),
            on_cross_origin_redirect: self.on_cross_origin_redirect.clone(),
            request_url: url.clone(),
            observed_navigations: Arc::clone(&self.observed_navigations),
            cookies: (credentials && self.security.sandbox.allows_same_origin())
                .then(|| (self.cookies.clone(), url.clone())),
            intercept: Some(intercept),
            pending: self.pending.clone(),
            send: self.send.clone(),
        }
    }

    fn finish_intercept_decision(&self, id: u64, decision: RequestDecision) -> io::Result<()> {
        match decision {
            RequestDecision::Block => (self.send)(rejected(id, "ERR_BLOCKED_BY_CLIENT")),
            RequestDecision::Redirect(target) => {
                (self.send)(Response::Head(
                    id,
                    307,
                    "Temporary Redirect".into(),
                    vec![("Location".into(), target)],
                ));
                (self.send)(Response::End(id));
            }
            RequestDecision::Synthetic { status, mime, body } => {
                (self.send)(Response::Head(
                    id,
                    status,
                    "OK".into(),
                    vec![
                        ("Content-Type".into(), mime.to_owned()),
                        ("Content-Length".into(), body.len().to_string()),
                    ],
                ));
                if !body.is_empty() {
                    (self.send)(Response::Chunk(id, body));
                }
                (self.send)(Response::End(id));
            }
            RequestDecision::Continue(_) => {}
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(service) = &self.service {
            let pending =
                std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
            for job in pending.jobs.into_values() {
                service.cancel(job.remote);
            }
            self.websockets.cancel_all(service);
        }
    }
}

fn rejected(id: u64, code: &str) -> Response {
    Response::Fail(id, code.into(), "renderer HTTP request rejected".into())
}

fn http_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_HEAD {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

// NetService 的 HTTP/1 编码器直接写入 method 和 headers。在 IPC 边界检查请求行、
// 字段值和消息长度，Host、逐跳连接头及代理认证只能由连接池添加。
fn valid_head(hop: &Hop) -> bool {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    if !token(&hop.method)
        || ["CONNECT", "TRACE", "TRACK"]
            .iter()
            .any(|name| hop.method.eq_ignore_ascii_case(name))
    {
        return false;
    }
    let mut framed = false;
    for (name, value) in &hop.headers {
        if !token(name) || value.bytes().any(|c| c < 32 && c != b'\t' || c == 127) {
            return false;
        }
        let name = name.to_ascii_lowercase();
        if name.starts_with("proxy-")
            || matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "transfer-encoding"
                    | "te"
                    | "trailer"
                    | "upgrade"
                    | "keep-alive"
                    | "expect"
            )
        {
            return false;
        }
        if name == "content-length" {
            if framed || value != &hop.body.as_ref().map_or(0, Vec::len).to_string() {
                return false;
            }
            framed = true;
        }
    }
    true
}

/// Normalizes a URL for navigation matching (strips `#fragment` while preserving scheme/host/path/query).
fn normalize_nav_url(raw: &str) -> Option<String> {
    if let Ok(mut parsed) = Url::parse(raw) {
        parsed.set_fragment(None);
        return Some(parsed.into());
    }
    (!raw.is_empty()).then(|| raw.split('#').next().unwrap_or(raw).to_owned())
}

/// 终态、取消与管道关闭在同一张表上竞争，只有先移除登记的一方可以完成这次请求。
struct Relay {
    id: u64,
    remote: u64,
    service: Weak<NetService>,
    is_main_frame: bool,
    resource_type: ResourceType,
    fetch_mode: &'static str,
    committed_url: String,
    security: FrameSecurityContext,
    on_cross_origin_redirect: Option<Arc<dyn Fn(Url) + Send + Sync>>,
    request_url: Url,
    observed_navigations: Arc<Mutex<HashSet<String>>>,
    cookies: Option<(BrowserCookies, Url)>,
    intercept: Option<ResponseIntercept>,
    pending: Jobs,
    send: SendResponse,
}

impl Relay {
    fn claim_and_cancel(&self) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let claimed = pending
            .jobs
            .get(&self.id)
            .is_some_and(|job| job.remote == self.remote);
        if claimed {
            pending.remove(self.id);
        }
        drop(pending);
        if claimed && let Some(service) = self.service.upgrade() {
            service.cancel(self.remote);
        }
        claimed
    }

    fn finish(&self, response: impl FnOnce() -> Response) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending
            .jobs
            .get(&self.id)
            .is_some_and(|job| job.remote == self.remote)
        {
            pending.remove(self.id);
            drop(pending);
            (self.send)(response());
        }
    }

    fn record_main_frame_redirect(&self, location: &str) {
        if !self.is_main_frame {
            return;
        }
        if let Ok(mut resolved) = self.request_url.join(location) {
            resolved.set_fragment(None);
            self.observed_navigations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(resolved.into());
        }
    }
}

impl Sink for Relay {
    fn head(&mut self, status: u16, reason: String, mut headers: Headers) {
        // cancel 可与已进入的回调交叉。释放后的文档不能写回网络 Cookie。
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending
            .jobs
            .get(&self.id)
            .is_none_or(|job| job.remote != self.remote)
        {
            return;
        }
        headers.retain(|(name, line)| {
            if name.eq_ignore_ascii_case("set-cookie") {
                if let Some((jar, url)) = &self.cookies {
                    jar.store(url, line.trim_matches([' ', '\t', '\r', '\n']));
                }
                return false;
            }
            !name.eq_ignore_ascii_case("set-cookie2")
        });
        drop(pending);
        if let Some(intercept) = &self.intercept {
            match intercept_response_head(intercept, status, &mut headers) {
                Ok(Some(redirect)) => {
                    self.record_main_frame_redirect(&redirect);
                    if self.claim_and_cancel() {
                        (self.send)(Response::Head(
                            self.id,
                            307,
                            "Temporary Redirect".into(),
                            vec![("Location".into(), redirect)],
                        ));
                        (self.send)(Response::End(self.id));
                    }
                    return;
                }
                Err(()) => {
                    if self.claim_and_cancel() {
                        (self.send)(rejected(self.id, "ERR_BLOCKED_BY_CLIENT"));
                    }
                    return;
                }
                Ok(None) => {}
            }
        }
        // 宿主侧权威响应安全检查（X-Frame-Options / CSP frame-ancestors / CORP）：
        // 拦截时立即终止上游流，绝不把被拒绝的响应体送入不可信渲染进程。
        if check_response_security(
            status,
            &headers,
            &self.request_url,
            &self.committed_url,
            self.resource_type,
            self.fetch_mode,
            &self.security,
        )
        .is_err()
        {
            if self.claim_and_cancel() {
                (self.send)(rejected(self.id, "ERR_BLOCKED_BY_RESPONSE"));
            }
            return;
        }
        // OOPIF 主帧发生跨源 3xx 重定向时通知宿主执行进程切换，避免旧源进程接收新源文档。
        if self.security.is_subframe
            && self.is_main_frame
            && let Some(on_swap) = &self.on_cross_origin_redirect
            && let Some(target) = cross_origin_redirect_target(status, &headers, &self.request_url)
        {
            if self.claim_and_cancel() {
                (self.send)(rejected(self.id, "ERR_ABORTED"));
            }
            on_swap(target);
            return;
        }
        if self.is_main_frame
            && matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some((_, loc)) = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        {
            self.record_main_frame_redirect(loc);
        }
        (self.send)(Response::Head(self.id, status, reason, headers));
    }

    fn chunk(&mut self, bytes: Vec<u8>) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(job) = pending.jobs.get_mut(&self.id)
            && job.remote == self.remote
        {
            job.pulls = job.pulls.saturating_sub(1);
            drop(pending);
            (self.send)(Response::Chunk(self.id, bytes));
        }
    }

    fn end(self: Box<Self>) {
        self.finish(|| Response::End(self.id));
    }

    fn fail(self: Box<Self>, code: &str, message: String) {
        self.finish(|| Response::Fail(self.id, code.into(), message));
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.finish(|| Response::Fail(self.id, "ECONNRESET".into(), "socket hang up".into()));
    }
}

//! 每个文档持有自己的请求编号表。释放 Server 即撤销该文档全部未完成请求。

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use url::Url;
use verve::browser_net::CookieJar;
use verve::transport::preconnect_route;
use verve_net::{NetService, Sink};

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

pub(crate) struct Server {
    service: Option<Arc<NetService>>,
    proxy: Option<verve::ProxyEnv>,
    partition: Partition,
    cookies: BrowserCookies,
    send: SendResponse,
    pending: Jobs,
    uploads: Uploads,
    hints: u8,
}

impl Server {
    pub(crate) fn new(partition: Partition, cookies: BrowserCookies, send: SendResponse) -> Self {
        Self {
            service: shared_service(),
            proxy: crate::proxy::detect(),
            partition,
            cookies,
            send,
            pending: Jobs::default(),
            uploads: Uploads::default(),
            hints: 64,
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
                self.start(service, hop)?;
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
        }
        Ok(())
    }

    fn start(&self, service: &NetService, mut hop: Hop) -> io::Result<()> {
        let id = hop.id;
        let reject = |code: &str| {
            (self.send)(rejected(id, code));
            Ok(())
        };
        let Some(url) = http_url(&hop.url) else {
            return reject("ERR_INVALID_URL");
        };
        let Some(route) = preconnect_route(&url, self.proxy.as_ref()) else {
            return reject("ERR_PROXY_INVALID_CONFIG");
        };
        // 请求里的 Cookie 不可信。只有宿主按当前 Profile 和本跳 URL 选择网络 Cookie。
        hop.headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("cookie") && !name.eq_ignore_ascii_case("cookie2")
        });
        if hop.credentials {
            let cookie = self.cookies.header(&url);
            if !cookie.is_empty() {
                hop.headers.push(("Cookie".into(), cookie));
            }
        }
        let Some(size) = hop.size() else {
            return reject("ENOBUFS");
        };
        if !valid_head(&hop) {
            return reject("ERR_INVALID_HTTP_TOKEN");
        }
        let remote = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .register(id, size)?;
        let Some(remote) = remote else {
            return reject("ENOBUFS");
        };
        let sink = Relay {
            id,
            remote,
            cookies: hop.credentials.then(|| (self.cookies.clone(), url.clone())),
            pending: self.pending.clone(),
            send: self.send.clone(),
        };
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
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(service) = &self.service {
            let pending =
                std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
            for job in pending.jobs.into_values() {
                service.cancel(job.remote);
            }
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

/// 终态、取消与管道关闭在同一张表上竞争，只有先移除登记的一方可以完成这次请求。
struct Relay {
    id: u64,
    remote: u64,
    cookies: Option<(BrowserCookies, Url)>,
    pending: Jobs,
    send: SendResponse,
}

impl Relay {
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

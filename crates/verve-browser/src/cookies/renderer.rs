//! Profile 由宿主持有，管道绑定本次导航所属的标签。网页只能使用脚本接口，
//! HTTP 的 Cookie/Set-Cookie 由宿主的网络服务处理，HttpOnly 值不进入此协议。

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::{RequestFilter, ResourceType};
use verve::origin::OriginValue;
use verve_dom::{CookieBackend, StorageBackend, StorageOperation, StorageReply, WebStorageArea};

use super::{BrowserCookies, DocumentStorage};
use crate::protection::{BlockedBy, PageSite, Protection, RuleListener, Rules};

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
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Response {
    Cookie(String),
    Storage(StorageReply),
    Rules(Rules),
    Done,
}

pub(crate) struct Server {
    cookies: BrowserCookies,
    storage: DocumentStorage,
    listener: Arc<RuleListener>,
}

impl Server {
    pub(crate) fn new(
        cookies: BrowserCookies,
        update: Arc<dyn Fn(Response) + Send + Sync>,
    ) -> Self {
        Self {
            storage: cookies.storage(),
            cookies,
            listener: Arc::new(move |rules| update(Response::Rules(rules))),
        }
    }

    pub(crate) fn subscribe(&mut self) -> Response {
        Response::Rules(self.cookies.protection().subscribe(&self.listener))
    }

    pub(crate) fn receive(&mut self, request: Request) -> io::Result<Response> {
        Ok(match request {
            Request::ReadCookie(raw) => {
                let url = web_url(&raw)?;
                Response::Cookie(self.cookies.pairs(&url, true))
            }
            Request::WriteCookie { url, line } => {
                self.cookies.take(&web_url(&url)?, &line, true);
                Response::Done
            }
            Request::Storage {
                origin,
                session,
                op,
            } => {
                let site = OriginValue::from_url(&web_url(&origin)?);
                if site.serialize() != origin {
                    return Err(invalid("non-canonical storage origin"));
                }
                let reply = self
                    .storage
                    .access(site, session, op)
                    .map_err(|_| invalid("missing profile storage"))?;
                Response::Storage(reply)
            }
            Request::Blocked(reason) => {
                self.cookies.protection().record(reason);
                Response::Done
            }
        })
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

#[derive(Clone)]
pub(crate) struct Client {
    call: Arc<dyn Fn(Request) -> Option<Response> + Send + Sync>,
    notify: Arc<dyn Fn(Request) + Send + Sync>,
    protection: Protection,
    site: PageSite,
    local: LocalAreas,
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
        })
    }

    pub(crate) fn receive(&self, update: Response) -> io::Result<()> {
        match update {
            Response::Rules(rules) => self.protection.install_renderer_rules(rules),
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
        if !matches!(&origin, OriginValue::Tuple { scheme, .. } if matches!(scheme.as_str(), "https" | "http"))
        {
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

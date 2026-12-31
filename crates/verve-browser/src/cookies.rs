//! The browser's cookies: one jar per profile, kept in memory by default. A script reaches it
//! through `document.cookie` ([`CookieBackend`]), a request through the runtime's `fetch`
//! ([`CookieJar`]), which attaches it only when the request includes credentials
//! (`docs/cookies.md`).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cookie::Cookie;
use url::Url;
use verve::browser_net::CookieJar;
use verve::origin::OriginValue;
use verve_dom::{CookieBackend, StorageBackend, StorageOperation, StorageReply, WebStorageArea};

use crate::net::{CacheProfile, Partition};

pub(crate) mod brokers;
mod persistence;
#[cfg(feature = "renderer-process")]
pub(crate) mod renderer;
pub(crate) mod windows;

/// The most bytes of a cookie's name and value together (RFC 6265bis 5.6).
const MAX_PAIR: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CookieSameSite {
    #[default]
    Unspecified,
    None,
    Lax,
    Strict,
}

/// Request/script cookie attachment context for RFC 6265bis `SameSite` enforcement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "renderer-process"), allow(dead_code))]
pub(crate) enum SameSiteContext {
    /// Same-site top-level navigation, same-site subresource, or same-site iframe chain.
    SameSite,
    /// Cross-site top-level safe navigation (e.g. clicking a link across sites) — allows `Lax`.
    TopLevelCrossSiteNavigation,
    /// Cross-site `<iframe>` (third-party context) or cross-site subresource — only `SameSite=None; Secure`.
    CrossSite,
}

impl CookieSameSite {
    fn allowed_in(self, ctx: SameSiteContext) -> bool {
        match self {
            Self::Strict => ctx == SameSiteContext::SameSite,
            Self::Lax | Self::Unspecified => matches!(
                ctx,
                SameSiteContext::SameSite | SameSiteContext::TopLevelCrossSiteNavigation
            ),
            Self::None => true,
        }
    }

    fn as_extension_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::None => "no_restriction",
            Self::Lax => "lax",
            Self::Strict => "strict",
        }
    }

    fn from_extension_str(s: Option<&str>) -> Self {
        match s.map(str::to_ascii_lowercase).as_deref() {
            Some("strict") => Self::Strict,
            Some("lax") => Self::Lax,
            Some("no_restriction" | "none") => Self::None,
            _ => Self::Unspecified,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    http_only: bool,
    #[serde(default)]
    same_site: CookieSameSite,
    expires: Option<SystemTime>,
    /// When it was first set, as a count: of two cookies with paths as long, the older goes
    /// first.
    created: u64,
}

#[derive(Default)]
struct Entries {
    cookies: Vec<StoredCookie>,
    next: u64,
}

impl Entries {
    /// 加入上次保存的 Cookie。同名的以当前值为准，恢复的排在前面。
    fn restore(&mut self, saved: Entries) {
        for cookie in &mut self.cookies {
            cookie.created += saved.next;
        }
        self.next += saved.next;
        let same = |a: &StoredCookie, b: &StoredCookie| {
            a.name == b.name && a.domain == b.domain && a.path == b.path
        };
        let older = saved.cookies.into_iter();
        let older: Vec<_> = older
            .filter(|old| !self.cookies.iter().any(|new| same(old, new)))
            .collect();
        self.cookies.splice(..0, older);
    }
}

type Area = Arc<Mutex<WebStorageArea>>;
type Areas = Arc<Mutex<HashMap<OriginValue, Area>>>;

/// 一个 Profile 一份 Cookie、localStorage、IndexedDB、跨进程广播与 HTTP 缓存分区。克隆共用登录态。
#[derive(Clone, Default)]
pub struct BrowserCookies {
    entries: Arc<Mutex<Entries>>,
    cache: CacheProfile,
    pub(crate) styles: verve_dom::css::LinkSheetCache,
    local: Areas,
    idb: brokers::IdbStore,
    storage_events: brokers::EventBroker<brokers::StorageNotice>,
    broadcasts: brokers::EventBroker<brokers::BroadcastNotice>,
    windows: windows::WindowBroker,
    saver: Arc<persistence::Saver>,
    session: Option<Areas>,
    pub(crate) protection: crate::protection::Protection,
    zooms: crate::zoom::Zooms,
    extensions: crate::extensions::BrowserExtensions,
}

/// 辨认两个句柄是否属于同一账号，不延长账号数据的生命周期。
pub(crate) struct ProfileKey(std::sync::Weak<Mutex<Entries>>);

impl ProfileKey {
    pub(crate) fn matches(&self, cookies: &BrowserCookies) -> bool {
        std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&cookies.entries))
    }
}

struct DocumentStorage {
    local: Areas,
    session: Areas,
    saver: Arc<persistence::Saver>,
    events: brokers::EventBroker<brokers::StorageNotice>,
    sender_id: u64,
    /// 沙箱、data: 等不透明源的状态随文档释放，不能落入共享的 "null" 分区。
    opaque: Mutex<HashMap<(u64, bool), Area>>,
}

fn persistable_origin(origin: &OriginValue) -> bool {
    matches!(origin, OriginValue::Tuple { scheme, .. } if matches!(scheme.as_str(), "http" | "https"))
}

impl StorageBackend for DocumentStorage {
    // 实时读取当前源的区域，不从 about:blank 的初始状态复制整张表。
    fn load(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn save(&self, _: &BTreeMap<String, String>) {}

    fn shared_area(&self, origin: OriginValue, session: bool) -> Option<Area> {
        if let OriginValue::Opaque(id) = origin {
            let mut areas = self.opaque.lock().unwrap_or_else(|e| e.into_inner());
            return Some(areas.entry((id, session)).or_default().clone());
        }
        let storage = if session { &self.session } else { &self.local };
        let mut areas = storage.lock().unwrap_or_else(|e| e.into_inner());
        if session {
            return Some(areas.entry(origin).or_default().clone());
        }
        Some(match areas.entry(origin) {
            Entry::Occupied(area) => area.get().clone(),
            Entry::Vacant(slot) => {
                let area = self.saver.area(slot.key());
                slot.insert(area).clone()
            }
        })
    }

    fn access_with_url(
        &self,
        origin: OriginValue,
        session: bool,
        url: &str,
        op: StorageOperation,
    ) -> Result<StorageReply, StorageOperation> {
        let notify_origin = (!session && !origin.is_opaque()).then(|| origin.clone());
        let Some(area) = self.shared_area(origin, session) else {
            return Err(op);
        };
        let (reply, delta) = area
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .access_with_delta(op);
        if let (Some(origin), Some(delta)) = (notify_origin, delta) {
            self.events.publish(
                self.sender_id,
                brokers::StorageNotice {
                    origin,
                    delta,
                    url: url.to_owned(),
                },
            );
        }
        Ok(reply)
    }
}

struct LocalBroadcastRelay {
    sender_id: u64,
    broker: brokers::EventBroker<brokers::BroadcastNotice>,
}

impl verve::BroadcastRelay for LocalBroadcastRelay {
    fn post(&self, origin: &OriginValue, name: &str, payload: Vec<u8>) {
        if origin.is_opaque() {
            return;
        }
        self.broker.publish(
            self.sender_id,
            brokers::BroadcastNotice {
                origin: origin.clone(),
                name: name.to_owned(),
                payload,
            },
        );
    }
}

/// Whether `host` is this machine, which Chromium treats as secure.
fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether a `Secure` cookie may travel with `url`, or be set from it.
fn secure_transport(url: &Url, host: &str) -> bool {
    matches!(url.scheme(), "https" | "wss") || is_loopback(host)
}

/// RFC 6265 5.1.3: `host` is `domain` or a name under it (never, for an address).
fn domain_match(host: &str, domain: &str) -> bool {
    host.eq_ignore_ascii_case(domain)
        || (host.trim_matches(['[', ']']).parse::<IpAddr>().is_err()
            && host.len() > domain.len()
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
            && host[host.len() - domain.len()..].eq_ignore_ascii_case(domain))
}

/// RFC 6265 5.1.4.
fn path_match(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie)
            && (cookie.ends_with('/') || request.as_bytes().get(cookie.len()) == Some(&b'/')))
}

/// RFC 6265 5.1.4: the directory of the address's path.
fn default_path(url: &Url) -> String {
    match url.path().rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(at) => url.path()[..at].to_owned(),
    }
}

/// Max-Age 优先于 Expires，已过期的时间由写入逻辑处理为删除。
fn cookie_expiry(parsed: &Cookie<'_>, line: &str, now: SystemTime) -> Option<SystemTime> {
    match parsed.max_age() {
        Some(age) => Some(match u64::try_from(age.whole_seconds()) {
            Ok(secs) if secs > 0 => now
                .checked_add(Duration::from_secs(secs))
                .unwrap_or_else(|| now + Duration::from_secs(400 * 86400)),
            _ => SystemTime::UNIX_EPOCH,
        }),
        None => verve_dom::cookie_expires(line).map(|at| {
            u64::try_from(at).map_or(SystemTime::UNIX_EPOCH, |secs| {
                SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
            })
        }),
    }
}

impl BrowserCookies {
    /// 此 Profile 的标签、页面与 Worker 共享规则快照和统计。
    pub fn protection(&self) -> &crate::protection::Protection {
        &self.protection
    }

    /// 此 Profile 各网站的缩放比例。
    pub fn zooms(&self) -> &crate::zoom::Zooms {
        &self.zooms
    }

    /// 此 Profile 的 Chrome 兼容扩展管理器与沙箱。
    pub fn extensions(&self) -> &crate::extensions::BrowserExtensions {
        &self.extensions
    }

    pub(crate) fn query_extension_cookies(
        &self,
        filter: &verve_extensions::CookieFilter,
    ) -> Vec<verve_extensions::CookieRecord> {
        let now = SystemTime::now();
        let filter_url = filter.url.as_deref().and_then(|u| Url::parse(u).ok());
        let Ok(mut entries) = self.entries.lock() else {
            return Vec::new();
        };
        entries
            .cookies
            .retain(|c| c.expires.is_none_or(|at| at > now));
        entries
            .cookies
            .iter()
            .filter(|c| {
                if let Some(ref name) = filter.name
                    && c.name != *name
                {
                    return false;
                }
                if let Some(ref dom) = filter.domain
                    && !c.domain.eq_ignore_ascii_case(dom.trim_start_matches('.'))
                {
                    return false;
                }
                if let Some(ref path) = filter.path
                    && c.path != *path
                {
                    return false;
                }
                if let Some(sec) = filter.secure
                    && c.secure != sec
                {
                    return false;
                }
                if let Some(ref u) = filter_url {
                    let host = u.host_str().unwrap_or("");
                    let ok = if c.host_only {
                        host.eq_ignore_ascii_case(&c.domain)
                    } else {
                        domain_match(host, &c.domain)
                    };
                    if !ok || !path_match(u.path(), &c.path) {
                        return false;
                    }
                    if c.secure && !secure_transport(u, host) {
                        return false;
                    }
                }
                true
            })
            .map(stored_to_record)
            .collect()
    }

    pub(crate) fn set_extension_cookie(
        &self,
        details: verve_extensions::CookieSetDetails,
    ) -> Result<verve_extensions::CookieRecord, String> {
        let parsed = Url::parse(&details.url).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or("Cookie URL must include a host.")?
            .to_ascii_lowercase();
        let (domain, host_only) = match details.domain {
            Some(raw) if !raw.trim_start_matches('.').is_empty() => {
                let d = raw.trim_start_matches('.').to_ascii_lowercase();
                if !domain_match(&host, &d) {
                    return Err(format!("Cookie domain '{d}' does not match host '{host}'."));
                }
                let is_host_only = d == host;
                (d, is_host_only)
            }
            _ => (host, true),
        };
        let path = details.path.unwrap_or_else(|| default_path(&parsed));
        let secure = details.secure.unwrap_or(parsed.scheme() == "https");
        let http_only = details.http_only.unwrap_or(false);
        let name = details.name.unwrap_or_default();
        let value = details.value.unwrap_or_default();
        let expires = details.expiration_date.map(|secs| {
            if secs <= 0.0 {
                SystemTime::UNIX_EPOCH
            } else {
                SystemTime::UNIX_EPOCH + Duration::from_secs_f64(secs)
            }
        });
        let now = SystemTime::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let old = entries
            .cookies
            .iter()
            .position(|c| c.name == name && c.domain == domain && c.path == path);
        let created = match old {
            Some(at) => entries.cookies.remove(at).created,
            None => {
                entries.next += 1;
                entries.next
            }
        };
        let same_site = CookieSameSite::from_extension_str(details.same_site.as_deref());
        let stored = StoredCookie {
            name,
            value,
            domain,
            host_only,
            path,
            secure,
            http_only,
            same_site,
            expires,
            created,
        };
        let record = stored_to_record(&stored);
        if expires.is_none_or(|at| at > now) {
            entries.cookies.push(stored);
        }
        self.saver.changed();
        Ok(record)
    }

    pub(crate) fn remove_extension_cookie(
        &self,
        url: &str,
        name: &str,
    ) -> Result<Option<(String, String)>, String> {
        let parsed = Url::parse(url).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        let host = parsed.host_str().unwrap_or("");
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = entries.cookies.len();
        entries.cookies.retain(|c| {
            let domain_ok = if c.host_only {
                host.eq_ignore_ascii_case(&c.domain)
            } else {
                domain_match(host, &c.domain)
            };
            !(c.name == name && domain_ok && path_match(parsed.path(), &c.path))
        });
        if entries.cookies.len() != before {
            self.saver.changed();
            Ok(Some((url.to_owned(), name.to_owned())))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn key(&self) -> ProfileKey {
        ProfileKey(Arc::downgrade(&self.entries))
    }

    /// Starts an isolated profile. Clone it for tabs that should share sign-in state.
    pub fn new() -> Self {
        Self::default()
    }

    /// 只在新标签创建时分配 sessionStorage，重载和丢弃后恢复均沿用本标签的区域。
    pub(crate) fn for_tab(mut self) -> Self {
        self.session = Some(Areas::default());
        self
    }

    pub(crate) fn partition(&self) -> Partition {
        Partition::for_profile(self.cache.clone())
    }

    #[cfg(test)]
    pub(crate) fn document_storage(&self) -> Box<dyn StorageBackend> {
        Box::new(self.storage(0))
    }

    pub(crate) fn document_storage_for(&self, sender_id: u64) -> Box<dyn StorageBackend> {
        Box::new(self.storage(sender_id))
    }

    fn storage(&self, sender_id: u64) -> DocumentStorage {
        DocumentStorage {
            local: Arc::clone(&self.local),
            session: self.session.clone().unwrap_or_default(),
            saver: Arc::clone(&self.saver),
            events: self.storage_events.clone(),
            sender_id,
            opaque: Mutex::default(),
        }
    }

    pub(crate) fn subscribe_storage(
        &self,
        listener: Arc<dyn Fn(brokers::StorageNotice) + Send + Sync>,
    ) -> brokers::Subscription<brokers::StorageNotice> {
        self.storage_events.subscribe(listener)
    }

    pub(crate) fn subscribe_broadcast(
        &self,
        listener: Arc<dyn Fn(brokers::BroadcastNotice) + Send + Sync>,
    ) -> brokers::Subscription<brokers::BroadcastNotice> {
        self.broadcasts.subscribe(listener)
    }

    #[cfg(feature = "renderer-process")]
    pub(crate) fn publish_broadcast(&self, sender_id: u64, notice: brokers::BroadcastNotice) {
        self.broadcasts.publish(sender_id, notice);
    }

    pub(crate) fn local_broadcast_relay(&self, sender_id: u64) -> Arc<dyn verve::BroadcastRelay> {
        Arc::new(LocalBroadcastRelay {
            sender_id,
            broker: self.broadcasts.clone(),
        })
    }

    pub(crate) fn idb_backend(&self) -> Arc<dyn verve::IdbBackend> {
        Arc::new(brokers::ProfileIdbBackend::new(
            self.idb.clone(),
            Arc::clone(&self.saver),
        ))
    }

    pub(crate) fn windows(&self) -> &windows::WindowBroker {
        &self.windows
    }

    /// The `name=value` pairs of the cookies that go with `url`, longest path first, then
    /// oldest; a script does not see the `HttpOnly` ones.
    fn pairs(&self, url: &Url, script: bool) -> String {
        self.pairs_for_context(url, script, SameSiteContext::SameSite)
    }

    /// Context-aware variant enforcing RFC 6265bis `SameSite` rules for cross-site iframes and
    /// subresources.
    pub(crate) fn pairs_for_context(
        &self,
        url: &Url,
        script: bool,
        ctx: SameSiteContext,
    ) -> String {
        let Some(host) = url.host_str() else {
            return String::new();
        };
        let secure = secure_transport(url, host);
        let now = SystemTime::now();
        let Ok(mut entries) = self.entries.lock() else {
            return String::new();
        };
        entries
            .cookies
            .retain(|c| c.expires.is_none_or(|at| at > now));
        let mut found: Vec<&StoredCookie> = entries
            .cookies
            .iter()
            .filter(|c| !(script && c.http_only) && (secure || !c.secure))
            .filter(|c| c.same_site.allowed_in(ctx))
            .filter(|c| {
                let domain = if c.host_only {
                    host.eq_ignore_ascii_case(&c.domain)
                } else {
                    domain_match(host, &c.domain)
                };
                domain && path_match(url.path(), &c.path)
            })
            .collect();
        found.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then(a.created.cmp(&b.created))
        });
        found
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Stores the cookie `line` sets at `url`, from a script or a response, if it may.
    fn take(&self, url: &Url, line: &str, script: bool) {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return;
        };
        let Ok(parsed) = Cookie::parse(line.trim()) else {
            return;
        };
        let http_only = parsed.http_only() == Some(true);
        let secure = parsed.secure() == Some(true);
        let Some(same_site) = parse_same_site_attr(parsed.same_site(), secure) else {
            return;
        };
        if parsed.name().len() + parsed.value().len() > MAX_PAIR
            || (script && http_only)
            || (secure && !secure_transport(url, &host))
        {
            return;
        }
        let (domain, host_only) = match parsed.domain() {
            Some(raw) if !raw.trim_start_matches('.').is_empty() => {
                let domain = raw.trim_start_matches('.').to_ascii_lowercase();
                if !domain_match(&host, &domain) {
                    return;
                }
                // An address takes a cookie only for itself.
                let host_only = domain == host;
                (domain, host_only)
            }
            _ => (host.clone(), true),
        };
        let path = parsed
            .path()
            .filter(|path| path.starts_with('/'))
            .map_or_else(|| default_path(url), ToOwned::to_owned);
        // The prefixes promise where the cookie came from (RFC 6265bis 4.1.3).
        let name = parsed.name();
        if (name.starts_with("__Secure-") && !secure)
            || (name.starts_with("__Host-") && !(secure && host_only && path == "/"))
        {
            return;
        }
        let now = SystemTime::now();
        let expires = cookie_expiry(&parsed, line, now);
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        let same = |c: &StoredCookie| c.name == name && c.domain == domain && c.path == path;
        let old = entries.cookies.iter().position(same);
        // A script may not replace an `HttpOnly` cookie.
        if script && old.is_some_and(|at| entries.cookies[at].http_only) {
            return;
        }
        let persist =
            expires.is_some() || old.is_some_and(|at| entries.cookies[at].expires.is_some());
        let created = match old {
            Some(at) => entries.cookies.remove(at).created,
            None => {
                entries.next += 1;
                entries.next
            }
        };
        if expires.is_none_or(|at| at > now) {
            entries.cookies.push(StoredCookie {
                name: name.to_owned(),
                value: parsed.value().to_owned(),
                domain,
                host_only,
                path,
                secure,
                http_only,
                same_site,
                expires,
                created,
            });
        }
        if persist {
            self.saver.changed();
        }
    }
}

fn parse_same_site_attr(raw: Option<cookie::SameSite>, secure: bool) -> Option<CookieSameSite> {
    match raw {
        Some(cookie::SameSite::Strict) => Some(CookieSameSite::Strict),
        Some(cookie::SameSite::Lax) => Some(CookieSameSite::Lax),
        // RFC 6265bis: `SameSite=None` MUST carry `Secure`, otherwise reject.
        Some(cookie::SameSite::None) => secure.then_some(CookieSameSite::None),
        None => Some(CookieSameSite::Unspecified),
    }
}

fn stored_to_record(c: &StoredCookie) -> verve_extensions::CookieRecord {
    verve_extensions::CookieRecord {
        name: c.name.clone(),
        value: c.value.clone(),
        domain: c.domain.clone(),
        host_only: c.host_only,
        path: c.path.clone(),
        secure: c.secure,
        http_only: c.http_only,
        same_site: c.same_site.as_extension_str().to_owned(),
        session: c.expires.is_none(),
        expiration_date: c.expires.and_then(|t| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs_f64())
        }),
        store_id: "0".to_owned(),
    }
}

impl CookieBackend for BrowserCookies {
    fn get(&self, url: &str) -> String {
        Url::parse(url).map_or_else(|_| String::new(), |url| self.pairs(&url, true))
    }

    fn set(&self, url: &str, line: &str) {
        if let Ok(url) = Url::parse(url) {
            self.take(&url, line, true);
        }
    }
}

impl CookieJar for BrowserCookies {
    fn header(&self, url: &Url) -> String {
        self.pairs(url, false)
    }

    fn store(&self, url: &Url, line: &str) {
        self.take(url, line, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(url: &str) -> Url {
        Url::parse(url).unwrap()
    }

    #[test]
    fn profile_cookie_requests_share_only_their_own_jar() {
        let work = BrowserCookies::new();
        let personal = BrowserCookies::new();
        let url = at("https://mail.example.test/inbox");
        work.store(&url, "account=work; HttpOnly; Secure");
        personal.store(&url, "account=personal; HttpOnly; Secure");
        assert_eq!(work.clone().for_tab().header(&url), "account=work");
        assert_eq!(personal.clone().for_tab().header(&url), "account=personal");
        assert_eq!(work.get(url.as_str()), "");
        personal.store(&url, "account=; Max-Age=0");
        assert_eq!(personal.header(&url), "");
        assert_eq!(work.header(&url), "account=work");
    }

    #[test]
    fn storage_uses_tuple_origins_and_keeps_opaque_state_in_one_document() {
        let tab = BrowserCookies::new().for_tab();
        let a = tab.document_storage();
        let b = tab.document_storage();
        let area = |doc: &dyn StorageBackend, url: &str| {
            doc.shared_area(OriginValue::from_url(&at(url)), false)
                .expect("browser area")
        };
        let mail = area(&*a, "https://mail.example.test/inbox");
        assert!(Arc::ptr_eq(
            &mail,
            &area(&*b, "https://mail.example.test:443/drafts")
        ));
        for other in [
            "http://mail.example.test",
            "https://mail.example.test:444",
            "https://chat.example.test",
        ] {
            assert!(!Arc::ptr_eq(&mail, &area(&*a, other)));
        }
        let opaque = |doc: &dyn StorageBackend, id| {
            doc.shared_area(OriginValue::Opaque(id), false)
                .expect("opaque area")
        };
        assert!(Arc::ptr_eq(&opaque(&*a, 1), &opaque(&*a, 1)));
        assert!(!Arc::ptr_eq(&opaque(&*a, 1), &opaque(&*a, 2)));
        assert!(!Arc::ptr_eq(&opaque(&*a, 1), &opaque(&*b, 1)));
    }

    #[test]
    fn cookies_roundtrip_and_respect_domain_and_path() {
        let jar = BrowserCookies::new();
        jar.set("https://example.com/app/home", "sid=abc123; Path=/app");
        assert_eq!(jar.get("https://example.com/app/settings"), "sid=abc123");
        assert_eq!(jar.get("https://example.com/other"), "");
        assert_eq!(jar.get("https://other.com/app/home"), "");
        jar.set(
            "https://example.com/app/home",
            "sid=expired; Path=/app; Max-Age=0",
        );
        assert_eq!(jar.get("https://example.com/app/settings"), "");
    }

    #[test]
    fn a_request_carries_what_a_script_may_not_see_or_set() {
        let jar = BrowserCookies::new();
        jar.store(&at("http://a.test/"), "s=1; HttpOnly");
        jar.set("http://a.test/", "t=2");
        assert_eq!(jar.get("http://a.test/x"), "t=2");
        assert_eq!(jar.header(&at("http://a.test/x")), "s=1; t=2");
        // A script neither sets an `HttpOnly` cookie nor replaces one.
        jar.set("http://a.test/", "u=3; HttpOnly");
        jar.set("http://a.test/", "s=4");
        assert_eq!(jar.header(&at("http://a.test/x")), "s=1; t=2");
    }

    #[test]
    fn longer_paths_go_first_and_secure_ones_only_where_secure() {
        let jar = BrowserCookies::new();
        jar.store(&at("https://a.test/"), "a=1; Path=/");
        jar.store(&at("https://a.test/"), "b=2; Path=/deep; Secure");
        jar.store(&at("http://a.test/"), "c=3; Secure");
        assert_eq!(jar.header(&at("https://a.test/deep/x")), "b=2; a=1");
        assert_eq!(jar.header(&at("http://a.test/deep/x")), "a=1");
        jar.store(&at("http://127.0.0.1/"), "d=4; Secure");
        assert_eq!(jar.header(&at("http://127.0.0.1/")), "d=4");
    }

    #[test]
    fn expires_is_read_and_a_domain_reaches_the_names_under_it() {
        let jar = BrowserCookies::new();
        jar.store(&at("http://www.a.test/"), "e=1; Domain=a.test");
        jar.store(&at("http://www.a.test/"), "f=2; Domain=other.test");
        jar.store(
            &at("http://www.a.test/"),
            "g=3; Expires=Wed, 21 Oct 2015 07:28:00 GMT",
        );
        // As wptserve writes it: no week day.
        jar.store(
            &at("http://www.a.test/"),
            "h=4; Expires=01 Jan 2099 00:00:00 GMT",
        );
        jar.store(
            &at("http://www.a.test/"),
            "h=5; Expires=01 Jan 2000 00:00:00 GMT",
        );
        assert_eq!(jar.header(&at("http://b.a.test/")), "e=1");
        assert_eq!(jar.header(&at("http://www.a.test/")), "e=1");
        jar.store(
            &at("http://www.a.test/"),
            "i=6; Expires=01 Jan 2099 00:00:00 GMT",
        );
        assert_eq!(jar.header(&at("http://www.a.test/")), "e=1; i=6");
    }

    #[test]
    fn same_site_enforces_strict_lax_and_none_secure_across_iframe_contexts() {
        let jar = BrowserCookies::new();
        let target = at("https://bank.test/account");
        jar.store(&target, "strict=1; Secure; SameSite=Strict");
        jar.store(&target, "lax=2; Secure; SameSite=Lax");
        jar.store(&target, "default=3; Secure");
        jar.store(&target, "none_ok=4; Secure; SameSite=None");
        // SameSite=None without Secure MUST be rejected.
        jar.store(&target, "none_bad=5; SameSite=None");

        let same = jar.pairs_for_context(&target, false, SameSiteContext::SameSite);
        assert!(same.contains("strict=1"));
        assert!(same.contains("lax=2"));
        assert!(same.contains("default=3"));
        assert!(same.contains("none_ok=4"));
        assert!(!same.contains("none_bad=5"));

        let top_nav =
            jar.pairs_for_context(&target, false, SameSiteContext::TopLevelCrossSiteNavigation);
        assert!(!top_nav.contains("strict=1"));
        assert!(top_nav.contains("lax=2"));
        assert!(top_nav.contains("default=3"));
        assert!(top_nav.contains("none_ok=4"));

        // Cross-site iframe only receives SameSite=None; Secure cookies (Lax-by-default blocked).
        let cross = jar.pairs_for_context(&target, false, SameSiteContext::CrossSite);
        assert_eq!(cross, "none_ok=4");
        assert_eq!(
            jar.pairs_for_context(&target, true, SameSiteContext::CrossSite),
            "none_ok=4"
        );
    }
}

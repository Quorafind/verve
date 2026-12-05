//! The browser's cookies: one jar for every tab of a run, kept in memory. A script reaches it
//! through `document.cookie` ([`CookieBackend`]), a request through the runtime's `fetch`
//! ([`CookieJar`]), which attaches it only when the request includes credentials
//! (`docs/cookies.md`).

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cookie::Cookie;
use url::Url;
use verve::browser_net::CookieJar;
use verve_dom::CookieBackend;

/// The most bytes of a cookie's name and value together (RFC 6265bis 5.6).
const MAX_PAIR: usize = 4096;

#[derive(Clone, Debug)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    http_only: bool,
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

/// Process-shared in-memory cookie store: [`CookieBackend`] for scripts, [`CookieJar`] for
/// requests.
#[derive(Clone, Default)]
pub struct BrowserCookies {
    entries: Arc<Mutex<Entries>>,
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

impl BrowserCookies {
    pub fn new() -> Self {
        Self::default()
    }

    /// The `name=value` pairs of the cookies that go with `url`, longest path first, then
    /// oldest; a script does not see the `HttpOnly` ones.
    fn pairs(&self, url: &Url, script: bool) -> String {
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
        // `Max-Age` wins over `Expires`; a time already past removes the cookie.
        let expires = match parsed.max_age() {
            Some(age) => Some(match u64::try_from(age.whole_seconds()) {
                Ok(secs) if secs > 0 => now + Duration::from_secs(secs),
                _ => SystemTime::UNIX_EPOCH,
            }),
            None => verve_dom::cookie_expires(line).map(|at| {
                u64::try_from(at).map_or(SystemTime::UNIX_EPOCH, |secs| {
                    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
                })
            }),
        };
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        let same = |c: &StoredCookie| c.name == name && c.domain == domain && c.path == path;
        let old = entries.cookies.iter().position(same);
        // A script may not replace an `HttpOnly` cookie.
        if script && old.is_some_and(|at| entries.cookies[at].http_only) {
            return;
        }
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
                expires,
                created,
            });
        }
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
}

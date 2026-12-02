//! Lightweight in-memory cookie jar shared across tabs in a single browser session.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cookie::Cookie;
use url::Url;
use verve_dom::CookieBackend;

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
}

/// Process-shared in-memory cookie store implementing [`CookieBackend`].
#[derive(Clone, Default)]
pub struct BrowserCookies {
    entries: Arc<Mutex<Vec<StoredCookie>>>,
}

impl BrowserCookies {
    pub fn new() -> Self {
        Self::default()
    }

    fn matches_domain(cookie: &StoredCookie, host: &str) -> bool {
        if cookie.host_only {
            host.eq_ignore_ascii_case(&cookie.domain)
        } else {
            host.eq_ignore_ascii_case(&cookie.domain)
                || (host.len() > cookie.domain.len()
                    && host
                        .as_bytes()
                        .get(host.len() - cookie.domain.len() - 1)
                        .is_some_and(|b| *b == b'.')
                    && host[host.len() - cookie.domain.len()..]
                        .eq_ignore_ascii_case(&cookie.domain))
        }
    }

    fn matches_path(cookie_path: &str, req_path: &str) -> bool {
        if req_path == cookie_path {
            return true;
        }
        if !req_path.starts_with(cookie_path) {
            return false;
        }
        cookie_path.ends_with('/')
            || req_path
                .as_bytes()
                .get(cookie_path.len())
                .is_some_and(|b| *b == b'/')
    }

    fn default_path(url: &Url) -> String {
        let path = url.path();
        if !path.starts_with('/') || path == "/" {
            return "/".to_owned();
        }
        match path.rfind('/') {
            Some(0) | None => "/".to_owned(),
            Some(pos) => path[..pos].to_owned(),
        }
    }
}

impl CookieBackend for BrowserCookies {
    fn get(&self, url: &str) -> String {
        let Ok(parsed) = Url::parse(url) else {
            return String::new();
        };
        let Some(host) = parsed.host_str() else {
            return String::new();
        };
        let is_secure = parsed.scheme().eq_ignore_ascii_case("https");
        let path = parsed.path();
        let now = SystemTime::now();
        let Ok(mut entries) = self.entries.lock() else {
            return String::new();
        };
        entries.retain(|c| c.expires.is_none_or(|exp| exp > now));
        let mut pairs = Vec::new();
        for c in entries.iter() {
            if c.http_only || (c.secure && !is_secure) {
                continue;
            }
            if Self::matches_domain(c, host) && Self::matches_path(&c.path, path) {
                pairs.push(format!("{}={}", c.name, c.value));
            }
        }
        pairs.join("; ")
    }

    fn set(&self, url: &str, line: &str) {
        let Ok(parsed) = Url::parse(url) else {
            return;
        };
        let Some(host) = parsed.host_str() else {
            return;
        };
        let Ok(parsed_cookie) = Cookie::parse(line) else {
            return;
        };
        if parsed_cookie.http_only() == Some(true) {
            // Scripts setting `document.cookie` cannot overwrite or create HttpOnly entries.
            return;
        }
        let (domain, host_only) = match parsed_cookie.domain() {
            Some(raw) => {
                let d = raw.trim_start_matches('.').to_ascii_lowercase();
                let candidate = StoredCookie {
                    name: String::new(),
                    value: String::new(),
                    domain: d.clone(),
                    host_only: false,
                    path: "/".into(),
                    secure: false,
                    http_only: false,
                    expires: None,
                };
                if !Self::matches_domain(&candidate, host) {
                    return;
                }
                (d, false)
            }
            None => (host.to_ascii_lowercase(), true),
        };
        let path = parsed_cookie
            .path()
            .filter(|p| p.starts_with('/'))
            .map_or_else(|| Self::default_path(&parsed), ToOwned::to_owned);
        let now = SystemTime::now();
        let expires = parsed_cookie.max_age().map(|age| {
            let secs = age.whole_seconds();
            if secs <= 0 {
                SystemTime::UNIX_EPOCH
            } else {
                now + Duration::from_secs(secs as u64)
            }
        });
        let entry = StoredCookie {
            name: parsed_cookie.name().to_owned(),
            value: parsed_cookie.value().to_owned(),
            domain,
            host_only,
            path,
            secure: parsed_cookie.secure() == Some(true),
            http_only: false,
            expires,
        };
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        entries.retain(|existing| {
            !(existing.name == entry.name
                && existing.domain == entry.domain
                && existing.path == entry.path)
        });
        if entry.expires.is_none_or(|exp| exp > now) {
            entries.push(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

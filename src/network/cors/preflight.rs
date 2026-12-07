//! The CORS preflight: a `cors` request that is not simple (a method other than `GET`, `HEAD`
//! and `POST`, or a header that is not safelisted) is first asked about with `OPTIONS`, and goes
//! only if the answer allows its method and its headers. What an answer allows is kept for its
//! `Access-Control-Max-Age` ([`PreflightCache`]), so the next such request goes at once.
//!
//! The preflight is the network's own: the host's `webRequest` does not see it, as Chromium's
//! does not, and it is neither redirected nor shown to the page.

use web_time::{Duration, Instant};

use super::{Cors, Tainting, safelisted_request_header, values};

/// How long an answer is kept when it says nothing: the standard's five seconds.
const DEFAULT_MAX_AGE: u64 = 5;
/// The longest an answer is kept, whatever it says: Chromium's two hours.
const MAX_AGE_CAP: u64 = 7200;

/// What preflights allowed, per request origin, URL and credentials, until each runs out.
#[derive(Default)]
pub(crate) struct PreflightCache {
    entries: Vec<Allowed>,
}

/// One method or header name an answer allowed.
struct Allowed {
    key: Key,
    what: Allowance,
    until: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    origin: String,
    url: String,
    include: bool,
}

#[derive(PartialEq, Eq)]
enum Allowance {
    Method(String),
    /// Lower case.
    Header(String),
}

impl PreflightCache {
    /// Whether an answer still kept allows `method` (the standard's method cache entry match).
    fn method(&self, key: &Key, method: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.key == *key
                && matches!(&entry.what, Allowance::Method(m)
                    if m == method || (m == "*" && !key.include))
        })
    }

    /// Whether an answer still kept allows header `name` (a header-name cache entry match).
    fn header(&self, key: &Key, name: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.key == *key
                && matches!(&entry.what, Allowance::Header(h)
                    if h.eq_ignore_ascii_case(name)
                        || (h == "*" && !key.include && !name.eq_ignore_ascii_case("authorization")))
        })
    }

    /// Keeps `what` for `key` until `until`, in place of what was kept for it.
    fn allow(&mut self, key: &Key, what: Allowance, until: Instant) {
        match self
            .entries
            .iter_mut()
            .find(|entry| entry.key == *key && entry.what == what)
        {
            Some(entry) => entry.until = until,
            None => self.entries.push(Allowed {
                key: key.clone(),
                what,
                until,
            }),
        }
    }

    /// Forgets the answers that ran out.
    fn prune(&mut self) {
        let now = Instant::now();
        self.entries.retain(|entry| entry.until > now);
    }
}

impl Cors {
    fn key(&self, url: &url::Url) -> Key {
        Key {
            origin: self.request_origin().to_owned(),
            url: url.to_string(),
            include: self.include,
        }
    }

    /// The headers of the preflight the request to `url` needs first, if it needs one: a `cors`
    /// request whose method is not simple, or that has a header that is not safelisted, unless
    /// a kept answer already allows them.
    pub fn preflight(
        &self,
        url: &url::Url,
        method: &str,
        headers: &[(String, String)],
        cache: &mut PreflightCache,
    ) -> Option<Vec<(String, String)>> {
        if self.tainting != Tainting::Cors {
            return None;
        }
        let simple = is_simple_method(method) && !self.forced;
        let names = unsafe_header_names(headers);
        if simple && names.is_empty() {
            return None;
        }
        cache.prune();
        let key = self.key(url);
        if (simple || cache.method(&key, method)) && names.iter().all(|n| cache.header(&key, n)) {
            return None;
        }
        let mut asked = vec![
            ("accept".to_owned(), "*/*".to_owned()),
            (
                "access-control-request-method".to_owned(),
                method.to_owned(),
            ),
        ];
        if !names.is_empty() {
            asked.push(("access-control-request-headers".to_owned(), names.join(",")));
        }
        asked.push(("origin".to_owned(), self.request_origin().to_owned()));
        Some(asked)
    }

    /// The preflight's answer, `status` and `answer` its head, for the request to `url` with
    /// `method` and `headers`: whether the request may go (the error is the console's message),
    /// and what the answer allows kept for its max age.
    pub fn preflighted(
        &self,
        url: &url::Url,
        (method, headers): (&str, &[(String, String)]),
        (status, answer): (u16, &[(String, String)]),
        cache: &mut PreflightCache,
    ) -> Result<(), String> {
        let refused = |reason: &str| {
            let reason = format!(
                "Response to preflight request doesn't pass access control check: {reason}"
            );
            self.blocked(url, &reason)
        };
        self.allows(answer).map_err(|reason| refused(&reason))?;
        if (300..400).contains(&status) {
            return Err(refused("Redirect is not allowed for a preflight request."));
        }
        if !(200..300).contains(&status) {
            return Err(refused("It does not have HTTP ok status."));
        }
        let unparsable = |name: &str| {
            self.blocked(
                url,
                &format!("Cannot parse {name} response header field in preflight response."),
            )
        };
        let methods = token_list(answer, "access-control-allow-methods")
            .ok_or_else(|| unparsable("Access-Control-Allow-Methods"))?;
        let names = token_list(answer, "access-control-allow-headers")
            .ok_or_else(|| unparsable("Access-Control-Allow-Headers"))?;
        let star = |list: &[String]| !self.include && list.iter().any(|item| item == "*");
        if !is_simple_method(method) && !methods.iter().any(|m| m == method) && !star(&methods) {
            let reason = format!(
                "Method {method} is not allowed by Access-Control-Allow-Methods in preflight \
                 response."
            );
            return Err(self.blocked(url, &reason));
        }
        for name in unsafe_header_names(headers) {
            let listed = names.iter().any(|n| n.eq_ignore_ascii_case(&name));
            // `*` never stands for `Authorization`: the standard's non-wildcard header name.
            if !listed && (name == "authorization" || !star(&names)) {
                let reason = format!(
                    "Request header field {name} is not allowed by Access-Control-Allow-Headers \
                     in preflight response."
                );
                return Err(self.blocked(url, &reason));
            }
        }
        let max_age = values(answer, "access-control-max-age")
            .first()
            .and_then(|age| age.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_AGE)
            .min(MAX_AGE_CAP);
        if max_age > 0 {
            let key = self.key(url);
            let until = Instant::now() + Duration::from_secs(max_age);
            for method in methods {
                cache.allow(&key, Allowance::Method(method), until);
            }
            for name in names {
                cache.allow(&key, Allowance::Header(name.to_ascii_lowercase()), until);
            }
        }
        Ok(())
    }
}

/// `GET`, `HEAD` or `POST`, the methods a page sends anywhere without asking first.
fn is_simple_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "POST")
}

/// The standard's CORS-unsafe request-header names of `headers`: those that are not
/// safelisted, and the safelisted ones too once their values pass 1024 bytes together; lower
/// case, sorted, each once.
pub(crate) fn unsafe_header_names(headers: &[(String, String)]) -> Vec<String> {
    let mut names = Vec::new();
    let mut safe = Vec::new();
    let mut size = 0;
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        if safelisted_request_header(&name, value) {
            size += value.len();
            safe.push(name);
        } else {
            names.push(name);
        }
    }
    if size > 1024 {
        names.extend(safe);
    }
    names.sort();
    names.dedup();
    names
}

/// The comma-separated tokens of every `name` header, `None` when one is not a token (as
/// `Bad value` is not).
fn token_list(headers: &[(String, String)], name: &str) -> Option<Vec<String>> {
    let mut items = Vec::new();
    for (_, value) in headers.iter().filter(|(n, _)| n == name) {
        for item in value.split(',') {
            let item = item.trim_matches([' ', '\t']);
            if item.is_empty() {
                continue;
            }
            if !item.bytes().all(is_token_byte) {
                return None;
            }
            items.push(item.to_owned());
        }
    }
    Some(items)
}

/// A byte of an HTTP token (`tchar`).
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> url::Url {
        url::Url::parse(text).unwrap()
    }

    fn head(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn cors_to(target: &url::Url, credentials: &str) -> Cors {
        let mut cors = Cors::new("https://a.test", "cors", credentials, true);
        cors.enter(target).unwrap();
        cors
    }

    #[test]
    fn a_simple_request_goes_without_asking() {
        let target = url("https://b.test/x");
        let cors = cors_to(&target, "same-origin");
        let mut cache = PreflightCache::default();
        let plain = head(&[("content-type", "text/plain"), ("accept", "*/*")]);
        assert!(
            cors.preflight(&target, "POST", &plain, &mut cache)
                .is_none()
        );
        let asked = cors.preflight(
            &target,
            "PUT",
            &head(&[("X-B", "1"), ("x-a", "2")]),
            &mut cache,
        );
        assert_eq!(
            asked.unwrap(),
            head(&[
                ("accept", "*/*"),
                ("access-control-request-method", "PUT"),
                ("access-control-request-headers", "x-a,x-b"),
                ("origin", "https://a.test"),
            ])
        );
    }

    #[test]
    fn an_answer_allows_what_it_lists_and_is_kept_for_its_max_age() {
        let target = url("https://b.test/x");
        let cors = cors_to(&target, "same-origin");
        let mut cache = PreflightCache::default();
        let sent = head(&[("x-a", "1")]);
        let answer = head(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "PUT, DELETE"),
            ("access-control-allow-headers", "X-A"),
            ("access-control-max-age", "60"),
        ]);
        cors.preflighted(&target, ("PUT", &sent), (200, &answer), &mut cache)
            .unwrap();
        assert!(cors.preflight(&target, "PUT", &sent, &mut cache).is_none());
        assert!(
            cors.preflight(&target, "PATCH", &sent, &mut cache)
                .is_some()
        );
        let refused = cors
            .preflighted(&target, ("PATCH", &sent), (200, &answer), &mut cache)
            .unwrap_err();
        assert!(refused.contains("Method PATCH is not allowed"), "{refused}");
        let other = head(&[("x-b", "1")]);
        let refused = cors
            .preflighted(&target, ("PUT", &other), (200, &answer), &mut cache)
            .unwrap_err();
        assert!(refused.contains("Request header field x-b"), "{refused}");
    }

    #[test]
    fn a_failed_answer_says_why() {
        let target = url("https://b.test/x");
        let cors = cors_to(&target, "same-origin");
        let mut cache = PreflightCache::default();
        let sent = head(&[("x-a", "1")]);
        let open = ("access-control-allow-origin", "*");
        let status = cors
            .preflighted(&target, ("PUT", &sent), (500, &head(&[open])), &mut cache)
            .unwrap_err();
        assert!(status.contains("HTTP ok status"), "{status}");
        let bad = head(&[open, ("access-control-allow-methods", "Bad value")]);
        assert!(
            cors.preflighted(&target, ("PUT", &sent), (200, &bad), &mut cache)
                .is_err()
        );
        let missing = cors
            .preflighted(&target, ("PUT", &sent), (200, &[]), &mut cache)
            .unwrap_err();
        assert!(
            missing.contains("Response to preflight request"),
            "{missing}"
        );
    }

    #[test]
    fn a_wildcard_allows_all_but_authorization_and_only_without_credentials() {
        let target = url("https://b.test/x");
        let star = head(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "*"),
            ("access-control-allow-headers", "*"),
        ]);
        let mut cache = PreflightCache::default();
        let cors = cors_to(&target, "same-origin");
        let custom = head(&[("x-a", "1")]);
        assert!(
            cors.preflighted(&target, ("SUPER", &custom), (200, &star), &mut cache)
                .is_ok()
        );
        let auth = head(&[("authorization", "x")]);
        assert!(
            cors.preflighted(&target, ("PUT", &auth), (200, &star), &mut cache)
                .is_err()
        );
        let credentialed = cors_to(&target, "include");
        let exact = head(&[
            ("access-control-allow-origin", "https://a.test"),
            ("access-control-allow-credentials", "true"),
            ("access-control-allow-methods", "*"),
        ]);
        assert!(
            credentialed
                .preflighted(&target, ("PUT", &[]), (200, &exact), &mut cache)
                .is_err()
        );
    }

    #[test]
    fn safelisted_values_past_1024_bytes_need_asking() {
        let long = "a".repeat(100);
        let mut headers = head(&[("accept", &long)]);
        assert!(unsafe_header_names(&headers).is_empty());
        for _ in 0..10 {
            headers.push(("accept-language".to_owned(), long.clone()));
        }
        assert_eq!(unsafe_header_names(&headers), ["accept", "accept-language"]);
    }
}

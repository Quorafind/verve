//! The rules of HTTP caching (RFC 9111) as the cache of a browser follows them, as functions of the
//! heads: what may be stored, how long a stored response stays fresh, how old it is, what a
//! request's own `Cache-Control` asks, and how a `304` freshens what is stored.

use std::time::{Duration, SystemTime};

/// The statuses whose responses may be given a heuristic freshness (RFC 9110 §15.1).
const HEURISTIC: [u16; 12] = [200, 203, 204, 206, 300, 301, 308, 404, 405, 410, 414, 501];

/// The headers a stored response does not keep: those of one connection, and the cookies, which
/// the realm sets from the response it reads off the network and must not set again from a
/// stored copy.
const NOT_STORED: [&str; 11] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "set-cookie",
    "set-cookie2",
];

/// The headers of a `304` that do not replace the stored ones: they describe the stored content
/// itself, which the `304` does not carry.
const NOT_FRESHENED: [&str; 4] = [
    "content-length",
    "content-encoding",
    "content-type",
    "content-range",
];

/// The value of the first header named `name`.
pub(crate) fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(spelled, _)| spelled.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Every value of the headers named `name`, joined as one list.
fn joined(headers: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(spelled, _)| spelled.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// An HTTP date: `None` when it cannot be read.
fn date(value: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(value.trim()).ok()
}

/// The directives of a head's `Cache-Control` fields, lower-cased, each with its value if it has
/// one.
#[derive(Debug, Default)]
pub(crate) struct Directives(Vec<(String, Option<String>)>);

impl Directives {
    pub(crate) fn of(headers: &[(String, String)]) -> Self {
        let mut directives = Vec::new();
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("cache-control") {
                continue;
            }
            for part in split_list(value) {
                let (key, value) = match part.split_once('=') {
                    Some((key, value)) => (key, Some(value.trim().trim_matches('"').to_owned())),
                    None => (part, None),
                };
                let key = key.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    directives.push((key, value));
                }
            }
        }
        Self(directives)
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(key, _)| key == name)
    }

    /// The seconds of a directive like `max-age`. One whose value is not a number counts as `0`,
    /// as RFC 9111 §1.2.2 asks of a cache that reads a bad delta: the stored response is stale.
    pub(crate) fn seconds(&self, name: &str) -> Option<Duration> {
        let (_, value) = self.0.iter().find(|(key, _)| key == name)?;
        let seconds = value
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        Some(Duration::from_secs(seconds))
    }

    /// The value of `max-stale`: any staleness when it has none.
    fn max_stale(&self) -> Option<Duration> {
        let (_, value) = self.0.iter().find(|(key, _)| key == "max-stale")?;
        Some(match value.as_deref().map(str::parse::<u64>) {
            Some(Ok(seconds)) => Duration::from_secs(seconds),
            _ => Duration::MAX,
        })
    }
}

/// The items of a comma-separated list, with a comma inside quotes kept in its item.
fn split_list(value: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (at, character) in value.char_indices() {
        match character {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                items.push(value[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    items.push(value[start..].trim());
    items.retain(|item| !item.is_empty());
    items
}

/// What a request's own headers ask of the cache.
#[derive(Debug, Default)]
pub(crate) struct Asks {
    /// `no-store`: the cache is neither read nor written.
    pub no_store: bool,
    /// `no-cache` (or `Pragma: no-cache` with no `Cache-Control`): a stored response is used only
    /// once the server has validated it.
    pub no_cache: bool,
    /// `only-if-cached`: a stored response, or a `504` (RFC 9111 §5.2.1.7).
    pub only_if_cached: bool,
    max_age: Option<Duration>,
    min_fresh: Option<Duration>,
    max_stale: Option<Duration>,
}

impl Asks {
    pub(crate) fn of(headers: &[(String, String)]) -> Self {
        let directives = Directives::of(headers);
        let pragma = header(headers, "cache-control").is_none()
            && header(headers, "pragma").is_some_and(|value| {
                split_list(value)
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case("no-cache"))
            });
        Self {
            no_store: directives.has("no-store"),
            no_cache: directives.has("no-cache") || pragma,
            only_if_cached: directives.has("only-if-cached"),
            max_age: directives.seconds("max-age"),
            min_fresh: directives.seconds("min-fresh"),
            max_stale: directives.max_stale(),
        }
    }
}

/// What the cache knows of a stored response's times.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Times {
    /// When the request that brought it was sent.
    pub requested: SystemTime,
    /// When its head came.
    pub received: SystemTime,
}

/// Whether a response to a `GET` may be stored (RFC 9111 §3), by a cache that is private: one
/// marked `private` may be. Only one that the cache can use later is: fresh for a while, or with
/// a validator to ask the server about it.
pub(crate) fn storable(
    request_headers: &[(String, String)],
    status: u16,
    headers: &[(String, String)],
    times: Times,
) -> bool {
    let directives = Directives::of(headers);
    if (100..200).contains(&status)
        || matches!(status, 206 | 304)
        || directives.has("no-store")
        || Asks::of(request_headers).no_store
        || vary_names(headers).is_none()
    {
        return false;
    }
    let explicit = directives.has("max-age")
        || directives.has("public")
        || directives.has("private")
        || header(headers, "expires").is_some();
    if !explicit && !HEURISTIC.contains(&status) {
        return false;
    }
    let fresh_for = lifetime(status, headers, times.received);
    fresh_for > Duration::ZERO || has_validator(headers)
}

/// Whether the server can be asked whether the stored response is still good.
pub(crate) fn has_validator(headers: &[(String, String)]) -> bool {
    header(headers, "etag").is_some() || header(headers, "last-modified").is_some()
}

/// How long a response is fresh for (RFC 9111 §4.2.1): its `max-age`, else its `Expires` less its
/// `Date`, else a tenth of the time since its `Last-Modified` when its status or `public` allows a
/// heuristic (§4.2.2). `s-maxage` is for shared caches and is not read.
pub(crate) fn lifetime(
    status: u16,
    headers: &[(String, String)],
    received: SystemTime,
) -> Duration {
    let directives = Directives::of(headers);
    if let Some(max_age) = directives.seconds("max-age") {
        return max_age;
    }
    let sent = header(headers, "date").and_then(date).unwrap_or(received);
    if let Some(expires) = header(headers, "expires") {
        // A date that cannot be read is one in the past (RFC 9111 §5.3).
        return date(expires)
            .and_then(|expires| expires.duration_since(sent).ok())
            .unwrap_or(Duration::ZERO);
    }
    if !HEURISTIC.contains(&status) && !directives.has("public") {
        return Duration::ZERO;
    }
    header(headers, "last-modified")
        .and_then(date)
        .and_then(|modified| sent.duration_since(modified).ok())
        .map_or(Duration::ZERO, |since| since / 10)
}

/// How old a stored response is now (RFC 9111 §4.2.3).
pub(crate) fn age(headers: &[(String, String)], times: Times, now: SystemTime) -> Duration {
    let sent = header(headers, "date")
        .and_then(date)
        .unwrap_or(times.received);
    let apparent = times.received.duration_since(sent).unwrap_or_default();
    let said = header(headers, "age")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(Duration::ZERO, Duration::from_secs);
    let delay = times
        .received
        .duration_since(times.requested)
        .unwrap_or_default();
    let initial = apparent.max(said.saturating_add(delay));
    let resident = now.duration_since(times.received).unwrap_or_default();
    initial.saturating_add(resident)
}

/// Whether a stored response may be used as it is for a request that asks `asks`, or must be
/// validated first.
pub(crate) fn is_fresh_for(
    asks: &Asks,
    status: u16,
    headers: &[(String, String)],
    times: Times,
    now: SystemTime,
) -> bool {
    let directives = Directives::of(headers);
    if asks.no_cache || directives.has("no-cache") {
        return false;
    }
    // A response that says `Pragma: no-cache` is validated each time unless it is `immutable`, as
    // Chromium and Firefox treat it: some servers mean it, whatever their `Cache-Control` says.
    let pragma = header(headers, "pragma").is_some_and(|value| {
        split_list(value)
            .iter()
            .any(|item| item.eq_ignore_ascii_case("no-cache"))
    });
    if pragma && !directives.has("immutable") {
        return false;
    }
    let lifetime = lifetime(status, headers, times.received);
    let age = age(headers, times, now);
    if asks.max_age.is_some_and(|max_age| age > max_age) {
        return false;
    }
    let left = lifetime.saturating_sub(age);
    if let Some(min_fresh) = asks.min_fresh {
        return lifetime > age && left >= min_fresh;
    }
    if lifetime > age {
        return true;
    }
    // A stale response the request accepts as it is, unless the server forbids that.
    let stale = age - lifetime;
    let forbidden = directives.has("must-revalidate") || directives.has("proxy-revalidate");
    !forbidden && asks.max_stale.is_some_and(|max_stale| stale <= max_stale)
}

/// The names a response varies on, lower-cased: `None` for `Vary: *`, which no request matches.
pub(crate) fn vary_names(headers: &[(String, String)]) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("vary") {
            continue;
        }
        for item in split_list(value) {
            if item == "*" {
                return None;
            }
            names.push(item.to_ascii_lowercase());
        }
    }
    Some(names)
}

/// The values a request has for the headers a response varies on, kept with the response to
/// match later requests by.
pub(crate) fn vary_values(
    names: &[String],
    request_headers: &[(String, String)],
) -> Vec<(String, Option<String>)> {
    names
        .iter()
        .map(|name| (name.clone(), joined(request_headers, name)))
        .collect()
}

/// The headers a stored response keeps.
pub(crate) fn stored_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| {
            !NOT_STORED
                .iter()
                .any(|kept| name.eq_ignore_ascii_case(kept))
        })
        .cloned()
        .collect()
}

/// A stored response's headers freshened by a `304` (RFC 9111 §3.2): each header the `304` has
/// replaces the stored ones of its name, except those that describe the stored content.
pub(crate) fn freshened(
    stored: &[(String, String)],
    validated: &[(String, String)],
) -> Vec<(String, String)> {
    let fresh = stored_headers(validated);
    let replaced = |name: &str| {
        !NOT_FRESHENED
            .iter()
            .any(|kept| name.eq_ignore_ascii_case(kept))
            && fresh
                .iter()
                .any(|(spelled, _)| spelled.eq_ignore_ascii_case(name))
    };
    let mut headers: Vec<(String, String)> = stored
        .iter()
        .filter(|(name, _)| !replaced(name))
        .cloned()
        .collect();
    headers.extend(fresh.into_iter().filter(|(name, _)| {
        !NOT_FRESHENED
            .iter()
            .any(|kept| name.eq_ignore_ascii_case(kept))
    }));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heads(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds)
    }

    fn http_date(time: SystemTime) -> String {
        httpdate::fmt_http_date(time)
    }

    fn times(seconds: u64) -> Times {
        Times {
            requested: at(seconds),
            received: at(seconds),
        }
    }

    #[test]
    fn directives_are_read_case_blind_with_quoted_values_kept_whole() {
        let directives = Directives::of(&heads(&[
            ("Cache-Control", "Max-Age=60, no-cache=\"set-cookie, x\""),
            ("cache-control", "private"),
        ]));
        assert_eq!(directives.seconds("max-age"), Some(Duration::from_secs(60)));
        assert!(directives.has("no-cache") && directives.has("private"));
        assert_eq!(
            Directives::of(&heads(&[("cache-control", "max-age=soon")])).seconds("max-age"),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn a_lifetime_comes_from_max_age_then_expires_then_last_modified() {
        let date = http_date(at(0));
        let max_age = heads(&[("cache-control", "max-age=30"), ("expires", &date)]);
        assert_eq!(lifetime(200, &max_age, at(0)), Duration::from_secs(30));
        let expires = heads(&[("date", &date), ("expires", &http_date(at(100)))]);
        assert_eq!(lifetime(200, &expires, at(5)), Duration::from_secs(100));
        assert_eq!(
            lifetime(200, &heads(&[("expires", "0")]), at(0)),
            Duration::ZERO
        );
        let modified = heads(&[
            ("date", &date),
            (
                "last-modified",
                &http_date(at(0) - Duration::from_secs(1000)),
            ),
        ]);
        assert_eq!(lifetime(200, &modified, at(0)), Duration::from_secs(100));
        assert_eq!(lifetime(302, &modified, at(0)), Duration::ZERO);
        let public = heads(&[
            ("date", &date),
            ("cache-control", "public"),
            (
                "last-modified",
                &http_date(at(0) - Duration::from_secs(1000)),
            ),
        ]);
        assert_eq!(lifetime(299, &public, at(0)), Duration::from_secs(100));
    }

    #[test]
    fn an_age_counts_the_age_header_the_delay_and_the_time_stored() {
        let headers = heads(&[("date", &http_date(at(0))), ("age", "10")]);
        let times = Times {
            requested: at(0),
            received: at(2),
        };
        assert_eq!(age(&headers, times, at(7)), Duration::from_secs(17));
    }

    #[test]
    fn only_a_response_that_can_be_used_later_is_stored() {
        let none: Vec<(String, String)> = Vec::new();
        let fresh = heads(&[("cache-control", "max-age=60")]);
        assert!(storable(&none, 200, &fresh, times(0)));
        assert!(storable(&none, 200, &heads(&[("etag", "\"a\"")]), times(0)));
        assert!(
            !storable(&none, 200, &none, times(0)),
            "nothing to reuse it by"
        );
        assert!(!storable(
            &none,
            200,
            &heads(&[("cache-control", "no-store, max-age=60")]),
            times(0)
        ));
        assert!(!storable(
            &heads(&[("cache-control", "no-store")]),
            200,
            &fresh,
            times(0)
        ));
        assert!(!storable(
            &none,
            200,
            &heads(&[("cache-control", "max-age=60"), ("vary", "*")]),
            times(0)
        ));
        assert!(!storable(&none, 206, &fresh, times(0)));
        assert!(storable(
            &none,
            200,
            &heads(&[("cache-control", "private, max-age=60")]),
            times(0)
        ));
        assert!(!storable(
            &none,
            302,
            &heads(&[("etag", "\"a\"")]),
            times(0)
        ));
        assert!(storable(&none, 302, &fresh, times(0)));
    }

    #[test]
    fn a_request_may_ask_for_fresher_or_accept_staler() {
        let headers = heads(&[("cache-control", "max-age=60")]);
        let fresh = |asked: &[(&str, &str)], now| {
            is_fresh_for(&Asks::of(&heads(asked)), 200, &headers, times(0), at(now))
        };
        assert!(fresh(&[], 30));
        assert!(!fresh(&[], 61));
        assert!(!fresh(&[("cache-control", "no-cache")], 1));
        assert!(!fresh(&[("pragma", "no-cache")], 1));
        assert!(!fresh(&[("cache-control", "max-age=10")], 30));
        assert!(!fresh(&[("cache-control", "min-fresh=40")], 30));
        assert!(fresh(&[("cache-control", "max-stale=10")], 65));
        assert!(fresh(&[("cache-control", "max-stale")], 6000));
        let strict = heads(&[("cache-control", "max-age=60, must-revalidate")]);
        let asks = Asks::of(&heads(&[("cache-control", "max-stale")]));
        assert!(!is_fresh_for(&asks, 200, &strict, times(0), at(65)));
        let no_cache = heads(&[("cache-control", "no-cache, max-age=60")]);
        assert!(!is_fresh_for(
            &Asks::default(),
            200,
            &no_cache,
            times(0),
            at(1)
        ));
        let pragma = |control: &str| {
            let headers = heads(&[("cache-control", control), ("pragma", "no-cache")]);
            is_fresh_for(&Asks::default(), 200, &headers, times(0), at(1))
        };
        assert!(!pragma("max-age=60, public"));
        assert!(pragma("max-age=60, immutable"));
    }

    #[test]
    fn a_304_replaces_the_headers_it_has_but_not_those_of_the_content() {
        let stored = heads(&[
            ("content-type", "text/css"),
            ("content-length", "10"),
            ("etag", "\"a\""),
            ("x-kept", "1"),
            ("cache-control", "max-age=1"),
        ]);
        let validated = heads(&[
            ("cache-control", "max-age=60"),
            ("content-length", "0"),
            ("set-cookie", "a=1"),
            ("connection", "keep-alive"),
        ]);
        assert_eq!(
            freshened(&stored, &validated),
            heads(&[
                ("content-type", "text/css"),
                ("content-length", "10"),
                ("etag", "\"a\""),
                ("x-kept", "1"),
                ("cache-control", "max-age=60"),
            ])
        );
    }

    #[test]
    fn a_request_matches_by_the_values_of_the_headers_the_response_varies_on() {
        let names = vary_names(&heads(&[("Vary", "Accept-Encoding, origin")])).unwrap_or_default();
        assert_eq!(names, ["accept-encoding", "origin"]);
        let values = vary_values(&names, &heads(&[("accept-encoding", "gzip")]));
        assert_eq!(
            values,
            [
                ("accept-encoding".to_owned(), Some("gzip".to_owned())),
                ("origin".to_owned(), None)
            ]
        );
    }
}

//! The same-origin policy for a web page's requests: what the Fetch standard's main fetch does
//! with a request's origin, mode and credentials mode (see `docs/cors.md`). A request has a
//! [`Cors`] only when a page's script made it ([`super::fetch::InternalFetch::client`]); Node's
//! `fetch`, a host's own requests and a page without web security have none, and go as before.
//!
//! Each hop of the request is tainted as the standard taints it: `basic` while it stays on the
//! request's origin, then `cors` or `opaque` for good. A `cors` hop carries `Origin` and its
//! response must allow it; a `cors` response shows only the headers it may, an `opaque` one
//! nothing at all. A `cors` request that is not simple is first asked about ([`preflight`]).

mod preflight;

pub(crate) use preflight::PreflightCache;

/// How the request may cross origins: the `mode` of its `Request`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    SameOrigin,
    NoCors,
    Cors,
}

/// What the response may show the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tainting {
    /// The request never left its origin: all of the response but `Set-Cookie`.
    Basic,
    /// It did, and the server allowed it: the safelisted headers and those it exposes.
    Cors,
    /// It did in `no-cors` mode: nothing.
    Opaque,
}

/// A page's request, as the same-origin policy follows it from hop to hop.
#[derive(Clone, Debug)]
pub(crate) struct Cors {
    /// The page's origin, written (`null` for an opaque one).
    origin: String,
    /// A redirect went from one origin to another away from the page's: the request's origin
    /// is `null` from then on (the standard's tainted origin flag).
    tainted: bool,
    mode: Mode,
    /// Credentials are included (`credentials: "include"`, `withCredentials`).
    include: bool,
    /// They never are (`credentials: "omit"`).
    omit: bool,
    /// Its redirect mode is `follow`.
    follow: bool,
    /// What asks, as the console names it.
    what: &'static str,
    /// It is preflighted even when simple (the standard's use-CORS-preflight flag: an
    /// `XMLHttpRequest` whose `upload` has a listener).
    forced: bool,
    pub tainting: Tainting,
}

/// The origin of `url`, written: a custom scheme's address with a host has one as `http`'s
/// does (an origin a page of a standard custom scheme has too), where the URL standard gives
/// every scheme it does not know an opaque one.
fn origin_of(url: &url::Url) -> String {
    let origin = url.origin();
    if origin.is_tuple() {
        return origin.ascii_serialization();
    }
    match url.host_str() {
        Some(host) if !host.is_empty() && url.scheme() != "file" => match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        },
        _ => "null".to_owned(),
    }
}

/// The response headers a `cors` response always shows.
const SAFELISTED_RESPONSE: &[&str] = &[
    "cache-control",
    "content-language",
    "content-length",
    "content-type",
    "expires",
    "last-modified",
    "pragma",
];

impl Cors {
    /// The policy for a request of the page whose origin is `origin` (`file://` is a local
    /// page's, which Chromium sends as `null`), with the `Request`'s `mode` and `credentials`,
    /// and whether it follows redirects.
    pub fn new(origin: &str, mode: &str, credentials: &str, follow: bool) -> Self {
        let origin = match origin {
            "" | "file://" => "null",
            origin => origin,
        };
        Self {
            origin: origin.to_owned(),
            tainted: false,
            mode: match mode {
                "same-origin" => Mode::SameOrigin,
                "no-cors" => Mode::NoCors,
                _ => Mode::Cors,
            },
            include: credentials == "include",
            omit: credentials == "omit",
            follow,
            what: "fetch",
            forced: false,
            tainting: Tainting::Basic,
        }
    }

    /// The same, preflighted even when simple when `forced`.
    pub fn forced(mut self, forced: bool) -> Self {
        self.forced = forced;
        self
    }

    /// The same, asked by `what` (`XMLHttpRequest`, `script`, `font`...) rather than `fetch`.
    pub fn asked_by(mut self, what: &'static str) -> Self {
        self.what = what;
        self
    }

    /// Whether this hop carries cookies and keeps the ones its response sets (the standard's
    /// includeCredentials): in `include` mode, or in `same-origin` mode while the request has
    /// not left the page's origin.
    pub fn credentials(&self) -> bool {
        self.include || (!self.omit && self.tainting == Tainting::Basic)
    }

    /// The request's origin as it is sent: `null` once a redirect tainted it.
    fn request_origin(&self) -> &str {
        if self.tainted { "null" } else { &self.origin }
    }

    /// Whether `url` has the request's origin. An opaque origin (`null`) has no URL's.
    fn same_origin(&self, url: &url::Url) -> bool {
        let origin = self.request_origin();
        origin != "null" && origin_of(url) == origin
    }

    /// The policy for a request the host answers itself (a custom scheme): whether its answer
    /// is opaque, or the console's message when it may not go. As Electron 39.8.10 has it, the
    /// page's own origin reads the answer; another origin reads it whole when the scheme is one
    /// of `cors_schemes` (`corsEnabled`: no `Origin`, no preflight, no check) and gets an
    /// opaque answer in `no-cors` mode; any other `cors` request is refused before the host is
    /// asked.
    pub fn custom(&mut self, url: &url::Url, cors_schemes: &[String]) -> Result<bool, String> {
        if self.same_origin(url) {
            return Ok(false);
        }
        match self.mode {
            Mode::SameOrigin => self.enter(url).map(|()| false),
            Mode::NoCors => {
                self.tainting = Tainting::Opaque;
                Ok(true)
            }
            Mode::Cors if cors_schemes.iter().any(|s| s == url.scheme()) => Ok(false),
            Mode::Cors => {
                Err(self.blocked(url, &crate::browser_net::cross_scheme_refusal(cors_schemes)))
            }
        }
    }

    /// The tainting of the hop to `url`, as main fetch decides it before it is sent; the error
    /// is the console's message when `same-origin` mode forbids the hop.
    pub fn enter(&mut self, url: &url::Url) -> Result<(), String> {
        if self.tainting == Tainting::Basic && self.same_origin(url) {
            return Ok(());
        }
        match self.mode {
            Mode::SameOrigin => Err(format!(
                "Fetch API cannot load {url}. Request mode is \"same-origin\" but the URL's \
                 origin is not same as the request origin {}.",
                self.request_origin()
            )),
            Mode::NoCors if !self.follow => Err(format!(
                "Fetch API cannot load {url}. Request mode is \"no-cors\" but the redirect mode \
                 is not \"follow\"."
            )),
            Mode::NoCors => {
                self.tainting = Tainting::Opaque;
                Ok(())
            }
            Mode::Cors => {
                self.tainting = Tainting::Cors;
                Ok(())
            }
        }
    }

    /// The headers this hop is sent with: `Origin` on a `cors` hop and on any hop that is not
    /// a `GET` or a `HEAD`, as the standard appends it; a `no-cors` hop keeps only the
    /// safelisted request headers.
    pub fn outgoing(&self, method: &str, headers: &mut Vec<(String, String)>) {
        if self.tainting == Tainting::Opaque {
            headers.retain(|(name, value)| safelisted_request_header(name, value));
        }
        let cors = self.tainting == Tainting::Cors;
        if cors || !matches!(method, "GET" | "HEAD") {
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("origin"));
            headers.push(("origin".to_owned(), self.request_origin().to_owned()));
        }
    }

    /// The CORS check of a `cors` hop's response head (a redirect's too): the error is the
    /// console's message, naming what the server answered.
    pub fn check(&self, url: &url::Url, headers: &[(String, String)]) -> Result<(), String> {
        if self.tainting != Tainting::Cors {
            return Ok(());
        }
        self.allows(headers)
            .map_err(|reason| self.blocked(url, &reason))
    }

    /// The console's message for a request to `url` the policy refused for `reason`.
    fn blocked(&self, url: &url::Url, reason: &str) -> String {
        let origin = self.request_origin();
        let what = self.what;
        format!(
            "Access to {what} at '{url}' from origin '{origin}' has been blocked by CORS policy: \
             {reason}"
        )
    }

    /// Whether response `headers` allow the request's origin (and its credentials): the error
    /// is why not.
    fn allows(&self, headers: &[(String, String)]) -> Result<(), String> {
        let origin = self.request_origin();
        let allowed = values(headers, "access-control-allow-origin");
        let allowed = match allowed.as_slice() {
            [] => {
                return Err(
                    "No 'Access-Control-Allow-Origin' header is present on the requested \
                     resource."
                        .to_owned(),
                );
            }
            // Only HTTP white space: `\x0b*` is no `*`.
            [one] => one.trim_matches([' ', '\t']),
            many => {
                return Err(format!(
                    "The 'Access-Control-Allow-Origin' header contains multiple values '{}', \
                     but only one is allowed.",
                    many.join(", ")
                ));
            }
        };
        if allowed == "*" && !self.include {
            return Ok(());
        }
        if allowed == "*" {
            return Err(
                "The value of the 'Access-Control-Allow-Origin' header in the response must \
                 not be the wildcard '*' when the request's credentials mode is 'include'."
                    .to_owned(),
            );
        }
        if allowed != origin {
            return Err(format!(
                "The 'Access-Control-Allow-Origin' header has a value '{allowed}' that is not \
                 equal to the supplied origin '{origin}'."
            ));
        }
        if self.include {
            let credentials = values(headers, "access-control-allow-credentials");
            if credentials.as_slice() != ["true"] {
                return Err(format!(
                    "The value of the 'Access-Control-Allow-Credentials' header in the response \
                     is '{}' which must be 'true' when the request's credentials mode is \
                     'include'.",
                    credentials.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// A redirect from `from` to `to` is about to be followed: whether it may be, and the
    /// request's origin tainted when it leaves an origin that is not the page's for another.
    pub fn redirect(&mut self, from: &url::Url, to: &url::Url) -> Result<(), String> {
        let credentials = !to.username().is_empty() || to.password().is_some();
        if credentials
            && (self.tainting == Tainting::Cors
                || (self.mode == Mode::Cors && !self.same_origin(to)))
        {
            return Err(format!(
                "Redirect from '{from}' to '{to}' has been blocked by CORS policy: The request \
                 was redirected to a URL ('{to}') which has credentials."
            ));
        }
        if to.origin() != from.origin() && !self.same_origin(from) {
            self.tainted = true;
        }
        Ok(())
    }

    /// The headers the page sees: all but `Set-Cookie` of a `basic` response, the safelisted
    /// ones and those `Access-Control-Expose-Headers` names of a `cors` one (every one but
    /// `Set-Cookie` for `*` without credentials), none of an `opaque` one.
    pub fn visible_headers(&self, headers: Vec<(String, String)>) -> Vec<(String, String)> {
        let cookie = |name: &str| name == "set-cookie" || name == "set-cookie2";
        match self.tainting {
            Tainting::Basic => headers.into_iter().filter(|(n, _)| !cookie(n)).collect(),
            Tainting::Opaque => Vec::new(),
            Tainting::Cors => {
                // Fetch § 2.2.2 / § 4.4: every non-empty comma-separated item in
                // Access-Control-Expose-Headers must be a valid HTTP header name token; any
                // invalid item invalidates the entire exposed list.
                let is_token = |name: &str| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                };
                let mut exposed = Vec::new();
                let mut valid = true;
                for value in values(&headers, "access-control-expose-headers") {
                    for part in value.split(',') {
                        let name = part.trim_matches([' ', '\t']);
                        if name.is_empty() {
                            continue;
                        }
                        if !is_token(name) {
                            valid = false;
                            break;
                        }
                        exposed.push(name.to_ascii_lowercase());
                    }
                    if !valid {
                        exposed.clear();
                        break;
                    }
                }
                let every = !self.include && exposed.iter().any(|name| name == "*");
                headers
                    .into_iter()
                    .filter(|(name, _)| {
                        !cookie(name)
                            && (every
                                || SAFELISTED_RESPONSE.contains(&name.as_str())
                                || exposed.contains(name))
                    })
                    .collect()
            }
        }
    }
}

/// Every value of header `name` (lower case), in order.
fn values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(n, _)| n == name)
        .flat_map(|(_, value)| {
            // A header sent twice reaches here as two entries, or as one joined by ", ".
            if name == "access-control-allow-origin" || name == "access-control-allow-credentials" {
                value.split(", ").collect::<Vec<_>>()
            } else {
                vec![value.as_str()]
            }
        })
        .collect()
}

/// A CORS-safelisted request header: one a page may send to another origin without asking
/// first, as the standard lists them.
pub(crate) fn safelisted_request_header(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    let unsafe_byte = |c: char| {
        (c < ' ' && c != '\t')
            || matches!(
                c,
                '"' | '('
                    | ')'
                    | ':'
                    | '<'
                    | '>'
                    | '?'
                    | '@'
                    | '['
                    | '\\'
                    | ']'
                    | '{'
                    | '}'
                    | '\u{7f}'
            )
    };
    match name.to_ascii_lowercase().as_str() {
        "accept" => !value.chars().any(unsafe_byte),
        "accept-language" | "content-language" => value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " *,-.;=".contains(c)),
        "content-type" => {
            if value.chars().any(unsafe_byte) {
                return false;
            }
            let essence = value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        }
        "range" => simple_range(value),
        _ => false,
    }
}

/// `bytes=<start>-` or `bytes=<start>-<end>`, the one range a page sends without asking.
fn simple_range(value: &str) -> bool {
    let Some(range) = value.strip_prefix("bytes=") else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(start) {
        return false;
    }
    if end.is_empty() {
        return true;
    }
    digits(end) && start.parse::<u64>().ok() <= end.parse::<u64>().ok()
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

    #[test]
    fn a_hop_on_the_page_origin_is_basic_and_another_is_cors_or_opaque() {
        let mut cors = Cors::new("https://a.test", "cors", "same-origin", true);
        cors.enter(&url("https://a.test/x")).unwrap();
        assert_eq!(cors.tainting, Tainting::Basic);
        cors.enter(&url("https://b.test/x")).unwrap();
        assert_eq!(cors.tainting, Tainting::Cors);
        // Back on the page's origin, the request stays `cors`.
        cors.enter(&url("https://a.test/y")).unwrap();
        assert_eq!(cors.tainting, Tainting::Cors);

        let mut opaque = Cors::new("https://a.test", "no-cors", "same-origin", true);
        opaque.enter(&url("https://b.test/x")).unwrap();
        assert_eq!(opaque.tainting, Tainting::Opaque);

        let mut same = Cors::new("https://a.test", "same-origin", "same-origin", true);
        assert!(same.enter(&url("https://b.test/x")).is_err());
        // A local page's origin is opaque: nothing is its origin.
        let mut local = Cors::new("file://", "cors", "same-origin", true);
        local.enter(&url("http://a.test/")).unwrap();
        assert_eq!(local.tainting, Tainting::Cors);
    }

    #[test]
    fn the_cors_check_wants_the_origin_or_a_wildcard_without_credentials() {
        let target = url("https://b.test/x");
        let mut cors = Cors::new("https://a.test", "cors", "same-origin", true);
        cors.enter(&target).unwrap();
        assert!(cors.check(&target, &head(&[])).is_err());
        assert!(
            cors.check(&target, &head(&[("access-control-allow-origin", "*")]))
                .is_ok()
        );
        assert!(
            cors.check(
                &target,
                &head(&[("access-control-allow-origin", "https://a.test")])
            )
            .is_ok()
        );
        let wrong = cors
            .check(
                &target,
                &head(&[("access-control-allow-origin", "https://c.test")]),
            )
            .unwrap_err();
        assert!(wrong.contains("'https://c.test'"), "{wrong}");

        let mut credentialed = Cors::new("https://a.test", "cors", "include", true);
        credentialed.enter(&target).unwrap();
        let star = head(&[("access-control-allow-origin", "*")]);
        assert!(credentialed.check(&target, &star).is_err());
        let exact = head(&[("access-control-allow-origin", "https://a.test")]);
        assert!(credentialed.check(&target, &exact).is_err());
        let allowed = head(&[
            ("access-control-allow-origin", "https://a.test"),
            ("access-control-allow-credentials", "true"),
        ]);
        assert!(credentialed.check(&target, &allowed).is_ok());
    }

    #[test]
    fn a_cors_response_shows_the_safelisted_and_exposed_headers() {
        let mut cors = Cors::new("https://a.test", "cors", "same-origin", true);
        cors.enter(&url("https://b.test/x")).unwrap();
        let shown = cors.visible_headers(head(&[
            ("content-type", "text/plain"),
            ("x-secret", "1"),
            ("x-shown", "2"),
            ("set-cookie", "a=b"),
            ("access-control-expose-headers", "X-Shown"),
        ]));
        let names: Vec<&str> = shown.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["content-type", "x-shown"]);

        // Invalid tokens anywhere in Access-Control-Expose-Headers invalidate the whole list.
        for bad in [
            "bb-8, no no",
            "bb-8,,@#$()!",
            "\"bb-8\",bb-8",
            "bb-8\u{000b},bb-8",
        ] {
            let shown = cors.visible_headers(head(&[
                ("content-language", "mkay"),
                ("bb-8", "hey"),
                ("access-control-expose-headers", bad),
            ]));
            let names: Vec<&str> = shown.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["content-language"], "bad header: {bad:?}");
        }
        let shown = cors.visible_headers(head(&[
            ("bb-8", "hey"),
            ("access-control-expose-headers", "'bb-8',bb-8"),
        ]));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, "bb-8");
    }

    #[test]
    fn a_redirect_across_origins_away_from_the_page_taints_the_origin() {
        let mut cors = Cors::new("https://a.test", "cors", "same-origin", true);
        cors.enter(&url("https://b.test/x")).unwrap();
        cors.redirect(&url("https://b.test/x"), &url("https://c.test/y"))
            .unwrap();
        let mut sent = Vec::new();
        cors.outgoing("GET", &mut sent);
        assert_eq!(sent, head(&[("origin", "null")]));
        assert!(
            cors.redirect(&url("https://c.test/y"), &url("https://u:p@d.test/"))
                .is_err()
        );
    }

    #[test]
    fn safelisted_request_headers_are_the_standards() {
        assert!(safelisted_request_header(
            "Content-Type",
            "text/plain;charset=UTF-8"
        ));
        assert!(!safelisted_request_header(
            "content-type",
            "application/json"
        ));
        assert!(safelisted_request_header("range", "bytes=0-10"));
        assert!(!safelisted_request_header("range", "bytes=10-0"));
        assert!(!safelisted_request_header("x-custom", "1"));
    }
}

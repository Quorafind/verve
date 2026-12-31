//! Whether a frame may show the document a response brings (`docs/frames.md`, step 6): HTML's
//! "check a navigation response's adherence to `X-Frame-Options`" and CSP's `frame-ancestors`.
//! A refused frame shows a document of Verve's that says which header refused it and why, and the
//! console says it as Chromium does; an embedder can let named origins be framed anyway
//! (`Options::framing_allowed`).

use url::Url;

use crate::dom::NodeId;
use crate::state::State;

/// Why a frame may not show what came.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `X-Frame-Options` said `value`; `ancestor` is the origin of the first document the frame is
    /// in that it does not let frame it (for `sameorigin`).
    FrameOptions {
        value: String,
        ancestor: Option<String>,
    },
    /// A policy's `frame-ancestors` directive, written as the header wrote it, does not let the
    /// document of origin `ancestor`, one the frame is in, frame it.
    FrameAncestors { directive: String, ancestor: String },
}

/// Standalone host-side evaluator for `Content-Security-Policy: frame-ancestors` and
/// `X-Frame-Options` against an authoritative list of ancestor origins (`None` denotes an opaque
/// origin such as a sandboxed frame without `allow-same-origin` or `data:`).
pub fn check_framing_policy(
    ancestors: &[Option<Url>],
    url: &Url,
    headers: &[(String, String)],
) -> Option<Refusal> {
    let origin_text = |u: &Url| -> String {
        if u.scheme() == "file" {
            return "file://".to_owned();
        }
        u.origin().ascii_serialization()
    };
    eval_framing_policy(ancestors, url, headers, &origin_text)
}

/// Why the frame of `iframe` may not show what came from `url` with `headers`; `None` when it may.
pub(crate) fn refusal(
    state: &State,
    iframe: NodeId,
    url: &Url,
    headers: &[(String, String)],
) -> Option<Refusal> {
    let own = state.origin_text(url);
    if state.framing_allowed.contains(&own) {
        return None;
    }
    let ancestors: Vec<Option<Url>> = state
        .frame_ancestors(iframe)
        .into_iter()
        .map(|doc| ancestor_origin(state, doc))
        .collect();
    eval_framing_policy(&ancestors, url, headers, &|u| state.origin_text(u))
}

fn eval_framing_policy(
    ancestors: &[Option<Url>],
    url: &Url,
    headers: &[(String, String)],
    origin_text: &dyn Fn(&Url) -> String,
) -> Option<Refusal> {
    let policies = frame_ancestors_directives(headers);
    let says = |(name, _): &(String, String)| name.eq_ignore_ascii_case("x-frame-options");
    if policies.is_empty() && !headers.iter().any(says) {
        return None;
    }
    // A policy that says `frame-ancestors` decides, and `X-Frame-Options` is not read.
    if !policies.is_empty() {
        for directive in policies {
            let sources = directive
                .split_ascii_whitespace()
                .skip(1)
                .collect::<Vec<_>>();
            for ancestor in ancestors {
                if !ancestor
                    .as_ref()
                    .is_some_and(|ancestor| allows(origin_text, &sources, ancestor, url))
                {
                    return Some(Refusal::FrameAncestors {
                        directive,
                        ancestor: written(origin_text, ancestor.as_ref()),
                    });
                }
            }
        }
        return None;
    }
    frame_options(origin_text, ancestors, url, headers)
}

/// The origin of the document `doc`, one a frame is in, as an address; `None` for an opaque one.
/// The embedder's standard schemes (Electron's `app:`) have origins too.
fn ancestor_origin(state: &State, doc: NodeId) -> Option<Url> {
    let origin = state.document_origin(doc);
    if origin == "null" {
        return None;
    }
    Url::parse(&origin).ok()
}

/// Whether the addresses `a` and `b` have one origin, an opaque one never.
fn same_origin(origin_text: &dyn Fn(&Url) -> String, a: &Url, b: &Url) -> bool {
    let origin = origin_text(a);
    origin != "null" && origin == origin_text(b)
}

fn written(origin_text: &dyn Fn(&Url) -> String, origin: Option<&Url>) -> String {
    origin.map_or_else(|| "null".to_owned(), origin_text)
}

/// HTML's `X-Frame-Options` steps: `deny` refuses; `sameorigin` refuses unless every document the
/// frame is in has the origin of `url`; several values that differ refuse when one of them is
/// known; anything else lets it show.
fn frame_options(
    origin_text: &dyn Fn(&Url) -> String,
    ancestors: &[Option<Url>],
    url: &Url,
    headers: &[(String, String)],
) -> Option<Refusal> {
    let mut values: Vec<String> = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("x-frame-options") {
            continue;
        }
        for part in value.split(',') {
            let part = part
                .trim_matches(|c| c == ' ' || c == '\t')
                .to_ascii_lowercase();
            if !values.contains(&part) {
                values.push(part);
            }
        }
    }
    let known = |value: &str| matches!(value, "deny" | "allowall" | "sameorigin");
    let refused = |ancestor| {
        Some(Refusal::FrameOptions {
            value: values.join(", "),
            ancestor,
        })
    };
    match values.as_slice() {
        [] => None,
        [_, _, ..] if values.iter().any(|value| known(value)) => refused(None),
        [_, _, ..] => None,
        [value] if value == "deny" => refused(None),
        [value] if value == "sameorigin" => {
            let foreign = ancestors.iter().find(|ancestor| {
                ancestor
                    .as_ref()
                    .is_none_or(|ancestor| !same_origin(origin_text, ancestor, url))
            })?;
            refused(Some(written(origin_text, foreign.as_ref())))
        }
        [_] => None,
    }
}

/// The `frame-ancestors` directive of each enforced policy the response's
/// `Content-Security-Policy` headers deliver, the first of each policy, as written.
fn frame_ancestors_directives(headers: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("content-security-policy") {
            continue;
        }
        for policy in value.split(',') {
            let directive = policy.split(';').map(str::trim).find(|directive| {
                directive
                    .split_ascii_whitespace()
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case("frame-ancestors"))
            });
            if let Some(directive) = directive {
                found.push(directive.to_owned());
            }
        }
    }
    found
}

/// Whether the source list `sources` lets the document of origin `ancestor` frame the resource at
/// `own` (CSP's "does url match source list", for `frame-ancestors`: a path is not looked at).
fn allows(
    origin_text: &dyn Fn(&Url) -> String,
    sources: &[&str],
    ancestor: &Url,
    own: &Url,
) -> bool {
    sources
        .iter()
        .any(|source| matches(origin_text, &source.to_ascii_lowercase(), ancestor, own))
}

fn matches(origin_text: &dyn Fn(&Url) -> String, source: &str, ancestor: &Url, own: &Url) -> bool {
    match source {
        "'none'" => false,
        "'self'" => {
            same_origin(origin_text, ancestor, own)
                || (scheme_matches(own.scheme(), ancestor.scheme())
                    && ancestor.host_str() == own.host_str()
                    && (ancestor.port_or_known_default() == own.port_or_known_default()
                        || (ancestor.scheme() == "https" && ancestor.port().is_none())))
        }
        "*" => {
            matches!(ancestor.scheme(), "http" | "https" | "ws" | "wss")
                || ancestor.scheme() == own.scheme()
        }
        _ if source.starts_with('\'') => false,
        _ if is_scheme_source(source) => {
            scheme_matches(source.trim_end_matches(':'), ancestor.scheme())
        }
        _ => host_source_matches(source, ancestor, own),
    }
}

/// Whether `source` is a `scheme-source`, `https:`.
fn is_scheme_source(source: &str) -> bool {
    source.strip_suffix(':').is_some_and(|scheme| {
        let mut chars = scheme.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// CSP's "scheme-part matches": the same scheme, or the secure one of the scheme named.
fn scheme_matches(expected: &str, actual: &str) -> bool {
    expected == actual
        || matches!(
            (expected, actual),
            ("http", "https") | ("ws", "wss") | ("ws", "https") | ("wss", "https") | ("ws", "http")
        )
}

/// Whether the `host-source` `source` (`[scheme://]host[:port][/path]`) matches `ancestor`. An
/// ancestor is an origin, whose path is empty: a source with a path other than `/` matches none.
fn host_source_matches(source: &str, ancestor: &Url, own: &Url) -> bool {
    let (scheme, rest) = match source.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, source),
    };
    let authority = rest.split('/').next().unwrap_or("");
    if !matches!(&rest[authority.len()..], "" | "/") {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => {
            (host, Some(port))
        }
        _ => (authority, None),
    };
    let scheme_ok = match scheme {
        Some(scheme) => scheme_matches(scheme, ancestor.scheme()),
        None => scheme_matches(own.scheme(), ancestor.scheme()),
    };
    if !scheme_ok {
        return false;
    }
    let Some(ancestor_host) = ancestor.host_str() else {
        return false;
    };
    let ancestor_host = ancestor_host.to_ascii_lowercase();
    let host_ok = if host == "*" {
        true
    } else if let Some(suffix) = host.strip_prefix("*.") {
        ancestor_host.ends_with(&format!(".{suffix}"))
    } else {
        ancestor_host == host
    };
    if !host_ok {
        return false;
    }
    let actual = ancestor.port_or_known_default();
    match port {
        Some("*") => true,
        Some(port) => {
            let port = port.parse::<u16>().ok();
            port == actual
                || (port == Some(80) && ancestor.scheme() == "https" && actual == Some(443))
        }
        None => {
            let default = scheme.map_or_else(|| default_port(own.scheme()), default_port);
            actual == default
                || (default == Some(80) && ancestor.scheme() == "https" && actual == Some(443))
        }
    }
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

/// What the console says of `refusal`, of the frame sent to `url`: Chromium's words, then whose
/// header it was and what would let it show.
pub fn console_text(refusal: &Refusal, url: &Url) -> String {
    match refusal {
        Refusal::FrameOptions { value, .. } => format!(
            "Refused to display '{url}' in a frame because it set 'X-Frame-Options' to '{value}'."
        ),
        Refusal::FrameAncestors { directive, .. } => format!(
            "Refused to frame '{url}' because an ancestor violates the following Content \
             Security Policy directive: \"{directive}\"."
        ),
    }
}

/// The document a refused frame shows: what refused it, and why, in words.
pub fn refused_document(refusal: &Refusal, url: &Url, framing: &str) -> String {
    let site = escape(url.host_str().unwrap_or(url.as_str()));
    let address = escape(url.as_str());
    let framing = escape(framing);
    let (header, why) = match refusal {
        Refusal::FrameOptions { value, ancestor } => {
            let value = escape(value);
            let why = match ancestor {
                Some(ancestor) => format!(
                    "It answered <code>X-Frame-Options: {value}</code>: only pages of its own origin \
                     may show it in a frame, and this frame is in a page of <code>{}</code>.",
                    escape(ancestor)
                ),
                None if value == "deny" => format!(
                    "It answered <code>X-Frame-Options: {value}</code>: no page may show it in a frame."
                ),
                None => format!(
                    "It answered <code>X-Frame-Options: {value}</code>, values that contradict each \
                     other, so no page may show it in a frame."
                ),
            };
            ("X-Frame-Options", why)
        }
        Refusal::FrameAncestors {
            directive,
            ancestor,
        } => (
            "Content-Security-Policy",
            format!(
                "Its <code>Content-Security-Policy</code> says <code>{}</code>, which does not \
                 name <code>{}</code>, a page this frame is in.",
                escape(directive),
                escape(ancestor)
            ),
        ),
    };
    format!(
        "<!DOCTYPE html><meta charset=utf-8><title>{site} refused to be framed</title>\
         <style>html{{color-scheme:light dark}}body{{font:14px/1.5 system-ui,sans-serif;\
         margin:0;padding:16px;color:CanvasText;background:Canvas}}h1{{font-size:16px;\
         margin:0 0 8px}}p{{margin:0 0 8px}}code{{font-size:13px;word-break:break-all}}\
         small{{opacity:.7}}</style>\
         <h1>{site} refused to be shown in a frame</h1>\
         <p>{why}</p>\
         <p><small>The {header} header of <code>{address}</code> decides where it may be framed \
         ({framing} asked). Open it in a window of its own, or, if you run the site, change the \
         header.</small></p>"
    )
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

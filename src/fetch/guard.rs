//! What a `Headers` may be changed with: the Fetch standard's guards (`docs/cookies.md`). A web
//! page's `Request` drops the headers a page may not set (`Cookie`, `Host`, `Origin`, `Sec-*`,
//! ...), in `no-cors` mode all but the safelisted ones, and its `Response` drops `Set-Cookie`,
//! silently, as the standard has it. Only a web page's realm ([`crate::Runtime::set_web_page`])
//! makes such headers: Node's, like undici's, forbid nothing, and the host's own requests
//! ([`crate::browser_net::as_host`]) keep what the host sets.

use boa_engine::{Context, JsResult};

use crate::native::type_error;
use crate::network::cors::safelisted_request_header;

/// A `Headers`' guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Guard {
    /// Anything goes: a `Headers` made with `new`, and any of a realm that is not a page's.
    None,
    /// Nothing changes: a fetched response's, `Response.error()`'s, `Response.redirect()`'s.
    Immutable,
    /// A page's `Request`'s.
    Request,
    /// A page's `Request`'s in `no-cors` mode.
    RequestNoCors,
    /// A page's `Response`'s.
    Response,
}

impl Guard {
    /// The guard of a `Request` in `mode` made now: none outside a web page, or in the host's
    /// own request.
    pub(crate) fn of_request(mode: &str, cx: &Context) -> Self {
        match (crate::browser_net::guards_headers(cx), mode) {
            (false, _) => Self::None,
            (true, "no-cors") => Self::RequestNoCors,
            (true, _) => Self::Request,
        }
    }

    /// The guard of a `Response` made now.
    pub(crate) fn of_response(cx: &Context) -> Self {
        if crate::browser_net::guards_headers(cx) {
            Self::Response
        } else {
            Self::None
        }
    }

    /// The standard's validate: whether `(name, value)` may go in, or an error for an immutable
    /// list.
    fn admits(self, name: &str, value: &str) -> JsResult<bool> {
        Ok(match self {
            Self::Immutable => return Err(type_error("These headers are immutable")),
            Self::Request => !forbidden_request_header(name, value),
            Self::Response => !matches!(name, "set-cookie" | "set-cookie2"),
            Self::None | Self::RequestNoCors => true,
        })
    }
}

/// Appends `(name, value)` to `list` as `guard` lets it.
pub(crate) fn append(
    guard: Guard,
    list: &mut Vec<(String, String)>,
    name: String,
    value: String,
) -> JsResult<()> {
    if !guard.admits(&name, &value)? {
        return Ok(());
    }
    if guard == Guard::RequestNoCors {
        let combined = match super::header_get(list, &name) {
            Some(old) => format!("{old}, {value}"),
            None => value.clone(),
        };
        if !no_cors_safelisted(&name, &combined) {
            return Ok(());
        }
    }
    list.push((name, value));
    drop_privileged(guard, list);
    Ok(())
}

/// Sets `name` to `value` in `list` as `guard` lets it: the first of its entries takes the
/// value and the others go.
pub(crate) fn set(
    guard: Guard,
    list: &mut Vec<(String, String)>,
    name: String,
    value: String,
) -> JsResult<()> {
    if !guard.admits(&name, &value)?
        || (guard == Guard::RequestNoCors && !no_cors_safelisted(&name, &value))
    {
        return Ok(());
    }
    match list.iter().position(|(n, _)| *n == name) {
        Some(at) => {
            list[at].1 = value;
            let mut index = 0;
            list.retain(|(n, _)| {
                let keep = index <= at || *n != name;
                index += 1;
                keep
            });
        }
        None => list.push((name, value)),
    }
    drop_privileged(guard, list);
    Ok(())
}

/// Removes `name` from `list` as `guard` lets it.
pub(crate) fn delete(guard: Guard, list: &mut Vec<(String, String)>, name: &str) -> JsResult<()> {
    if !guard.admits(name, "")?
        || (guard == Guard::RequestNoCors && !NO_CORS_NAMES.contains(&name) && name != "range")
    {
        return Ok(());
    }
    list.retain(|(n, _)| n != name);
    drop_privileged(guard, list);
    Ok(())
}

/// `pairs`, appended one by one to an empty list as `guard` lets them: how a `Request` or a
/// `Response` takes the headers of its init.
pub(crate) fn filled(guard: Guard, pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    if matches!(guard, Guard::None | Guard::Immutable) {
        return pairs;
    }
    let mut list = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        // Only `Immutable` refuses, and it was answered above.
        let _ = append(guard, &mut list, name, value);
    }
    list
}

/// The names a `no-cors` request may carry, if their values are safelisted too.
const NO_CORS_NAMES: &[&str] = &[
    "accept",
    "accept-language",
    "content-language",
    "content-type",
];

fn no_cors_safelisted(name: &str, value: &str) -> bool {
    NO_CORS_NAMES.contains(&name) && safelisted_request_header(name, value)
}

/// A `no-cors` request drops `Range`, which only the browser may put on it.
fn drop_privileged(guard: Guard, list: &mut Vec<(String, String)>) {
    if guard == Guard::RequestNoCors {
        list.retain(|(name, _)| name != "range");
    }
}

/// The standard's forbidden request-header: a name the browser alone sets, or a method override
/// that names a forbidden method. `name` is lower case.
pub fn forbidden_request_header(name: &str, value: &str) -> bool {
    const NAMES: &[&str] = &[
        "accept-charset",
        "accept-encoding",
        "access-control-request-headers",
        "access-control-request-method",
        "connection",
        "content-length",
        "cookie",
        "cookie2",
        "date",
        "dnt",
        "expect",
        "host",
        "keep-alive",
        "origin",
        "referer",
        "set-cookie",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "via",
    ];
    if NAMES.contains(&name) || name.starts_with("proxy-") || name.starts_with("sec-") {
        return true;
    }
    matches!(
        name,
        "x-http-method" | "x-http-method-override" | "x-method-override"
    ) && value.split(',').any(|method| {
        let method = method.trim_matches([' ', '\t']);
        ["connect", "trace", "track"]
            .iter()
            .any(|forbidden| method.eq_ignore_ascii_case(forbidden))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_page_request_drops_what_only_the_browser_sets() {
        let given = pairs(&[
            ("cookie", "a=b"),
            ("x-custom", "1"),
            ("sec-fetch-mode", "cors"),
            ("proxy-authorization", "x"),
            ("x-http-method-override", "GET, TRACE"),
            ("x-method-override", "PUT"),
        ]);
        assert_eq!(
            filled(Guard::Request, given.clone()),
            pairs(&[("x-custom", "1"), ("x-method-override", "PUT")])
        );
        assert_eq!(filled(Guard::None, given.clone()), given);
    }

    #[test]
    fn a_no_cors_request_keeps_only_safelisted_headers() {
        let given = pairs(&[
            ("accept", "text/html"),
            ("content-type", "application/json"),
            ("content-type", "text/plain"),
            ("x-custom", "1"),
            ("range", "bytes=0-1"),
        ]);
        assert_eq!(
            filled(Guard::RequestNoCors, given),
            pairs(&[("accept", "text/html"), ("content-type", "text/plain")])
        );
    }

    #[test]
    fn a_page_response_drops_set_cookie_and_an_immutable_list_refuses() {
        let mut list = Vec::new();
        append(
            Guard::Response,
            &mut list,
            "set-cookie".into(),
            "a=b".into(),
        )
        .unwrap();
        append(Guard::Response, &mut list, "x-a".into(), "1".into()).unwrap();
        assert_eq!(list, pairs(&[("x-a", "1")]));
        assert!(set(Guard::Immutable, &mut list, "x-a".into(), "2".into()).is_err());
    }
}

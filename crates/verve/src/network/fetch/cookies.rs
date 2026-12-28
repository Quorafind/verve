//! The realm's cookie jar in a fetch (`docs/cookies.md`): a hop that includes credentials
//! carries the jar's cookies, and the `Set-Cookie` lines of its response are stored.

use boa_engine::{Context, JsObject};

use super::{ResponseHead, with};

/// Adds the jar's `Cookie` header for `url`, unless the request already has one.
pub(super) fn attach(url: &url::Url, headers: &mut Vec<(String, String)>, cx: &Context) {
    let Some(jar) = crate::browser_net::cookie_jar(cx) else {
        return;
    };
    if headers.iter().any(|(name, _)| name == "cookie") {
        return;
    }
    let cookie = jar.header(url);
    if !cookie.is_empty() {
        headers.push(("cookie".to_owned(), cookie));
    }
}

/// Stores the `Set-Cookie` lines of this hop's response, when the hop includes credentials:
/// before the same-origin policy looks at it, so a response the page may not read still sets
/// its cookies, as the standard and Chromium have it.
pub(super) fn keep(fetch: &JsObject, head: &ResponseHead, cx: &Context) {
    let Some(jar) = crate::browser_net::cookie_jar(cx) else {
        return;
    };
    let Some(url) = with(fetch, |f| f.hop.credentials().then(|| f.hop.url.clone())) else {
        return;
    };
    for (_, line) in head.headers.iter().filter(|(name, _)| name == "set-cookie") {
        jar.store(&url, line);
    }
}

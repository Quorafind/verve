//! HTTP authentication of a page's request, as the Fetch standard and Chromium do it: a URL's
//! credentials (an `XMLHttpRequest`'s `open()` user and password become them) are not sent at
//! first; a `401` that challenges a request including credentials sends it again with them, as
//! `Authorization: Basic`. The credentials that worked are kept for their origin and directory,
//! and a later request under it carries them from the start, as Chromium's cache has it.
//!
//! Only `Basic` is spoken, and nobody is prompted: a `401` without URL credentials is the
//! response.

use boa_engine::{Context, JsObject};

use super::{ResponseHead, with};
use crate::network::cors::Tainting;

/// A user and password, percent-decoded.
pub(super) type Credentials = (String, String);

/// Takes the credentials out of `url`, if it has any.
pub(super) fn of_url(url: &mut url::Url) -> Option<Credentials> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let decode =
        |text: &str| String::from_utf8_lossy(&crate::encoding::percent_decode(text)).into_owned();
    let credentials = (
        decode(url.username()),
        decode(url.password().unwrap_or_default()),
    );
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Some(credentials)
}

/// The kept credentials, for the realm: origin, directory, user and password.
#[derive(Default)]
pub(crate) struct Cache(Vec<(String, String, Credentials)>);

/// The directory of `url`'s path, which the credentials that worked for it hold for.
fn directory(url: &url::Url) -> String {
    let path = url.path();
    path[..=path.rfind('/').unwrap_or(0)].to_owned()
}

/// Adds the `Authorization` a page's hop goes with, unless it has one: the URL's credentials
/// once a `401` asked for them, else those kept for the hop's address.
pub(super) fn attach(
    fetch: &JsObject,
    url: &url::Url,
    headers: &mut Vec<(String, String)>,
    cx: &Context,
) {
    if headers.iter().any(|(name, _)| name == "authorization") {
        return;
    }
    let (asked, given, page) = with(fetch, |f| {
        (
            f.hop.authenticating,
            f.hop.auth.clone(),
            f.hop.cors.is_some() && f.hop.credentials(),
        )
    });
    if !page {
        return;
    }
    let credentials = match given {
        Some(given) if asked => Some(given),
        Some(_) => None,
        None => {
            let origin = url.origin().ascii_serialization();
            let path = url.path();
            let shared = crate::shared(cx);
            let state = shared.browser.borrow();
            state
                .auth
                .0
                .iter()
                .rev()
                .find(|(o, dir, _)| *o == origin && path.starts_with(dir.as_str()))
                .map(|(_, _, credentials)| credentials.clone())
        }
    };
    if let Some((user, password)) = credentials {
        let token = crate::encoding::base64(format!("{user}:{password}").as_bytes(), false);
        headers.push(("authorization".to_owned(), format!("Basic {token}")));
    }
}

/// Whether a `401` this hop had is to be answered with its URL's credentials: a page's request
/// that includes credentials and is no CORS request, challenged for `Basic`, not answered yet.
/// The hop is then sent again.
pub(super) fn again(fetch: &JsObject, head: &ResponseHead) -> bool {
    if head.status != 401 {
        return false;
    }
    let basic = head.headers.iter().any(|(name, value)| {
        name == "www-authenticate"
            && value
                .trim_start()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("basic"))
    });
    with(fetch, |f| {
        let hop = &mut f.hop;
        let page = hop
            .cors
            .as_ref()
            .is_some_and(|cors| cors.tainting != Tainting::Cors);
        let again = basic && page && hop.credentials() && hop.auth.is_some() && !hop.authenticating;
        if again {
            hop.authenticating = true;
            hop.sends += 1;
            hop.retried = false;
        }
        again
    })
}

/// Keeps the credentials an answered `401` asked for, once they worked.
pub(super) fn remember(fetch: &JsObject, head: &ResponseHead, cx: &Context) {
    if head.status == 401 {
        return;
    }
    let worked = with(fetch, |f| {
        let hop = &f.hop;
        let credentials = hop.auth.clone().filter(|_| hop.authenticating)?;
        Some((
            hop.url.origin().ascii_serialization(),
            directory(&hop.url),
            credentials,
        ))
    });
    if let Some((origin, dir, credentials)) = worked {
        let shared = crate::shared(cx);
        let mut state = shared.browser.borrow_mut();
        state
            .auth
            .0
            .retain(|(o, d, _)| !(*o == origin && *d == dir));
        state.auth.0.push((origin, dir, credentials));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_urls_credentials_are_taken_out_and_decoded() {
        let mut url = url::Url::parse("http://us%20er:p%3Ass@a.test/x/y?z").unwrap();
        assert_eq!(of_url(&mut url), Some(("us er".into(), "p:ss".into())));
        assert_eq!(url.as_str(), "http://a.test/x/y?z");
        assert_eq!(of_url(&mut url), None);
        assert_eq!(directory(&url), "/x/");
    }
}

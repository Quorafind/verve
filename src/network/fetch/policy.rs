//! The same-origin policy's part in a page's fetch (`docs/cors.md`): the preflight a hop
//! sends first and its answer, a redirect the policy refuses, and the refusal itself.

use boa_engine::{Context, JsObject, JsResult, JsValue};

use super::{ResponseHead, drain, end_with, send, watch, with};
use crate::browser_net::NetError;
use crate::native::{invoke, js_text};

/// The same-origin policy refused the request: the console says why, as Chromium's does, and
/// the page gets only what Chromium's gets, `TypeError: Failed to fetch`.
pub(super) fn blocked(fetch: &JsObject, message: &str, cx: &mut Context) {
    if with(fetch, |f| f.hop.done) {
        return;
    }
    let console = crate::native::global(cx, "console").unwrap_or_default();
    let _ = invoke(&console, "error", &[js_text(message)], cx);
    watch(fetch, cx, |gate| gate.failed(NetError::from_code(-2)));
    let reason = crate::native::construct_global(cx, "TypeError", &[js_text("Failed to fetch")])
        .map(JsValue::from)
        .unwrap_or_default();
    end_with(fetch, reason, cx);
}

/// The same-origin policy refused a request before it began (one the host would answer
/// itself): the console says why, and the page gets `TypeError: Failed to fetch`.
pub(super) fn refuse(
    message: &str,
    resolvers: &boa_engine::builtins::promise::ResolvingFunctions,
    cx: &mut Context,
) {
    let console = crate::native::global(cx, "console").unwrap_or_default();
    let _ = invoke(&console, "error", &[js_text(message)], cx);
    let reason = crate::native::construct_global(cx, "TypeError", &[js_text("Failed to fetch")])
        .map(JsValue::from)
        .unwrap_or_default();
    let _ = resolvers.reject.call(&JsValue::undefined(), &[reason], cx);
}

/// Whether the same-origin policy lets the request follow a redirect to `location`: the
/// console's message when it does not.
pub(super) fn cors_redirect(fetch: &JsObject, location: &str) -> Option<String> {
    with(fetch, |f| {
        let hop = &mut f.hop;
        let next = hop.url.join(location).ok()?;
        let cors = hop.cors.as_mut()?;
        cors.redirect(&hop.url, &next).err()
    })
}

/// The headers of the CORS preflight this hop needs before it goes, if it needs one now.
pub(super) fn preflight_of(fetch: &JsObject, cx: &mut Context) -> Option<Vec<(String, String)>> {
    let (cors, url, method, headers) = with(fetch, |f| {
        let hop = &f.hop;
        let cors = hop.cors.clone()?;
        let done = hop.preflighted == Some(hop.redirects);
        (!done).then(|| {
            (
                cors,
                hop.url.clone(),
                hop.method.clone(),
                hop.headers.clone(),
            )
        })
    })?;
    let shared = crate::shared(cx);
    let mut network = shared.network.borrow_mut();
    cors.preflight(&url, &method, &headers, &mut network.preflights)
}

/// The preflight answered: the request goes now, or the policy refuses it.
pub(super) fn preflighted(
    fetch: &JsObject,
    message: &JsValue,
    head: &ResponseHead,
    cx: &mut Context,
) -> JsResult<()> {
    drain(message, cx)?;
    let asked = with(fetch, |f| {
        let hop = &mut f.hop;
        hop.preflight = false;
        hop.preflighted = Some(hop.redirects);
        hop.sends += 1;
        let cors = hop.cors.clone()?;
        Some((
            cors,
            hop.url.clone(),
            hop.method.clone(),
            hop.headers.clone(),
        ))
    });
    let Some((cors, url, method, headers)) = asked else {
        return Ok(());
    };
    let verdict = {
        let shared = crate::shared(cx);
        let mut network = shared.network.borrow_mut();
        let answer = (head.status, head.headers.as_slice());
        cors.preflighted(&url, (&method, &headers), answer, &mut network.preflights)
    };
    match verdict {
        Ok(()) => send(fetch, cx),
        Err(refusal) => blocked(fetch, &refusal, cx),
    }
    Ok(())
}

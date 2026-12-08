//! The connections `fetch` sends on: the agent that keeps them alive between requests, and the
//! one retry a request gets when the connection it was given back from the pool turns out to be
//! closed, as Chromium retries one: the server hung up on an idle connection just as it was
//! reused, and never saw the request.

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};

use super::with;
use crate::native::{arg, get, hidden, invoke, js_text};

/// How long an idle kept-alive connection is kept.
const IDLE_MS: u32 = 4_000;

/// The errors of a connection that was closed under a request before any answer came.
const CLOSED: [&str; 3] = ["ECONNRESET", "EPIPE", "ECONNABORTED"];

/// The agent `fetch` keeps per module: kept-alive connections, closed after [`IDLE_MS`] unused.
pub(super) fn agent(module: &JsValue, cx: &mut Context) -> JsResult<JsValue> {
    // A synchronous request's beat hears only the connections made in it: none from the pool.
    let lone = crate::network::focus::focused(cx);
    let kept = get(module, "__fetchAgent", cx)?;
    if kept.is_object() && !lone {
        return Ok(kept);
    }
    let class = get(module, "Agent", cx)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("Agent"))?;
    let options = JsObject::with_null_proto_in(cx.heap_mut());
    options.set(js_string!("keepAlive"), !lone, false, cx)?;
    let agent = class.construct(&[options.into()], None, cx)?;
    // Undici's proxy rules: the realm's proxy, `HTTP_PROXY` standing in for `HTTPS_PROXY`.
    hidden(&agent, js_string!("__proxyRealm"), js_text("fetch"), cx)?;
    let agent: JsValue = agent.into();
    let free = crate::native::function(cx, "", 1, |_, args, cx| {
        let socket = arg(args, 0);
        if !get(&socket, "__fetchIdle", cx)?.to_boolean() {
            if let Some(target) = socket.as_object() {
                hidden(&target, js_string!("__fetchIdle"), true, cx)?;
            }
            let idle = crate::native::function(cx, "", 0, |this, _, cx| {
                // Still in the pool, unused: closed. One back at work keeps going.
                if get(this, "__httpRequest", cx)?.is_undefined() {
                    invoke(this, "destroy", &[], cx)?;
                }
                Ok(JsValue::undefined())
            });
            invoke(&socket, "on", &[js_text("timeout"), idle.into()], cx)?;
        }
        invoke(&socket, "setTimeout", &[IDLE_MS.into()], cx)?;
        Ok(JsValue::undefined())
    });
    invoke(&agent, "on", &[js_text("free"), free.into()], cx)?;
    if let Some(target) = module.as_object().filter(|_| !lone) {
        hidden(&target, js_string!("__fetchAgent"), agent.clone(), cx)?;
    }
    Ok(agent)
}

/// `wire`'s names as a page's request sends them: as the page gave them (`spelled`), and the
/// browser's own as Chromium writes them, each word capitalised. Lower-cased elsewhere.
pub(super) fn spelled(
    wire: &[(String, String)],
    spelled: Option<&[String]>,
) -> Vec<(String, String)> {
    let Some(spelled) = spelled else {
        return wire.to_vec();
    };
    let chromium = |name: &str| {
        name.split('-')
            .map(|word| {
                let mut chars = word.chars();
                chars.next().map_or(String::new(), |first| {
                    first.to_ascii_uppercase().to_string() + chars.as_str()
                })
            })
            .collect::<Vec<_>>()
            .join("-")
    };
    wire.iter()
        .map(|(name, value)| {
            let given = spelled.iter().find(|s| s.eq_ignore_ascii_case(name));
            (
                given.cloned().unwrap_or_else(|| chromium(name)),
                value.clone(),
            )
        })
        .collect()
}

/// `headers` as the object `http.request` is given holds them: a name given twice is one header,
/// at the place of its first, with the value of its last.
pub(super) fn merged(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        match kept.iter_mut().find(|(known, _)| *known == name) {
            Some(held) => held.1 = value,
            None => kept.push((name, value)),
        }
    }
    kept
}

/// The request to send again when `error` closed the reused connection it went on before any
/// answer came: once per hop. `None` when it is the fetch's failure.
pub(super) fn retry(
    fetch: &JsObject,
    error: &JsValue,
    cx: &mut Context,
) -> JsResult<Option<Vec<(String, String)>>> {
    let code = crate::print(&get(error, "code", cx)?);
    if !CLOSED.contains(&code.as_str()) {
        return Ok(None);
    }
    Ok(with(fetch, |f| {
        let again = f.hop.reused && !f.hop.retried && f.message.is_undefined();
        f.hop.retried |= again;
        again.then(|| f.hop.wire.clone())
    }))
}

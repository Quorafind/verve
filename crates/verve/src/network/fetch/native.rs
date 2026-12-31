//! The realm's own HTTP client: the node `http`/`https` modules, their pooled agent, and the
//! listeners that read a response back into the fetch. Built only when the build carries one of
//! those (`node` or `native-http`); without them `fetch` has no client to fall back to and
//! [`super::dispatch`] refuses a hop that no transport carried.

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};

use super::{
    Source, agent as http_agent, answered, chosen_route, fail, plain_error, stale, wire_header,
    with,
};
use crate::browser_net::{ResponseHead, Route};
use crate::native::{arg, closure, get, hidden, invoke, js_text, list_of, text_of};

/// How long an idle kept-alive connection is kept.
const IDLE_MS: u32 = 4_000;

/// The errors of a connection that was closed under a request before any answer came.
const CLOSED: [&str; 3] = ["ECONNRESET", "EPIPE", "ECONNABORTED"];

type Listener = fn(&JsValue, &[JsValue], &(HeapObj, u32), &mut Context) -> JsResult<JsValue>;

/// The agent `fetch` keeps per module: kept-alive connections, closed after [`IDLE_MS`] unused.
fn agent(module: &JsValue, cx: &mut Context) -> JsResult<JsValue> {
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

/// The request to send again when `error` closed the reused connection it went on before any
/// answer came: once per hop. `None` when it is the fetch's failure.
fn retry(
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

/// Puts the request on the realm's own client: `http.request` or `https.request`, the agent's
/// pool, and the listeners that read the answer.
pub(super) fn dispatch(
    fetch: &JsObject,
    wire: Vec<(String, String)>,
    cx: &mut Context,
) -> JsResult<()> {
    let (url, (method, body), hop) = with(fetch, |f| {
        (f.hop.url.clone(), f.hop.outgoing(), f.hop.sends)
    });
    let https = url.scheme() == "https";
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });
    let module = crate::modules::node_module(cx, if https { "https" } else { "http" })?;
    let agent = agent(&module, cx)?;
    let options = JsObject::with_null_proto_in(cx.heap_mut());
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let headers = with(fetch, |f| {
        http_agent::spelled(&wire, f.hop.spelled.as_deref())
    });
    let headers = header_object(&headers, cx)?;
    for (key, value) in [
        ("protocol", js_text(&format!("{}:", url.scheme()))),
        ("hostname", js_text(&host)),
        ("port", port.into()),
        ("path", js_text(if path.is_empty() { "/" } else { path })),
        ("method", js_text(&method)),
        ("__exactMethod", true.into()),
        ("__exactHeaders", true.into()),
        (
            "insecureHTTPParser",
            crate::browser_net::web_page(cx).into(),
        ),
        ("agent", agent),
        ("headers", headers.into()),
    ] {
        options.set(JsString::from(key), value, false, cx)?;
    }
    set_route(fetch, &options, &url, cx)?;
    let request = invoke(&module, "request", &[options.into()], cx)?;
    with(fetch, |f| {
        f.request = HeapVal::from_js_value(request.clone());
        f.message = HeapVal::undefined();
        f.hop.ticket = None;
    });
    for (event, listener) in [
        ("response", on_response as Listener),
        ("error", on_request_error),
    ] {
        let listener = closure(
            cx,
            "",
            1,
            listener,
            (HeapObj::from_js_object(fetch.clone()), hop),
        );
        invoke(&request, "on", &[js_text(event), listener.into()], cx)?;
    }
    let reused = get(&request, "reusedSocket", cx)?.to_boolean();
    with(fetch, |f| (f.hop.wire, f.hop.reused) = (wire, reused));
    // A connection from the pool is in use again: its idle timer stops.
    if reused {
        let socket = get(&request, "socket", cx)?;
        invoke(&socket, "setTimeout", &[0.into()], cx)?;
    }
    let end = match body {
        Some(bytes) => vec![crate::encoding::make_buffer(cx, bytes)?],
        None => Vec::new(),
    };
    invoke(&request, "end", &end, cx)?;
    Ok(())
}

/// Puts the route the host chose for this hop on the request's options: a proxy of its own, or
/// the direct connection. Without a host, or when it leaves the route to the realm, the agent's
/// configuration decides.
fn set_route(
    fetch: &JsObject,
    options: &JsObject,
    url: &url::Url,
    cx: &mut Context,
) -> JsResult<()> {
    match chosen_route(fetch, url) {
        Route::Realm => {}
        Route::Direct => crate::network::proxy::direct(options, cx)?,
        Route::Via { host, port } => {
            let tunnel = url.scheme() == "https";
            crate::network::proxy::via(options, (host, port), tunnel, cx)?;
        }
        Route::Unsupported(message) => {
            return Err(crate::native::coded_error(
                cx,
                &message,
                "ERR_PROXY_INVALID_CONFIG",
            ));
        }
    }
    Ok(())
}

/// The headers as the plain object `http.request` takes.
fn header_object(list: &[(String, String)], cx: &mut Context) -> JsResult<JsObject> {
    let headers = JsObject::with_null_proto_in(cx.heap_mut());
    for (name, value) in list {
        headers.set(JsString::from(name.as_str()), js_text(value), false, cx)?;
    }
    Ok(headers)
}

fn on_request_error(
    _: &JsValue,
    args: &[JsValue],
    (fetch, hop): &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    if !stale(fetch, *hop) {
        if let Some(wire) = retry(fetch, &arg(args, 0), cx)? {
            super::dispatch(fetch, wire, cx)?;
            return Ok(JsValue::undefined());
        }
        let cause = undici_cause(arg(args, 0), cx)?;
        fail(fetch, cause, cx);
    }
    Ok(JsValue::undefined())
}

fn on_response(
    _: &JsValue,
    args: &[JsValue],
    (fetch, hop): &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    let message = arg(args, 0);
    let source = Source::Message(message.clone());
    if stale(fetch, *hop) {
        source.drain(cx)?;
        return Ok(JsValue::undefined());
    }
    let status = get(&message, "statusCode", cx)?.as_number().unwrap_or(0.) as u16;
    let status_text = get(&message, "statusMessage", cx)?;
    let status_text = if status_text.is_undefined() {
        String::new()
    } else {
        text_of(&status_text, cx)?
    };
    let mut headers = Vec::new();
    for pair in list_of(&get(&message, "rawHeaders", cx)?, cx)?
        .as_chunks::<2>()
        .0
    {
        let (name, value) = (text_of(&pair[0], cx)?, text_of(&pair[1], cx)?);
        headers.push(wire_header(&(name, value)));
    }
    let head = ResponseHead {
        status,
        status_text,
        headers,
    };
    answered(fetch, *hop, source, head, cx)?;
    Ok(JsValue::undefined())
}

/// A proxy's refusal to tunnel, as undici's `ProxyAgent` reports it; any other error as it is.
fn undici_cause(error: JsValue, cx: &mut Context) -> JsResult<JsValue> {
    if crate::print(&get(&error, "code", cx)?) != "ERR_PROXY_TUNNEL" {
        return Ok(error);
    }
    let status = crate::print(&get(&error, "statusCode", cx)?);
    let message = format!("Proxy response ({status}) !== 200 when HTTP Tunneling");
    let cause = plain_error(cx, &message, Some("UND_ERR_ABORTED"));
    crate::network::tcp::put(&cause, "name", js_text("RequestAbortedError"), cx)?;
    crate::network::tcp::put(&cause, "cause", error, cx)?;
    Ok(cause)
}

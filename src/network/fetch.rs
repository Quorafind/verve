//! `fetch`, on the realm's own HTTP client. A request goes out through `http.request` or
//! `https.request` — the same reactor, TLS, keepalive pooling and outbound
//! [`Permissions`](crate::Permissions) as Node's modules — so an embedder grants a host once and
//! both paths obey it. Nothing waits: the reactor's events reach the realm on the host's beat
//! ([`crate::Runtime::run_due`] and friends), as the `http` module's do, and `fetch` listens to
//! the `ClientRequest` and `IncomingMessage` they drive.
//!
//! The response's body is a `ReadableStream` fed as the bytes arrive, not when they have all
//! come: an SSE reply is read event by event (`body.pipeThrough(new TextDecoderStream())`). Its
//! queue holds one chunk; while it is full the message is paused, which pauses the socket, so a
//! reader that stops reading stops the network too. `content-encoding` (`gzip`, `deflate`,
//! `br`) is undone on the way, chunk by chunk.
//!
//! What undici does, this does: a host the permissions refuse, a name that does not resolve or a
//! connection refused rejects with `TypeError: fetch failed`, its `cause` the error underneath;
//! redirects are followed (up to 20), returned (`manual`) or refused (`error`), with the method,
//! body and credentials changed as the standard says; an `AbortSignal` rejects the response or
//! errors its body with the signal's `reason`, and closes the connection. A request body that is
//! a stream is read whole before sending. `data:` and `blob:` addresses are answered without any
//! network.
//!
//! A realm whose host set a [`BrowserNet`](crate::browser_net::BrowserNet) has each request shown
//! to it: it may answer the address itself, change the request before it is sent or the
//! response head when it is back, and is told how the request ends. Without one nothing here
//! changes.

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsString, JsValue,
    builtins::promise::ResolvingFunctions,
    heap::{HeapObj, HeapVal},
    js_string,
};
use boa_heap::Trace;
use std::io::Write;
use std::rc::Rc;

use super::cors::{Cors, Tainting};
use crate::browser_net::{
    BrowserNet, Decision, Gate, NetError, NetEvent, RequestHead, ResourceType, ResponseDecision,
    ResponseHead, Route, fresh_id, gate,
};
use crate::fetch::{Fetched, FetchedBody, OutgoingBody};
use crate::native::{HeapResolvers, arg, closure, get, invoke, js_text, list_of, object, text_of};
use crate::streams::{error_value, pending, reject, when};

mod agent;
pub(crate) mod auth;
mod cookies;
mod local;
mod policy;
mod referrer;

use policy::{blocked, cors_redirect, preflight_of, preflighted};

/// The most redirects one fetch follows, as the standard says.
const MAX_REDIRECTS: u32 = 20;

/// The global `fetch`.
pub(crate) fn create(context: &mut Context) -> JsObject {
    crate::native::function(context, "fetch", 1, |_, args, cx| {
        let how = InternalFetch::of_realm(cx);
        Ok(fetch_internal(cx, &arg(args, 0), &arg(args, 1), how).into())
    })
}

/// How a fetch the host makes differs from the global one a script calls.
pub struct InternalFetch {
    /// The hook it asks about the request; `None` fetches as a realm with no
    /// [`BrowserNet`] does.
    pub net: Option<Rc<dyn BrowserNet>>,
    /// What the request is for, as the hook is told.
    pub resource_type: ResourceType,
    /// The origin of the page that makes it.
    pub initiator: Option<String>,
    /// The web page whose script or document makes it: with one, the same-origin policy holds
    /// (`docs/cors.md`). `None` for Node's `fetch`, a host's own requests and a page without
    /// web security.
    pub client: Option<PageClient>,
}

/// The web page a request is made for.
#[derive(Clone, Debug)]
pub struct PageClient {
    /// Its origin, written (`null` for an opaque one).
    pub origin: String,
    /// What asks, as the console names it: `fetch`, `XMLHttpRequest`, `script`, `font`...
    pub what: &'static str,
    /// A cross-origin request is preflighted even when simple (the standard's
    /// use-CORS-preflight flag): an `XMLHttpRequest` whose `upload` has a listener.
    pub preflight: bool,
    /// The page's address, which its requests are referred from (`Referer`); empty for none.
    pub referrer: String,
}

impl InternalFetch {
    /// What the realm's own `fetch` is: asked of the realm's hook, as an `xhr`.
    pub fn of_realm(cx: &Context) -> Self {
        Self {
            net: crate::browser_net::runtime_net(cx),
            resource_type: ResourceType::Xhr,
            initiator: None,
            client: crate::browser_net::page_client(cx),
        }
    }
}

/// `fetch(input, init)` for the host: the global `fetch`, with the hook, the resource type and
/// the initiator the caller gives instead of the realm's. Answers the promise of the response;
/// nothing is thrown, every failure, even a bad argument, is the promise's.
pub fn fetch_internal(
    context: &mut Context,
    input: &JsValue,
    init: &JsValue,
    how: InternalFetch,
) -> JsObject {
    let (promise, resolvers) = pending(context);
    if let Err(error) = begin(input, init, &resolvers, how, context) {
        let reason = error_value(error, context);
        reject(&resolvers, reason, context);
    }
    promise
}

// ─── One fetch ──────────────────────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Redirect {
    Follow,
    Manual,
    Error,
}

/// What the request is now: the redirects followed may have changed every part of it.
struct Hop {
    url: url::Url,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    redirect: Redirect,
    /// Redirects followed so far.
    redirects: u32,
    /// Which request's events are current: grows with each redirect and each preflight
    /// answered, so a late event of an earlier request is ignored.
    sends: u32,
    /// The request out now is the CORS preflight of this hop's.
    preflight: bool,
    /// The redirect count at which this request's preflight was answered: the hop goes.
    preflighted: Option<u32>,
    /// Answered and read to the end, failed, cancelled or aborted: nothing more to do.
    done: bool,
    /// The message is paused because the body's queue is full.
    paused: bool,
    decoders: Vec<Decoder>,
    /// The same-origin policy, for a page's request.
    cors: Option<Cors>,
    /// Its credentials mode is `omit`.
    omit: bool,
    /// The request as it last went on the wire, on a connection from the pool (`reused`); it
    /// is sent once more if that connection was closed under it ([`agent::retry`]).
    wire: Vec<(String, String)>,
    reused: bool,
    retried: bool,
    /// For a page's request, how its headers' names were given: they go out so, and the
    /// browser's own as Chromium writes them ([`agent::spelled`]).
    spelled: Option<Vec<String>>,
    /// For a page's request, what its `Referer` is decided by at each hop.
    referrer: Option<referrer::Referrer>,
    /// The credentials its URL had, taken out of it, and whether a `401` asked for them: the
    /// hop then goes with them ([`auth`]).
    auth: Option<auth::Credentials>,
    authenticating: bool,
}

impl Hop {
    /// Whether this hop carries cookies and keeps those its response sets: a page's request as
    /// its policy says, any other unless its mode is `omit`, a preflight never.
    fn credentials(&self) -> bool {
        !self.preflight && self.cors.as_ref().map_or(!self.omit, Cors::credentials)
    }
}
#[derive(Trace, JsData)]
struct Fetch {
    /// The response promise's, until it settles.
    resolvers: Option<HeapResolvers>,
    signal: HeapVal,
    on_abort: HeapVal,
    /// This hop's `ClientRequest` and, once it answered, its `IncomingMessage`.
    request: HeapVal,
    message: HeapVal,
    /// The response's body, once there is a response with one.
    stream: Option<HeapObj>,
    #[boa_heap(ignore)]
    hop: Hop,
    /// The host's watch over the request, when the realm has a hook.
    #[boa_heap(ignore)]
    gate: Option<Gate>,
}

fn with<R>(fetch: &JsObject, f: impl FnOnce(&mut Fetch) -> R) -> R {
    f(&mut fetch.downcast_mut::<Fetch>().expect("a fetch"))
}

fn begin(
    input: &JsValue,
    init: &JsValue,
    resolvers: &ResolvingFunctions,
    how: InternalFetch,
    cx: &mut Context,
) -> JsResult<()> {
    let allow_credentials = how
        .client
        .as_ref()
        .is_some_and(|c| c.what == "XMLHttpRequest");
    let outgoing = crate::fetch::outgoing(input, init, allow_credentials, cx)?;
    let signal = outgoing.signal.clone();
    if get(&signal, "aborted", cx)?.to_boolean() {
        let reason = get(&signal, "reason", cx)?;
        if let OutgoingBody::Stream(stream) = &outgoing.body {
            let _ = crate::streams::cancel_stream(cx, stream, reason.clone());
        }
        reject(resolvers, reason, cx);
        return Ok(());
    }
    let mut url = url::Url::parse(&outgoing.url)
        .map_err(|_| crate::native::type_error(format!("Invalid URL: {}", outgoing.url)))?;
    let credentials = auth::of_url(&mut url);
    let referrer = how.client.as_ref().and_then(|client| {
        referrer::Referrer::of(
            &outgoing.referrer,
            &outgoing.referrer_policy,
            &client.referrer,
        )
    });
    let mut head = request_head(&outgoing, &url, how.resource_type, how.initiator.clone());
    head.referrer = referrer
        .as_ref()
        .and_then(|r| r.header(&url))
        .unwrap_or_default();
    if let Some(net) = how.net.clone().filter(|net| net.custom(&url)) {
        // A page's request: the same-origin policy decides before the host is asked.
        let opaque = match &how.client {
            Some(client) => {
                let follow = !matches!(outgoing.redirect.as_str(), "manual" | "error");
                let mut cors = Cors::new(
                    &client.origin,
                    &outgoing.mode,
                    &outgoing.credentials,
                    follow,
                )
                .asked_by(client.what)
                .forced(client.preflight);
                match cors.custom(&url, &net.cors_schemes()) {
                    Ok(opaque) => opaque,
                    Err(message) => {
                        policy::refuse(&message, resolvers, cx);
                        return Ok(());
                    }
                }
            }
            None => false,
        };
        let body = outgoing.body;
        let answer = (signal, resolvers.clone(), opaque);
        return crate::browser_net::begin_custom(net, head, body, answer, cx);
    }
    let asked = (outgoing.method.as_str(), outgoing.headers.as_slice());
    if local::answered_without_network(asked, &url, how.net.as_ref(), resolvers, cx)? {
        return Ok(());
    }
    let redirect = match outgoing.redirect.as_str() {
        "manual" => Redirect::Manual,
        "error" => Redirect::Error,
        _ => Redirect::Follow,
    };
    let cors = how.client.as_ref().map(|client| {
        let follow = redirect == Redirect::Follow;
        Cors::new(
            &client.origin,
            &outgoing.mode,
            &outgoing.credentials,
            follow,
        )
        .asked_by(client.what)
        .forced(client.preflight)
    });
    let fetch = JsObject::from_proto_and_data_in(
        None,
        Fetch {
            resolvers: Some(HeapResolvers::from_resolvers(resolvers.clone())),
            signal: HeapVal::from_js_value(signal.clone()),
            on_abort: HeapVal::undefined(),
            request: HeapVal::undefined(),
            message: HeapVal::undefined(),
            stream: None,
            hop: Hop {
                url,
                method: outgoing.method,
                headers: outgoing.headers,
                body: None,
                redirect,
                redirects: 0,
                sends: 0,
                preflight: false,
                preflighted: None,
                done: false,
                paused: false,
                decoders: Vec::new(),
                cors,
                omit: outgoing.credentials == "omit",
                wire: Vec::new(),
                reused: false,
                retried: false,
                spelled: crate::browser_net::web_page(cx).then_some(outgoing.spelled),
                referrer,
                auth: credentials,
                authenticating: false,
            },
            gate: how.net.map(|net| Gate {
                net,
                head,
                response: None,
            }),
        },
        cx.heap_mut(),
    );
    if signal.is_object() {
        let listener: JsValue =
            closure(cx, "", 1, on_abort, HeapObj::from_js_object(fetch.clone())).into();
        invoke(
            &signal,
            "addEventListener",
            &[js_text("abort"), listener.clone()],
            cx,
        )?;
        with(&fetch, |f| f.on_abort = HeapVal::from_js_value(listener));
    }
    match outgoing.body {
        OutgoingBody::None => send(&fetch, cx),
        OutgoingBody::Bytes(bytes) => {
            with(&fetch, |f| f.hop.body = Some(bytes));
            send(&fetch, cx);
        }
        OutgoingBody::Stream(stream) => {
            let bytes = crate::fetch::read_stream(&stream, cx)?;
            when(
                cx,
                bytes,
                HeapObj::from_js_object(fetch),
                |fetch, bytes, cx| {
                    let fetch = &fetch.to_js_object();
                    let bytes = crate::encoding::bytes_of(&bytes, cx)?.unwrap_or_default();
                    with(fetch, |f| f.hop.body = Some(bytes));
                    if !with(fetch, |f| f.hop.done) {
                        send(fetch, cx);
                    }
                    Ok(JsValue::undefined())
                },
                |fetch, reason, cx| {
                    fail(&fetch.to_js_object(), reason, cx);
                    Ok(JsValue::undefined())
                },
            )?;
        }
    }
    Ok(())
}

/// The request as the host sees it.
fn request_head(
    outgoing: &crate::fetch::Outgoing,
    url: &url::Url,
    resource_type: ResourceType,
    initiator: Option<String>,
) -> RequestHead {
    RequestHead {
        id: fresh_id(),
        method: outgoing.method.clone(),
        url: url.to_string(),
        headers: outgoing.headers.clone(),
        resource_type,
        referrer: String::new(),
        initiator,
        credentials: outgoing.credentials != "omit",
    }
}

/// Sends this hop's request; whatever stops it from going out fails the fetch.
fn send(fetch: &JsObject, cx: &mut Context) {
    if let Err(error) = start(fetch, cx) {
        let cause = error_value(error, cx);
        fail(fetch, cause, cx);
    }
}

fn start(fetch: &JsObject, cx: &mut Context) -> JsResult<()> {
    if with(fetch, |f| {
        f.hop.cors.is_some() && policy::is_bad_port(&f.hop.url)
    }) {
        let url = with(fetch, |f| f.hop.url.clone());
        blocked(fetch, &format!("Fetch to '{url}' blocked: unsafe port"), cx);
        return Ok(());
    }
    let policy = with(fetch, |f| {
        let hop = &mut f.hop;
        let cors = hop.cors.as_mut()?;
        Some(cors.enter(&hop.url).map(|()| cors.clone()))
    });
    let cors = match policy {
        Some(Err(message)) => {
            blocked(fetch, &message, cx);
            return Ok(());
        }
        Some(Ok(cors)) => Some(cors),
        None => None,
    };
    let (url, method, mut headers, body, hop) = with(fetch, |f| {
        (
            f.hop.url.clone(),
            f.hop.method.clone(),
            f.hop.headers.clone(),
            f.hop.body.clone(),
            f.hop.sends,
        )
    });
    if let Some(cors) = &cors {
        cors.outgoing(&method, &mut headers);
    }
    // The browser's own `Referer`, for this hop's address: a page may set none.
    let referer = with(fetch, |f| {
        referrer::Referrer::hop(&mut f.hop.referrer, &url)
    });
    headers.retain(|(name, _)| name != "referer");
    if let Some(referer) = referer {
        headers.push(("referer".to_owned(), referer));
    }
    let https = url.scheme() == "https";
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url
        .port_or_known_default()
        .unwrap_or(if https { 443 } else { 80 });
    if !crate::shared(cx)
        .network
        .borrow()
        .permissions
        .allows_outbound(&host, port)
    {
        // Shaped as Node's permission model shapes its refusals.
        let resource = format!("{host}:{port}");
        let message = format!("Verve's permissions do not allow connecting to {resource}");
        let refusal = plain_error(cx, &message, Some("ERR_ACCESS_DENIED"));
        super::tcp::put(&refusal, "permission", js_text("net"), cx)?;
        super::tcp::put(&refusal, "resource", js_text(&resource), cx)?;
        return Err(JsError::from_opaque(refusal));
    }
    // A page's request goes as `navigator.userAgent` says, as a browser's does.
    let agent = with(fetch, |f| f.gate.as_ref().and_then(|g| g.net.user_agent()))
        .or_else(|| crate::browser_net::web_page(cx).then(|| crate::navigator::agent_of(cx)));
    if let Some(mut asked) = preflight_of(fetch, cx) {
        // The network's own request: the host is not asked about it. It is referred as the
        // request it asks for is.
        asked.extend(headers.iter().filter(|(n, _)| n == "referer").cloned());
        with(fetch, |f| f.hop.preflight = true);
        let wire = wire_list(&asked, "OPTIONS", None, agent.as_deref());
        return dispatch(fetch, wire, cx);
    }
    let credentials = with(fetch, |f| f.hop.credentials());
    if credentials {
        cookies::attach(&url, &mut headers, cx);
    }
    auth::attach(fetch, &url, &mut headers, cx);
    let wire = wire_list(&headers, &method, body.as_deref(), agent.as_deref());
    // A request the host watches waits for its say before it is sent.
    let watch = with(fetch, |f| {
        let gate = f.gate.as_mut()?;
        gate.head.url = url.to_string();
        gate.head.method = method;
        gate.head.credentials = credentials;
        gate.head.headers = wire.clone();
        gate.response = None;
        Some((Rc::clone(&gate.net), gate.head.clone()))
    });
    let Some((net, head)) = watch else {
        return dispatch(fetch, wire, cx);
    };
    let waiting = fetch.clone();
    gate::ask_request(cx, &net, (head, body), move |decision, cx| {
        resume(&waiting, hop, decision, cx);
    });
    Ok(())
}

/// The host has decided about this hop's request: it goes out, is refused or goes elsewhere.
fn resume(fetch: &JsObject, hop: u32, decision: Option<Decision>, cx: &mut Context) {
    if stale(fetch, hop) {
        return;
    }
    let sent = match decision {
        Some(Decision::Cancel) => return fail(fetch, gate::blocked(cx), cx),
        Some(Decision::Redirect(to)) => return redirect_to(fetch, &to, cx),
        Some(Decision::Continue(head)) => {
            let headers = crate::browser_net::lowercase(head.headers);
            with(fetch, |f| {
                if let Some(gate) = f.gate.as_mut() {
                    gate.head.headers.clone_from(&headers);
                }
            });
            headers
        }
        None => {
            with(fetch, |f| f.gate.as_ref().map(|g| g.head.headers.clone())).unwrap_or_default()
        }
    };
    match dispatch(fetch, sent, cx) {
        Ok(()) => watch(fetch, cx, Gate::sent),
        Err(error) => {
            let cause = error_value(error, cx);
            fail(fetch, cause, cx);
        }
    }
}

/// The host sent the request to `to` instead: the next hop, as a redirect makes it.
fn redirect_to(fetch: &JsObject, to: &str, cx: &mut Context) {
    let moved = with(fetch, |f| {
        let hop = &mut f.hop;
        let next = url::Url::parse(to).map_err(|_| format!("invalid redirect location '{to}'"))?;
        if !matches!(next.scheme(), "http" | "https") {
            return Err("URL scheme must be a HTTP(S) scheme".to_owned());
        }
        if hop.redirects >= MAX_REDIRECTS {
            return Err("redirect count exceeded".to_owned());
        }
        hop.redirects += 1;
        hop.sends += 1;
        hop.url = next;
        hop.retried = false;
        // The credentials were the address's: the next one has its own, if any.
        hop.auth = auth::of_url(&mut hop.url);
        hop.authenticating = false;
        Ok(())
    });
    match moved {
        Ok(()) => {
            let internal = ResponseHead {
                status: 307,
                status_text: "Internal Redirect".to_owned(),
                headers: vec![("location".to_owned(), to.to_owned())],
            };
            note_redirect(fetch, internal, to, cx);
            send(fetch, cx);
        }
        Err(message) => {
            let cause = plain_error(cx, &message, None);
            fail(fetch, cause, cx);
        }
    }
}

/// Tells the host the request is being sent on to `to`, as `response` said or the host asked.
fn note_redirect(fetch: &JsObject, response: ResponseHead, to: &str, cx: &mut Context) {
    watch(fetch, cx, |gate| gate.redirected(response, to));
}

/// Puts the request on the wire with these headers.
fn dispatch(fetch: &JsObject, wire: Vec<(String, String)>, cx: &mut Context) -> JsResult<()> {
    let (url, method, body, hop) = with(fetch, |f| {
        let preflight = f.hop.preflight;
        (
            f.hop.url.clone(),
            if preflight {
                "OPTIONS".to_owned()
            } else {
                f.hop.method.clone()
            },
            if preflight { None } else { f.hop.body.clone() },
            f.hop.sends,
        )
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
    let agent = agent::agent(&module, cx)?;
    let options = JsObject::with_null_proto_in(cx.heap_mut());
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let headers = with(fetch, |f| agent::spelled(&wire, f.hop.spelled.as_deref()));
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
    let net = with(fetch, |f| f.gate.as_ref().map(|g| Rc::clone(&g.net)));
    let route = net.map_or(Route::Realm, |net| net.proxy(url));
    match route {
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

type Listener = fn(&JsValue, &[JsValue], &(HeapObj, u32), &mut Context) -> JsResult<JsValue>;
type BodyListener = fn(&JsValue, &[JsValue], &HeapObj, &mut Context) -> JsResult<JsValue>;

/// The request's headers as `http.request` takes them, with what undici adds when they are not
/// there: `accept`, `accept-language`, `accept-encoding` (what this module decodes),
/// `user-agent` (the host's, else `Verve`), and the body's `content-length`. A name sent twice
/// is joined.
fn wire_list(
    list: &[(String, String)],
    method: &str,
    body: Option<&[u8]>,
    agent: Option<&str>,
) -> Vec<(String, String)> {
    let mut joined: Vec<(String, String)> = Vec::new();
    for (name, value) in list {
        match joined.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) => {
                old.push_str(", ");
                old.push_str(value);
            }
            None => joined.push((name.clone(), value.clone())),
        }
    }
    let length = match body {
        Some(bytes) => Some(bytes.len()),
        None if matches!(method, "POST" | "PUT" | "PATCH") => Some(0),
        None => None,
    };
    let defaults = [
        ("accept", Some("*/*".to_owned())),
        ("accept-language", Some("*".to_owned())),
        ("sec-fetch-mode", Some("cors".to_owned())),
        ("user-agent", Some(agent.unwrap_or("Verve").to_owned())),
        ("accept-encoding", Some("gzip, deflate, br".to_owned())),
        ("content-length", length.map(|n| n.to_string())),
    ];
    for (name, value) in defaults {
        if let Some(value) = value
            && !joined.iter().any(|(n, _)| n == name)
        {
            joined.push((name.to_owned(), value));
        }
    }
    joined
}

/// The headers as the plain object `http.request` takes.
fn header_object(list: &[(String, String)], cx: &mut Context) -> JsResult<JsObject> {
    let headers = JsObject::with_null_proto_in(cx.heap_mut());
    for (name, value) in list {
        headers.set(JsString::from(name.as_str()), js_text(value), false, cx)?;
    }
    Ok(headers)
}

/// A `Location` value, a byte string, read as UTF-8 when its bytes are, as undici and Chromium
/// read one.
fn utf8_location(value: &str) -> String {
    let bytes: Option<Vec<u8>> = value.chars().map(|c| u8::try_from(c).ok()).collect();
    bytes
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| value.to_owned())
}

/// Whether a listener belongs to a hop the fetch has moved past, or to a fetch already over.
fn stale(fetch: &JsObject, hop: u32) -> bool {
    with(fetch, |f| f.hop.done || f.hop.sends != hop)
}

fn on_request_error(
    _: &JsValue,
    args: &[JsValue],
    (fetch, hop): &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    if !stale(fetch, *hop) {
        if let Some(wire) = agent::retry(fetch, &arg(args, 0), cx)? {
            dispatch(fetch, wire, cx)?;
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
    if stale(fetch, *hop) {
        drain(&message, cx)?;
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
    for pair in list_of(&get(&message, "rawHeaders", cx)?, cx)?.chunks_exact(2) {
        headers.push((
            text_of(&pair[0], cx)?.to_ascii_lowercase(),
            // Only HTTP white space: a `\x0b` or `\x0c` is part of the value.
            text_of(&pair[1], cx)?
                .trim_matches([' ', '\t', '\r', '\n'])
                .to_owned(),
        ));
    }
    let head = ResponseHead {
        status,
        status_text,
        headers,
    };
    if with(fetch, |f| f.hop.preflight) {
        preflighted(fetch, &message, &head, cx)?;
        return Ok(JsValue::undefined());
    }
    let watch = with(fetch, |f| {
        f.gate.as_ref().map(|g| (Rc::clone(&g.net), g.head.clone()))
    });
    let Some((net, request)) = watch else {
        proceed(fetch, &message, head, cx)?;
        return Ok(JsValue::undefined());
    };
    // The host sees the head first, and the message waits unread meanwhile.
    let (waiting, hop) = ((fetch.clone(), message, head.clone()), *hop);
    gate::ask_response(cx, &net, &request, head, move |decision, cx| {
        let (fetch, message, original) = waiting;
        host_decided(&fetch, hop, message, original, decision, cx);
    });
    Ok(JsValue::undefined())
}

/// The host has decided about a response head: it goes on, as it was or changed, or the request
/// is refused.
fn host_decided(
    fetch: &JsObject,
    hop: u32,
    message: JsValue,
    original: ResponseHead,
    decision: Option<ResponseDecision>,
    cx: &mut Context,
) {
    let outcome = if stale(fetch, hop) {
        drain(&message, cx)
    } else {
        match decision {
            Some(ResponseDecision::Cancel) => {
                let blocked = gate::blocked(cx);
                drain(&message, cx).map(|()| fail(fetch, blocked, cx))
            }
            Some(ResponseDecision::Continue(head)) => {
                let headers = crate::browser_net::lowercase(head.headers);
                proceed(fetch, &message, ResponseHead { headers, ..head }, cx)
            }
            None => proceed(fetch, &message, original, cx),
        }
    };
    if let Err(error) = outcome {
        let cause = error_value(error, cx);
        fail(fetch, cause, cx);
    }
}

/// The response head is settled: a redirect is followed, returned or refused, anything else is
/// the response.
fn proceed(
    fetch: &JsObject,
    message: &JsValue,
    head: ResponseHead,
    cx: &mut Context,
) -> JsResult<()> {
    cookies::keep(fetch, &head, cx);
    if auth::again(fetch, &head) {
        drain(message, cx)?;
        send(fetch, cx);
        return Ok(());
    }
    auth::remember(fetch, &head, cx);
    let refused = with(fetch, |f| {
        let cors = f.hop.cors.as_ref()?;
        cors.check(&f.hop.url, &head.headers).err()
    });
    if let Some(refusal) = refused {
        drain(message, cx)?;
        blocked(fetch, &refusal, cx);
        return Ok(());
    }
    let location = head
        .headers
        .iter()
        .find(|(n, _)| n == "location")
        .map(|(_, v)| utf8_location(v));
    let mode = with(fetch, |f| f.hop.redirect);
    if let Some(location) = location.filter(|_| matches!(head.status, 301 | 302 | 303 | 307 | 308))
    {
        match mode {
            Redirect::Manual => {}
            Redirect::Error => {
                drain(message, cx)?;
                let cause = plain_error(cx, "unexpected redirect", None);
                fail(fetch, cause, cx);
                return Ok(());
            }
            Redirect::Follow => {
                drain(message, cx)?;
                if let Some(refusal) = cors_redirect(fetch, &location) {
                    blocked(fetch, &refusal, cx);
                    return Ok(());
                }
                // A redirect's `Referrer-Policy` is the request's from then on.
                with(fetch, |f| {
                    if let Some(referrer) = &mut f.hop.referrer {
                        referrer.adopt(&head.headers);
                    }
                });
                match follow(fetch, head.status, &location) {
                    Ok(()) => {
                        let to = with(fetch, |f| f.hop.url.to_string());
                        note_redirect(fetch, head, &to, cx);
                        send(fetch, cx);
                    }
                    Err(message) => {
                        let cause = plain_error(cx, &message, None);
                        fail(fetch, cause, cx);
                    }
                }
                return Ok(());
            }
        }
    }
    respond(fetch, message, head, cx)
}

/// Reads and drops a message the fetch has no use for, so its connection can go back to the
/// pool.
fn drain(message: &JsValue, cx: &mut Context) -> JsResult<()> {
    let ignore = crate::native::function(cx, "", 1, |_, _, _| Ok(JsValue::undefined()));
    invoke(message, "on", &[js_text("error"), ignore.into()], cx)?;
    invoke(message, "resume", &[], cx)?;
    Ok(())
}

/// The next hop of a redirect, as the standard's HTTP-redirect fetch makes it.
fn follow(fetch: &JsObject, status: u16, location: &str) -> Result<(), String> {
    with(fetch, |f| {
        let hop = &mut f.hop;
        let next = hop
            .url
            .join(location)
            .map_err(|_| format!("invalid redirect location '{location}'"))?;
        if !matches!(next.scheme(), "http" | "https") {
            return Err("URL scheme must be a HTTP(S) scheme".into());
        }
        if hop.redirects >= MAX_REDIRECTS {
            return Err("redirect count exceeded".into());
        }
        hop.redirects += 1;
        hop.sends += 1;
        if ((status == 301 || status == 302) && hop.method == "POST")
            || (status == 303 && hop.method != "GET" && hop.method != "HEAD")
        {
            hop.method = "GET".into();
            hop.body = None;
            hop.headers.retain(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "content-encoding"
                        | "content-language"
                        | "content-location"
                        | "content-type"
                        | "content-length"
                )
            });
        }
        if next.origin() != hop.url.origin() {
            hop.headers.retain(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "authorization" | "proxy-authorization" | "cookie" | "host"
                )
            });
        }
        hop.url = next;
        hop.retried = false;
        // The credentials were the address's: the next one has its own, if any.
        hop.auth = auth::of_url(&mut hop.url);
        hop.authenticating = false;
        Ok(())
    })
}

/// The response, resolved: its body a stream the message feeds, or none.
fn respond(
    fetch: &JsObject,
    message: &JsValue,
    head: ResponseHead,
    cx: &mut Context,
) -> JsResult<()> {
    let ResponseHead {
        status,
        status_text,
        headers,
    } = head.clone();
    watch(fetch, cx, |gate| gate.started(head));
    let (method, mut url, redirects, cors, manual) = with(fetch, |f| {
        (
            f.hop.method.clone(),
            f.hop.url.clone(),
            f.hop.redirects,
            f.hop.cors.clone(),
            f.hop.redirect == Redirect::Manual,
        )
    });
    url.set_fragment(None);
    let redirect = manual && matches!(status, 301 | 302 | 303 | 307 | 308);
    let kind = match &cors {
        None => "basic",
        Some(_) if redirect => "opaqueredirect",
        Some(cors) => match cors.tainting {
            Tainting::Basic => "basic",
            Tainting::Cors => "cors",
            Tainting::Opaque => "opaque",
        },
    };
    // An opaque response, or an opaque redirect, shows the page nothing.
    let hidden = matches!(kind, "opaque" | "opaqueredirect");
    let (status, status_text, headers) = match &cors {
        _ if hidden => (0, String::new(), Vec::new()),
        Some(cors) => (status, status_text, cors.visible_headers(headers)),
        None => (status, status_text, headers),
    };
    let null_body = hidden || method == "HEAD" || matches!(status, 101 | 103 | 204 | 205 | 304);
    let body = if null_body {
        drain(message, cx)?;
        finish(fetch, cx)?;
        if hidden {
            // Nobody reads an opaque body: its connection closes rather than read it through.
            teardown(fetch, cx)?;
        }
        watch(fetch, cx, Gate::completed);
        None
    } else {
        let encodings = headers
            .iter()
            .filter(|(n, _)| n == "content-encoding")
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let decoders = Decoder::chain(&encodings);
        let source = JsObject::with_null_proto_in(cx.heap_mut());
        let pull = closure(
            cx,
            "pull",
            1,
            pull_body,
            HeapObj::from_js_object(fetch.clone()),
        );
        let cancel = closure(
            cx,
            "cancel",
            1,
            cancel_body,
            HeapObj::from_js_object(fetch.clone()),
        );
        source.set(js_string!("pull"), pull, false, cx)?;
        source.set(js_string!("cancel"), cancel, false, cx)?;
        let stream = crate::streams::new_readable(cx, &source.into(), &JsValue::undefined())?;
        with(fetch, |f| {
            f.message = HeapVal::from_js_value(message.clone());
            f.stream = Some(HeapObj::from_js_object(stream.clone()));
            f.hop.decoders = decoders;
        });
        for (event, listener) in [
            ("data", on_body_data as BodyListener),
            ("end", on_body_end),
            ("error", on_body_error),
        ] {
            let listener = closure(cx, "", 1, listener, HeapObj::from_js_object(fetch.clone()));
            invoke(message, "on", &[js_text(event), listener.into()], cx)?;
        }
        Some(FetchedBody::Stream(stream))
    };
    let response = crate::fetch::fetched_response(
        Fetched {
            kind,
            status,
            status_text,
            headers,
            url: if kind == "opaque" {
                String::new()
            } else {
                url.to_string()
            },
            redirected: redirects > 0 && kind != "opaque",
            body,
        },
        cx,
    )?;
    if let Some(resolvers) = with(fetch, |f| f.resolvers.take()) {
        let _ = resolvers.resolve(response.into(), cx);
    }
    Ok(())
}

// ─── The body, as it arrives ────────────────────────────────────────────────────────────────

/// The body's stream, while the fetch is still going.
fn live_stream(fetch: &JsObject) -> Option<JsObject> {
    with(fetch, |f| {
        if f.hop.done {
            None
        } else {
            f.stream.as_ref().map(HeapObj::to_js_object)
        }
    })
}

fn on_body_data(
    _: &JsValue,
    args: &[JsValue],
    fetch: &HeapObj,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    let Some(stream) = live_stream(fetch) else {
        return Ok(JsValue::undefined());
    };
    let bytes = crate::encoding::bytes_of(&arg(args, 0), cx)?.unwrap_or_default();
    let decoded = with(fetch, |f| Decoder::run(&mut f.hop.decoders, &bytes, false));
    let bytes = match decoded {
        Ok(bytes) => bytes,
        Err(error) => {
            let cause = plain_error(cx, &error.to_string(), Some("Z_DATA_ERROR"));
            fail(fetch, cause, cx);
            return Ok(JsValue::undefined());
        }
    };
    if !bytes.is_empty() {
        let chunk = crate::streams::u8array(bytes, cx)?;
        if !crate::streams::source_enqueue(cx, &stream, chunk)? {
            return Ok(JsValue::undefined());
        }
    }
    // A full queue pauses the message — and with it the socket — until the reader pulls.
    if crate::streams::source_desired_size(&stream).is_some_and(|size| size <= 0.) {
        let message = with(fetch, |f| {
            f.hop.paused = true;
            f.message.to_js_value()
        });
        invoke(&message, "pause", &[], cx)?;
    }
    Ok(JsValue::undefined())
}

fn on_body_end(_: &JsValue, _: &[JsValue], fetch: &HeapObj, cx: &mut Context) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    let Some(stream) = live_stream(fetch) else {
        return Ok(JsValue::undefined());
    };
    match with(fetch, |f| Decoder::run(&mut f.hop.decoders, &[], true)) {
        Ok(rest) => {
            if !rest.is_empty() {
                let chunk = crate::streams::u8array(rest, cx)?;
                crate::streams::source_enqueue(cx, &stream, chunk)?;
            }
            finish(fetch, cx)?;
            watch(fetch, cx, Gate::completed);
            crate::streams::source_close(cx, &stream)?;
        }
        Err(error) => {
            let cause = plain_error(cx, &error.to_string(), Some("Z_DATA_ERROR"));
            fail(fetch, cause, cx);
        }
    }
    Ok(JsValue::undefined())
}

fn on_body_error(
    _: &JsValue,
    args: &[JsValue],
    fetch: &HeapObj,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    if !with(fetch, |f| f.hop.done) {
        fail(fetch, arg(args, 0), cx);
    }
    Ok(JsValue::undefined())
}

/// The source's `pull`: the reader wants more, so a paused message flows again.
fn pull_body(_: &JsValue, _: &[JsValue], fetch: &HeapObj, cx: &mut Context) -> JsResult<JsValue> {
    let message = with(&fetch.to_js_object(), |f| {
        std::mem::take(&mut f.hop.paused).then(|| f.message.to_js_value())
    });
    if let Some(message) = message {
        invoke(&message, "resume", &[], cx)?;
    }
    Ok(JsValue::undefined())
}

/// The source's `cancel`: the reader is done with the body, so is the connection.
fn cancel_body(_: &JsValue, _: &[JsValue], fetch: &HeapObj, cx: &mut Context) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    if !with(fetch, |f| f.hop.done) {
        watch(fetch, cx, |gate| gate.failed(NetError::from_code(-3)));
        finish(fetch, cx)?;
        teardown(fetch, cx)?;
    }
    Ok(JsValue::undefined())
}

/// Lets the host's watch over the request, if it has one, note something.
fn watch(fetch: &JsObject, cx: &mut Context, note: impl FnOnce(&mut Gate) -> Option<NetEvent>) {
    let told = with(fetch, |f| {
        let gate = f.gate.as_mut()?;
        Some((Rc::clone(&gate.net), note(gate)?))
    });
    // Outside the borrow: the host's listener may run scripts that reach this fetch again.
    if let Some((net, event)) = told {
        net.notify(event, cx);
    }
}

// ─── Endings ────────────────────────────────────────────────────────────────────────────────

/// The signal's `abort`: the response rejects, or its body errors, with the signal's reason.
fn on_abort(_: &JsValue, _: &[JsValue], fetch: &HeapObj, cx: &mut Context) -> JsResult<JsValue> {
    let fetch = &fetch.to_js_object();
    if with(fetch, |f| f.hop.done) {
        return Ok(JsValue::undefined());
    }
    let signal = with(fetch, |f| f.signal.to_js_value());
    let reason = get(&signal, "reason", cx)?;
    watch(fetch, cx, |gate| gate.failed(NetError::from_code(-3)));
    end_with(fetch, reason, cx);
    Ok(JsValue::undefined())
}

/// The fetch failed with `cause` underneath: `TypeError: fetch failed` before the response,
/// `TypeError: terminated` once its body was on its way — undici's two.
fn fail(fetch: &JsObject, cause: JsValue, cx: &mut Context) {
    if with(fetch, |f| f.hop.done) {
        return;
    }
    let style = with(fetch, |f| f.gate.as_ref().map(|g| g.net.failure_style()));
    let error = style.map(|_| gate::net_error_of(&cause, cx));
    if let Some(error) = error.clone() {
        watch(fetch, cx, |gate| gate.failed(error));
    }
    let answered = with(fetch, |f| f.resolvers.is_none());
    let reason = match (answered, style, error) {
        (true, ..) => type_error_with_cause(cx, "terminated", cause),
        (false, Some(style), Some(error)) => gate::failure(cx, style, cause, &error),
        _ => fetch_failed(cx, cause),
    };
    end_with(fetch, reason, cx);
}

/// Rejects the response or errors the body with `reason`, and closes the connection.
fn end_with(fetch: &JsObject, reason: JsValue, cx: &mut Context) {
    let (resolvers, stream) = with(fetch, |f| {
        (
            f.resolvers.take(),
            f.stream.as_ref().map(HeapObj::to_js_object),
        )
    });
    if let Some(resolvers) = resolvers {
        let _ = resolvers.reject(reason.clone(), cx);
    }
    if let Some(stream) = stream {
        crate::streams::source_error(cx, &stream, reason);
    }
    let _ = finish(fetch, cx);
    let _ = teardown(fetch, cx);
}

/// Nothing more will happen: the signal no longer matters.
fn finish(fetch: &JsObject, cx: &mut Context) -> JsResult<()> {
    let (signal, listener) = with(fetch, |f| {
        f.hop.done = true;
        (
            f.signal.to_js_value(),
            std::mem::take(&mut f.on_abort).into_js_value(),
        )
    });
    if listener.is_callable() {
        invoke(
            &signal,
            "removeEventListener",
            &[js_text("abort"), listener],
            cx,
        )?;
    }
    Ok(())
}

/// Closes this hop's connection: it is not handed back to the pool half read.
fn teardown(fetch: &JsObject, cx: &mut Context) -> JsResult<()> {
    let request = with(fetch, |f| f.request.to_js_value());
    if request.is_object() {
        let socket = get(&request, "socket", cx)?;
        if socket.is_object() {
            invoke(&socket, "destroy", &[], cx)?;
        }
    }
    Ok(())
}

// ─── Errors ─────────────────────────────────────────────────────────────────────────────────

/// An `Error` with `message`, and Node's `code` when there is one.
pub(crate) fn plain_error(cx: &mut Context, message: &str, code: Option<&str>) -> JsValue {
    match code {
        Some(code) => crate::native::coded_error_value(cx, message, code),
        None => crate::native::construct_global(cx, "Error", &[js_text(message)])
            .map(JsValue::from)
            .unwrap_or_default(),
    }
}

pub(crate) fn type_error_with_cause(cx: &mut Context, message: &str, cause: JsValue) -> JsValue {
    let options = object(cx);
    let _ = options.set(js_string!("cause"), cause, false, cx);
    crate::native::construct_global(cx, "TypeError", &[js_text(message), options.into()])
        .map(JsValue::from)
        .unwrap_or_default()
}

/// A proxy's refusal to tunnel, as undici's `ProxyAgent` reports it; any other error as it is.
fn undici_cause(error: JsValue, cx: &mut Context) -> JsResult<JsValue> {
    if crate::print(&get(&error, "code", cx)?) != "ERR_PROXY_TUNNEL" {
        return Ok(error);
    }
    let status = crate::print(&get(&error, "statusCode", cx)?);
    let message = format!("Proxy response ({status}) !== 200 when HTTP Tunneling");
    let cause = plain_error(cx, &message, Some("UND_ERR_ABORTED"));
    super::tcp::put(&cause, "name", js_text("RequestAbortedError"), cx)?;
    super::tcp::put(&cause, "cause", error, cx)?;
    Ok(cause)
}

/// `TypeError: fetch failed`, as undici rejects with for any network error.
pub(crate) fn fetch_failed(cx: &mut Context, cause: JsValue) -> JsValue {
    type_error_with_cause(cx, "fetch failed", cause)
}

// ─── content-encoding ───────────────────────────────────────────────────────────────────────

/// One coding undone, chunk by chunk.
enum Decoder {
    Gzip(flate2::write::MultiGzDecoder<Vec<u8>>),
    Zlib(flate2::write::ZlibDecoder<Vec<u8>>),
    Raw(flate2::write::DeflateDecoder<Vec<u8>>),
    /// `deflate` before its first two bytes say which: servers send both zlib-wrapped and raw
    /// deflate under that name, and undici reads both.
    Deflate(Vec<u8>),
    Brotli(Box<brotli::DecompressorWriter<Vec<u8>>>),
}

impl Decoder {
    /// The decoders for a `content-encoding` value, the last coding applied first undone. An
    /// unknown coding leaves the body as it came, as undici does.
    fn chain(value: &str) -> Vec<Decoder> {
        let mut decoders = Vec::new();
        for coding in value.split(',').rev() {
            match coding.trim().to_ascii_lowercase().as_str() {
                "gzip" | "x-gzip" => decoders.push(Decoder::Gzip(
                    flate2::write::MultiGzDecoder::new(Vec::new()),
                )),
                "deflate" => decoders.push(Decoder::Deflate(Vec::new())),
                "br" => decoders.push(Decoder::Brotli(Box::new(brotli::DecompressorWriter::new(
                    Vec::new(),
                    4096,
                )))),
                "" | "identity" => {}
                _ => return Vec::new(),
            }
        }
        decoders
    }

    /// `bytes` through every decoder in turn; `last` finishes them.
    fn run(chain: &mut [Decoder], bytes: &[u8], last: bool) -> std::io::Result<Vec<u8>> {
        let mut bytes = bytes.to_vec();
        for decoder in chain {
            bytes = decoder.write(&bytes)?;
            if last {
                bytes.extend(decoder.finish()?);
            }
        }
        Ok(bytes)
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            Decoder::Deflate(seen) => {
                seen.extend_from_slice(bytes);
                if seen.len() < 2 {
                    return Ok(Vec::new());
                }
                let header = (u16::from(seen[0]) << 8) | u16::from(seen[1]);
                let zlib = seen[0] & 0x0f == 8 && header % 31 == 0;
                let seen = std::mem::take(seen);
                *self = if zlib {
                    Decoder::Zlib(flate2::write::ZlibDecoder::new(Vec::new()))
                } else {
                    Decoder::Raw(flate2::write::DeflateDecoder::new(Vec::new()))
                };
                self.write(&seen)
            }
            Decoder::Gzip(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Zlib(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Raw(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Brotli(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }

    fn finish(&mut self) -> std::io::Result<Vec<u8>> {
        match self {
            Decoder::Deflate(seen) if seen.is_empty() => Ok(Vec::new()),
            Decoder::Deflate(_) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated deflate body",
            )),
            Decoder::Gzip(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Zlib(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Raw(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Brotli(d) => {
                d.close()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoders_undo_each_coding_in_pieces() {
        let text = b"data: one\n\ndata: two\n\n".repeat(50);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&text).unwrap();
        let gzip = gzip.finish().unwrap();
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&text).unwrap();
        let zlib = zlib.finish().unwrap();
        let mut raw =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        raw.write_all(&text).unwrap();
        let raw = raw.finish().unwrap();
        // Encoded once with Node's brotli: the decoder is tested without `zlib`'s optional
        // encoder.
        let br: Vec<u8> = vec![
            27, 75, 4, 248, 29, 7, 110, 44, 199, 59, 55, 175, 179, 4, 33, 115, 107, 5, 157, 55, 58,
            29, 86, 246, 118, 39, 49, 32, 168, 176, 10, 160, 132, 138, 81, 11, 124, 195, 15,
        ];
        for (coding, body) in [
            ("gzip", gzip),
            ("deflate", zlib),
            ("deflate", raw),
            ("br", br),
        ] {
            let mut chain = Decoder::chain(coding);
            let mut out = Vec::new();
            for piece in body.chunks(7) {
                out.extend(Decoder::run(&mut chain, piece, false).unwrap());
            }
            out.extend(Decoder::run(&mut chain, &[], true).unwrap());
            assert_eq!(out, text, "{coding}");
        }
        assert!(Decoder::chain("compress").is_empty());
    }
}

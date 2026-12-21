//! `XMLHttpRequest`, as the XMLHttpRequest Living Standard has it (`docs/xhr.md`), with
//! Chromium's messages. A request goes through the runtime's `fetch` as the page asks
//! ([`super::fetch::xhr_fetch`]): the loader's claims, the same-origin policy, the cookie jar and
//! the host's hooks hold for it as for a page's `fetch`. What the standard's fetch would hand an
//! `XMLHttpRequest` is taken from the `Response`: its head, then its body a chunk at a time
//! through its reader.
//!
//! The state lives in Rust ([`Xhr`]), on an object the request keeps hidden. Every callback of
//! a fetch carries the generation it was started in; `open()`, `abort()` and a timeout move the
//! generation on, so what an older fetch says is not heard.
//!
//! A synchronous request (`open(…, false)`) waits in `send()` for its fetch in a nested beat
//! ([`verve::Focus`]): only what the fetch itself makes is heard meanwhile, and the page's other
//! tasks, timers and microtasks wait for it.

use std::time::Instant;

use boa_engine::heap::{HeapRefCell, HeapVal};
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{self, arg, arg_text, illegal_constructor, js_text, text_of, type_error};

use super::{Accessor, Method, WebIdlClass, dom_error, webidl_class};
use crate::state::shared;

mod mime;
mod response;
mod send;

pub(crate) use mime::Mime;
pub(crate) use send::stop;

/// The events of `XMLHttpRequestEventTarget`: of a request and of its `upload`.
const TARGET_EVENTS: &[&str] = &[
    "abort",
    "error",
    "load",
    "loadend",
    "loadstart",
    "progress",
    "timeout",
];

/// `readyState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Unsent,
    Opened,
    HeadersReceived,
    Loading,
    Done,
}

/// `responseType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseType {
    Empty,
    ArrayBuffer,
    Blob,
    Document,
    Json,
    Text,
}

impl ResponseType {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "" => Self::Empty,
            "arraybuffer" => Self::ArrayBuffer,
            "blob" => Self::Blob,
            "document" => Self::Document,
            "json" => Self::Json,
            "text" => Self::Text,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::ArrayBuffer => "arraybuffer",
            Self::Blob => "blob",
            Self::Document => "document",
            Self::Json => "json",
            Self::Text => "text",
        }
    }
}

/// The response as far as it came: a network error until a head is in.
#[derive(Clone, Debug)]
struct Response {
    error: bool,
    status: u16,
    status_text: String,
    /// Without its fragment.
    url: String,
    headers: Vec<(String, String)>,
    /// It has a body (a `HEAD` or a 204 has none).
    body: bool,
}

impl Response {
    fn network_error() -> Self {
        Self {
            error: true,
            status: 0,
            status_text: String::new(),
            url: String::new(),
            headers: Vec::new(),
            body: false,
        }
    }
}

/// An `XMLHttpRequest`'s state, by the standard's names.
#[derive(Trace)]
struct Xhr {
    #[boa_heap(ignore)]
    state: State,
    #[boa_heap(ignore)]
    send_invoked: bool,
    #[boa_heap(ignore)]
    upload_complete: bool,
    #[boa_heap(ignore)]
    upload_listener: bool,
    #[boa_heap(ignore)]
    timed_out: bool,
    #[boa_heap(ignore)]
    synchronous: bool,
    /// The fetch of a synchronous request has said all it will (the standard's
    /// processedResponse).
    #[boa_heap(ignore)]
    finished: bool,
    /// `withCredentials`.
    #[boa_heap(ignore)]
    credentials: bool,
    #[boa_heap(ignore)]
    timeout: u32,
    #[boa_heap(ignore)]
    response_type: ResponseType,
    #[boa_heap(ignore)]
    override_mime: Option<Mime>,
    #[boa_heap(ignore)]
    method: String,
    #[boa_heap(ignore)]
    url: Option<url::Url>,
    /// The author request headers, a value each, in the order given: the wire joins a name's
    /// values with `, ` ([`send::combined`] reads them so), and none is trimmed again on the way.
    #[boa_heap(ignore)]
    headers: Vec<(String, String)>,
    #[boa_heap(ignore)]
    body: Option<verve::ExternalBytes>,
    #[boa_heap(ignore)]
    response: Response,
    #[boa_heap(ignore)]
    received: verve::ExternalBytes,
    /// The response's `Content-Length`, 0 when it has none.
    #[boa_heap(ignore)]
    length: u64,
    /// The response object (`undefined` for none yet), or a failure to make one.
    object: HeapVal,
    #[boa_heap(ignore)]
    object_failed: bool,
    /// Moves on whenever the fetch under way is let go.
    #[boa_heap(ignore)]
    generation: u32,
    /// The `AbortController` of the fetch under way.
    controller: HeapVal,
    upload: HeapVal,
    /// When `send()` began, for `timeout`.
    #[boa_heap(ignore)]
    started: Option<Instant>,
    /// Moves on whenever the timeout is set again: an older timer is not heard.
    #[boa_heap(ignore)]
    timer: u32,
    /// When `progress` last fired, at most every 50 ms while loading, and the `loaded` it
    /// carried.
    #[boa_heap(ignore)]
    last_progress: Option<Instant>,
    #[boa_heap(ignore)]
    progress_loaded: Option<u64>,
    /// The document of the window the request was made in.
    #[boa_heap(ignore)]
    document: crate::NodeId,
}

#[derive(Trace, JsData)]
struct XhrData(HeapRefCell<Xhr>);

/// The state of the request `this`.
fn data_of(this: &JsValue, cx: &mut Context) -> JsResult<JsObject> {
    native::get(this, "__xhr", cx)?
        .as_object()
        .filter(|o| o.is::<XhrData>())
        .ok_or_else(|| type_error("Illegal invocation"))
}

fn with<R>(data: &JsObject, f: impl FnOnce(&mut Xhr) -> R) -> R {
    // `downcast_mut` triggers the generational write barrier for `HeapVal` fields inside `Xhr`.
    let data = data.downcast_mut::<XhrData>().expect("an XMLHttpRequest");
    f(&mut data.0.borrow_mut())
}

fn construct(new_target: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let target = crate::state::class_of(cx, "EventTarget").expect("made").0;
    let object = target.construct(&[], new_target.as_object().as_ref(), cx)?;
    let upload = target.construct(&[], None, cx)?;
    if let Some((_, prototype)) = crate::state::class_of(cx, "XMLHttpRequestUpload") {
        upload.set_prototype_in(Some(prototype), cx.heap_mut());
    }
    let xhr = Xhr {
        state: State::Unsent,
        send_invoked: false,
        upload_complete: false,
        upload_listener: false,
        timed_out: false,
        synchronous: false,
        finished: false,
        credentials: false,
        timeout: 0,
        response_type: ResponseType::Empty,
        override_mime: None,
        method: String::new(),
        url: None,
        headers: Vec::new(),
        body: None,
        response: Response::network_error(),
        received: verve::ExternalBytes::new(),
        length: 0,
        object: HeapVal::undefined(),
        object_failed: false,
        generation: 0,
        controller: HeapVal::undefined(),
        upload: HeapVal::from_js_value(upload.into()),
        started: None,
        timer: 0,
        last_progress: None,
        progress_loaded: None,
        document: super::frames::window_document(cx),
    };
    let data =
        JsObject::from_proto_and_data_in(None, XhrData(HeapRefCell::new(xhr)), cx.heap_mut());
    native::hidden(&object, js_string!("__xhr"), data, cx)?;
    Ok(object.into())
}

/// A WebIDL `ByteString`: a string of code units up to 0xFF, else a `TypeError`.
fn byte_string(value: &JsValue, what: &str, cx: &mut Context) -> JsResult<String> {
    let text = text_of(value, cx)?;
    if text.chars().any(|c| c as u32 > 0xff) {
        return Err(type_error(format!(
            "Failed to execute '{what}' on 'XMLHttpRequest': Value is not a valid ByteString."
        )));
    }
    Ok(text)
}

/// WebIDL's check of a call's arity: fewer arguments than the operation requires is a
/// `TypeError`.
pub(super) fn required(args: &[JsValue], count: usize, what: &str) -> JsResult<()> {
    if args.len() >= count {
        return Ok(());
    }
    let (noun, present) = (
        if count == 1 { "argument" } else { "arguments" },
        args.len(),
    );
    Err(type_error(format!(
        "Failed to execute '{what}' on 'XMLHttpRequest': {count} {noun} required, but only {present} present."
    )))
}

/// Whether the document of the request's window is fully active: a request of a window whose
/// frame was removed, or went to another document, may not be opened or sent, and what its
/// fetch answers is a network error.
fn active(data: &JsObject, cx: &Context) -> bool {
    let document = with(data, |x| x.document);
    shared(cx).borrow().fully_active(document)
}

/// The `InvalidStateError` of a request whose document is not fully active.
fn inactive(cx: &mut Context, what: &str) -> boa_engine::JsError {
    invalid_state(
        cx,
        &format!(
            "Failed to execute '{what}' on 'XMLHttpRequest': The document is not fully active."
        ),
    )
}

/// An HTTP token.
fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// Whether the realm is a window's, not a worker's.
fn in_window(cx: &Context) -> bool {
    !shared(cx).borrow().worker
}

fn invalid_state(cx: &mut Context, message: &str) -> boa_engine::JsError {
    dom_error(cx, message, "InvalidStateError")
}

// ─── open() and what comes before send() ────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)]
fn open(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    required(args, 2, "open")?;
    if !active(&data, cx) {
        return Err(inactive(cx, "open"));
    }
    let method = byte_string(&arg(args, 0), "open", cx)?;
    if !is_token(&method) {
        return Err(dom_error(
            cx,
            &format!(
                "Failed to execute 'open' on 'XMLHttpRequest': '{method}' is not a valid HTTP method."
            ),
            "SyntaxError",
        ));
    }
    if ["CONNECT", "TRACE", "TRACK"]
        .iter()
        .any(|m| m.eq_ignore_ascii_case(&method))
    {
        return Err(dom_error(
            cx,
            &format!(
                "Failed to execute 'open' on 'XMLHttpRequest': '{method}' HTTP method is unsupported."
            ),
            "SecurityError",
        ));
    }
    let method = match ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"]
        .iter()
        .find(|m| m.eq_ignore_ascii_case(&method))
    {
        Some(normal) => (*normal).to_owned(),
        None => method,
    };
    let address = arg(args, 1).to_string(cx)?.to_std_string_lossy();
    let doc = super::frames::window_document(cx);
    let parsed = shared(cx).borrow().parse_url_for(doc, &address);
    let Ok(mut url) = parsed else {
        return Err(dom_error(
            cx,
            "Failed to execute 'open' on 'XMLHttpRequest': Invalid URL",
            "SyntaxError",
        ));
    };
    // `open(method, url)` is asynchronous; with more arguments, `async` is what the third is.
    let asynchronous = args.len() < 3 || arg(args, 2).to_boolean();
    if args.len() >= 3 && url.host().is_some() {
        for (at, password) in [(3, false), (4, true)] {
            let given = arg(args, at);
            if given.is_null_or_undefined() {
                continue;
            }
            let text = given.to_string(cx)?.to_std_string_lossy();
            let _ = if password {
                url.set_password(Some(&text))
            } else {
                url.set_username(&text)
            };
        }
    }
    let (timeout, response_type) = with(&data, |x| (x.timeout, x.response_type));
    if !asynchronous && in_window(cx) && (timeout != 0 || response_type != ResponseType::Empty) {
        let what = if timeout != 0 {
            "Synchronous requests must not set a timeout."
        } else {
            "Synchronous requests from a document must not set a response type."
        };
        return Err(dom_error(
            cx,
            &format!("Failed to execute 'open' on 'XMLHttpRequest': {what}"),
            "InvalidAccessError",
        ));
    }
    send::terminate(&data, cx)?;
    let opened = with(&data, |x| {
        x.send_invoked = false;
        x.method = method;
        x.url = Some(url);
        x.headers.clear();
        x.body = None;
        x.synchronous = !asynchronous;
        x.upload_listener = false;
        x.response = Response::network_error();
        x.received.clear();
        x.length = 0;
        x.object = HeapVal::undefined();
        x.object_failed = false;
        let was = x.state;
        x.state = State::Opened;
        was == State::Opened
    });
    if !opened {
        send::ready_state_change(this, cx)?;
    }
    Ok(JsValue::undefined())
}

/// HTTP whitespace, which a header value is trimmed of.
const WHITESPACE: &[char] = &['\t', '\n', '\r', ' '];

fn set_request_header(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    required(args, 2, "setRequestHeader")?;
    let name = byte_string(&arg(args, 0), "setRequestHeader", cx)?;
    let value = byte_string(&arg(args, 1), "setRequestHeader", cx)?;
    if with(&data, |x| x.state != State::Opened || x.send_invoked) {
        return Err(invalid_state(
            cx,
            "Failed to execute 'setRequestHeader' on 'XMLHttpRequest': The object's state must be OPENED.",
        ));
    }
    let value = value.trim_matches(WHITESPACE);
    if !is_token(&name) {
        return Err(dom_error(
            cx,
            &format!(
                "Failed to execute 'setRequestHeader' on 'XMLHttpRequest': '{name}' is not a valid HTTP header field name."
            ),
            "SyntaxError",
        ));
    }
    if value.contains(['\0', '\r', '\n']) {
        return Err(dom_error(
            cx,
            &format!(
                "Failed to execute 'setRequestHeader' on 'XMLHttpRequest': '{value}' is not a valid HTTP header field value."
            ),
            "SyntaxError",
        ));
    }
    if verve::forbidden_request_header(&name.to_ascii_lowercase(), value) {
        return Ok(JsValue::undefined());
    }
    with(&data, |x| x.headers.push((name, value.to_owned())));
    Ok(JsValue::undefined())
}

fn override_mime_type(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    required(args, 1, "overrideMimeType")?;
    let mime = arg_text(args, 0, cx)?;
    if with(&data, |x| matches!(x.state, State::Loading | State::Done)) {
        return Err(invalid_state(
            cx,
            "Failed to execute 'overrideMimeType' on 'XMLHttpRequest': MimeType cannot be overridden when the state is LOADING or DONE.",
        ));
    }
    let mime = Mime::parse(&mime)
        .unwrap_or_else(|| Mime::parse("application/octet-stream").expect("a MIME type"));
    with(&data, |x| x.override_mime = Some(mime));
    Ok(JsValue::undefined())
}

// ─── Attributes ─────────────────────────────────────────────────────────────────────────────

fn read<R: Into<JsValue>>(
    this: &JsValue,
    cx: &mut Context,
    f: impl FnOnce(&Xhr) -> R,
) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    Ok(with(&data, |x| f(x)).into())
}

fn set_timeout(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let timeout = arg(args, 0).to_u32(cx)?;
    if in_window(cx) && with(&data, |x| x.synchronous) {
        return Err(dom_error(
            cx,
            "Failed to set the 'timeout' property on 'XMLHttpRequest': Timeouts cannot be set for synchronous requests made from a document.",
            "InvalidAccessError",
        ));
    }
    let under_way = with(&data, |x| {
        x.timeout = timeout;
        x.send_invoked && !x.synchronous
    });
    // The time is still counted from `send()`.
    if under_way {
        send::arm_timeout(this, &data, cx);
    }
    Ok(JsValue::undefined())
}

fn set_response_type(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let Some(kind) = ResponseType::parse(&arg_text(args, 0, cx)?) else {
        return Ok(JsValue::undefined());
    };
    // A worker has no documents.
    if kind == ResponseType::Document && !in_window(cx) {
        return Ok(JsValue::undefined());
    }
    let (state, synchronous) = with(&data, |x| (x.state, x.synchronous));
    if matches!(state, State::Loading | State::Done) {
        return Err(invalid_state(
            cx,
            "Failed to set the 'responseType' property on 'XMLHttpRequest': The response type cannot be set if the object's state is LOADING or DONE.",
        ));
    }
    if in_window(cx) && synchronous {
        return Err(dom_error(
            cx,
            "Failed to set the 'responseType' property on 'XMLHttpRequest': The response type cannot be changed for synchronous requests made from a document.",
            "InvalidAccessError",
        ));
    }
    with(&data, |x| x.response_type = kind);
    Ok(JsValue::undefined())
}

fn set_with_credentials(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    if with(&data, |x| {
        !matches!(x.state, State::Unsent | State::Opened) || x.send_invoked
    }) {
        return Err(invalid_state(
            cx,
            "Failed to set the 'withCredentials' property on 'XMLHttpRequest': The value may only be set if the object's state is UNSENT or OPENED.",
        ));
    }
    with(&data, |x| x.credentials = arg(args, 0).to_boolean());
    Ok(JsValue::undefined())
}

const XHR_ACCESSORS: &[Accessor] = &[
    (
        "readyState",
        Some(|this, _, cx| read(this, cx, |x| x.state as u8)),
        None,
    ),
    (
        "status",
        Some(|this, _, cx| read(this, cx, |x| x.response.status)),
        None,
    ),
    (
        "statusText",
        Some(|this, _, cx| read(this, cx, |x| js_text(&x.response.status_text))),
        None,
    ),
    (
        "responseURL",
        Some(|this, _, cx| read(this, cx, |x| js_text(&x.response.url))),
        None,
    ),
    (
        "responseType",
        Some(|this, _, cx| read(this, cx, |x| js_text(x.response_type.name()))),
        Some(set_response_type),
    ),
    (
        "timeout",
        Some(|this, _, cx| read(this, cx, |x| x.timeout)),
        Some(set_timeout),
    ),
    (
        "withCredentials",
        Some(|this, _, cx| read(this, cx, |x| x.credentials)),
        Some(set_with_credentials),
    ),
    (
        "upload",
        Some(|this, _, cx| read(this, cx, |x| x.upload.to_js_value())),
        None,
    ),
    ("response", Some(response::response), None),
    ("responseText", Some(response::response_text), None),
    ("responseXML", Some(response::response_xml), None),
];

const XHR_METHODS: &[Method] = &[
    ("open", 2, open),
    ("setRequestHeader", 2, set_request_header),
    ("send", 0, send::send),
    ("abort", 0, send::abort),
    ("getResponseHeader", 1, response::get_response_header),
    (
        "getAllResponseHeaders",
        0,
        response::get_all_response_headers,
    ),
    ("overrideMimeType", 1, override_mime_type),
];

pub fn install(context: &mut Context) -> JsResult<()> {
    let (_, target) = webidl_class(
        context,
        WebIdlClass {
            name: "XMLHttpRequestEventTarget",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &target, TARGET_EVENTS)?;
    webidl_class(
        context,
        WebIdlClass {
            name: "XMLHttpRequestUpload",
            length: 0,
            construct: illegal_constructor,
            parent: Some("XMLHttpRequestEventTarget"),
            methods: &[],
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    // A worker's has no `responseXML`, which is a window's alone.
    let accessors: Vec<Accessor> = XHR_ACCESSORS
        .iter()
        .copied()
        .filter(|(name, ..)| in_window(context) || *name != "responseXML")
        .collect();
    let (constructor, prototype) = webidl_class(
        context,
        WebIdlClass {
            name: "XMLHttpRequest",
            length: 0,
            construct,
            parent: Some("XMLHttpRequestEventTarget"),
            methods: XHR_METHODS,
            accessors: &accessors,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &prototype, &["readystatechange"])?;
    for (name, value) in [
        ("UNSENT", 0),
        ("OPENED", 1),
        ("HEADERS_RECEIVED", 2),
        ("LOADING", 3),
        ("DONE", 4),
    ] {
        // WebIDL constants: read-only, enumerable, not configurable.
        for holder in [&constructor, &prototype] {
            holder.define_property_or_throw(
                boa_engine::JsString::from(name),
                boa_engine::property::PropertyDescriptor::builder()
                    .value(value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(())
}

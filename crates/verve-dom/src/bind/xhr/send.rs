//! `send()` and `abort()`, and what the fetch they start says: the request body's end, the
//! response's head, its body a chunk at a time, and the standard's request error steps. A
//! synchronous request's fetch says the same with no event; `send()` waits for its end in a
//! nested beat ([`verve::Focus`]), then fires what the standard's end-of-body steps fire.

use std::time::Duration;
use web_time::Instant;

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::object::builtins::JsUint8Array;
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, closure, get, js_text, list_of, text_of};

use super::{Mime, Response, State, active, data_of, inactive, invalid_state, with};
use crate::bind::{call_method, set};
use crate::dom::NodeKind;

/// How often `progress` fires while the body comes, at most.
const PROGRESS_EVERY: Duration = Duration::from_millis(50);

/// What an `XMLHttpRequest`'s events are: they neither bubble nor can be cancelled.
const STILL: [(&str, bool); 3] = [
    ("bubbles", false),
    ("cancelable", false),
    ("composed", false),
];

pub(super) fn ready_state_change(target: &JsValue, cx: &mut Context) -> JsResult<()> {
    let init = STILL.map(|(key, value)| (key, JsValue::from(value)));
    crate::bind::events::fire(cx, target, "Event", "readystatechange", &init)?;
    Ok(())
}

/// Fires the `ProgressEvent` `kind` at `target`: `loaded` bytes of `length` (0: not known).
fn progress(
    target: &JsValue,
    kind: &str,
    loaded: u64,
    length: u64,
    cx: &mut Context,
) -> JsResult<()> {
    let mut init: Vec<(&str, JsValue)> = STILL.map(|(key, value)| (key, value.into())).to_vec();
    init.extend([
        ("loaded", (loaded as f64).into()),
        ("total", (length as f64).into()),
        ("lengthComputable", (length != 0).into()),
    ]);
    crate::bind::events::fire(cx, target, "ProgressEvent", kind, &init)?;
    Ok(())
}

/// Whether `generation` is still the request's own.
fn current(data: &JsObject, generation: u32) -> bool {
    with(data, |x| x.generation == generation)
}

/// The request and its state, if `generation` is still its own: what an older fetch says is
/// not heard.
fn live(xhr: &HeapObj, generation: u32, cx: &mut Context) -> JsResult<Option<(JsValue, JsObject)>> {
    let xhr: JsValue = xhr.to_js_object().into();
    let data = data_of(&xhr, cx)?;
    Ok(current(&data, generation).then_some((xhr, data)))
}

/// Lets the fetch under way go (the standard's "terminate the fetch controller"): nothing it
/// says from now on is heard.
pub(super) fn terminate(data: &JsObject, cx: &mut Context) -> JsResult<()> {
    let controller = with(data, |x| {
        x.generation = x.generation.wrapping_add(1);
        std::mem::replace(&mut x.controller, HeapVal::undefined()).to_js_value()
    });
    if controller.is_object() {
        call_method(&controller, "abort", &[], cx)?;
    }
    Ok(())
}

// ─── send() ─────────────────────────────────────────────────────────────────────────────────

/// What `send()` was given, as the request's body.
struct Body {
    bytes: Vec<u8>,
    /// The `Content-Type` it implies.
    kind: Option<String>,
    /// A string, `URLSearchParams` or `Document`: an author's `Content-Type` has its charset
    /// made UTF-8.
    textual: bool,
}

fn request_body(value: &JsValue, cx: &mut Context) -> JsResult<Body> {
    let document = crate::bind::node_id(value).filter(|id| {
        super::super::node::read_dom(cx, |dom| {
            matches!(dom.get(*id).map(|n| &n.kind), Some(NodeKind::Document))
        })
    });
    if let Some(doc) = document {
        let xml = super::super::node::read_dom(cx, |dom| !dom.is_html_document(doc));
        let text = super::super::node::read_dom(cx, |dom| {
            if xml {
                crate::html::inner_xml(dom, doc)
            } else {
                crate::html::inner(dom, doc)
            }
        });
        let kind = if xml {
            "application/xml;charset=UTF-8"
        } else {
            "text/html;charset=UTF-8"
        };
        return Ok(Body {
            bytes: text.into_bytes(),
            kind: Some(kind.to_owned()),
            textual: true,
        });
    }
    if shared_buffer(value, cx)? {
        return Err(native::type_error(
            "Failed to execute 'send' on 'XMLHttpRequest': The provided ArrayBufferView value must not be shared.",
        ));
    }
    let params = native::global(cx, "URLSearchParams")?;
    let textual = value.is_string() || (params.is_callable() && value.instance_of(&params, cx)?);
    let (bytes, kind) = verve::xhr_body(value, cx)?;
    Ok(Body {
        bytes,
        kind,
        textual,
    })
}

/// Whether `value` is a `SharedArrayBuffer` or a view of one, which a `BufferSource` may not be.
fn shared_buffer(value: &JsValue, cx: &mut Context) -> JsResult<bool> {
    use boa_engine::object::builtins::{JsDataView, JsSharedArrayBuffer, JsTypedArray};
    let shared = |o: &JsObject| JsSharedArrayBuffer::from_object(o.clone()).is_ok();
    let Some(object) = value.as_object() else {
        return Ok(false);
    };
    if shared(&object) {
        return Ok(true);
    }
    let viewed = JsTypedArray::from_object(object.clone()).is_ok()
        || JsDataView::from_object(object.clone()).is_ok();
    if !viewed {
        return Ok(false);
    }
    Ok(object
        .get(js_string!("buffer"), cx)?
        .as_object()
        .is_some_and(|b| shared(&b)))
}

/// Sets the author request header `name` to `value`, in the place of the first of that name;
/// the others go.
fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    match headers
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case(name))
    {
        Some(at) => {
            headers[at].1 = value;
            let mut index = 0;
            headers.retain(|(n, _)| {
                index += 1;
                index <= at + 1 || !n.eq_ignore_ascii_case(name)
            });
        }
        None => headers.push((name.to_owned(), value)),
    }
}

/// The author request header `name`: its values joined with `, `, as the wire carries them.
pub(super) fn combined(headers: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

pub(super) fn send(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    // The argument is converted before the method's steps, as WebIDL does: a body whose
    // `toString` sends the request itself leaves this `send()` to find it sent.
    let given = arg(args, 0);
    let body = if given.is_null_or_undefined() {
        None
    } else {
        Some(request_body(&given, cx)?)
    };
    if !active(&data, cx) {
        return Err(inactive(cx, "send"));
    }
    let (state, invoked, method) = with(&data, |x| (x.state, x.send_invoked, x.method.clone()));
    if state != State::Opened || invoked {
        return Err(invalid_state(
            cx,
            "Failed to execute 'send' on 'XMLHttpRequest': The object's state must be OPENED.",
        ));
    }
    if let Some(body) = body.filter(|_| method != "GET" && method != "HEAD") {
        with(&data, |x| {
            let author = combined(&x.headers, "content-type");
            match author {
                Some(original) => {
                    if body.textual
                        && let Some(mut mime) = Mime::parse(&original)
                        && mime
                            .param("charset")
                            .is_some_and(|c| !c.eq_ignore_ascii_case("utf-8"))
                    {
                        mime.set_param("charset", "UTF-8");
                        set_header(&mut x.headers, "Content-Type", mime.serialize());
                    }
                }
                None => {
                    if let Some(kind) = body.kind {
                        set_header(&mut x.headers, "Content-Type", kind);
                    }
                }
            }
            x.body = Some(verve::ExternalBytes::from_vec(body.bytes));
        });
    }
    let (upload, synchronous) = with(&data, |x| (x.upload.to_js_value(), x.synchronous));
    // A synchronous request's `upload` hears nothing.
    let listener = !synchronous && verve::dom_events::listener_count(&upload, cx) > 0;
    let (generation, length) = with(&data, |x| {
        x.upload_listener = listener;
        x.upload_complete = x.body.is_none();
        x.timed_out = false;
        x.finished = false;
        x.send_invoked = true;
        x.started = Some(Instant::now());
        x.last_progress = None;
        x.progress_loaded = None;
        (x.generation, x.body.as_ref().map_or(0, |b| b.len() as u64))
    });
    if synchronous {
        send_synchronously(this, &data, generation, cx)?;
        return Ok(JsValue::undefined());
    }
    progress(this, "loadstart", 0, 0, cx)?;
    if with(&data, |x| !x.upload_complete && x.upload_listener) {
        progress(&upload, "loadstart", 0, length, cx)?;
    }
    if !current(&data, generation) || with(&data, |x| x.state != State::Opened || !x.send_invoked) {
        return Ok(JsValue::undefined());
    }
    start(this, &data, cx)?;
    arm_timeout(this, &data, cx);
    keep_under_way(this, &data, cx)?;
    Ok(JsValue::undefined())
}

/// Whether the request's asynchronous fetch is under way.
fn under_way(data: &JsObject) -> bool {
    with(data, |x| {
        x.send_invoked
            && !x.synchronous
            && matches!(
                x.state,
                State::Opened | State::HeadersReceived | State::Loading
            )
    })
}

/// Releases any completed or aborted requests from `State.xhrs` so the last finished XHR does not
/// remain strongly rooted until the next request starts.
fn prune_finished(cx: &mut Context) -> JsResult<()> {
    let held = std::mem::take(&mut crate::state::shared(cx).borrow_mut().xhrs);
    if held.is_empty() {
        return Ok(());
    }
    let mut kept = Vec::with_capacity(held.len());
    for (document, other) in held {
        if under_way(&data_of(&other, cx)?) {
            kept.push((document, other));
        }
    }
    crate::state::shared(cx).borrow_mut().xhrs.extend(kept);
    Ok(())
}

/// Keeps the request among its document's requests under way, for `window.stop()`; those done
/// since the last are let go.
fn keep_under_way(xhr: &JsValue, data: &JsObject, cx: &mut Context) -> JsResult<()> {
    prune_finished(cx)?;
    crate::state::shared(cx)
        .borrow_mut()
        .xhrs
        .push((with(data, |x| x.document), xhr.clone()));
    Ok(())
}

/// `window.stop()` of the window of `document`: each of its requests under way is let go, as
/// aborting the document cancels its fetches, and fires `abort` in a task of its own (the
/// standard's handle errors, for a response that was aborted).
pub(crate) fn stop(cx: &mut Context, document: crate::NodeId) -> JsResult<()> {
    let held = std::mem::take(&mut crate::state::shared(cx).borrow_mut().xhrs);
    let mut kept = Vec::with_capacity(held.len());
    for (of, xhr) in held {
        let data = data_of(&xhr, cx)?;
        if !under_way(&data) {
            continue;
        }
        if of != document {
            kept.push((of, xhr));
            continue;
        }
        terminate(&data, cx)?;
        let Some(object) = xhr.as_object() else {
            continue;
        };
        let captures = (
            HeapObj::from_js_object(object),
            with(&data, |x| x.generation),
        );
        let callback = closure(cx, "", 0, on_stopped, captures);
        verve::set_timeout(cx, callback.into(), 0., false, Vec::new());
    }
    crate::state::shared(cx).borrow_mut().xhrs.extend(kept);
    Ok(())
}

fn on_stopped(
    _: &JsValue,
    _: &[JsValue],
    captures: &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    if let Some((xhr, data)) = live(&captures.0, captures.1, cx)?
        && under_way(&data)
    {
        request_error(&xhr, &data, "abort", cx)?;
    }
    Ok(JsValue::undefined())
}

/// A synchronous request: its fetch is waited for in a nested beat, for `timeout` at most, then
/// its end is told (or its failure thrown).
fn send_synchronously(
    this: &JsValue,
    data: &JsObject,
    generation: u32,
    cx: &mut Context,
) -> JsResult<()> {
    let timeout = with(data, |x| x.timeout);
    let deadline = (timeout != 0).then(|| Instant::now() + Duration::from_millis(timeout.into()));
    let mut focus = verve::Focus::begin(cx);
    let started = start(this, data, cx);
    let finished = started.is_ok() && focus.wait(cx, deadline, |_| with(data, |x| x.finished));
    focus.end(cx);
    started?;
    if !finished {
        with(data, |x| x.timed_out = true);
        terminate(data, cx)?;
    }
    end_of_body(this, data, generation, cx)
}

/// Asks the page's `fetch` for the request, and listens to what it says.
fn start(this: &JsValue, data: &JsObject, cx: &mut Context) -> JsResult<()> {
    let controller = native::construct_global(cx, "AbortController", &[])?;
    let signal = get(&controller.clone().into(), "signal", cx)?;
    let (method, url, headers, body, credentials, preflight, generation) = with(data, |x| {
        x.controller = HeapVal::from_js_value(controller.into());
        (
            x.method.clone(),
            x.url.clone().expect("an opened request has its URL"),
            x.headers.clone(),
            x.body.as_ref().map(|b| b.as_slice().to_vec()),
            x.credentials,
            // Chromium forces the preflight only for a request with a body to upload.
            x.upload_listener && x.body.is_some(),
            x.generation,
        )
    });
    // The URL's credentials go with it: `fetch` answers a `401` with them.
    let mut pairs = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        pairs.push(native::array(cx, vec![js_text(name), js_text(value)]));
    }
    let init = native::object(cx);
    let headers = native::array(cx, pairs);
    set(&init, "method", js_text(&method), cx)?;
    set(&init, "headers", headers, cx)?;
    let credentials = if credentials {
        "include"
    } else {
        "same-origin"
    };
    set(&init, "credentials", js_text(credentials), cx)?;
    set(&init, "signal", signal, cx)?;
    if let Some(bytes) = body {
        let array = JsUint8Array::from_iter(bytes, cx)?;
        set(&init, "body", array, cx)?;
    }
    let synchronous = with(data, |x| x.synchronous);
    let asked = (preflight, synchronous);
    let promise = match super::super::fetch::xhr_fetch(cx, &url, init.into(), asked) {
        Ok(promise) => promise,
        Err(error) => native::settled(Err(error), cx)?,
    };
    let xhr = HeapObj::from_js_object(this.as_object().expect("an XMLHttpRequest"));
    let on_response = closure(cx, "", 1, on_response, (xhr.clone(), generation));
    let on_failure = closure(cx, "", 1, on_failure, (xhr, generation));
    call_method(
        &promise,
        "then",
        &[on_response.into(), on_failure.into()],
        cx,
    )?;
    Ok(())
}

// ─── What the fetch says ────────────────────────────────────────────────────────────────────

/// The response's head is in: the request body has all gone, then the head is the request's.
fn on_response(
    _: &JsValue,
    args: &[JsValue],
    captures: &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let generation = captures.1;
    let Some((xhr, data)) = live(&captures.0, generation, cx)? else {
        return Ok(JsValue::undefined());
    };
    if !active(&data, cx) {
        return gone(&xhr, &data, cx);
    }
    let response = arg(args, 0);
    request_body_sent(&data, generation, cx)?;
    if !current(&data, generation) {
        return Ok(JsValue::undefined());
    }
    let head = head_of(&response, cx)?;
    let has_body = head.body;
    let synchronous = with(&data, |x| {
        x.length = length_of(&head.headers);
        x.response = head;
        if !x.synchronous {
            x.state = State::HeadersReceived;
        }
        x.synchronous
    });
    if !synchronous {
        ready_state_change(&xhr, cx)?;
        if !current(&data, generation) || with(&data, |x| x.state != State::HeadersReceived) {
            return Ok(JsValue::undefined());
        }
    }
    if !has_body {
        body_done(&xhr, &data, generation, cx)?;
        return Ok(JsValue::undefined());
    }
    let body = get(&response, "body", cx)?;
    let reader = call_method(&body, "getReader", &[], cx)?;
    read_next(&xhr, generation, reader, cx)?;
    Ok(JsValue::undefined())
}

/// The fetch failed before a head came: a network error, or the request's timeout.
fn on_failure(
    _: &JsValue,
    _: &[JsValue],
    captures: &(HeapObj, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let Some((xhr, data)) = live(&captures.0, captures.1, cx)? else {
        return Ok(JsValue::undefined());
    };
    failed(&xhr, &data, cx)?;
    Ok(JsValue::undefined())
}

/// The request's document is no longer fully active: its fetch is let go, and the request ends
/// as one that met a network error.
fn gone(xhr: &JsValue, data: &JsObject, cx: &mut Context) -> JsResult<JsValue> {
    terminate(data, cx)?;
    failed(xhr, data, cx)?;
    Ok(JsValue::undefined())
}

/// The fetch failed: a synchronous request's `send()` is told when it stops waiting.
fn failed(xhr: &JsValue, data: &JsObject, cx: &mut Context) -> JsResult<()> {
    let synchronous = with(data, |x| {
        x.response = Response::network_error();
        x.finished = true;
        x.synchronous
    });
    if synchronous {
        return Ok(());
    }
    handle_errors(xhr, data, cx)
}

/// The body has all come: a synchronous request's `send()` is told when it stops waiting.
fn body_done(xhr: &JsValue, data: &JsObject, generation: u32, cx: &mut Context) -> JsResult<()> {
    let synchronous = with(data, |x| {
        x.finished = true;
        x.synchronous
    });
    if synchronous {
        return Ok(());
    }
    end_of_body(xhr, data, generation, cx)
}

/// The request's body has all gone: what `upload` hears (the standard's
/// processRequestEndOfBody). The body goes in one write, so it hears it whole.
fn request_body_sent(data: &JsObject, generation: u32, cx: &mut Context) -> JsResult<()> {
    let heard = with(data, |x| {
        if x.upload_complete {
            return None;
        }
        x.upload_complete = true;
        let length = x.body.as_ref().map_or(0, |b| b.len() as u64);
        x.upload_listener.then(|| (x.upload.to_js_value(), length))
    });
    let Some((upload, length)) = heard else {
        return Ok(());
    };
    for kind in ["progress", "load", "loadend"] {
        progress(&upload, kind, length, length, cx)?;
        if !current(data, generation) {
            break;
        }
    }
    Ok(())
}

/// What a `Response` says of itself.
fn head_of(response: &JsValue, cx: &mut Context) -> JsResult<Response> {
    let status = get(response, "status", cx)?.to_u32(cx)? as u16;
    let status_text = text_of(&get(response, "statusText", cx)?, cx)?;
    let mut url = text_of(&get(response, "url", cx)?, cx)?;
    if let Some(at) = url.find('#') {
        url.truncate(at);
    }
    let headers = get(response, "headers", cx)?;
    let array_from = cx
        .intrinsics()
        .constructors()
        .array()
        .constructor()
        .get(js_string!("from"), cx)?;
    let pairs = verve::call(cx, &array_from, &JsValue::undefined(), &[headers])?;
    let mut list = Vec::new();
    for pair in list_of(&pairs, cx)? {
        if let [name, value] = list_of(&pair, cx)?.as_slice() {
            list.push((text_of(name, cx)?, text_of(value, cx)?));
        }
    }
    let body = !get(response, "body", cx)?.is_null_or_undefined();
    Ok(Response {
        error: false,
        status,
        status_text,
        url,
        headers: list,
        body,
    })
}

/// The `Content-Length` of a header list (the Fetch standard's "extract a length"): 0 when it
/// has none, or values that disagree, or one that is not a number.
fn length_of(headers: &[(String, String)]) -> u64 {
    // The body is counted as it is read, decoded: the length of an encoded one says nothing of
    // it, and progress is not computable (one of the two ways `xhr/progress-events-response-
    // data-gzip` allows).
    let encoded = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("content-encoding") && !v.trim().eq_ignore_ascii_case("identity")
    });
    if encoded {
        return 0;
    }
    let values: Vec<&str> = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .flat_map(|(_, v)| v.split(','))
        .map(|v| v.trim_matches([' ', '\t']))
        .collect();
    let Some(first) = values.first() else {
        return 0;
    };
    if values.iter().any(|v| v != first) || !first.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    first.parse().unwrap_or(0)
}

/// Asks the response's reader for its next chunk.
fn read_next(xhr: &JsValue, generation: u32, reader: JsValue, cx: &mut Context) -> JsResult<()> {
    let promise = call_method(&reader, "read", &[], cx)?;
    let xhr = HeapObj::from_js_object(xhr.as_object().expect("an XMLHttpRequest"));
    let captures = (xhr, generation, HeapVal::from_js_value(reader));
    let on_chunk = closure(cx, "", 1, on_chunk, captures.clone());
    let on_error = closure(cx, "", 1, on_body_error, captures);
    call_method(&promise, "then", &[on_chunk.into(), on_error.into()], cx)?;
    Ok(())
}

/// A chunk of the body, or its end. Chromium fires `readystatechange` for each chunk, and
/// `progress` at most every 50 ms.
fn on_chunk(
    _: &JsValue,
    args: &[JsValue],
    captures: &(HeapObj, u32, HeapVal),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let generation = captures.1;
    let Some((xhr, data)) = live(&captures.0, generation, cx)? else {
        return Ok(JsValue::undefined());
    };
    if !active(&data, cx) {
        return gone(&xhr, &data, cx);
    }
    let result = arg(args, 0);
    if get(&result, "done", cx)?.to_boolean() {
        body_done(&xhr, &data, generation, cx)?;
        return Ok(JsValue::undefined());
    }
    let value = get(&result, "value", cx)?;
    let bytes = verve::encoding::bytes_of(&value, cx)?.unwrap_or_default();
    let synchronous = with(&data, |x| x.synchronous);
    if synchronous {
        with(&data, |x| x.received.extend_from_slice(&bytes));
    } else if !bytes.is_empty() {
        let (received, length, due) = with(&data, |x| {
            x.received.extend_from_slice(&bytes);
            if x.state == State::HeadersReceived {
                x.state = State::Loading;
            }
            let now = Instant::now();
            let due = x
                .last_progress
                .is_none_or(|last| now.duration_since(last) >= PROGRESS_EVERY);
            if due {
                x.last_progress = Some(now);
                x.progress_loaded = Some(x.received.len() as u64);
            }
            (x.received.len() as u64, x.length, due)
        });
        ready_state_change(&xhr, cx)?;
        if !current(&data, generation) {
            return Ok(JsValue::undefined());
        }
        if due {
            progress(&xhr, "progress", received, length, cx)?;
            if !current(&data, generation) {
                return Ok(JsValue::undefined());
            }
        }
    }
    read_next(&xhr, generation, captures.2.to_js_value(), cx)?;
    Ok(JsValue::undefined())
}

/// The body failed part way: a network error, or the request's timeout.
fn on_body_error(
    _: &JsValue,
    _: &[JsValue],
    captures: &(HeapObj, u32, HeapVal),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let Some((xhr, data)) = live(&captures.0, captures.1, cx)? else {
        return Ok(JsValue::undefined());
    };
    failed(&xhr, &data, cx)?;
    Ok(JsValue::undefined())
}

/// The standard's "handle response end-of-body".
fn end_of_body(xhr: &JsValue, data: &JsObject, generation: u32, cx: &mut Context) -> JsResult<()> {
    handle_errors(xhr, data, cx)?;
    let (error, transmitted, length, flush) = with(data, |x| {
        let transmitted = x.received.len() as u64;
        // As Chromium's throttle: the end fires what `progress` held back, never the same
        // `loaded` twice.
        let flush = !x.synchronous && x.progress_loaded != Some(transmitted);
        (x.response.error, transmitted, x.length, flush)
    });
    if error || !current(data, generation) {
        return Ok(());
    }
    if flush {
        progress(xhr, "progress", transmitted, length, cx)?;
        if !current(data, generation) {
            return Ok(());
        }
    }
    with(data, |x| {
        x.state = State::Done;
        x.send_invoked = false;
        x.body = None;
    });
    prune_finished(cx)?;
    ready_state_change(xhr, cx)?;
    // As Chromium: a listener that opened or aborted the request again takes `load` away.
    if !current(data, generation) || with(data, |x| x.state != State::Done) {
        return Ok(());
    }
    progress(xhr, "load", transmitted, length, cx)?;
    progress(xhr, "loadend", transmitted, length, cx)?;
    Ok(())
}

/// The standard's "handle errors": a timeout, else a network error, takes the request error
/// steps.
fn handle_errors(xhr: &JsValue, data: &JsObject, cx: &mut Context) -> JsResult<()> {
    let (invoked, timed_out, error) =
        with(data, |x| (x.send_invoked, x.timed_out, x.response.error));
    if !invoked {
        return Ok(());
    }
    if timed_out {
        request_error(xhr, data, "timeout", cx)
    } else if error {
        request_error(xhr, data, "error", cx)
    } else {
        Ok(())
    }
}

/// The standard's request error steps, with `event` (`error`, `abort` or `timeout`). A
/// synchronous request throws instead of firing.
fn request_error(xhr: &JsValue, data: &JsObject, event: &str, cx: &mut Context) -> JsResult<()> {
    let (synchronous, url) = with(data, |x| {
        x.state = State::Done;
        x.send_invoked = false;
        x.body = None;
        x.received.clear();
        x.response = Response::network_error();
        let url = x.url.as_ref().map(url::Url::to_string).unwrap_or_default();
        (x.synchronous, url)
    });
    prune_finished(cx)?;
    if synchronous {
        let name = match event {
            "abort" => "AbortError",
            "timeout" => "TimeoutError",
            _ => "NetworkError",
        };
        let message =
            format!("Failed to execute 'send' on 'XMLHttpRequest': Failed to load '{url}'.");
        return Err(crate::bind::dom_error(cx, &message, name));
    }
    ready_state_change(xhr, cx)?;
    let upload = with(data, |x| {
        if x.upload_complete {
            return None;
        }
        x.upload_complete = true;
        x.upload_listener.then(|| x.upload.to_js_value())
    });
    if let Some(upload) = upload {
        progress(&upload, event, 0, 0, cx)?;
        progress(&upload, "loadend", 0, 0, cx)?;
    }
    progress(xhr, event, 0, 0, cx)?;
    progress(xhr, "loadend", 0, 0, cx)?;
    Ok(())
}

// ─── abort() and timeout ────────────────────────────────────────────────────────────────────

pub(super) fn abort(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    terminate(&data, cx)?;
    let (state, invoked) = with(&data, |x| (x.state, x.send_invoked));
    if (state == State::Opened && invoked)
        || matches!(state, State::HeadersReceived | State::Loading)
    {
        request_error(this, &data, "abort", cx)?;
    }
    // A request that is done is unsent again, and says nothing of it.
    with(&data, |x| {
        if x.state == State::Done {
            x.state = State::Unsent;
            x.response = Response::network_error();
        }
    });
    Ok(JsValue::undefined())
}

/// Starts the request's timer again, for what is left of `timeout` since `send()`.
pub(super) fn arm_timeout(xhr: &JsValue, data: &JsObject, cx: &mut Context) {
    let (timeout, started, generation, timer) = with(data, |x| {
        x.timer = x.timer.wrapping_add(1);
        (x.timeout, x.started, x.generation, x.timer)
    });
    let Some(object) = xhr.as_object().filter(|_| timeout != 0) else {
        return;
    };
    let elapsed = started.map_or(0., |s| s.elapsed().as_secs_f64() * 1000.);
    let captures = (HeapObj::from_js_object(object), generation, timer);
    let callback = closure(cx, "", 0, on_timeout, captures);
    let delay = (f64::from(timeout) - elapsed).max(0.);
    verve::set_timeout(cx, callback.into(), delay, false, Vec::new());
}

fn on_timeout(
    _: &JsValue,
    _: &[JsValue],
    captures: &(HeapObj, u32, u32),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let Some((xhr, data)) = live(&captures.0, captures.1, cx)? else {
        return Ok(JsValue::undefined());
    };
    if with(&data, |x| x.timer != captures.2 || !x.send_invoked) {
        return Ok(JsValue::undefined());
    }
    with(&data, |x| x.timed_out = true);
    terminate(&data, cx)?;
    handle_errors(&xhr, &data, cx)?;
    Ok(JsValue::undefined())
}

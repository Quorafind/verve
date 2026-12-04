//! Asking for things: through the embedder's [`Loader`] when it answers the scheme, through the
//! realm's own `fetch` for the network's (`http`, `https`, `data`, `blob`), and the page's own
//! `fetch` the same way round.

use boa_engine::object::builtins::{JsArrayBuffer, JsFunction, JsPromise, JsUint8Array};
use boa_engine::{Context, JsError, JsObject, JsResult, JsValue};
use boa_gc::{Finalize, Trace};
use url::Url;
use verve::native::{self, closure, get, invoke, js_text, object};

use super::{Destination, Inbox, LoadError, LoadRequest, LoadResult, Wait};
use crate::state::shared;

/// The schemes Verve's own `fetch` answers.
/// Whether the realm's own `fetch` answers `scheme`.
pub(crate) fn is_network(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "data" | "blob")
}

/// Decodes response bytes honoring BOM, HTTP `Content-Type` `charset`, and (for HTML documents)
/// `<meta charset>` / `<meta http-equiv="content-type">` hints.
pub(crate) fn decoded_text_for(
    bytes: &[u8],
    content_type: Option<&str>,
    sniff_html: bool,
) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, false);
    }
    let label = content_type
        .and_then(charset_from_content_type)
        .or_else(|| sniff_html.then(|| sniff_html_charset(bytes)).flatten());
    match label.as_deref().map(normalize_charset) {
        Some("windows-1252") => decode_windows_1252(bytes),
        Some("utf-16le") => decode_utf16(bytes, true),
        Some("utf-16be") => decode_utf16(bytes, false),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn charset_from_content_type(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("charset") {
            let val = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            if !val.is_empty() {
                return Some(val.to_ascii_lowercase());
            }
        }
    }
    None
}

fn sniff_html_charset(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(2048)];
    let lower: String = head
        .iter()
        .map(|&b| {
            if b.is_ascii() {
                (b as char).to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel + 5;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &lower[start..start + end_rel];
        if let Some(cs) = extract_charset_token(tag) {
            return Some(cs);
        }
        pos = start + end_rel + 1;
    }
    None
}

fn extract_charset_token(tag: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(idx) = rest.find("charset") {
        let after = rest[idx + 7..].trim_start();
        let Some(after) = after.strip_prefix('=') else {
            rest = &rest[idx + 7..];
            continue;
        };
        let after = after.trim_start();
        let (val, _) = if let Some(q) = after.strip_prefix('"') {
            q.split_once('"').unwrap_or((q, ""))
        } else if let Some(q) = after.strip_prefix('\'') {
            q.split_once('\'').unwrap_or((q, ""))
        } else {
            let end = after
                .find(|c: char| c.is_ascii_whitespace() || matches!(c, ';' | '"' | '\'' | '/'))
                .unwrap_or(after.len());
            (&after[..end], "")
        };
        let val = val.trim();
        if !val.is_empty() {
            return Some(val.to_owned());
        }
        rest = after;
    }
    None
}

fn normalize_charset(label: &str) -> &'static str {
    match label.trim().to_ascii_lowercase().as_str() {
        "iso-8859-1" | "iso_8859-1" | "iso8859-1" | "iso88591" | "latin1" | "latin-1" | "l1"
        | "windows-1252" | "cp1252" | "x-cp1252" | "ascii" | "us-ascii" | "ansi_x3.4-1968"
        | "csisolatin1" | "ibm819" | "cp819" => "windows-1252",
        "utf-16" | "utf-16le" | "utf16" | "utf16le" => "utf-16le",
        "utf-16be" | "utf16be" => "utf-16be",
        _ => "utf-8",
    }
}

/// WHATWG Encoding Standard windows-1252 `0x80..=0x9F` code point table.
const WIN1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_windows_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x80..=0x9F).contains(&b) {
            out.push(WIN1252_80_9F[(b - 0x80) as usize]);
        } else {
            out.push(char::from(b));
        }
    }
    out
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// Whether the loader answers `scheme`.
fn loader_handles(context: &Context, scheme: &str) -> bool {
    shared(context)
        .borrow()
        .load
        .loader
        .as_ref()
        .is_some_and(|loader| loader.handles(scheme))
}

/// Whether a page's `fetch` of `url` is the loader's to answer: it handles the scheme, and does
/// not leave it to the realm's own `fetch`.
pub(crate) fn claims(context: &Context, url: &Url) -> bool {
    loader_handles(context, url.scheme()) && !forwards(context, url)
}

/// Whether the loader has the realm's own `fetch` answer the scheme of `url`.
pub(crate) fn forwards(context: &Context, url: &Url) -> bool {
    loader_says(context, |loader| loader.forwards(url.scheme()))
}

/// Whether `fetch()` may use the scheme of `url`, which the loader forwards.
pub(crate) fn allows_fetch(context: &Context, url: &Url) -> bool {
    loader_says(context, |loader| loader.allows_fetch(url.scheme()))
}

fn loader_says(context: &Context, ask: impl FnOnce(&dyn super::Loader) -> bool) -> bool {
    shared(context)
        .borrow()
        .load
        .loader
        .as_ref()
        .is_some_and(|loader| ask(loader.as_ref()))
}

/// Whether the page may send itself to `url` besides the network's addresses: Chromium blocks
/// a page's own navigation to `data:`, and to `file:` unless the page is one; the loader's
/// schemes are the app's.
pub(crate) fn navigable(context: &Context, url: &Url) -> bool {
    let state = shared(context);
    let (active, own) = {
        let state = state.borrow();
        (state.load.active, state.url.scheme().to_owned())
    };
    active
        && match url.scheme() {
            "file" => own == "file",
            "data" | "blob" => false,
            scheme => loader_handles(context, scheme),
        }
}

/// Asks for `url`; the answer is taken by [`crate::Document::pump_loads`] and handed to `wait`.
pub(crate) fn start(context: &mut Context, url: Url, destination: Destination, wait: Wait) {
    start_with_headers(context, url, destination, Vec::new(), wait);
}

/// Asks for `url` with explicit request headers (e.g. `Range` for media streaming).
pub(crate) fn start_with_headers(
    context: &mut Context,
    url: Url,
    destination: Destination,
    headers: Vec<(String, String)>,
    wait: Wait,
) {
    let (token, inbox, loader) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let load = &mut state.load;
        let token = load.next;
        load.next += 1;
        load.waiting.insert(token, wait);
        (token, load.inbox.clone(), load.loader.clone())
    };
    let initiator = match destination {
        Destination::Document => None,
        _ => Some(shared(context).borrow().url.clone()),
    };
    let request = LoadRequest {
        url,
        destination,
        initiator,
        method: "GET".into(),
        headers,
        body: None,
    };
    send(context, request, inbox, token, loader);
}

fn send(
    context: &mut Context,
    request: LoadRequest,
    inbox: Inbox,
    token: u64,
    loader: Option<std::rc::Rc<dyn super::Loader>>,
) {
    let scheme = request.url.scheme().to_owned();
    let document = request.destination == Destination::Document;
    let claimed = loader
        .as_ref()
        .is_some_and(|l| l.handles(&scheme) || !is_network(&scheme));
    match loader.filter(|_| claimed) {
        Some(loader) => loader.fetch(
            request,
            Box::new(move |result| inbox.borrow_mut().push((token, result))),
        ),
        None if is_network(&scheme) => through_fetch(
            context,
            request.url,
            &request.headers,
            (inbox, token),
            document,
        ),
        None => inbox
            .borrow_mut()
            .push((token, LoadResult::failed(request.url, -2, "ERR_FAILED"))),
    }
}

/// Where a result goes when the realm's `fetch` has it.
#[derive(Trace, Finalize)]
struct Reply {
    #[unsafe_ignore_trace]
    inbox: Inbox,
    token: u64,
    #[unsafe_ignore_trace]
    url: Url,
    response: Option<JsObject>,
    /// Whether this is the load of a document, which may turn out to be an attachment.
    document: bool,
}

impl Reply {
    fn push(
        &self,
        status: u16,
        url: Option<Url>,
        mime: Option<String>,
        headers: Vec<(String, String)>,
        body: Result<Vec<u8>, LoadError>,
    ) {
        let result = LoadResult {
            status,
            url: url.unwrap_or_else(|| self.url.clone()),
            mime,
            headers,
            body,
        };
        self.inbox.borrow_mut().push((self.token, result));
    }

    /// The answer is an attachment: no body, and the header that says so.
    fn attached(&self, status: u16, disposition: String) {
        let result = LoadResult {
            status,
            url: self.url.clone(),
            mime: None,
            headers: vec![("content-disposition".to_owned(), disposition)],
            body: Ok(Vec::new()),
        };
        self.inbox.borrow_mut().push((self.token, result));
    }

    fn fail(&self) {
        self.fail_with(None);
    }

    fn fail_with(&self, detail: Option<String>) {
        let description = match detail.filter(|d| !d.is_empty()) {
            Some(detail) => format!("ERR_FAILED: {detail}"),
            None => "ERR_FAILED".into(),
        };
        let error = LoadError {
            code: -2,
            description,
        };
        self.push(0, None, None, Vec::new(), Err(error));
    }
}

fn through_fetch(
    context: &mut Context,
    url: Url,
    headers: &[(String, String)],
    (inbox, token): (Inbox, u64),
    document: bool,
) {
    let reply = Reply {
        inbox,
        token,
        url,
        response: None,
        document,
    };
    let started = (|| -> JsResult<()> {
        // The runtime's own `fetch`, not the page's: a page that wraps `window.fetch` does not
        // see its own scripts and sheets go by.
        let fetch = shared(context)
            .borrow()
            .load
            .original_fetch
            .clone()
            .unwrap_or_default();
        let mut call_args = vec![js_text(reply.url.as_str())];
        if !headers.is_empty() {
            let init = object(context);
            let hdr_obj = object(context);
            for (name, value) in headers {
                let _ = hdr_obj.set(
                    boa_engine::JsString::from(name.as_str()),
                    js_text(value),
                    false,
                    context,
                );
            }
            let _ = init.set(
                boa_engine::js_string!("headers"),
                JsValue::from(hdr_obj),
                false,
                context,
            );
            call_args.push(init.into());
        }
        let promise = verve::call(context, &fetch, &JsValue::undefined(), &call_args)?;
        let on_response = closure(context, "response", 0, got_response, copy_of(&reply));
        let on_error = closure(context, "failed", 0, failed, copy_of(&reply));
        invoke(
            &promise,
            "then",
            &[on_response.into(), on_error.into()],
            context,
        )?;
        Ok(())
    })();
    if started.is_err() {
        reply.fail();
    }
}

fn copy_of(reply: &Reply) -> Reply {
    Reply {
        inbox: reply.inbox.clone(),
        token: reply.token,
        url: reply.url.clone(),
        response: reply.response.clone(),
        document: reply.document,
    }
}

fn failed(
    _: &JsValue,
    args: &[JsValue],
    reply: &Reply,
    context: &mut Context,
) -> JsResult<JsValue> {
    reply.fail_with(describe_rejection(args.first(), context));
    Ok(JsValue::undefined())
}

fn describe_rejection(value: Option<&JsValue>, context: &mut Context) -> Option<String> {
    let val = value?;
    let mut parts = Vec::new();
    let msg = get(val, "message", context)
        .ok()
        .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()))
        .or_else(|| {
            val.to_string(context)
                .ok()
                .map(|s| s.to_std_string_escaped())
        })
        .unwrap_or_default();
    if !msg.is_empty() && msg != "undefined" {
        parts.push(msg);
    }
    if let Ok(cause) = get(val, "cause", context)
        && !cause.is_undefined()
        && !cause.is_null()
    {
        let code = get(&cause, "code", context)
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()));
        let cause_msg = get(&cause, "message", context)
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()))
            .or_else(|| {
                cause
                    .to_string(context)
                    .ok()
                    .map(|s| s.to_std_string_escaped())
            });
        let detail = match (code, cause_msg) {
            (Some(c), Some(m)) if !m.contains(&c) => format!("{c}: {m}"),
            (_, Some(m)) => m,
            (Some(c), None) => c,
            (None, None) => String::new(),
        };
        if !detail.is_empty() && detail != "undefined" {
            parts.push(detail);
        }
    }
    let joined = parts.join(" — ");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(180).collect())
    }
}

/// The runtime's `fetch` answered. The page can replace what the chain calls on the response
/// (`Response.prototype.arrayBuffer`): a step that throws fails the load, which would else wait
/// for an answer that never comes.
fn got_response(
    _: &JsValue,
    args: &[JsValue],
    reply: &Reply,
    context: &mut Context,
) -> JsResult<JsValue> {
    if read_response(args, reply, context).is_err() {
        reply.fail();
    }
    Ok(JsValue::undefined())
}

fn read_response(args: &[JsValue], reply: &Reply, context: &mut Context) -> JsResult<()> {
    let response = args.first().and_then(JsValue::as_object);
    let Some(response) = response else {
        reply.fail();
        return Ok(());
    };
    if reply.document && save_instead(&response, reply, context)? {
        return Ok(());
    }
    let body = invoke(&response.clone().into(), "arrayBuffer", &[], context)?;
    let mut next = copy_of(reply);
    next.response = Some(response);
    let on_body = closure(context, "body", 0, got_body, copy_of(&next));
    let on_error = closure(context, "failed", 0, failed, next);
    invoke(&body, "then", &[on_body.into(), on_error.into()], context)?;
    Ok(())
}

/// A document whose head says it is an attachment is saved, not shown: its body is given up on
/// unread, and the load is told only what it needs to hand the address to the embedder.
fn save_instead(response: &JsObject, reply: &Reply, context: &mut Context) -> JsResult<bool> {
    let response: JsValue = response.clone().into();
    let headers = get(&response, "headers", context)?;
    let disposition = invoke(&headers, "get", &[js_text("content-disposition")], context)?;
    let Some(disposition) = disposition
        .as_string()
        .map(|text| text.to_std_string_escaped())
    else {
        return Ok(false);
    };
    if !super::is_attachment(&[("content-disposition".to_owned(), disposition.clone())]) {
        return Ok(false);
    }
    let body = get(&response, "body", context)?;
    // The cancelled body's promise is not awaited: nothing in it matters any more.
    let _ = invoke(&body, "cancel", &[], context);
    let status = get(&response, "status", context)?
        .to_u32(context)
        .unwrap_or(0) as u16;
    reply.attached(status, disposition);
    Ok(true)
}

fn got_body(
    _: &JsValue,
    args: &[JsValue],
    reply: &Reply,
    context: &mut Context,
) -> JsResult<JsValue> {
    if read_body(args, reply, context).is_err() {
        reply.fail();
    }
    Ok(JsValue::undefined())
}

fn read_body(args: &[JsValue], reply: &Reply, context: &mut Context) -> JsResult<()> {
    let response: JsValue = reply.response.clone().map(Into::into).unwrap_or_default();
    let status = get(&response, "status", context)?
        .to_u32(context)
        .unwrap_or(0) as u16;
    let headers_obj = get(&response, "headers", context)?;
    let read_header = |name: &str, cx: &mut Context| -> JsResult<Option<String>> {
        let val = invoke(&headers_obj, "get", &[js_text(name)], cx)?;
        Ok(val.as_string().map(|m| m.to_std_string_escaped()))
    };
    let mime = read_header("content-type", context)?;
    let mut kept_headers = Vec::new();
    for name in [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
    ] {
        if let Some(value) = read_header(name, context)? {
            kept_headers.push((name.to_owned(), value));
        }
    }
    // Where it came from after redirects: relative addresses in it resolve against that.
    // The runtime's own getter, not the page's: `Response.prototype.url` may be replaced.
    let getter = shared(context).borrow().load.original_response_url.clone();
    let finally = match getter.as_ref().and_then(JsValue::as_callable) {
        Some(getter) => getter.call(&response, &[], context)?,
        None => JsValue::undefined(),
    };
    let finally = finally
        .as_string()
        .and_then(|u| Url::parse(&u.to_std_string_escaped()).ok());
    let bytes = args
        .first()
        .and_then(JsValue::as_object)
        .and_then(|o| JsArrayBuffer::from_object(o.clone()).ok())
        .and_then(|buffer| buffer.data().map(|data| data.to_vec()));
    match bytes {
        Some(bytes) => reply.push(status, finally, mime, kept_headers, Ok(bytes)),
        None => reply.fail(),
    }
    Ok(())
}

/// The page's own `fetch` of an address the loader answers: a promise for a `Response`.
pub(crate) fn fetch_response(context: &mut Context, url: Url, method: &str) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let (token, inbox, loader) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let load = &mut state.load;
        let token = load.next;
        load.next += 1;
        load.waiting
            .insert(token, Wait::Fetch(resolvers.resolve, resolvers.reject));
        (token, load.inbox.clone(), load.loader.clone())
    };
    let initiator = Some(shared(context).borrow().url.clone());
    let request = LoadRequest {
        url,
        destination: Destination::Fetch,
        initiator,
        method: method.to_owned(),
        headers: Vec::new(),
        body: None,
    };
    send(context, request, inbox, token, loader);
    Ok(promise.into())
}

/// A loader's answer to a page's `fetch`: the `Response`, or the `TypeError` fetch rejects with.
pub(crate) fn answer(
    runtime: &mut verve::Runtime,
    resolve: JsFunction,
    reject: JsFunction,
    result: LoadResult,
) {
    let context = runtime.context();
    let outcome = (|| -> JsResult<(bool, JsValue)> {
        let Ok(body) = result.body else {
            let error = verve::native::type_error("Failed to fetch");
            return Ok((false, JsError::into_opaque(error, context)?));
        };
        let bytes = JsUint8Array::from_iter(body, context)?;
        let init = object(context);
        init.set(
            boa_engine::js_string!("status"),
            result.status,
            false,
            context,
        )?;
        if let Some(mime) = &result.mime {
            let headers = native::object(context);
            headers.set(
                boa_engine::js_string!("content-type"),
                js_text(mime),
                false,
                context,
            )?;
            init.set(boa_engine::js_string!("headers"), headers, false, context)?;
        }
        let response =
            verve::native::construct_global(context, "Response", &[bytes.into(), init.into()])?;
        Ok((true, response.into()))
    })();
    let (ok, value) = outcome.unwrap_or((false, JsValue::undefined()));
    let settle = if ok { resolve } else { reject };
    if let Err(error) = settle.call(&JsValue::undefined(), &[value], runtime.context()) {
        verve::report(runtime.context(), &error);
    }
    runtime.run_microtasks();
}

#[cfg(test)]
mod charset_tests {
    use super::decoded_text_for;

    #[test]
    fn decodes_iso_8859_1_from_header_and_meta() {
        let bytes = b"Google offered in: Fran\xe7ais \x80";
        assert_eq!(
            decoded_text_for(bytes, Some("text/html; charset=ISO-8859-1"), true),
            "Google offered in: Français €"
        );
        let html = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=ISO-8859-1\">Fran\xe7ais";
        assert_eq!(
            decoded_text_for(html, Some("text/html"), true),
            "<meta http-equiv=\"Content-Type\" content=\"text/html; charset=ISO-8859-1\">Français"
        );
    }

    #[test]
    fn decodes_utf16_bom() {
        let bytes = [0xFF, 0xFE, b'H', 0, b'i', 0];
        assert_eq!(decoded_text_for(&bytes, None, true), "Hi");
    }
}

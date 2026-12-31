//! Asking for things: through the embedder's [`Loader`] when it answers the scheme, through the
//! realm's own `fetch` for the network's (`http`, `https`, `data`, `blob`), and the page's own
//! `fetch` the same way round.

use boa_engine::heap::HeapObj;
use boa_engine::object::builtins::{JsArrayBuffer, JsFunction, JsPromise, JsUint8Array};
use boa_engine::{Context, JsError, JsObject, JsResult, JsValue};
use boa_heap::Trace;
use url::Url;
use verve::browser_net::RequestSource;
use verve::native::{self, closure, get, invoke, js_text, object};

use super::{
    CorsMode, Destination, Inbox, LoadError, LoadRequest, LoadResult, Piece, Pieces, Wait,
};
use crate::dom::NodeId;
use crate::state::shared;

/// Fetch 的重定向链不属于公开的 Loader 协议；只随引擎内部响应和预加载传递。
#[derive(Clone)]
pub(crate) struct Received {
    pub(super) result: LoadResult,
    pub(super) origin: Origin,
}

#[derive(Clone, Copy)]
pub(super) enum Origin {
    Loader,
    Fetch { crossed: Option<bool>, cors: bool },
}

impl From<LoadResult> for Received {
    fn from(result: LoadResult) -> Self {
        Self {
            result,
            origin: Origin::Loader,
        }
    }
}

/// Whether a response says it is to be saved, not shown (`Content-Disposition: attachment`).
pub(super) fn is_attachment(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-disposition")
            && value
                .trim_start()
                .get(..10)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("attachment"))
    })
}

#[cfg(test)]
mod tests {
    use super::is_attachment;

    #[test]
    fn only_an_attachment_disposition_is_saved() {
        let header = |value: &str| vec![("Content-Disposition".to_owned(), value.to_owned())];
        assert!(is_attachment(&header("attachment; filename=\"a.txt\"")));
        assert!(is_attachment(&header("Attachment")));
        assert!(!is_attachment(&header("inline")));
        assert!(!is_attachment(&[]));
    }
}

/// The schemes Verve's own `fetch` answers.
/// Whether the realm's own `fetch` answers `scheme`.
pub(crate) fn is_network(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "data" | "blob")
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
    let how = (CorsMode::NoCors, wait.node());
    start_as(context, (url, destination), headers, how, wait);
}

pub(super) fn start_document(
    context: &mut Context,
    url: Url,
    source: RequestSource,
    post: Option<crate::FormPost>,
) {
    start_from(
        context,
        (url, Destination::Document),
        Vec::new(),
        (CorsMode::NoCors, None),
        Wait::Document,
        Some((source, post)),
    );
}

pub(super) fn start_frame(
    context: &mut Context,
    url: Url,
    (iframe, navigation): (NodeId, u64),
    client: NodeId,
    user_activated: bool,
) {
    // 只携带这次导航的可信点击，不继承文档或宿主窗口的历史激活。
    let mut source = resource_source(context, Some(client));
    source.user_activated = user_activated;
    start_from(
        context,
        (url, Destination::Frame),
        Vec::new(),
        (CorsMode::NoCors, Some(client)),
        Wait::Frame(iframe, navigation),
        Some((source, None)),
    );
}

/// Asks for `url` in CORS mode `cors`, for the document of `client` (the window's when
/// `None`): a `cors` load of another origin goes only as the server allows it.
pub(crate) fn start_as(
    context: &mut Context,
    target: (Url, Destination),
    headers: Vec<(String, String)>,
    how: (CorsMode, Option<NodeId>),
    wait: Wait,
) {
    start_from(context, target, headers, how, wait, None);
}

fn start_from(
    context: &mut Context,
    (url, destination): (Url, Destination),
    mut headers: Vec<(String, String)>,
    (cors, client): (CorsMode, Option<NodeId>),
    mut wait: Wait,
    navigation: Option<(RequestSource, Option<crate::FormPost>)>,
) {
    let (token, inbox, loader) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if headers.is_empty()
            && matches!(
                destination,
                Destination::Script
                    | Destination::Style
                    | Destination::Module
                    | Destination::Image
                    | Destination::Font
            )
            && !matches!(wait, Wait::Preload(_))
        {
            let Some(next) = super::preload::attach(&mut state, &url, destination, cors, wait)
            else {
                return;
            };
            wait = next;
        }
        let load = &mut state.load;
        let token = load.next;
        load.next += 1;
        load.waiting.insert(token, wait);
        (token, load.inbox.clone(), load.loader.clone())
    };
    super::timing::begin(context, token, &url, destination, client);
    let initiator = match destination {
        Destination::Document => None,
        _ => Some(shared(context).borrow().url.clone()),
    };
    let (source, post) = navigation.unwrap_or_else(|| (resource_source(context, client), None));
    let body = post.map(|post| {
        headers.push((
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        post.0.into_bytes()
    });
    let request = LoadRequest {
        url,
        destination,
        initiator,
        method: if body.is_some() { "POST" } else { "GET" }.into(),
        headers,
        body,
        cors,
    };
    send(context, (request, source), inbox, token, loader);
}

/// 按发起文档的安全源生成元数据，沙箱帧的 "null" 不能用地址栏 URL 替代。
fn resource_source(context: &Context, client: Option<NodeId>) -> RequestSource {
    let state = shared(context);
    let state = state.borrow();
    let doc = client.map_or(state.dom.document, |node| state.dom.node_document(node));
    RequestSource {
        origin: Some(state.document_origin(doc)),
        user_activated: false,
    }
}

/// What asks for a load of `destination`, as the console names it.
fn asker(destination: Destination) -> &'static str {
    match destination {
        Destination::Script | Destination::Module => "script",
        Destination::Font => "font",
        Destination::Image | Destination::Icon => "image",
        Destination::Style => "CSS stylesheet",
        Destination::Media => "media",
        Destination::Document | Destination::Frame | Destination::Fetch => "resource",
    }
}

fn send(
    context: &mut Context,
    (request, source): (LoadRequest, RequestSource),
    inbox: Inbox,
    token: u64,
    loader: Option<std::rc::Rc<dyn super::Loader>>,
) {
    let scheme = request.url.scheme().to_owned();
    // 来源仅描述请求。导航和经典资源不能因为存在发起方就启用 CORS。
    let origin = match request.cors {
        CorsMode::Cors { .. } if !shared(context).borrow().universal_access => {
            source.origin.clone()
        }
        _ => None,
    };
    // The window's document is read as it arrives.
    let pieces = matches!(request.destination, Destination::Document)
        .then(|| shared(context).borrow().load.pieces.clone());
    let claimed = loader
        .as_ref()
        .is_some_and(|l| l.handles(&scheme) || !is_network(&scheme));
    match loader.filter(|_| claimed) {
        Some(loader) => {
            let mut request = request;
            if let Some(origin) = origin.filter(|_| loader.forwards(&scheme))
                // An opaque origin (`null`) is no address's, its own scheme's included.
                && (origin == "null"
                    || shared(context).borrow().schemes.origin_of(&request.url) != origin)
            {
                let allowed = loader.cors_schemes();
                if !allowed.contains(&scheme) {
                    let reason = verve::browser_net::cross_scheme_refusal(&allowed);
                    let what = asker(request.destination);
                    let said = format!(
                        "Access to {what} at '{}' from origin '{origin}' has been blocked by \
                         CORS policy: {reason}",
                        request.url
                    );
                    verve::console_line(context, verve::Level::Error, said);
                    let failed = LoadResult::failed(request.url, -2, "ERR_FAILED");
                    inbox.borrow_mut().push((token, failed.into()));
                    return;
                }
                // Electron sends a `cors` load of another origin with the page's.
                request.headers.push(("Origin".to_owned(), origin));
            }
            loader.fetch(
                request,
                Box::new(move |result| inbox.borrow_mut().push((token, result.into()))),
            );
        }
        None if is_network(&scheme) => {
            let cors = match (request.cors, origin) {
                (CorsMode::Cors { credentials }, Some(origin)) => Some(CorsLoad {
                    origin,
                    credentials,
                    what: asker(request.destination),
                }),
                _ => None,
            };
            through_fetch(context, request, (inbox, token, pieces), cors, source);
        }
        None => inbox.borrow_mut().push((
            token,
            LoadResult::failed(request.url, -2, "ERR_FAILED").into(),
        )),
    }
}

/// Where a result goes when the realm's `fetch` has it.
#[derive(Trace)]
struct Reply {
    #[boa_heap(ignore)]
    inbox: Inbox,
    token: u64,
    #[boa_heap(ignore)]
    url: Url,
    response: Option<HeapObj>,
    cors: bool,
    /// Whether this is the load of a document, which may turn out to be an attachment.
    document: bool,
    /// 合并在预加载中的样式表仍然需要原始响应的缓存声明。
    style: bool,
    /// Where the pieces of a body read as it arrives go: the window's document's.
    #[boa_heap(ignore)]
    pieces: Option<Pieces>,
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
        let crossed = self
            .response
            .as_ref()
            .and_then(|response| verve::fetch_cross_origin_redirect(&response.to_js_object()));
        let origin = Origin::Fetch {
            crossed,
            cors: self.cors,
        };
        self.inbox
            .borrow_mut()
            .push((self.token, Received { result, origin }));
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
        self.inbox.borrow_mut().push((self.token, result.into()));
    }

    fn fail(&self) {
        self.fail_with(None);
    }

    /// A piece of a body read as it arrives.
    fn piece(&self, piece: Piece) {
        if let Some(pieces) = &self.pieces {
            pieces.borrow_mut().push((self.token, piece));
        }
    }

    fn fail_with(&self, detail: Option<String>) {
        self.push(0, None, None, Vec::new(), Err(broken(detail)));
    }
}

/// A `cors` load, as the realm's `fetch` is asked to send it.
struct CorsLoad {
    /// The origin of the document it is for.
    origin: String,
    credentials: bool,
    what: &'static str,
}

fn through_fetch(
    context: &mut Context,
    request: LoadRequest,
    (inbox, token, pieces): (Inbox, u64, Option<Pieces>),
    cors: Option<CorsLoad>,
    source: RequestSource,
) {
    use verve::browser_net::ResourceType;
    let destination = request.destination;
    let headers = &request.headers;
    let cors_mode = matches!(request.cors, CorsMode::Cors { .. });
    let kind = match destination {
        Destination::Document => ResourceType::MainFrame,
        Destination::Frame => ResourceType::SubFrame,
        Destination::Script | Destination::Module => ResourceType::Script,
        Destination::Style => ResourceType::Stylesheet,
        Destination::Image | Destination::Icon => ResourceType::Image,
        Destination::Font => ResourceType::Font,
        Destination::Media => ResourceType::Media,
        Destination::Fetch => ResourceType::Xhr,
    };
    let reply = Reply {
        inbox,
        token,
        url: request.url,
        response: None,
        cors: cors.is_some(),
        document: matches!(destination, Destination::Document | Destination::Frame),
        style: destination == Destination::Style,
        pieces,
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
        if !headers.is_empty() || cors.is_some() || request.body.is_some() {
            let init = object(context);
            if let Some(body) = request.body {
                let bytes = JsUint8Array::from_iter(body, context)?;
                init.set(
                    boa_engine::js_string!("method"),
                    js_text(&request.method),
                    false,
                    context,
                )?;
                init.set(boa_engine::js_string!("body"), bytes, false, context)?;
            }
            if let Some(cors) = &cors {
                let credentials = if cors.credentials {
                    "include"
                } else {
                    "same-origin"
                };
                init.set(
                    boa_engine::js_string!("mode"),
                    js_text("cors"),
                    false,
                    context,
                )?;
                init.set(
                    boa_engine::js_string!("credentials"),
                    js_text(credentials),
                    false,
                    context,
                )?;
            }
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
        // The DOM's own load: its headers are the browser's, not a page's.
        let call = |cx: &mut Context| {
            verve::browser_net::as_host_resource_from(cx, kind, source, cors_mode, |cx| {
                verve::call(cx, &fetch, &JsValue::undefined(), &call_args)
            })
        };
        let promise = match &cors {
            // The page's own load: the same-origin policy holds for it.
            Some(cors) => verve::browser_net::as_page(context, &cors.origin, cors.what, call)?,
            None => call(context)?,
        };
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
        cors: reply.cors,
        document: reply.document,
        style: reply.style,
        pieces: reply.pieces.clone(),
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
    if reply.pieces.is_some() {
        return stream(&response, reply, context);
    }
    let body = invoke(&response.clone().into(), "arrayBuffer", &[], context)?;
    let mut next = copy_of(reply);
    next.response = Some(HeapObj::from_js_object(response));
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
    if !is_attachment(&[("content-disposition".to_owned(), disposition.clone())]) {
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
    let response: JsValue = reply
        .response
        .as_ref()
        .map_or_else(JsValue::default, |r| r.to_js_object().into());
    let (status, finally, mime, mut kept_headers) = head_of(&response, context)?;
    if reply.style
        && let Some(control) = response
            .as_object()
            .and_then(|obj| verve::fetch_cache_control(&obj))
    {
        kept_headers.push(("cache-control".to_owned(), control));
    }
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

/// What a load keeps of a response's head: its status, where it came from after redirects, its
/// `Content-Type` and the headers a page's loads read.
type Head = (u16, Option<Url>, Option<String>, Vec<(String, String)>);

fn head_of(response: &JsValue, context: &mut Context) -> JsResult<Head> {
    let status = get(response, "status", context)?
        .to_u32(context)
        .unwrap_or(0) as u16;
    let headers_obj = get(response, "headers", context)?;
    let read_header = |name: &str, cx: &mut Context| -> JsResult<Option<String>> {
        let val = invoke(&headers_obj, "get", &[js_text(name)], cx)?;
        Ok(val.as_string().map(|m| m.to_std_string_escaped()))
    };
    let mime = read_header("content-type", context)?;
    let mut kept_headers = Vec::new();
    for name in [
        "content-type",
        "x-content-type-options",
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
        // What a frame reads before it shows what came (`frame_policy`).
        "x-frame-options",
        "content-security-policy",
    ] {
        if let Some(value) = read_header(name, context)? {
            kept_headers.push((name.to_owned(), value));
        }
    }
    // Where it came from after redirects: relative addresses in it resolve against that.
    // The runtime's own getter, not the page's: `Response.prototype.url` may be replaced.
    let getter = shared(context).borrow().load.original_response_url.clone();
    let finally = match getter.as_ref().and_then(JsValue::as_callable) {
        Some(getter) => getter.call(response, &[], context)?,
        None => JsValue::undefined(),
    };
    let finally = finally
        .as_string()
        .and_then(|u| Url::parse(&u.to_std_string_escaped()).ok());
    Ok((status, finally, mime, kept_headers))
}

/// The window's document: its head goes now, and its body piece by piece as a reader of the
/// response's body reads it.
fn stream(response: &JsObject, reply: &Reply, context: &mut Context) -> JsResult<()> {
    let response: JsValue = response.clone().into();
    let (status, finally, mime, headers) = head_of(&response, context)?;
    reply.piece(Piece::Head(LoadResult {
        status,
        url: finally.unwrap_or_else(|| reply.url.clone()),
        mime,
        headers,
        body: Ok(Vec::new()),
    }));
    let body = get(&response, "body", context)?;
    if body.is_null() || body.is_undefined() {
        reply.piece(Piece::End);
        return Ok(());
    }
    let reader = invoke(&body, "getReader", &[], context)?;
    let Some(reader) = reader.as_object() else {
        reply.piece(Piece::Failed(broken(None)));
        return Ok(());
    };
    let mut next = copy_of(reply);
    next.response = Some(HeapObj::from_js_object(reader.clone()));
    read_next(&next, context)
}

/// Asks the reader in `reply.response` for the next piece of the body.
fn read_next(reply: &Reply, context: &mut Context) -> JsResult<()> {
    let reader: JsValue = reply
        .response
        .as_ref()
        .map_or_else(JsValue::default, |r| r.to_js_object().into());
    let read = invoke(&reader, "read", &[], context)?;
    let on_piece = closure(context, "piece", 0, got_piece, copy_of(reply));
    let on_error = closure(context, "broke", 0, broke, copy_of(reply));
    invoke(&read, "then", &[on_piece.into(), on_error.into()], context)?;
    Ok(())
}

fn got_piece(
    _: &JsValue,
    args: &[JsValue],
    reply: &Reply,
    context: &mut Context,
) -> JsResult<JsValue> {
    if take_piece(args, reply, context).is_err() {
        reply.piece(Piece::Failed(broken(None)));
    }
    Ok(JsValue::undefined())
}

fn take_piece(args: &[JsValue], reply: &Reply, context: &mut Context) -> JsResult<()> {
    let result = args.first().cloned().unwrap_or_default();
    if get(&result, "done", context)?.to_boolean() {
        reply.piece(Piece::End);
        return Ok(());
    }
    let value = get(&result, "value", context)?;
    let bytes = verve::encoding::bytes_of(&value, context)?.unwrap_or_default();
    reply.piece(Piece::Bytes(bytes));
    read_next(reply, context)
}

fn broke(_: &JsValue, args: &[JsValue], reply: &Reply, context: &mut Context) -> JsResult<JsValue> {
    let detail = describe_rejection(args.first(), context);
    reply.piece(Piece::Failed(broken(detail)));
    Ok(JsValue::undefined())
}

/// Why a body broke off, as a load that fails says it.
fn broken(detail: Option<String>) -> LoadError {
    let description = match detail.filter(|d| !d.is_empty()) {
        Some(detail) => format!("ERR_FAILED: {detail}"),
        None => "ERR_FAILED".into(),
    };
    LoadError {
        code: -2,
        description,
    }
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
        cors: CorsMode::NoCors,
    };
    let source = resource_source(context, Some(crate::bind::frames::window_document(context)));
    send(context, (request, source), inbox, token, loader);
    Ok(promise.into())
}

/// A synchronous request's [`fetch_response`]: a promise settled already, as the loader answers
/// at once; one that answers later is not waited for, and the request fails.
pub(crate) fn fetch_now(context: &mut Context, url: Url, method: &str) -> JsResult<JsValue> {
    let inbox: Inbox = Default::default();
    let loader = shared(context).borrow().load.loader.clone();
    let initiator = Some(shared(context).borrow().url.clone());
    let request = LoadRequest {
        url: url.clone(),
        destination: Destination::Fetch,
        initiator,
        method: method.to_owned(),
        headers: Vec::new(),
        body: None,
        cors: CorsMode::NoCors,
    };
    let source = resource_source(context, Some(crate::bind::frames::window_document(context)));
    send(context, (request, source), inbox.clone(), 0, loader);
    let result = inbox
        .borrow_mut()
        .pop()
        .map(|(_, received)| received.result);
    let result = result.unwrap_or_else(|| LoadResult::failed(url, -2, "ERR_FAILED"));
    let (ok, value) = response_of(result, context)?;
    native::settled(
        if ok {
            Ok(value)
        } else {
            Err(JsError::from_opaque(value))
        },
        context,
    )
}

/// A loader's answer to a page's `fetch`: the `Response`, or the `TypeError` fetch rejects with.
pub(crate) fn answer(
    runtime: &mut verve::Runtime,
    resolve: JsFunction,
    reject: JsFunction,
    result: LoadResult,
) {
    let outcome = response_of(result, runtime.context());
    let (ok, value) = outcome.unwrap_or((false, JsValue::undefined()));
    let settle = if ok { resolve } else { reject };
    if let Err(error) = settle.call(&JsValue::undefined(), &[value], runtime.context()) {
        verve::report(runtime.context(), &error);
    }
    runtime.run_microtasks();
}

/// The `Response` a loader's answer makes (`true`), or the `TypeError` a fetch fails with.
fn response_of(result: LoadResult, context: &mut Context) -> JsResult<(bool, JsValue)> {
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
}

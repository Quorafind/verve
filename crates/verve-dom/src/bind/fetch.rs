//! DOM 地址解析与传输分离；真正的请求仍经过安装前的 Verve fetch 和权限链。

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::native_function::NativeCallBehavior;
use boa_engine::{
    Context, JsObject, JsResult, JsValue, NativeFunction, js_string,
    object::FunctionObjectBuilder,
    property::{Attribute, PropertyDescriptor},
};
use boa_heap::Trace;
use verve::native::{self, arg, closure, get, js_text, text_of, type_error};

use crate::state::shared;

/// The getter of `Response.prototype.url`, as the runtime made it.
fn response_url_getter(context: &mut Context) -> Option<boa_engine::JsValue> {
    let global = context.global_object();
    let response = global.get(js_string!("Response"), context).ok()?;
    let proto = get(&response, "prototype", context).ok()?;
    let object = global.get(js_string!("Object"), context).ok()?;
    let describe = get(&object, "getOwnPropertyDescriptor", context).ok()?;
    let descriptor = describe
        .as_callable()?
        .call(&object, &[proto, js_text("url")], context)
        .ok()?;
    get(&descriptor, "get", context).ok()
}
pub fn install(context: &mut Context) -> JsResult<()> {
    let global = context.global_object();
    let original = global.get(js_string!("fetch"), context)?;
    let original = original
        .as_callable()
        .ok_or_else(|| type_error("DOM requires the runtime's fetch"))?;
    let request = install_request_proxy(context)?;
    // The page loads its own subresources through this one, whatever it makes of `window.fetch`.
    // The page loads its subresources through the window's world's, not a frame's, which goes.
    let first = shared(context).borrow().load.original_fetch.is_none();
    if first {
        shared(context).borrow_mut().load.original_fetch = Some(original.clone().into());
        shared(context).borrow_mut().load.original_response_url = response_url_getter(context);
    }
    let captures = Captures {
        original: HeapObj::from_js_object(original),
        request: HeapVal::from_js_value(request),
    };
    let fetch = closure(context, "fetch", 0, page_fetch, captures);
    if first {
        shared(context).borrow_mut().load.dom_fetch = Some(fetch.clone().into());
    }
    global.set(js_string!("fetch"), fetch, true, context)?;
    Ok(())
}

/// What an `XMLHttpRequest` asks for: `init` of `url` through the runtime's `fetch` as the page
/// asks, whatever the page did to `window.fetch`. The loader answers what it claims; every
/// scheme the loader forwards may be asked, which `supportFetchAPI` does not limit. A
/// cross-origin request is preflighted even when simple when `preflight` (its `upload` has a
/// listener). A `synchronous` request asks the loader for an answer at once. Answers the promise
/// of the response.
pub(crate) fn xhr_fetch(
    context: &mut Context,
    url: &url::Url,
    init: JsValue,
    (preflight, synchronous): (bool, bool),
) -> JsResult<JsValue> {
    let original = shared(context)
        .borrow()
        .load
        .original_fetch
        .clone()
        .ok_or_else(|| type_error("Failed to fetch"))?;
    if crate::load::claims(context, url) {
        let method = text_of(&get(&init, "method", context)?, context)?;
        if synchronous {
            return crate::load::fetch_now(context, url.clone(), &method);
        }
        return crate::load::fetch_response(context, url.clone(), &method);
    }
    let forwarded = crate::load::forwards(context, url);
    // A page of a scheme with no origin is cross-origin to everything, itself included: its
    // `XMLHttpRequest` to a custom scheme fails (Electron 39.8.10, probe3 `bare`), where a
    // standard scheme's page reads its own.
    if forwarded && opaque_page_asks_custom(context, url) {
        return Err(type_error("Failed to fetch"));
    }
    if !forwarded && !crate::load::is_network(url.scheme()) {
        return Err(type_error("fetch does not support this URL scheme"));
    }
    let args = [js_text(url.as_str()), init];
    let call = |cx: &mut Context| verve::call(cx, &original, &JsValue::undefined(), &args);
    // The page's own request: the same-origin policy holds for it (`docs/cors.md`).
    match page_client(context, "XMLHttpRequest") {
        Some(client) => {
            let client = verve::browser_net::PageClient {
                preflight,
                ..client
            };
            verve::browser_net::as_page_with(context, client, call)
        }
        None => call(context),
    }
}

/// Wraps `globalThis.Request` with a native constructor so relative URLs (e.g.
/// `new Request('/models/foo.glb')`) resolve against the document's `base_url` before
/// constructing Verve's native `Request` (no `Proxy` wrapper).
fn install_request_proxy(context: &mut Context) -> JsResult<JsValue> {
    let original = context
        .global_object()
        .get(js_string!("Request"), context)?;
    let Some(original_obj) = original.as_object() else {
        return Ok(original);
    };
    let original_proto = original_obj.get(js_string!("prototype"), context)?;
    let length = original_obj
        .get(js_string!("length"), context)?
        .as_number()
        .map_or(1, |n| n.max(0.0) as usize);
    let realm = context.realm().clone();
    let wrapper: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |new_target, args, target_obj: &HeapObj, cx| {
                let target = target_obj.to_js_object();
                let target_val: JsValue = target.clone().into();
                let mut given: Vec<JsValue> = args.to_vec();
                if let Some(first) = given.first() {
                    let is_request = first.is_object() && first.instance_of(&target_val, cx)?;
                    if !is_request {
                        let address = text_of(first, cx)?;
                        let resolved =
                            super::frames::window_base(cx).join(&address).map_err(|_| {
                                type_error(format!("Failed to parse URL from {address}"))
                            })?;
                        given[0] = js_text(resolved.as_str());
                    }
                }
                let made = target.construct(&given, new_target.as_object().as_ref(), cx)?;
                Ok(made.into())
            },
            HeapObj::from_js_object(original_obj.clone()),
        ),
    )
    .name(js_string!("Request"))
    .length(length)
    .constructor(true)
    .call_behavior(NativeCallBehavior::RejectClass)
    .build_in(context.heap_mut())
    .into();
    wrapper.set_prototype_in(Some(original_obj), context.heap_mut());
    wrapper.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(original_proto)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    let value: JsValue = wrapper.into();
    context.register_global_property(
        js_string!("Request"),
        value.clone(),
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(value)
}

/// What the page's `fetch` keeps.
#[derive(Clone, Trace)]
struct Captures {
    original: HeapObj,
    request: HeapVal,
}

fn page_fetch(
    this: &JsValue,
    args: &[JsValue],
    captures: &Captures,
    context: &mut Context,
) -> JsResult<JsValue> {
    match fetch_of(this, args, captures, context) {
        Ok(value) => Ok(value),
        Err(error) => native::settled(Err(error), context),
    }
}

fn fetch_of(
    this: &JsValue,
    args: &[JsValue],
    captures: &Captures,
    context: &mut Context,
) -> JsResult<JsValue> {
    let input = arg(args, 0);
    let is_request =
        input.is_object() && input.instance_of(&captures.request.to_js_value(), context)?;
    let address = if is_request {
        text_of(&get(&input, "url", context)?, context)?
    } else {
        text_of(&input, context)?
    };
    let url = super::frames::window_base(context)
        .join(&address)
        .map_err(|_| type_error(format!("Failed to parse URL from {address}")))?;
    if crate::load::claims(context, &url) {
        let method = request_method(args, &input, is_request, context)?;
        return crate::load::fetch_response(context, url, &method);
    }
    let forwarded = crate::load::forwards(context, &url);
    if forwarded && !crate::load::allows_fetch(context, &url) {
        return Err(type_error("Failed to fetch"));
    }
    if !forwarded && !crate::load::is_network(url.scheme()) {
        return Err(type_error("fetch does not support this URL scheme"));
    }
    // A `Request` is handed on as it is, or its body, signal and the original's checks are lost.
    let mut sent = args.to_vec();
    if !is_request {
        if sent.is_empty() {
            sent.push(js_text(url.as_str()));
        } else {
            sent[0] = js_text(url.as_str());
        }
    }
    let original = captures.original.to_js_object();
    // The page's own request: the same-origin policy holds for it (`docs/cors.md`).
    match page_client(context, "fetch") {
        Some(client) => {
            verve::browser_net::as_page_with(context, client, |cx| original.call(this, &sent, cx))
        }
        None => original.call(this, &sent, context),
    }
}

/// The page a request goes from: the running window's document, its origin as the origin
/// header writes it and its address as `Referer` does (an `about:blank` frame's is its
/// creator's). `None` without web security, where every request goes as it is.
fn page_client(context: &Context, what: &'static str) -> Option<verve::browser_net::PageClient> {
    let doc = super::frames::window_document(context);
    let state = shared(context);
    let state = state.borrow();
    (!state.universal_access).then(|| verve::browser_net::PageClient {
        origin: state.document_origin(doc),
        what,
        preflight: false,
        referrer: state.document_url(state.origin_document(doc)).to_string(),
    })
}

/// Whether a page with no origin (a document of a non-standard custom scheme) asks `url`, a
/// custom scheme's address.
fn opaque_page_asks_custom(context: &Context, url: &url::Url) -> bool {
    let page = super::frames::window_base(context);
    let state = shared(context);
    let state = state.borrow();
    !matches!(url.scheme(), "http" | "https" | "file" | "data" | "blob")
        && state.schemes.origin_of(&page) == "null"
}

/// The method a `fetch` asks for: the `Request`'s, else the init's, else `GET`.
fn request_method(
    args: &[boa_engine::JsValue],
    input: &boa_engine::JsValue,
    is_request: bool,
    context: &mut Context,
) -> JsResult<String> {
    let source = if is_request {
        input.clone()
    } else {
        arg(args, 1)
    };
    let method = get(&source, "method", context)?;
    if method.is_undefined() {
        return Ok("GET".to_owned());
    }
    Ok(text_of(&method, context)?.to_ascii_uppercase())
}

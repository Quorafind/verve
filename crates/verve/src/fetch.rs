//! The classes `fetch` speaks in — `Headers`, `Request`, `Response` and `FormData` — made
//! without any network: bundled libraries build these objects whether or not they send them. An
//! SDK makes a `Request` to sign it, wraps bytes it already has in a `Response` to read them as
//! JSON, posts a `FormData`; a polyfill checks that `Response` exists before choosing its path.
//!
//! `fetch` itself sends them, on the realm's permissioned HTTP client: it lives with the network
//! in [`crate::network::fetch`], and takes requests apart and makes responses with what this
//! module gives it ([`outgoing`], [`fetched_response`]). A host with a `fetch` of its own puts it
//! in the global's place.
//!
//! A body is kept as bytes until something asks for it as a stream (`response.body`), and from
//! then on is that `ReadableStream`; `text()`, `json()`, `arrayBuffer()`, `bytes()`, `blob()` and
//! `formData()` read either, once. `FormData` is sent as `multipart/form-data` and read back from
//! that or from a urlencoded body.

use boa_engine::heap::{HeapBox, HeapObj, HeapVal};
use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsSymbol, JsValue, js_string,
    native_function::NativeFunctionPointer,
    property::{PropertyDescriptor, PropertyKey},
};
use boa_heap::Trace;

use crate::native::{
    HeapResolvers, arg, arg_text, array, get, js_text, object, text_of, type_error,
};
use crate::streams::{
    error_value, pending, prototype_for, rethrow, symbol_method, type_error_value, u8array,
    web_class, when,
};

mod form_data;
mod guard;
use form_data::{FORM_DATA_METHODS, FormData, construct_form_data, multipart, parse_form};
pub use guard::forbidden_request_header;
mod wire;
use guard::Guard;

use wire::Response;
pub use wire::{CacheMode, fetch_cross_origin_redirect};
pub(crate) use wire::{
    Fetched, FetchedBody, Outgoing, OutgoingBody, fetched_response, outgoing, read_stream,
};

// ─── The classes, made once ─────────────────────────────────────────────────────────────────
#[derive(Trace)]
pub(crate) struct Classes {
    headers: HeapObj,
    headers_proto: HeapObj,
    /// `%HeadersIteratorPrototype%`: `next()`, over `%IteratorPrototype%`.
    headers_iterator: HeapObj,
    request: HeapObj,
    request_proto: HeapObj,
    response: HeapObj,
    response_proto: HeapObj,
    form_data: HeapObj,
    form_data_proto: HeapObj,
    /// `%FormDataIteratorPrototype%`: `next()`, over `%IteratorPrototype%`.
    form_data_iterator: HeapObj,
}

fn classes(context: &mut Context) -> JsResult<HeapBox<Classes>> {
    if let Some(classes) = crate::world::realm_data::<HeapBox<Classes>>(context) {
        return Ok(classes);
    }
    let classes = HeapBox::new_in(make_classes(context)?, context.heap_mut());
    crate::world::set_realm_data(context, classes.clone());
    Ok(classes)
}

fn make_classes(context: &mut Context) -> JsResult<Classes> {
    let (headers, headers_proto) = web_class(
        context,
        "Headers",
        0,
        construct_headers,
        HEADERS_METHODS,
        &[],
        &[],
    )?;
    let entries = headers_proto.get(js_string!("entries"), context)?;
    headers_proto.define_property_or_throw(
        JsSymbol::iterator(),
        PropertyDescriptor::builder()
            .value(entries)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    let headers_iterator = headers_iterator_prototype(context)?;
    let (request, request_proto) = web_class(
        context,
        "Request",
        1,
        construct_request,
        REQUEST_METHODS,
        REQUEST_ACCESSORS,
        &[],
    )?;
    let (response, response_proto) = web_class(
        context,
        "Response",
        0,
        construct_response,
        RESPONSE_METHODS,
        RESPONSE_ACCESSORS,
        RESPONSE_STATICS,
    )?;
    let (form_data, form_data_proto) = web_class(
        context,
        "FormData",
        0,
        construct_form_data,
        FORM_DATA_METHODS,
        &[],
        &[],
    )?;
    symbol_method(
        context,
        &form_data_proto,
        JsSymbol::iterator(),
        "entries",
        |this, _, cx| form_data::iterator(this, cx, 2),
    )?;
    let form_data_iterator = form_data::iterator_prototype(context)?;
    let o = HeapObj::from;
    Ok(Classes {
        headers: o(headers),
        headers_proto: o(headers_proto),
        headers_iterator: o(headers_iterator),
        request: o(request),
        request_proto: o(request_proto),
        response: o(response),
        response_proto: o(response_proto),
        form_data: o(form_data),
        form_data_proto: o(form_data_proto),
        form_data_iterator: o(form_data_iterator),
    })
}

// ─── Headers ────────────────────────────────────────────────────────────────────────────────

/// A header list: names in lower case, in the order they were added, and what may change it
/// ([`Guard`]). `spelled` keeps each name as it was first given: the standard's header list
/// keeps it so, and a page's request goes out with it ([`header_spellings`]).
#[derive(Trace, JsData)]
struct Headers {
    #[boa_heap(ignore)]
    list: Vec<(String, String)>,
    #[boa_heap(ignore)]
    guard: Guard,
    #[boa_heap(ignore)]
    spelled: Vec<String>,
}

/// Keeps `name` as it was given, unless a spelling of it is kept already.
fn spell(spelled: &mut Vec<String>, name: &str) {
    if !spelled.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        spelled.push(name.to_owned());
    }
}

/// How the names of a request's headers were first given.
pub(crate) fn header_spellings(headers: &JsObject) -> Vec<String> {
    with_headers(headers, |h| h.spelled.clone())
}

fn headers_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Headers>())
        .ok_or_else(|| type_error("not a Headers"))
}

fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Converts `value` to a WebIDL `ByteString` (all UTF-16 code units <= 0xFF).
fn byte_string(value: &JsValue, context: &mut Context) -> JsResult<String> {
    let s = value.to_string(context)?;
    let mut out = String::with_capacity(s.len());
    for unit in s.iter() {
        if unit > 0xff {
            return Err(type_error(
                "Cannot convert argument to a ByteString because a character has a value greater than 255",
            ));
        }
        out.push(char::from(unit as u8));
    }
    Ok(out)
}

/// Converts a property key to a WebIDL `ByteString`, rejecting symbols and code units > 0xFF.
fn key_to_byte_string(key: &PropertyKey) -> JsResult<String> {
    match key {
        PropertyKey::Symbol(_) => Err(type_error("Cannot convert a Symbol value to a string")),
        PropertyKey::Index(i) => Ok(i.get().to_string()),
        PropertyKey::String(s) => {
            let mut out = String::with_capacity(s.len());
            for unit in s.iter() {
                if unit > 0xff {
                    return Err(type_error(
                        "Cannot convert argument to a ByteString because a character has a value greater than 255",
                    ));
                }
                out.push(char::from(unit as u8));
            }
            Ok(out)
        }
    }
}

fn header_name_str(name: &str) -> JsResult<String> {
    if !is_token(name) {
        return Err(type_error(format!(
            "'{name}' is not a valid HTTP header name"
        )));
    }
    Ok(name.to_ascii_lowercase())
}

fn header_value_str(text: &str) -> JsResult<String> {
    let text = text.trim_matches([' ', '\t', '\r', '\n']).to_owned();
    if text.contains(['\0', '\r', '\n']) {
        return Err(type_error(format!(
            "'{text}' is not a valid HTTP header value"
        )));
    }
    Ok(text)
}

/// A header's name, checked and lower-cased, along with its original spelling.
fn header_name_with_spelling(value: &JsValue, context: &mut Context) -> JsResult<(String, String)> {
    let given = byte_string(value, context)?;
    let name = header_name_str(&given)?;
    Ok((name, given))
}

/// A header's name, checked and lower-cased.
fn header_name(value: &JsValue, context: &mut Context) -> JsResult<String> {
    Ok(header_name_with_spelling(value, context)?.0)
}

/// A header's value, trimmed of white space and checked.
fn header_value(value: &JsValue, context: &mut Context) -> JsResult<String> {
    let text = byte_string(value, context)?;
    header_value_str(&text)
}

fn with_headers<R>(headers: &JsObject, f: impl FnOnce(&mut Headers) -> R) -> R {
    f(&mut headers.downcast_mut::<Headers>().expect("a Headers"))
}

/// The value of `name`: its values joined by `, `, or `None`.
fn header_get(list: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = list
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// The list as iteration sees it: sorted by name, the values of a name joined, `set-cookie`'s
/// kept apart.
fn sorted(list: &[(String, String)]) -> Vec<(String, String)> {
    let mut names: Vec<&str> = list.iter().map(|(n, _)| n.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let mut out = Vec::new();
    for name in names {
        if name == "set-cookie" {
            out.extend(list.iter().filter(|(n, _)| n == name).cloned());
        } else if let Some(value) = header_get(list, name) {
            out.push((name.to_owned(), value));
        }
    }
    out
}

/// A header list and its names' spellings.
type Filled = (Vec<(String, String)>, Vec<String>);

/// Iterates an iterable `value` using `method` (`@@iterator`), invoking `f` for each yielded item.
fn iterate_with(
    target: &JsValue,
    method: &JsValue,
    context: &mut Context,
    mut f: impl FnMut(JsValue, &mut Context) -> JsResult<()>,
) -> JsResult<()> {
    if !method.is_callable() {
        return Err(type_error("Object is not iterable"));
    }
    let iter = crate::call(context, method, target, &[])?;
    if !iter.is_object() {
        return Err(type_error("Iterator result is not an object"));
    }
    let next = get(&iter, "next", context)?;
    loop {
        let step = crate::call(context, &next, &iter, &[])?;
        if !step.is_object() {
            return Err(type_error("Iterator result is not an object"));
        }
        if get(&step, "done", context)?.to_boolean() {
            break;
        }
        let item = get(&step, "value", context)?;
        f(item, context)?;
    }
    Ok(())
}

/// Converts a JS iterable into a `sequence<ByteString>`.
fn byte_string_sequence(value: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    let Some(obj) = value.as_object() else {
        return Err(type_error(
            "Headers: each header must be a [name, value] pair",
        ));
    };
    let method = obj.get(JsSymbol::iterator(), context)?;
    if method.is_null_or_undefined() {
        return Err(type_error(
            "Headers: each header must be a [name, value] pair",
        ));
    }
    let mut items = Vec::new();
    iterate_with(value, &method, context, |item, cx| {
        items.push(byte_string(&item, cx)?);
        Ok(())
    })?;
    Ok(items)
}

/// Fills a header list from what `new Headers(init)` takes: a sequence of pairs or a record
/// (WebIDL `(sequence<sequence<ByteString>> or record<ByteString, ByteString>)`).
fn fill_headers(init: &JsValue, context: &mut Context) -> JsResult<Filled> {
    let mut list = Vec::new();
    let mut spelled = Vec::new();
    if init.is_undefined() {
        return Ok((list, spelled));
    }
    let Some(object) = init.as_object() else {
        return Err(type_error("Headers: the init must be an object"));
    };
    let mut raw_pairs: Vec<(String, String)> = Vec::new();
    let iterator = object.get(JsSymbol::iterator(), context)?;
    if !iterator.is_null_or_undefined() {
        iterate_with(init, &iterator, context, |pair, cx| {
            let mut items = byte_string_sequence(&pair, cx)?;
            if items.len() != 2 {
                return Err(type_error(
                    "Headers: each header must be a [name, value] pair",
                ));
            }
            let value = items.pop().expect("two items");
            let name = items.pop().expect("two items");
            raw_pairs.push((name, value));
            Ok(())
        })?;
    } else {
        // WebIDL `record<ByteString, ByteString>` conversion (§ 3.2.23).
        let keys = object.own_property_keys(context)?;
        for key in keys {
            let desc = object.get_own_property(key.clone(), context)?;
            if desc.is_some_and(|d| d.enumerable() == Some(true)) {
                let raw_name = key_to_byte_string(&key)?;
                let value = object.get(key, context)?;
                let raw_value = byte_string(&value, context)?;
                raw_pairs.push((raw_name, raw_value));
            }
        }
    }
    for (raw_name, raw_value) in raw_pairs {
        let name = header_name_str(&raw_name)?;
        let value = header_value_str(&raw_value)?;
        spell(&mut spelled, &raw_name);
        list.push((name, value));
    }
    Ok((list, spelled))
}

/// A `Headers` holding `list`, made from Rust.
fn new_headers(
    context: &mut Context,
    list: Vec<(String, String)>,
    guard: Guard,
) -> JsResult<JsObject> {
    let proto = classes(context)?.headers_proto.to_js_object();
    let data = Headers {
        list,
        guard,
        spelled: Vec::new(),
    };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        context.heap_mut(),
    ))
}

fn construct_headers(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let proto = classes(context)?.headers_proto.to_js_object();
    let proto = prototype_for(this, "Headers", proto, context)?;
    let (list, spelled) = fill_headers(&arg(args, 0), context)?;
    let data = Headers {
        list,
        guard: Guard::None,
        spelled,
    };
    Ok(JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut()).into())
}

/// Live WebIDL pair iterator over a `Headers` instance.
#[derive(Trace, JsData)]
struct HeadersIter {
    headers: HeapObj,
    #[boa_heap(ignore)]
    kind: u8,
    #[boa_heap(ignore)]
    index: usize,
}

/// `%HeadersIteratorPrototype%`: `next()` (enumerable/writable/configurable) over `%IteratorPrototype%`.
fn headers_iterator_prototype(context: &mut Context) -> JsResult<JsObject> {
    let prototype = object(context);
    let array_iterator = context.intrinsics().objects().iterator_prototypes().array();
    prototype.set_prototype_in(array_iterator.prototype(), context.heap_mut());
    crate::native::interface_members(context, &prototype, &[("next", 0, headers_iter_next)], &[])?;
    prototype.define_property_or_throw(
        JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(js_text("Headers Iterator"))
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(prototype)
}

fn headers_iter_next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let iterating = this
        .as_object()
        .filter(|o| o.is::<HeadersIter>())
        .ok_or_else(|| type_error("next() called on an object that is not a Headers Iterator"))?;
    let (headers, kind, index) = {
        let it = iterating
            .downcast_ref::<HeadersIter>()
            .expect("a HeadersIter");
        (it.headers.to_js_object(), it.kind, it.index)
    };
    let result = object(context);
    let item = with_headers(&headers, |h| sorted(&h.list).into_iter().nth(index));
    match item {
        Some((name, value)) => {
            iterating
                .downcast_mut::<HeadersIter>()
                .expect("a HeadersIter")
                .index += 1;
            let value = match kind {
                0 => js_text(&name),
                1 => js_text(&value),
                _ => array(context, vec![js_text(&name), js_text(&value)]),
            };
            result.create_data_property_or_throw(js_string!("value"), value, context)?;
            result.create_data_property_or_throw(js_string!("done"), false, context)?;
        }
        None => {
            result.create_data_property_or_throw(
                js_string!("value"),
                JsValue::undefined(),
                context,
            )?;
            result.create_data_property_or_throw(js_string!("done"), true, context)?;
        }
    }
    Ok(result.into())
}

/// A live iterator over the headers as iteration sees them: names (`0`), values (`1`) or pairs (`2`).
fn headers_iterator(this: &JsValue, context: &mut Context, which: u8) -> JsResult<JsValue> {
    let headers = headers_of(this)?;
    let proto = classes(context)?.headers_iterator.to_js_object();
    let iter = HeadersIter {
        headers: HeapObj::from(headers),
        kind: which,
        index: 0,
    };
    Ok(JsObject::from_proto_and_data_in(Some(proto), iter, context.heap_mut()).into())
}

const HEADERS_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("append", 2, |this, args, cx| {
        let headers = headers_of(this)?;
        let (name, given) = header_name_with_spelling(&arg(args, 0), cx)?;
        let value = header_value(&arg(args, 1), cx)?;
        with_headers(&headers, |h| {
            spell(&mut h.spelled, &given);
            guard::append(h.guard, &mut h.list, name, value)
        })?;
        Ok(JsValue::undefined())
    }),
    ("set", 2, |this, args, cx| {
        let headers = headers_of(this)?;
        let (name, given) = header_name_with_spelling(&arg(args, 0), cx)?;
        let value = header_value(&arg(args, 1), cx)?;
        with_headers(&headers, |h| {
            spell(&mut h.spelled, &given);
            guard::set(h.guard, &mut h.list, name, value)
        })?;
        Ok(JsValue::undefined())
    }),
    ("delete", 1, |this, args, cx| {
        let headers = headers_of(this)?;
        let name = header_name(&arg(args, 0), cx)?;
        with_headers(&headers, |h| guard::delete(h.guard, &mut h.list, &name))?;
        Ok(JsValue::undefined())
    }),
    ("get", 1, |this, args, cx| {
        let headers = headers_of(this)?;
        let name = header_name(&arg(args, 0), cx)?;
        Ok(with_headers(&headers, |h| header_get(&h.list, &name))
            .map_or(JsValue::null(), |v| js_text(&v)))
    }),
    ("getSetCookie", 0, |this, _, cx| {
        let headers = headers_of(this)?;
        let cookies: Vec<JsValue> = with_headers(&headers, |h| {
            h.list
                .iter()
                .filter(|(n, _)| n == "set-cookie")
                .map(|(_, v)| js_text(v))
                .collect()
        });
        Ok(array(cx, cookies))
    }),
    ("has", 1, |this, args, cx| {
        let headers = headers_of(this)?;
        let name = header_name(&arg(args, 0), cx)?;
        Ok(with_headers(&headers, |h| h.list.iter().any(|(n, _)| *n == name)).into())
    }),
    ("forEach", 2, |this, args, cx| {
        let headers = headers_of(this)?;
        let (callback, this_arg) = (arg(args, 0), arg(args, 1));
        if !callback.is_callable() {
            return Err(type_error("Headers.forEach: callback is not a function"));
        }
        let mut index = 0usize;
        while let Some((name, value)) =
            with_headers(&headers, |h| sorted(&h.list).into_iter().nth(index))
        {
            index += 1;
            crate::call(
                cx,
                &callback,
                &this_arg,
                &[js_text(&value), js_text(&name), headers.clone().into()],
            )?;
        }
        Ok(JsValue::undefined())
    }),
    ("keys", 0, |this, _, cx| headers_iterator(this, cx, 0)),
    ("values", 0, |this, _, cx| headers_iterator(this, cx, 1)),
    ("entries", 0, |this, _, cx| headers_iterator(this, cx, 2)),
];

fn headers_list(headers: &JsObject) -> Vec<(String, String)> {
    with_headers(headers, |h| h.list.clone())
}

/// The Cache-Control fields kept by a network response, without invoking page code.
/// A synthetic response has no network provenance and cannot opt in to reuse.
pub fn fetch_cache_control(response: &JsObject) -> Option<String> {
    let response = response.downcast_ref::<Response>()?;
    response.cross_origin_redirect?;
    let headers = response.headers.to_js_object();
    let headers = headers.downcast_ref::<Headers>()?;
    header_get(&headers.list, "cache-control")
}

fn content_type(headers: &JsObject) -> String {
    with_headers(headers, |h| header_get(&h.list, "content-type")).unwrap_or_default()
}

// ─── Bodies ─────────────────────────────────────────────────────────────────────────────────

/// A body: none, bytes not yet asked for as a stream, or a stream.
#[derive(Trace, Clone)]
enum Body {
    Empty,
    Bytes(crate::ExternalBytes),
    Stream(HeapObj),
}

/// Whether `value` is a `Blob` (or `File`) of this runtime's: its bytes kept with it.
fn is_blob(value: &JsValue, context: &mut Context) -> bool {
    value.as_object().is_some_and(|o| {
        o.has_own_property(js_string!("__bytes"), context)
            .unwrap_or(false)
    })
}

fn is_instance_of_global(value: &JsValue, name: &str, context: &mut Context) -> JsResult<bool> {
    let class = crate::native::global(context, name)?;
    if !value.is_object() || !class.is_callable() {
        return Ok(false);
    }
    value.instance_of(&class, context)
}

/// What a body given to `new Response(body)` or `new Request(url, { body })` is, and the
/// `Content-Type` it implies.
fn extract_body(value: &JsValue, context: &mut Context) -> JsResult<(Body, Option<String>)> {
    if value.is_null_or_undefined() {
        return Ok((Body::Empty, None));
    }
    if value.is_string() {
        return Ok((
            Body::Bytes(crate::ExternalBytes::from_vec(
                text_of(value, context)?.into_bytes(),
            )),
            Some("text/plain;charset=UTF-8".into()),
        ));
    }
    if crate::streams::is_readable(value) {
        let stream = value.as_object().expect("a stream");
        if crate::streams::is_locked(&stream) || crate::streams::is_disturbed(&stream) {
            return Err(type_error("The body stream is locked or has been read"));
        }
        return Ok((Body::Stream(HeapObj::from(stream)), None));
    }
    if is_blob(value, context) {
        let bytes = crate::web::blob_bytes(value, context)?;
        let kind = text_of(&get(value, "type", context)?, context)?;
        return Ok((
            Body::Bytes(crate::ExternalBytes::from_vec(bytes)),
            (!kind.is_empty()).then_some(kind),
        ));
    }
    if let Some(form) = value.as_object().filter(|o| o.is::<FormData>()) {
        let (bytes, boundary) = multipart(&form, context)?;
        return Ok((
            Body::Bytes(crate::ExternalBytes::from_vec(bytes)),
            Some(format!("multipart/form-data; boundary={boundary}")),
        ));
    }
    if is_instance_of_global(value, "URLSearchParams", context)? {
        let text = text_of(value, context)?;
        return Ok((
            Body::Bytes(crate::ExternalBytes::from_vec(text.into_bytes())),
            Some("application/x-www-form-urlencoded;charset=UTF-8".into()),
        ));
    }
    if let Some(bytes) = crate::encoding::bytes_of(value, context)? {
        return Ok((Body::Bytes(crate::ExternalBytes::from_vec(bytes)), None));
    }
    Ok((
        Body::Bytes(crate::ExternalBytes::from_vec(
            text_of(value, context)?.into_bytes(),
        )),
        Some("text/plain;charset=UTF-8".into()),
    ))
}

/// The bytes of an `XMLHttpRequest`'s body (`XMLHttpRequestBodyInit`) and the `Content-Type`
/// they imply, as `fetch` extracts a body; but a stream, which XHR does not take, goes as the
/// string it converts to, and a string's lone surrogates as U+FFFD (it is a `USVString`).
pub fn xhr_body(value: &JsValue, context: &mut Context) -> JsResult<(Vec<u8>, Option<String>)> {
    if value.is_string() || crate::streams::is_readable(value) {
        let text = value.to_string(context)?.to_std_string_lossy();
        return Ok((text.into_bytes(), Some("text/plain;charset=UTF-8".into())));
    }
    match extract_body(value, context)? {
        (Body::Bytes(bytes), kind) => Ok((bytes.into_vec(), kind)),
        (_, kind) => Ok((Vec::new(), kind)),
    }
}

/// The body, whether it was used, and the headers, of a `Request` or a `Response`.
fn with_body<R>(target: &JsObject, f: impl FnOnce(&mut Body, &mut bool) -> R) -> Option<R> {
    if let Some(mut response) = target.downcast_mut::<Response>() {
        let response = &mut *response;
        return Some(f(&mut response.body, &mut response.used));
    }
    if let Some(mut request) = target.downcast_mut::<Request>() {
        let request = &mut *request;
        return Some(f(&mut request.body, &mut request.used));
    }
    None
}

fn bodied(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Response>() || o.is::<Request>())
        .ok_or_else(|| type_error("not a Request or a Response"))
}

fn headers_object(target: &JsObject) -> JsObject {
    if let Some(response) = target.downcast_ref::<Response>() {
        return response.headers.to_js_object();
    }
    target
        .downcast_ref::<Request>()
        .map(|r| r.headers.to_js_object())
        .expect("a Request or a Response")
}

/// `body`: the stream of the body, made now from its bytes if it is still bytes; `null` for
/// none.
fn body_stream(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = bodied(this)?;
    enum Taken {
        Empty,
        Stream(HeapObj),
        Bytes(Vec<u8>),
    }
    let taken = with_body(&target, |body, _| match body {
        Body::Empty => Taken::Empty,
        Body::Stream(stream) => Taken::Stream(stream.clone()),
        Body::Bytes(bytes) => Taken::Bytes(bytes.take_vec()),
    })
    .expect("a body");
    match taken {
        Taken::Empty => Ok(JsValue::null()),
        Taken::Stream(stream) => Ok(stream.to_js_object().into()),
        Taken::Bytes(bytes) => {
            let chunks = (!bytes.is_empty()).then_some(bytes).into_iter().collect();
            let stream = crate::streams::readable_of_chunks(context, chunks)?;
            with_body(&target, |body, _| {
                *body = Body::Stream(HeapObj::from(stream.clone()))
            });
            Ok(stream.into())
        }
    }
}

fn body_used(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let target = bodied(this)?;
    Ok(with_body(&target, |body, used| {
        *used || matches!(body, Body::Stream(s) if crate::streams::is_disturbed(&s.to_js_object()))
    })
    .unwrap_or(false)
    .into())
}

/// Reads the whole body, once: a promise of its bytes as a `Uint8Array`.
fn consume(context: &mut Context, target: &JsObject) -> JsResult<JsValue> {
    let taken = with_body(target, |body, used| {
        let disturbed =
            matches!(body, Body::Stream(s) if is_disturbed_or_locked(&s.to_js_object()));
        if *used || disturbed {
            return Err(());
        }
        match body {
            Body::Empty => Ok(Body::Empty),
            Body::Bytes(bytes) => {
                *used = true;
                // Move out the underlying buffer instead of cloning so consumed responses do not
                // retain a duplicate copy of large payloads until GC.
                Ok(Body::Bytes(std::mem::take(bytes)))
            }
            Body::Stream(stream) => {
                *used = true;
                Ok(Body::Stream(stream.clone()))
            }
        }
    })
    .expect("a body");
    match taken {
        Err(()) => {
            let reason = type_error_value("Body is unusable: Body has already been read", context);
            crate::native::settled(Err(JsError::from_opaque(reason)), context)
        }
        Ok(Body::Empty) => {
            let bytes = u8array(Vec::new(), context)?;
            crate::native::settled(Ok(bytes), context)
        }
        Ok(Body::Bytes(bytes)) => {
            let bytes = u8array(bytes.into_vec(), context)?;
            crate::native::settled(Ok(bytes), context)
        }
        Ok(Body::Stream(stream)) => read_all(context, &stream.to_js_object()),
    }
}

/// Every chunk of a stream, read to its end and joined.
#[derive(Trace, JsData)]
struct Collect {
    reader: HeapObj,
    bytes: crate::ExternalBytes,
    resolvers: HeapResolvers,
}

fn read_all(context: &mut Context, stream: &JsObject) -> JsResult<JsValue> {
    let reader = crate::streams::acquire_reader(context, stream, false)?;
    let (promise, resolvers) = pending(context);
    let collect = JsObject::from_proto_and_data_in(
        None,
        Collect {
            reader: HeapObj::from(reader),
            bytes: crate::ExternalBytes::new(),
            resolvers: HeapResolvers::from_resolvers(resolvers),
        },
        context.heap_mut(),
    );
    collect_step(context, &collect)?;
    Ok(promise.into())
}

fn collect_step(context: &mut Context, collect: &JsObject) -> JsResult<()> {
    let reader = collect
        .downcast_ref::<Collect>()
        .map(|c| c.reader.to_js_object())
        .expect("a collect");
    let read = crate::streams::read(context, &reader)?;
    when(
        context,
        read.into(),
        HeapObj::from(collect.clone()),
        |collect, result, cx| {
            let collect = &collect.to_js_object();
            let (reader, resolvers) = {
                let c = collect.downcast_ref::<Collect>().expect("a collect");
                (c.reader.to_js_object(), c.resolvers.clone())
            };
            if get(&result, "done", cx)?.to_boolean() {
                let bytes = collect
                    .downcast_mut::<Collect>()
                    .expect("a collect")
                    .bytes
                    .take_vec();
                crate::streams::release_reader(cx, &reader);
                let bytes = u8array(bytes, cx)?;
                let _ = resolvers.resolve(bytes, cx);
                return Ok(JsValue::undefined());
            }
            let chunk = get(&result, "value", cx)?;
            match crate::encoding::bytes_of(&chunk, cx)? {
                Some(bytes) => {
                    collect
                        .downcast_mut::<Collect>()
                        .expect("a collect")
                        .bytes
                        .extend(bytes);
                    collect_step(cx, collect)?;
                }
                None => {
                    collect
                        .downcast_mut::<Collect>()
                        .expect("a collect")
                        .bytes
                        .clear();
                    let reason = type_error_value("A body stream's chunk is not a Uint8Array", cx);
                    crate::streams::release_reader(cx, &reader);
                    let _ = resolvers.reject(reason, cx);
                }
            }
            Ok(JsValue::undefined())
        },
        |collect, reason, cx| {
            let resolvers = {
                let mut c = collect.downcast_mut::<Collect>().expect("a collect");
                c.bytes.clear();
                c.resolvers.clone()
            };
            let _ = resolvers.reject(reason, cx);
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

/// Text as `text()` reads a body: UTF-8, a byte-order mark dropped.
fn utf8_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn body_bytes_of(value: &JsValue, context: &mut Context) -> JsResult<Vec<u8>> {
    Ok(crate::encoding::bytes_of(value, context)?.unwrap_or_default())
}

/// The body read, then made what `then` makes of its bytes; a rejected promise when `this` is
/// not a body at all.
fn consume_then(
    this: &JsValue,
    context: &mut Context,
    then: fn(&String, JsValue, &mut Context) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    let target = match bodied(this) {
        Ok(target) => target,
        Err(error) => {
            let reason = error_value(error, context);
            return crate::native::settled(Err(JsError::from_opaque(reason)), context);
        }
    };
    let pre_errored = with_body(&target, |body, _| {
        if let Body::Stream(s) = body {
            let stream = s.to_js_object();
            if !crate::streams::is_locked(&stream) {
                return crate::streams::errored_reason(&stream);
            }
        }
        None
    })
    .flatten();
    if let Some(reason) = pre_errored {
        return crate::native::settled(Err(JsError::from_opaque(reason)), context);
    }
    let kind = content_type(&headers_object(&target));
    let bytes = consume(context, &target)?;
    Ok(when(context, bytes, kind, then, rethrow)?.into())
}

const BODY_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("text", 0, |this, _, cx| {
        consume_then(this, cx, |_, bytes, cx| {
            Ok(js_text(&utf8_text(&body_bytes_of(&bytes, cx)?)))
        })
    }),
    ("json", 0, |this, _, cx| {
        consume_then(this, cx, |_, bytes, cx| {
            let text = utf8_text(&body_bytes_of(&bytes, cx)?);
            let parse = cx
                .intrinsics()
                .objects()
                .json()
                .get(js_string!("parse"), cx)?;
            crate::call(cx, &parse, &JsValue::undefined(), &[js_text(&text)])
        })
    }),
    ("arrayBuffer", 0, |this, _, cx| {
        consume_then(this, cx, |_, bytes, cx| get(&bytes, "buffer", cx))
    }),
    ("bytes", 0, |this, _, cx| {
        consume_then(this, cx, |_, bytes, _| Ok(bytes))
    }),
    ("blob", 0, |this, _, cx| {
        consume_then(this, cx, |kind, bytes, cx| {
            let options = JsObject::with_null_proto_in(cx.heap_mut());
            let mime = js_text(&kind.to_ascii_lowercase());
            options.set(js_string!("type"), mime, false, cx)?;
            let parts = array(cx, vec![bytes]);
            Ok(crate::native::construct_global(cx, "Blob", &[parts, options.into()])?.into())
        })
    }),
    ("formData", 0, |this, _, cx| {
        consume_then(this, cx, |kind, bytes, cx| {
            let bytes = body_bytes_of(&bytes, cx)?;
            Ok(parse_form(kind, &bytes, cx)?.into())
        })
    }),
];

// ─── Request ────────────────────────────────────────────────────────────────────────────────

/// What a request says besides its body and headers, kept as text.
#[derive(Clone, Default)]
struct RequestFields {
    url: String,
    method: String,
    mode: String,
    credentials: String,
    cache: String,
    redirect: String,
    referrer: String,
    referrer_policy: String,
    integrity: String,
    keepalive: bool,
    duplex: String,
    destination: String,
}
#[derive(Trace, JsData)]
struct Request {
    body: Body,
    #[boa_heap(ignore)]
    used: bool,
    headers: HeapObj,
    signal: HeapVal,
    #[boa_heap(ignore)]
    fields: RequestFields,
}

fn request_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Request>())
        .ok_or_else(|| type_error("not a Request"))
}

/// A method as `Request` takes it: a token; the six the standard names upper-cased; the three
/// it forbids refused.
fn normalize_method(method: &str) -> JsResult<String> {
    if !is_token(method) {
        return Err(type_error(format!("'{method}' is not a valid HTTP method")));
    }
    let upper = method.to_ascii_uppercase();
    if ["CONNECT", "TRACE", "TRACK"].contains(&upper.as_str()) {
        return Err(type_error(format!("'{method}' HTTP method is unsupported")));
    }
    if ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"].contains(&upper.as_str()) {
        return Ok(upper);
    }
    Ok(method.to_owned())
}

fn construct_request(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let proto = classes(context)?.request_proto.to_js_object();
    let proto = prototype_for(this, "Request", proto, context)?;
    Ok(construct_request_with_proto(context, proto, &arg(args, 0), &arg(args, 1), false)?.into())
}

pub(super) fn make_request_object(
    context: &mut Context,
    input: &JsValue,
    init: &JsValue,
    allow_credentials: bool,
) -> JsResult<JsObject> {
    let proto = classes(context)?.request_proto.to_js_object();
    construct_request_with_proto(context, proto, input, init, allow_credentials)
}

fn check_enum(name: &str, value: &str, allowed: &[&str]) -> JsResult<()> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(type_error(format!(
            "Failed to construct 'Request': '{value}' is not a valid value for '{name}'."
        )))
    }
}

fn construct_request_with_proto(
    context: &mut Context,
    proto: JsObject,
    input: &JsValue,
    init: &JsValue,
    allow_credentials: bool,
) -> JsResult<JsObject> {
    let field = |name: &str, cx: &mut Context| -> JsResult<Option<String>> {
        let value = get(init, name, cx)?;
        if value.is_undefined() {
            Ok(None)
        } else {
            Ok(Some(text_of(&value, cx)?))
        }
    };
    // Fetch § 5.4 step 12: RequestInit's window must be null (or undefined).
    let window = get(init, "window", context)?;
    if !window.is_undefined() && !window.is_null() {
        return Err(type_error(
            "Failed to construct 'Request': 'window' option can only be set to null.",
        ));
    }
    // From another request, or from a URL.
    let from = request_of(input).ok();
    let mut spelled = from
        .as_ref()
        .map(|other| {
            let r = other.downcast_ref::<Request>().expect("a Request");
            header_spellings(&r.headers.to_js_object())
        })
        .unwrap_or_default();
    let (mut fields, mut headers, signal, mut body) = match &from {
        Some(other) => {
            let r = other.downcast_ref::<Request>().expect("a Request");
            let disturbed = r.used
                || matches!(&r.body, Body::Stream(s) if is_disturbed_or_locked(&s.to_js_object()));
            (
                r.fields.clone(),
                headers_list(&r.headers.to_js_object()),
                r.signal.to_js_value(),
                Some((r.body.clone(), disturbed)),
            )
        }
        None => {
            let text = text_of(input, context)?;
            let url = crate::native::construct_global(context, "URL", &[js_text(&text)])
                .map_err(|_| type_error(format!("Failed to parse URL from {text}")))?;
            if !allow_credentials
                && (!text_of(&url.get(js_string!("username"), context)?, context)?.is_empty()
                    || !text_of(&url.get(js_string!("password"), context)?, context)?.is_empty())
            {
                return Err(type_error(
                    "Failed to construct 'Request': Request cannot be constructed from a URL that includes credentials.",
                ));
            }
            let href = text_of(&url.get(js_string!("href"), context)?, context)?;
            let fields = RequestFields {
                url: href,
                method: "GET".into(),
                mode: "cors".into(),
                credentials: "same-origin".into(),
                cache: "default".into(),
                redirect: "follow".into(),
                referrer: "about:client".into(),
                duplex: "half".into(),
                ..RequestFields::default()
            };
            (fields, Vec::new(), JsValue::undefined(), None)
        }
    };
    if let Some(method) = field("method", context)? {
        fields.method = normalize_method(&method)?;
    }
    if let Some(mode) = field("mode", context)? {
        check_enum("mode", &mode, &["same-origin", "no-cors", "cors"])?;
        fields.mode = mode;
    }
    if let Some(credentials) = field("credentials", context)? {
        check_enum(
            "credentials",
            &credentials,
            &["omit", "same-origin", "include"],
        )?;
        fields.credentials = credentials;
    }
    if let Some(cache) = field("cache", context)? {
        check_enum(
            "cache",
            &cache,
            &[
                "default",
                "no-store",
                "reload",
                "no-cache",
                "force-cache",
                "only-if-cached",
            ],
        )?;
        fields.cache = cache;
    }
    if let Some(redirect) = field("redirect", context)? {
        check_enum("redirect", &redirect, &["follow", "error", "manual"])?;
        fields.redirect = redirect;
    }
    if let Some(referrer) = field("referrer", context)? {
        if referrer.is_empty() || referrer == "about:client" {
            fields.referrer = referrer;
        } else {
            let parsed = url::Url::parse(&referrer)
                .or_else(|_| url::Url::parse(&fields.url).and_then(|base| base.join(&referrer)))
                .map_err(|_| {
                    type_error(format!(
                        "Failed to construct 'Request': Invalid referrer URL '{referrer}'."
                    ))
                })?;
            fields.referrer = parsed.to_string();
        }
    }
    if let Some(policy) = field("referrerPolicy", context)? {
        check_enum(
            "referrerPolicy",
            &policy,
            &[
                "",
                "no-referrer",
                "no-referrer-when-downgrade",
                "same-origin",
                "origin",
                "strict-origin",
                "origin-when-cross-origin",
                "strict-origin-when-cross-origin",
                "unsafe-url",
            ],
        )?;
        fields.referrer_policy = policy;
    }
    if let Some(integrity) = field("integrity", context)? {
        fields.integrity = integrity;
    }
    let mut has_duplex = false;
    if let Some(duplex) = field("duplex", context)? {
        check_enum("duplex", &duplex, &["half"])?;
        fields.duplex = duplex;
        has_duplex = true;
    }
    if fields.cache == "only-if-cached" && fields.mode != "same-origin" {
        return Err(type_error(
            "Failed to construct 'Request': 'only-if-cached' can be set only with 'same-origin' mode.",
        ));
    }
    if fields.mode == "no-cors" && !matches!(fields.method.as_str(), "GET" | "HEAD" | "POST") {
        return Err(type_error(format!(
            "Failed to construct 'Request': '{}' is unsupported in no-cors mode.",
            fields.method
        )));
    }
    let keepalive = get(init, "keepalive", context)?;
    if !keepalive.is_undefined() {
        fields.keepalive = keepalive.to_boolean();
    }
    let given_headers = get(init, "headers", context)?;
    if !given_headers.is_undefined() {
        (headers, spelled) = fill_headers(&given_headers, context)?;
    }
    let given_signal = get(init, "signal", context)?;
    let parent_signal = if given_signal.is_null() {
        None
    } else if !given_signal.is_undefined() {
        Some(given_signal)
    } else if !signal.is_undefined() {
        Some(signal)
    } else {
        None
    };
    let signal: JsValue =
        crate::dom_events::dependent_signal(parent_signal.as_ref(), context)?.into();
    let given_body = get(init, "body", context)?;
    let (body, implied) = if !given_body.is_undefined() {
        if crate::streams::is_readable(&given_body) && !has_duplex {
            return Err(type_error(
                "Failed to construct 'Request': duplex option is required when sending a body.",
            ));
        }
        extract_body(&given_body, context)?
    } else {
        match body.take() {
            Some((_, true)) => {
                return Err(type_error(
                    "Cannot construct a Request with a Request whose body was already used",
                ));
            }
            Some((body, false)) => {
                // The body moves to the new request: the old one is used up.
                if let Some(other) = &from
                    && !matches!(body, Body::Empty)
                {
                    other.downcast_mut::<Request>().expect("a Request").used = true;
                }
                (body, None)
            }
            None => (Body::Empty, None),
        }
    };
    if !matches!(body, Body::Empty) && (fields.method == "GET" || fields.method == "HEAD") {
        return Err(type_error("Request with GET/HEAD method cannot have body."));
    }
    if let Some(kind) = implied
        && header_get(&headers, "content-type").is_none()
    {
        headers.push(("content-type".into(), kind));
    }
    let guard = Guard::of_request(&fields.mode, context);
    let headers = new_headers(context, guard::filled(guard, headers), guard)?;
    with_headers(&headers, |h| h.spelled = spelled);
    let data = Request {
        body,
        used: false,
        headers: HeapObj::from(headers),
        signal: HeapVal::from(signal),
        fields,
    };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        context.heap_mut(),
    ))
}

macro_rules! request_text {
    ($name:literal, $field:ident) => {
        (
            $name,
            |this, _, _| {
                Ok(js_text(
                    &request_of(this)?
                        .downcast_ref::<Request>()
                        .expect("a Request")
                        .fields
                        .$field,
                ))
            },
            None,
        )
    };
}

const REQUEST_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    request_text!("url", url),
    request_text!("method", method),
    request_text!("mode", mode),
    request_text!("credentials", credentials),
    request_text!("cache", cache),
    request_text!("redirect", redirect),
    request_text!("referrer", referrer),
    request_text!("referrerPolicy", referrer_policy),
    request_text!("integrity", integrity),
    request_text!("duplex", duplex),
    request_text!("destination", destination),
    (
        "keepalive",
        |this, _, _| {
            Ok(request_of(this)?
                .downcast_ref::<Request>()
                .expect("a Request")
                .fields
                .keepalive
                .into())
        },
        None,
    ),
    (
        "headers",
        |this, _, _| {
            Ok(request_of(this)?
                .downcast_ref::<Request>()
                .expect("a Request")
                .headers
                .to_js_object()
                .into())
        },
        None,
    ),
    (
        "signal",
        |this, _, _| {
            Ok(request_of(this)?
                .downcast_ref::<Request>()
                .expect("a Request")
                .signal
                .to_js_value())
        },
        None,
    ),
    ("body", body_stream, None),
    ("bodyUsed", body_used, None),
];

/// A body copied for `clone()`: a stream is teed, one branch kept, the other given.
fn clone_body(context: &mut Context, target: &JsObject) -> JsResult<Body> {
    let (body, used) = with_body(target, |body, used| (body.clone(), *used)).expect("a body");
    if used || matches!(&body, Body::Stream(s) if is_disturbed_or_locked(&s.to_js_object())) {
        return Err(type_error("Cannot clone a body that was already read"));
    }
    Ok(match body {
        Body::Stream(stream) => {
            let (mine, theirs) =
                crate::streams::tee_with_clone(context, &stream.to_js_object(), true)?;
            with_body(target, |body, _| *body = Body::Stream(HeapObj::from(mine)));
            Body::Stream(HeapObj::from(theirs))
        }
        other => other,
    })
}

const REQUEST_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("clone", 0, |this, _, cx| {
        let request = request_of(this)?;
        let body = clone_body(cx, &request)?;
        let (headers, guard, parent_signal, fields) = {
            let r = request.downcast_ref::<Request>().expect("a Request");
            let list = headers_list(&r.headers.to_js_object());
            let guard = with_headers(&r.headers.to_js_object(), |h| h.guard);
            (list, guard, r.signal.to_js_value(), r.fields.clone())
        };
        let signal: JsValue = crate::dom_events::dependent_signal(Some(&parent_signal), cx)?.into();
        let headers = new_headers(cx, headers, guard)?;
        let proto = request
            .prototype()
            .unwrap_or(classes(cx)?.request_proto.to_js_object());
        let data = Request {
            body,
            used: false,
            headers: HeapObj::from(headers),
            signal: HeapVal::from(signal),
            fields,
        };
        Ok(JsObject::from_proto_and_data_in(Some(proto), data, cx.heap_mut()).into())
    }),
    BODY_METHODS[0],
    BODY_METHODS[1],
    BODY_METHODS[2],
    BODY_METHODS[3],
    BODY_METHODS[4],
    BODY_METHODS[5],
];

// ─── Response ───────────────────────────────────────────────────────────────────────────────
fn response_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Response>())
        .ok_or_else(|| type_error("not a Response"))
}

/// A status that cannot have a body.
fn null_body_status(status: u16) -> bool {
    matches!(status, 101 | 103 | 204 | 205 | 304)
}

/// A response's status, text and headers from `init`, its body from `body`.
fn make_response(
    context: &mut Context,
    proto: JsObject,
    body: &JsValue,
    init: &JsValue,
) -> JsResult<JsObject> {
    let status = get(init, "status", context)?;
    let status = if status.is_undefined() {
        200.
    } else {
        status.to_number(context)?
    };
    if status.fract() != 0. || !(200. ..=599.).contains(&status) {
        return Err(crate::native::range_error(format!(
            "init[\"status\"] must be in the range of 200 to 599, inclusive. Received {status}"
        )));
    }
    let status = status as u16;
    let text = get(init, "statusText", context)?;
    let status_text = if text.is_undefined() {
        String::new()
    } else {
        text_of(&text, context)?
    };
    if status_text.contains(['\r', '\n']) {
        return Err(type_error("Invalid statusText"));
    }
    let (mut headers, _) = fill_headers(&get(init, "headers", context)?, context)?;
    let (body, implied) = extract_body(body, context)?;
    if !matches!(body, Body::Empty) && null_body_status(status) {
        return Err(type_error(format!(
            "Response with null body status {status} cannot have body"
        )));
    }
    if let Some(kind) = implied
        && header_get(&headers, "content-type").is_none()
    {
        headers.push(("content-type".into(), kind));
    }
    let guard = Guard::of_response(context);
    let headers = new_headers(context, guard::filled(guard, headers), guard)?;
    let data = Response {
        body,
        used: false,
        headers: HeapObj::from(headers),
        status,
        status_text,
        kind: "default",
        url: String::new(),
        redirected: false,
        cross_origin_redirect: None,
    };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        context.heap_mut(),
    ))
}

fn construct_response(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(context)?.response_proto.to_js_object();
    let proto = prototype_for(this, "Response", proto, context)?;
    Ok(make_response(context, proto, &arg(args, 0), &arg(args, 1))?.into())
}

fn response_field<R>(this: &JsValue, f: impl FnOnce(&Response) -> R) -> JsResult<R> {
    let response = response_of(this)?;
    let r = response.downcast_ref::<Response>().expect("a Response");
    Ok(f(&r))
}

const RESPONSE_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    (
        "type",
        |this, _, _| response_field(this, |r| js_text(r.kind)),
        None,
    ),
    (
        "url",
        |this, _, _| response_field(this, |r| js_text(&r.url)),
        None,
    ),
    (
        "redirected",
        |this, _, _| response_field(this, |r| r.redirected.into()),
        None,
    ),
    (
        "status",
        |this, _, _| response_field(this, |r| r.status.into()),
        None,
    ),
    (
        "ok",
        |this, _, _| response_field(this, |r| (200..300).contains(&r.status).into()),
        None,
    ),
    (
        "statusText",
        |this, _, _| response_field(this, |r| js_text(&r.status_text)),
        None,
    ),
    (
        "headers",
        |this, _, _| response_field(this, |r| r.headers.to_js_object().into()),
        None,
    ),
    ("body", body_stream, None),
    ("bodyUsed", body_used, None),
];

const RESPONSE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("clone", 0, |this, _, cx| {
        let response = response_of(this)?;
        let body = clone_body(cx, &response)?;
        let (headers, status, status_text, kind, url, redirected, cross_origin_redirect, guard) = {
            let r = response.downcast_ref::<Response>().expect("a Response");
            let guard = with_headers(&r.headers.to_js_object(), |h| h.guard);
            (
                headers_list(&r.headers.to_js_object()),
                r.status,
                r.status_text.clone(),
                r.kind,
                r.url.clone(),
                r.redirected,
                r.cross_origin_redirect,
                guard,
            )
        };
        let headers = new_headers(cx, headers, guard)?;
        let proto = response
            .prototype()
            .unwrap_or(classes(cx)?.response_proto.to_js_object());
        let data = Response {
            body,
            used: false,
            headers: HeapObj::from(headers),
            status,
            status_text,
            kind,
            url,
            redirected,
            cross_origin_redirect,
        };
        Ok(JsObject::from_proto_and_data_in(Some(proto), data, cx.heap_mut()).into())
    }),
    BODY_METHODS[0],
    BODY_METHODS[1],
    BODY_METHODS[2],
    BODY_METHODS[3],
    BODY_METHODS[4],
    BODY_METHODS[5],
];

const RESPONSE_STATICS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("error", 0, |_, _, cx| {
        let proto = classes(cx)?.response_proto.to_js_object();
        let headers = new_headers(cx, Vec::new(), Guard::Immutable)?;
        let data = Response {
            body: Body::Empty,
            used: false,
            headers: HeapObj::from(headers),
            status: 0,
            status_text: String::new(),
            kind: "error",
            url: String::new(),
            redirected: false,
            cross_origin_redirect: None,
        };
        Ok(JsObject::from_proto_and_data_in(Some(proto), data, cx.heap_mut()).into())
    }),
    ("redirect", 2, |_, args, cx| {
        let text = arg_text(args, 0, cx)?;
        let url = crate::native::construct_global(cx, "URL", &[js_text(&text)])
            .map_err(|_| type_error(format!("Failed to parse URL from {text}")))?;
        let href = text_of(&url.get(js_string!("href"), cx)?, cx)?;
        let status = match arg(args, 1) {
            s if s.is_undefined() => 302,
            s => s.to_number(cx)? as u16,
        };
        if ![301, 302, 303, 307, 308].contains(&status) {
            return Err(crate::native::range_error(format!(
                "Invalid status code {status}"
            )));
        }
        let proto = classes(cx)?.response_proto.to_js_object();
        let headers = new_headers(cx, vec![("location".into(), href)], Guard::Immutable)?;
        let data = Response {
            body: Body::Empty,
            used: false,
            headers: HeapObj::from(headers),
            status,
            status_text: String::new(),
            kind: "default",
            url: String::new(),
            redirected: false,
            cross_origin_redirect: None,
        };
        Ok(JsObject::from_proto_and_data_in(Some(proto), data, cx.heap_mut()).into())
    }),
    ("json", 2, |_, args, cx| {
        let json = cx.intrinsics().objects().json();
        let stringify = json.get(js_string!("stringify"), cx)?;
        let text = crate::call(cx, &stringify, &json.into(), &[arg(args, 0)])?;
        if text.is_undefined() {
            return Err(type_error("Value is not JSON serializable"));
        }
        let proto = classes(cx)?.response_proto.to_js_object();
        let response = make_response(cx, proto, &text, &arg(args, 1))?;
        let headers = headers_object(&response);
        with_headers(&headers, |h| {
            h.list.retain(|(n, _)| n != "content-type");
            h.list
                .push(("content-type".into(), "application/json".into()));
        });
        Ok(response.into())
    }),
];

fn is_disturbed_or_locked(stream: &JsObject) -> bool {
    crate::streams::is_disturbed(stream) || crate::streams::is_locked(stream)
}

// ─── Installing them ────────────────────────────────────────────────────────────────────────

fn cls(cx: &mut Context, pick: fn(&Classes) -> &HeapObj) -> JsResult<JsValue> {
    Ok(pick(&*classes(cx)?).to_js_object().into())
}

const GLOBALS: &[(&str, crate::native::GlobalMaker)] = &[
    ("Headers", |cx| cls(cx, |c| &c.headers)),
    ("Request", |cx| cls(cx, |c| &c.request)),
    ("Response", |cx| cls(cx, |c| &c.response)),
    ("FormData", |cx| cls(cx, |c| &c.form_data)),
    ("fetch", |cx| Ok(crate::network::fetch::create(cx).into())),
];

/// The five globals, each made (with the rest) the first time one is read. A host with
/// classes of its own — a DOM's `FormData`, a `fetch` of its own — simply puts them in their
/// place.
pub fn install(context: &mut Context) -> JsResult<()> {
    for (name, make) in GLOBALS {
        crate::native::lazy_global(context, name, *make)?;
    }
    Ok(())
}

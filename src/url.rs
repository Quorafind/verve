//! `URL` and `URLSearchParams`, as the WHATWG URL standard has them — parsed by the `url`
//! crate, which implements that standard.
//!
//! A URL's `searchParams` is its own `URLSearchParams`, kept in step both ways: setting
//! `url.search` changes the params, and changing the params changes `url.search`.

use std::cell::RefCell;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsStr, JsString, JsValue, NativeFunction,
    heap::{HeapObj, HeapRefCell},
    js_string,
    native_function::NativeFunctionPointer,
    object::{FunctionObjectBuilder, builtins::JsArray},
    property::{PropertyDescriptor, PropertyKey},
};
use boa_heap::Trace;

use crate::native::{
    FastText, arg, define_global, function, hidden, intern_key, js_text, methods, type_error,
};

#[derive(Trace, JsData)]
struct UrlData {
    #[boa_heap(ignore)]
    url: RefCell<url::Url>,
    /// Its `searchParams`, made once.
    params: HeapRefCell<Option<HeapObj>>,
}

/// Compact inline-or-heap UTF-8 text (24 bytes, same size as `String`) so typical URL query
/// keys and values (`<= 22` bytes) require zero heap allocations.
#[derive(Clone)]
enum ParamText {
    Inline { len: u8, buf: [u8; 22] },
    Heap(String),
}

impl ParamText {
    #[inline]
    fn from_str(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(s.to_owned())
        }
    }

    #[inline]
    fn from_string(s: String) -> Self {
        if s.len() <= 22 {
            Self::from_str(&s)
        } else {
            Self::Heap(s)
        }
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(s) => s.as_bytes(),
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, buf } => {
                std::str::from_utf8(&buf[..usize::from(*len)]).unwrap_or("")
            }
            Self::Heap(s) => s.as_str(),
        }
    }
}

#[inline]
fn is_form_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_')
}

/// Parses an `application/x-www-form-urlencoded` query string (without leading `?`).
/// Fast-paths inputs containing neither `%` nor `+` directly without percent-decoding state.
fn parse_query_pairs(raw: &str) -> Vec<(ParamText, ParamText)> {
    if raw.is_empty() {
        return Vec::new();
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        let count = bytes.iter().filter(|&&b| b == b'&').count() + 1;
        let mut pairs = Vec::with_capacity(count);
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                Some((k, v)) => pairs.push((ParamText::from_str(k), ParamText::from_str(v))),
                None => pairs.push((ParamText::from_str(part), ParamText::from_str(""))),
            }
        }
        return pairs;
    }
    form_urlencoded::parse(bytes)
        .map(|(k, v)| (ParamText::from_str(&k), ParamText::from_str(&v)))
        .collect()
}

#[derive(Trace, JsData)]
struct ParamsData {
    #[boa_heap(ignore)]
    pairs: RefCell<Vec<(ParamText, ParamText)>>,
    /// The URL these are the query of, if they are one's.
    owner: HeapRefCell<Option<HeapObj>>,
}

/// Per-realm cached `(constructor, prototype)` pair so `new URL(...)` and
/// `new URLSearchParams(...)` skip `new_target.get("prototype")` on the common non-subclass path.
#[derive(Clone, Trace)]
struct ClassProto {
    class: HeapRefCell<Option<HeapObj>>,
    proto: HeapObj,
}

/// The prototype `new_target` names, or `fallback`'s.
fn prototype_of(new_target: &JsValue, fallback: &str, context: &mut Context) -> JsResult<JsObject> {
    let from = match new_target.as_object() {
        Some(target) => target.get(js_string!("prototype"), context)?,
        None => context
            .global_object()
            .get(intern_key(fallback), context)?
            .as_object()
            .map(|c| c.get(js_string!("prototype"), context))
            .transpose()?
            .unwrap_or_default(),
    };
    Ok(from
        .as_object()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype()))
}

#[inline]
fn fast_prototype_of(
    new_target: &JsValue,
    own: &ClassProto,
    fallback: &str,
    context: &mut Context,
) -> JsResult<JsObject> {
    if let Some(target) = new_target.as_object()
        && let Some(own_class) = own.class.borrow().as_ref()
        && JsObject::equals(&target, &own_class.to_js_object())
    {
        return Ok(own.proto.to_js_object());
    }
    prototype_of(new_target, fallback, context)
}

#[inline]
fn js_ascii_bytes(bytes: &[u8]) -> JsValue {
    JsString::from(JsStr::latin1(bytes)).into()
}

#[inline]
fn js_ascii_or_text(text: &str) -> JsValue {
    let bytes = text.as_bytes();
    if bytes.is_ascii() {
        js_ascii_bytes(bytes)
    } else {
        js_text(text)
    }
}

// ─── URL ────────────────────────────────────────────────────────────────────────────────────

fn parse(input: &str, base: Option<&str>) -> Result<url::Url, String> {
    let parsed = match base {
        Some(base) => url::Url::parse(base).and_then(|base| base.join(input)),
        None => url::Url::parse(input),
    };
    parsed.map_err(|_| format!("Invalid URL: {input}"))
}

fn parse_url_args(args: &[JsValue], context: &mut Context) -> JsResult<Result<url::Url, String>> {
    let input = FastText::from_arg(args, 0, context)?;
    let base = match args.get(1) {
        Some(b) if !b.is_undefined() => Some(FastText::from_value(b, context)?),
        _ => None,
    };
    Ok(parse(input.as_str(), base.as_ref().map(FastText::as_str)))
}

fn construct_url(
    new_target: &JsValue,
    args: &[JsValue],
    own: &ClassProto,
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URL cannot be invoked without 'new'",
        ));
    }
    let url = parse_url_args(args, context)?.map_err(type_error)?;
    let prototype = fast_prototype_of(new_target, own, "URL", context)?;
    let object = crate::native::native_object(
        context,
        prototype,
        UrlData {
            url: RefCell::new(url),
            params: HeapRefCell::new(None),
        },
    );
    Ok(object.into())
}

#[inline]
fn with_url<R>(this: &JsValue, f: impl FnOnce(&url::Url) -> R) -> JsResult<R> {
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    let data = object
        .downcast_ref::<UrlData>()
        .ok_or_else(|| type_error("not a URL"))?;
    Ok(f(&data.url.borrow()))
}

/// The underlying parsed URL of a `URL` instance, or `None` for any other value.
pub(crate) fn url_of(value: &JsValue) -> Option<url::Url> {
    let object = value.as_object()?;
    let data = object.downcast_ref::<UrlData>()?;
    Some(data.url.borrow().clone())
}

/// Changes the URL, and — when `sync_query` is true and `searchParams` exists — refreshes its pairs.
fn change_url(this: &JsValue, sync_query: bool, f: impl FnOnce(&mut url::Url)) -> JsResult<()> {
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    let params = {
        let data = object
            .downcast_ref::<UrlData>()
            .ok_or_else(|| type_error("not a URL"))?;
        f(&mut data.url.borrow_mut());
        if sync_query {
            data.params.borrow().as_ref().map(HeapObj::to_js_object)
        } else {
            None
        }
    };
    if let Some(params) = params
        && let Some(params) = params.downcast_ref::<ParamsData>()
    {
        let pairs = with_url(this, |u| u.query().map_or_else(Vec::new, parse_query_pairs))?;
        *params.pairs.borrow_mut() = pairs;
    }
    Ok(())
}

fn get_href(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| js_ascii_or_text(u.as_str()))
}

fn set_href(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let value = FastText::from_arg(args, 0, cx)?;
    let url = parse(value.as_str(), None).map_err(type_error)?;
    change_url(this, true, |u| *u = url)?;
    Ok(JsValue::undefined())
}

fn get_origin(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| {
        js_ascii_or_text(&u.origin().ascii_serialization())
    })
}

fn get_protocol(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| {
        let scheme = u.scheme().as_bytes();
        if scheme.len() < 64 && scheme.is_ascii() {
            let mut buf = [0u8; 64];
            buf[..scheme.len()].copy_from_slice(scheme);
            buf[scheme.len()] = b':';
            js_ascii_bytes(&buf[..=scheme.len()])
        } else {
            js_text(&format!("{}:", u.scheme()))
        }
    })
}

fn set_protocol(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    change_url(this, false, |u| {
        let _ = u.set_scheme(v.as_str().trim_end_matches(':'));
    })?;
    Ok(JsValue::undefined())
}

fn get_username(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| js_text(u.username()))
}

fn set_username(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    change_url(this, false, |u| {
        let _ = u.set_username(v.as_str());
    })?;
    Ok(JsValue::undefined())
}

fn get_password(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match u.password() {
        Some(p) if !p.is_empty() => js_text(p),
        _ => js_string!("").into(),
    })
}

fn set_password(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    let s = v.as_str();
    change_url(this, false, |u| {
        let _ = u.set_password(Some(s).filter(|v| !v.is_empty()));
    })?;
    Ok(JsValue::undefined())
}

#[inline]
fn format_u16_ascii(mut n: u16, buf: &mut [u8; 5]) -> &[u8] {
    let mut i = 5;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[i..]
}

fn get_host(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match (u.host_str(), u.port()) {
        (Some(h), None) => js_text(h),
        (Some(h), Some(p)) => {
            let hb = h.as_bytes();
            let mut pbuf = [0u8; 5];
            let pb = format_u16_ascii(p, &mut pbuf);
            if hb.len() + 1 + pb.len() <= 128 && hb.is_ascii() {
                let mut buf = [0u8; 128];
                buf[..hb.len()].copy_from_slice(hb);
                buf[hb.len()] = b':';
                buf[hb.len() + 1..hb.len() + 1 + pb.len()].copy_from_slice(pb);
                js_ascii_bytes(&buf[..hb.len() + 1 + pb.len()])
            } else {
                js_text(&format!("{h}:{p}"))
            }
        }
        _ => js_string!("").into(),
    })
}

fn set_host(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    let s = v.as_str();
    change_url(this, false, |u| {
        let (host, port) = match s.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().ok()),
            _ => (s, None),
        };
        if u.set_host(Some(host)).is_ok() {
            let _ = u.set_port(port);
        }
    })?;
    Ok(JsValue::undefined())
}

fn get_hostname(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match u.host_str() {
        Some(h) if !h.is_empty() => js_ascii_or_text(h),
        _ => js_string!("").into(),
    })
}

fn set_hostname(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    change_url(this, false, |u| {
        let _ = u.set_host(Some(v.as_str()));
    })?;
    Ok(JsValue::undefined())
}

fn get_port(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match u.port() {
        Some(p) => {
            let mut buf = [0u8; 5];
            js_ascii_bytes(format_u16_ascii(p, &mut buf))
        }
        None => js_string!("").into(),
    })
}

fn set_port(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    let s = v.as_str();
    change_url(this, false, |u| {
        let _ = u.set_port(if s.is_empty() { None } else { s.parse().ok() });
    })?;
    Ok(JsValue::undefined())
}

fn get_pathname(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| js_ascii_or_text(u.path()))
}

fn set_pathname(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    change_url(this, false, |u| u.set_path(v.as_str()))?;
    Ok(JsValue::undefined())
}

#[inline]
fn js_prefixed(prefix: u8, text: &str) -> JsValue {
    let bytes = text.as_bytes();
    if bytes.len() < 128 && bytes.is_ascii() {
        let mut buf = [0u8; 128];
        buf[0] = prefix;
        buf[1..=bytes.len()].copy_from_slice(bytes);
        js_ascii_bytes(&buf[..=bytes.len()])
    } else {
        let mut out = String::with_capacity(bytes.len() + 1);
        out.push(prefix as char);
        out.push_str(text);
        js_text(&out)
    }
}

fn get_search(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match u.query() {
        Some(q) if !q.is_empty() => js_prefixed(b'?', q),
        _ => js_string!("").into(),
    })
}

fn set_search(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    let s = v.as_str().strip_prefix('?').unwrap_or(v.as_str());
    change_url(this, true, |u| {
        u.set_query(if s.is_empty() { None } else { Some(s) });
    })?;
    Ok(JsValue::undefined())
}

fn get_hash(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |u| match u.fragment() {
        Some(f) if !f.is_empty() => js_prefixed(b'#', f),
        _ => js_string!("").into(),
    })
}

fn set_hash(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    let s = v.as_str().strip_prefix('#').unwrap_or(v.as_str());
    change_url(this, false, |u| {
        u.set_fragment(if s.is_empty() { None } else { Some(s) });
    })?;
    Ok(JsValue::undefined())
}

const URL_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    ("href", get_href, Some(set_href)),
    ("origin", get_origin, None),
    ("protocol", get_protocol, Some(set_protocol)),
    ("username", get_username, Some(set_username)),
    ("password", get_password, Some(set_password)),
    ("host", get_host, Some(set_host)),
    ("hostname", get_hostname, Some(set_hostname)),
    ("port", get_port, Some(set_port)),
    ("pathname", get_pathname, Some(set_pathname)),
    ("search", get_search, Some(set_search)),
    ("hash", get_hash, Some(set_hash)),
];

fn search_params(
    this: &JsValue,
    _: &[JsValue],
    params_proto: &HeapObj,
    context: &mut Context,
) -> JsResult<JsValue> {
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    let pairs = {
        let data = object
            .downcast_ref::<UrlData>()
            .ok_or_else(|| type_error("not a URL"))?;
        if let Some(existing) = data.params.borrow().as_ref() {
            return Ok(existing.to_js_object().into());
        }
        let u = data.url.borrow();
        u.query().map_or_else(Vec::new, parse_query_pairs)
    };
    let params = crate::native::native_object(
        context,
        params_proto.to_js_object(),
        ParamsData {
            pairs: RefCell::new(pairs),
            owner: HeapRefCell::new(Some(HeapObj::from_js_object(object.clone()))),
        },
    );
    if let Some(data) = object.downcast_mut::<UrlData>() {
        *data.params.borrow_mut() = Some(HeapObj::from_js_object(params.clone()));
    }
    Ok(params.into())
}

const URL_METHODS: &[(&str, usize, NativeFunctionPointer)] =
    &[("toString", 0, get_href), ("toJSON", 0, get_href)];

fn url_parse(
    _: &JsValue,
    args: &[JsValue],
    url_proto: &HeapObj,
    cx: &mut Context,
) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error("The \"url\" argument must be specified"));
    }
    let Ok(url) = parse_url_args(args, cx)? else {
        return Ok(JsValue::null());
    };
    let object = crate::native::native_object(
        cx,
        url_proto.to_js_object(),
        UrlData {
            url: RefCell::new(url),
            params: HeapRefCell::new(None),
        },
    );
    Ok(object.into())
}

const URL_STATICS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("canParse", 2, |_, args, cx| {
        Ok(parse_url_args(args, cx)?.is_ok().into())
    }),
    // A Blob's URL: `blob:<origin>/<uuid>` per WHATWG File API, falling back to `null` when
    // there is no document origin (Node/Worker without a tuple origin).
    ("createObjectURL", 1, |_, args, cx| {
        let creator_origin = crate::origin::current_origin(cx);
        let origin = creator_origin
            .as_ref()
            .map(crate::origin::OriginValue::serialize)
            .unwrap_or_else(|| blob_origin(cx));
        let stored_origin = creator_origin.or(Some(crate::origin::OriginValue::Opaque(0)));
        let id = blob_uuid();
        let url = format!("blob:{origin}/{id}");
        let blob = arg(args, 0);
        let bytes = match blob.as_object() {
            Some(b) => crate::encoding::bytes_of(&b.get(js_string!("__bytes"), cx)?, cx)?,
            None => None,
        };
        if let Some(bytes) = bytes {
            let kind = match blob.as_object() {
                Some(b) => crate::print(&b.get(js_string!("type"), cx)?),
                None => String::new(),
            };
            let shared = crate::shared(cx);
            shared
                .blobs
                .borrow()
                .insert(url.clone(), bytes, kind, stored_origin);
        }
        Ok(js_text(&url))
    }),
    ("revokeObjectURL", 1, |_, args, cx| {
        let url = FastText::from_arg(args, 0, cx)?;
        crate::shared(cx).blobs.borrow().remove(url.as_str());
        Ok(JsValue::undefined())
    }),
];

fn blob_origin(cx: &mut Context) -> String {
    let global = cx.global_object();
    let Ok(location) = global.get(js_string!("location"), cx) else {
        return "null".to_owned();
    };
    let Some(obj) = location.as_object() else {
        return "null".to_owned();
    };
    let Ok(origin) = obj.get(js_string!("origin"), cx) else {
        return "null".to_owned();
    };
    let Some(text) = origin.as_string() else {
        return "null".to_owned();
    };
    let value = text.to_std_string_escaped();
    if value.is_empty() || value == "null" {
        "null".to_owned()
    } else {
        value
    }
}

fn blob_uuid() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

// ─── URLSearchParams ────────────────────────────────────────────────────────────────────────

fn construct_params(
    new_target: &JsValue,
    args: &[JsValue],
    own: &ClassProto,
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URLSearchParams cannot be invoked without 'new'",
        ));
    }
    let init = args.first();
    let mut pairs: Vec<(ParamText, ParamText)> = Vec::new();
    if let Some(init) = init {
        if let Some(object) = init.as_object().filter(|_| !init.is_string()) {
            if let Some(other) = object.downcast_ref::<ParamsData>() {
                pairs = other.pairs.borrow().clone();
            } else if let Ok(list) = JsArray::from_object(object.clone()) {
                for at in 0..list.length(context)? {
                    let pair = list.get(at, context)?;
                    let pair = pair
                        .as_object()
                        .and_then(|p| JsArray::from_object(p.clone()).ok())
                        .ok_or_else(|| {
                            type_error("URLSearchParams: each pair must be [name, value]")
                        })?;
                    let name = FastText::from_value(&pair.get(0, context)?, context)?;
                    let value = FastText::from_value(&pair.get(1, context)?, context)?;
                    pairs.push((
                        ParamText::from_str(name.as_str()),
                        ParamText::from_str(value.as_str()),
                    ));
                }
            } else {
                for key in object.own_property_keys(context)? {
                    let PropertyKey::String(name) = &key else {
                        continue;
                    };
                    let value = object.get(key.clone(), context)?;
                    let val_text = FastText::from_value(&value, context)?;
                    pairs.push((
                        ParamText::from_string(name.to_std_string_escaped()),
                        ParamText::from_str(val_text.as_str()),
                    ));
                }
            }
        } else if !init.is_undefined() {
            let text = FastText::from_value(init, context)?;
            let raw = text.as_str().strip_prefix('?').unwrap_or(text.as_str());
            if !raw.is_empty() {
                pairs = parse_query_pairs(raw);
            }
        }
    }
    let prototype = fast_prototype_of(new_target, own, "URLSearchParams", context)?;
    Ok(crate::native::native_object(
        context,
        prototype,
        ParamsData {
            pairs: RefCell::new(pairs),
            owner: HeapRefCell::new(None),
        },
    )
    .into())
}

fn serialize(pairs: &[(ParamText, ParamText)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let mut cap = 0usize;
    let mut all_safe = true;
    for (idx, (k, v)) in pairs.iter().enumerate() {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        cap += kb.len() + vb.len() + 1 + usize::from(idx > 0);
        if all_safe
            && (!kb.iter().all(|&b| is_form_safe(b)) || !vb.iter().all(|&b| is_form_safe(b)))
        {
            all_safe = false;
        }
    }
    if all_safe {
        let mut out = String::with_capacity(cap);
        for (idx, (k, v)) in pairs.iter().enumerate() {
            if idx > 0 {
                out.push('&');
            }
            out.push_str(k.as_str());
            out.push('=');
            out.push_str(v.as_str());
        }
        return out;
    }
    form_urlencoded::Serializer::new(String::with_capacity(cap))
        .extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish()
}

fn serialize_to_js(pairs: &[(ParamText, ParamText)]) -> JsValue {
    if pairs.is_empty() {
        return js_string!("").into();
    }
    let mut total = 0usize;
    let mut stack_safe = true;
    for (idx, (k, v)) in pairs.iter().enumerate() {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        total += kb.len() + vb.len() + 1 + usize::from(idx > 0);
        if total > 512
            || !kb.iter().all(|&b| is_form_safe(b))
            || !vb.iter().all(|&b| is_form_safe(b))
        {
            stack_safe = false;
            break;
        }
    }
    if stack_safe {
        let mut buf = [0u8; 512];
        let mut pos = 0usize;
        for (idx, (k, v)) in pairs.iter().enumerate() {
            if idx > 0 {
                buf[pos] = b'&';
                pos += 1;
            }
            let kb = k.as_bytes();
            buf[pos..pos + kb.len()].copy_from_slice(kb);
            pos += kb.len();
            buf[pos] = b'=';
            pos += 1;
            let vb = v.as_bytes();
            buf[pos..pos + vb.len()].copy_from_slice(vb);
            pos += vb.len();
        }
        return js_ascii_bytes(&buf[..pos]);
    }
    js_text(&serialize(pairs))
}

#[inline]
fn with_params<R>(this: &JsValue, f: impl FnOnce(&[(ParamText, ParamText)]) -> R) -> JsResult<R> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    let data = object
        .downcast_ref::<ParamsData>()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    Ok(f(&data.pairs.borrow()))
}

fn params(this: &JsValue) -> JsResult<JsObject> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    if object.downcast_ref::<ParamsData>().is_none() {
        return Err(type_error("not a URLSearchParams"));
    }
    Ok(object.clone())
}

/// Changes the pairs, and — only if attached to a URL — updates its query string.
fn change_pairs(this: &JsValue, f: impl FnOnce(&mut Vec<(ParamText, ParamText)>)) -> JsResult<()> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    let owner_update = {
        let data = object
            .downcast_ref::<ParamsData>()
            .ok_or_else(|| type_error("not a URLSearchParams"))?;
        f(&mut data.pairs.borrow_mut());
        data.owner
            .borrow()
            .as_ref()
            .map(|o| (serialize(&data.pairs.borrow()), o.to_js_object()))
    };
    if let Some((query, owner)) = owner_update
        && let Some(url) = owner.downcast_ref::<UrlData>()
    {
        url.url
            .borrow_mut()
            .set_query(if query.is_empty() { None } else { Some(&query) });
    }
    Ok(())
}

fn pair_list(context: &mut Context, pairs: &[(ParamText, ParamText)], which: u8) -> JsValue {
    let values: Vec<JsValue> = pairs
        .iter()
        .map(|(k, v)| match which {
            0 => js_text(k.as_str()),
            1 => js_text(v.as_str()),
            _ => JsArray::from_iter([js_text(k.as_str()), js_text(v.as_str())], context).into(),
        })
        .collect();
    let list = JsArray::from_iter(values, context);
    // An iterator over them, as `entries()` and the rest answer.
    let values = list.values(context);
    values.unwrap_or_else(|_| list.into())
}

const PARAMS_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("append", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = FastText::from_arg(args, 1, cx)?;
        let (k, v) = (
            ParamText::from_str(name.as_str()),
            ParamText::from_str(value.as_str()),
        );
        change_pairs(this, |p| p.push((k, v)))?;
        Ok(JsValue::undefined())
    }),
    ("set", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = FastText::from_arg(args, 1, cx)?;
        let name_str = name.as_str();
        let val = ParamText::from_str(value.as_str());
        change_pairs(this, |p| {
            match p.iter().position(|(k, _)| k.as_str() == name_str) {
                Some(first) => {
                    p[first].1 = val;
                    let mut write = first + 1;
                    for read in (first + 1)..p.len() {
                        if p[read].0.as_str() != name_str {
                            if write != read {
                                p.swap(write, read);
                            }
                            write += 1;
                        }
                    }
                    p.truncate(write);
                }
                None => p.push((ParamText::from_str(name_str), val)),
            }
        })?;
        Ok(JsValue::undefined())
    }),
    ("delete", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = match args.get(1) {
            Some(v) if !v.is_undefined() => Some(FastText::from_value(v, cx)?),
            _ => None,
        };
        let name = name.as_str();
        let want = value.as_ref().map(FastText::as_str);
        change_pairs(this, |p| {
            p.retain(|(k, v)| !(k.as_str() == name && want.is_none_or(|w| w == v.as_str())))
        })?;
        Ok(JsValue::undefined())
    }),
    ("get", 1, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let name = name.as_str();
        with_params(this, |p| {
            p.iter()
                .find(|(k, _)| k.as_str() == name)
                .map_or(JsValue::null(), |(_, v)| js_text(v.as_str()))
        })
    }),
    ("getAll", 1, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let name = name.as_str();
        let values = with_params(this, |p| {
            p.iter()
                .filter(|(k, _)| k.as_str() == name)
                .map(|(_, v)| js_text(v.as_str()))
                .collect::<Vec<_>>()
        })?;
        Ok(JsArray::from_iter(values, cx).into())
    }),
    ("has", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = match args.get(1) {
            Some(v) if !v.is_undefined() => Some(FastText::from_value(v, cx)?),
            _ => None,
        };
        let name = name.as_str();
        let want = value.as_ref().map(FastText::as_str);
        let found = with_params(this, |p| {
            p.iter()
                .any(|(k, v)| k.as_str() == name && want.is_none_or(|w| w == v.as_str()))
        })?;
        Ok(found.into())
    }),
    ("sort", 0, |this, _, _| {
        change_pairs(this, |p| {
            p.sort_by(|a, b| a.0.as_str().encode_utf16().cmp(b.0.as_str().encode_utf16()))
        })?;
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |this, _, _| {
        with_params(this, serialize_to_js)
    }),
    ("keys", 0, |this, _, cx| {
        with_params(this, |p| pair_list(cx, p, 0))
    }),
    ("values", 0, |this, _, cx| {
        with_params(this, |p| pair_list(cx, p, 1))
    }),
    ("entries", 0, |this, _, cx| {
        with_params(this, |p| pair_list(cx, p, 2))
    }),
    ("forEach", 2, |this, args, cx| {
        let callback = arg(args, 0);
        let callable = callback
            .as_callable()
            .ok_or_else(|| type_error("URLSearchParams.forEach: callback is not a function"))?;
        let this_arg = arg(args, 1);
        let object = params(this)?;
        // Per WebIDL value/pair iterator semantics, read each entry live by index so deletions or
        // insertions performed inside the callback take effect on subsequent iterations (required
        // by `core-js` `USE_NATIVE_URL` feature detection).
        let mut index = 0usize;
        loop {
            let entry = {
                let data = object.downcast_ref::<ParamsData>().expect("checked");
                data.pairs.borrow().get(index).cloned()
            };
            let Some((k, v)) = entry else {
                break;
            };
            callable.call(
                &this_arg,
                &[js_text(v.as_str()), js_text(k.as_str()), this.clone()],
                cx,
            )?;
            index += 1;
        }
        Ok(JsValue::undefined())
    }),
];

// ─── Installing them ────────────────────────────────────────────────────────────────────────

/// Builds a realm-local global class whose constructor captures its own `(class, prototype)` pair.
fn install_cached_global_class(
    context: &mut Context,
    name: &str,
    construct: fn(&JsValue, &[JsValue], &ClassProto, &mut Context) -> JsResult<JsValue>,
    list: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<(JsObject, JsObject)> {
    let prototype = crate::native::prototype_object(context, None);
    let own = ClassProto {
        class: HeapRefCell::new(None),
        proto: HeapObj::from_js_object(prototype.clone()),
    };
    let realm = context.realm().clone();
    let class: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(construct, own.clone()),
    )
    .name(intern_key(name))
    .length(1)
    .constructor(true)
    .build_in(context.heap_mut())
    .into();
    *own.class.borrow_mut() = Some(HeapObj::from_js_object(class.clone()));
    methods(context, &prototype, list)?;
    hidden(
        &prototype,
        js_string!("constructor"),
        class.clone(),
        context,
    )?;
    class.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype.clone())
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    define_global(context, name, class.clone())?;
    Ok((class, prototype))
}

pub fn install(context: &mut Context) -> JsResult<()> {
    let (url_class, url_proto) =
        install_cached_global_class(context, "URL", construct_url, URL_METHODS)?;
    let (_, params_proto) =
        install_cached_global_class(context, "URLSearchParams", construct_params, PARAMS_METHODS)?;
    for (name, get, set) in URL_ACCESSORS {
        let getter = function(context, &format!("get {name}"), 0, *get);
        let mut descriptor = PropertyDescriptor::builder()
            .get(getter)
            .enumerable(true)
            .configurable(true);
        if let Some(set) = set {
            descriptor = descriptor.set(function(context, &format!("set {name}"), 1, *set));
        }
        url_proto.define_property_or_throw(intern_key(name), descriptor, context)?;
    }
    let realm = context.realm().clone();
    let sp_getter: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            search_params,
            HeapObj::from_js_object(params_proto.clone()),
        ),
    )
    .name(intern_key("get searchParams"))
    .length(0)
    .build_in(context.heap_mut())
    .into();
    url_proto.define_property_or_throw(
        js_string!("searchParams"),
        PropertyDescriptor::builder()
            .get(sp_getter)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    let parse_static: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            url_parse,
            HeapObj::from_js_object(url_proto),
        ),
    )
    .name(intern_key("parse"))
    .length(1)
    .build_in(context.heap_mut())
    .into();
    url_class.set(js_string!("parse"), parse_static, false, context)?;
    for (name, length, f) in URL_STATICS {
        let method = function(context, name, *length, *f);
        url_class.set(intern_key(name), method, false, context)?;
    }
    // `for (const [k, v] of params)`, and `params.size`.
    let entries = params_proto.get(js_string!("entries"), context)?;
    params_proto.define_property_or_throw(
        boa_engine::JsSymbol::iterator(),
        PropertyDescriptor::builder()
            .value(entries)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    let size = function(context, "get size", 0, |this, _, _| {
        with_params(this, |p| p.len().into())
    });
    params_proto.define_property_or_throw(
        js_string!("size"),
        PropertyDescriptor::builder()
            .get(size)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::Runtime;

    #[test]
    fn url_passes_core_js_use_native_url_checks() {
        let mut rt = Runtime::new();
        let passed = rt
            .eval(
                r##"(() => {
                    const t = new URL("b?a=1&b=2&c=3", "https://a");
                    const e = t.searchParams;
                    const n = new URLSearchParams("a=1&a=2&b=3");
                    let r = "";
                    t.pathname = "c%20d";
                    e.forEach(function(val, key) {
                        e.delete("b");
                        r += key + val;
                    });
                    n.delete("a", 2);
                    n.delete("b", void 0);
                    return Boolean(
                        t.toJSON &&
                        n.has("a", 1) &&
                        !n.has("a", 2) &&
                        n.has("a", void 0) &&
                        !n.has("b") &&
                        e.size === 2 &&
                        e.sort &&
                        t.href === "https://a/c%20d?a=1&c=3" &&
                        e.get("c") === "3" &&
                        String(new URLSearchParams("?a=1")) === "a=1" &&
                        e[Symbol.iterator] &&
                        new URL("https://a@b").username === "a" &&
                        new URLSearchParams(new URLSearchParams("a=b")).get("a") === "b" &&
                        new URL("https://\u0442\u0435\u0441\u0442").host === "xn--e1aybc" &&
                        new URL("https://a#\u0431").hash === "#%D0%B1" &&
                        r === "a1c3" &&
                        new URL("https://x", void 0).host === "x"
                    );
                })()"##,
            )
            .expect("eval USE_NATIVE_URL");
        assert_eq!(crate::print(&passed), "true");
    }
}

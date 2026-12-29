//! `URL` and `URLSearchParams`, as the WHATWG URL standard has them — with a zero-allocation
//! ASCII fast path ([`crate::url_fast::FastAsciiUrl`]) for canonical `http://`/`https://` URLs
//! and lazy upgrade to the `url` crate for complex URLs or mutations.
//!
//! A URL's `searchParams` is its own `URLSearchParams`, kept in step both ways: setting
//! `url.search` changes the params, and changing the params changes `url.search`.

use std::cell::RefCell;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsValue,
    heap::{HeapObj, HeapRefCell},
    js_string,
    native_function::NativeFunctionPointer,
    object::builtins::JsArray,
    property::{PropertyDescriptor, PropertyKey},
};
use boa_heap::Trace;

use crate::native::{
    FastText, arg, constructor, define_global, function, hidden, intern_key, js_text, methods,
    type_error,
};
use crate::url_fast::{
    FastAsciiUrl, ParamsStorage, UrlRepr, is_canonical_form_query, js_ascii_bytes,
    js_ascii_or_text, parse_query_storage, parse_query_storage_into, scan_query_get,
    scan_query_has, scan_query_len,
};

#[derive(Trace, JsData)]
struct UrlData {
    #[boa_heap(ignore)]
    url: RefCell<UrlRepr>,
    /// Its `searchParams`, made once.
    params: HeapRefCell<Option<HeapObj>>,
}

#[derive(Trace, JsData)]
struct ParamsData {
    #[boa_heap(ignore)]
    storage: RefCell<ParamsStorage>,
    /// The URL these are the query of, if they are one's.
    owner: HeapRefCell<Option<HeapObj>>,
}

impl ParamsData {
    /// Materializes `LazyOwner` / `LazyAscii` into owned `Inline`/`Heap` storage.
    fn materialize_if_lazy(&self) {
        let parsed = match &*self.storage.borrow() {
            ParamsStorage::LazyOwner => self
                .owner
                .borrow()
                .as_ref()
                .and_then(|o| {
                    let obj = o.to_js_object();
                    let u = obj.downcast_ref::<UrlData>()?;
                    Some(
                        u.url
                            .borrow()
                            .query_str()
                            .map_or_else(ParamsStorage::empty_inline, parse_query_storage),
                    )
                })
                .unwrap_or_else(ParamsStorage::empty_inline),
            ParamsStorage::LazyAscii(raw) => {
                parse_query_storage(ParamsStorage::lazy_ascii_query(raw))
            }
            _ => return,
        };
        *self.storage.borrow_mut() = parsed;
    }

    fn clone_materialized(&self) -> ParamsStorage {
        match &*self.storage.borrow() {
            ParamsStorage::LazyOwner => self
                .owner
                .borrow()
                .as_ref()
                .and_then(|o| {
                    let obj = o.to_js_object();
                    let u = obj.downcast_ref::<UrlData>()?;
                    Some(
                        u.url
                            .borrow()
                            .query_str()
                            .map_or_else(ParamsStorage::empty_inline, parse_query_storage),
                    )
                })
                .unwrap_or_else(ParamsStorage::empty_inline),
            ParamsStorage::LazyAscii(raw) => ParamsStorage::LazyAscii(raw.clone()),
            other => other.clone(),
        }
    }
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
fn alloc_url_cached(context: &mut Context, data: UrlData) -> JsObject {
    let shape_ptr = crate::shared(context)
        .url_instance_shape
        .borrow()
        .as_ref()
        .map(boa_engine::object::shape::Shape::cell_ptr);
    if let Some(shape_ptr) = shape_ptr {
        return JsObject::from_cached_shape_ptr_and_data_in(shape_ptr, data, &mut context.heap)
            .upcast();
    }
    let proto = crate::shared(context)
        .url_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    crate::native::native_object(context, proto, data)
}

#[inline]
fn alloc_url_with_target(
    new_target: &JsValue,
    context: &mut Context,
    data: UrlData,
) -> JsResult<JsObject> {
    let shape_ptr = new_target
        .with_object(|target| {
            let shared = crate::shared(context);
            let is_own = shared
                .url_class
                .borrow()
                .as_ref()
                .is_some_and(|c| c.cell_ptr().addr() == target.cell_ptr().addr());
            is_own
                .then(|| {
                    shared
                        .url_instance_shape
                        .borrow()
                        .as_ref()
                        .map(boa_engine::object::shape::Shape::cell_ptr)
                })
                .flatten()
        })
        .flatten();
    if let Some(shape_ptr) = shape_ptr {
        return Ok(
            JsObject::from_cached_shape_ptr_and_data_in(shape_ptr, data, &mut context.heap)
                .upcast(),
        );
    }
    let prototype = prototype_of(new_target, "URL", context)?;
    Ok(crate::native::native_object(context, prototype, data))
}

#[inline]
fn alloc_params_cached(context: &mut Context, data: ParamsData) -> JsObject {
    let shape_ptr = crate::shared(context)
        .url_params_instance_shape
        .borrow()
        .as_ref()
        .map(boa_engine::object::shape::Shape::cell_ptr);
    if let Some(shape_ptr) = shape_ptr {
        return JsObject::from_cached_shape_ptr_and_data_in(shape_ptr, data, &mut context.heap)
            .upcast();
    }
    let proto = crate::shared(context)
        .url_params_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    crate::native::native_object(context, proto, data)
}

#[inline]
fn alloc_params_with_target(
    new_target: &JsValue,
    context: &mut Context,
    data: ParamsData,
) -> JsResult<JsObject> {
    let shape_ptr = new_target
        .with_object(|target| {
            let shared = crate::shared(context);
            let is_own = shared
                .url_params_class
                .borrow()
                .as_ref()
                .is_some_and(|c| c.cell_ptr().addr() == target.cell_ptr().addr());
            is_own
                .then(|| {
                    shared
                        .url_params_instance_shape
                        .borrow()
                        .as_ref()
                        .map(boa_engine::object::shape::Shape::cell_ptr)
                })
                .flatten()
        })
        .flatten();
    if let Some(shape_ptr) = shape_ptr {
        return Ok(
            JsObject::from_cached_shape_ptr_and_data_in(shape_ptr, data, &mut context.heap)
                .upcast(),
        );
    }
    let prototype = prototype_of(new_target, "URLSearchParams", context)?;
    Ok(crate::native::native_object(context, prototype, data))
}

// ─── URL ────────────────────────────────────────────────────────────────────────────────────

fn parse(input: &str, base: Option<&str>) -> Result<url::Url, String> {
    let parsed = match base {
        Some(base) => url::Url::parse(base).and_then(|base| base.join(input)),
        None => url::Url::parse(input),
    };
    parsed.map_err(|_| format!("Invalid URL: {input}"))
}

fn parse_url_repr_args(
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<Result<UrlRepr, String>> {
    let no_base = args.get(1).is_none_or(JsValue::is_undefined);
    if no_base
        && let Some(first) = args.first()
        && let Some(js_str) = first.as_string()
        && let Some(fast) = FastAsciiUrl::try_parse(js_str)
    {
        return Ok(Ok(UrlRepr::Fast(fast)));
    }
    let input = FastText::from_arg(args, 0, context)?;
    let base = match args.get(1) {
        Some(b) if !b.is_undefined() => Some(FastText::from_value(b, context)?),
        _ => None,
    };
    Ok(parse(input.as_str(), base.as_ref().map(FastText::as_str))
        .map(|u| UrlRepr::Parsed(Box::new(u))))
}

fn fast_construct_url_cell(
    ctor_cell: boa_heap::CellPtr,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<boa_heap::CellPtr> {
    let repr = parse_url_repr_args(args, context)?.map_err(type_error)?;
    let data = UrlData {
        url: RefCell::new(repr),
        params: HeapRefCell::new(None),
    };
    let shape_ptr = {
        let shared = crate::shared(context);
        let is_own = shared
            .url_class
            .borrow()
            .as_ref()
            .is_some_and(|c| c.cell_ptr().addr() == ctor_cell.addr());
        is_own
            .then(|| {
                shared
                    .url_instance_shape
                    .borrow()
                    .as_ref()
                    .map(boa_engine::object::shape::Shape::cell_ptr)
            })
            .flatten()
    };
    if let Some(shape_ptr) = shape_ptr {
        return Ok(
            JsObject::<UrlData>::alloc_cell_from_cached_shape_ptr_and_data_in(
                shape_ptr,
                data,
                &mut context.heap,
            ),
        );
    }
    let proto = crate::shared(context)
        .url_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    Ok(crate::native::native_object(context, proto, data).cell_ptr())
}

fn fast_construct_params_cell(
    ctor_cell: boa_heap::CellPtr,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<boa_heap::CellPtr> {
    let storage = if let Some(init) = args.first()
        && let Some(s) = init.as_string()
        && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
        && bytes.is_ascii()
    {
        if bytes.is_empty() || bytes == b"?" {
            ParamsStorage::empty_inline()
        } else {
            ParamsStorage::LazyAscii(s)
        }
    } else if args.is_empty() || args[0].is_undefined() {
        ParamsStorage::empty_inline()
    } else {
        let new_target = JsValue::from(boa_engine::object::cell_to_js_object::<
            boa_engine::object::ErasedObjectData,
        >(ctor_cell));
        let val = construct_params(&new_target, args, context)?;
        return val
            .with_object(JsObject::cell_ptr)
            .ok_or_else(|| type_error("URLSearchParams constructor did not return an object"));
    };
    let data = ParamsData {
        storage: RefCell::new(storage),
        owner: HeapRefCell::new(None),
    };
    let shape_ptr = {
        let shared = crate::shared(context);
        let is_own = shared
            .url_params_class
            .borrow()
            .as_ref()
            .is_some_and(|c| c.cell_ptr().addr() == ctor_cell.addr());
        is_own
            .then(|| {
                shared
                    .url_params_instance_shape
                    .borrow()
                    .as_ref()
                    .map(boa_engine::object::shape::Shape::cell_ptr)
            })
            .flatten()
    };
    if let Some(shape_ptr) = shape_ptr {
        return Ok(
            JsObject::<ParamsData>::alloc_cell_from_cached_shape_ptr_and_data_in(
                shape_ptr,
                data,
                &mut context.heap,
            ),
        );
    }
    let proto = crate::shared(context)
        .url_params_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    Ok(crate::native::native_object(context, proto, data).cell_ptr())
}

fn construct_url(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URL cannot be invoked without 'new'",
        ));
    }
    let repr = parse_url_repr_args(args, context)?.map_err(type_error)?;
    let object = alloc_url_with_target(
        new_target,
        context,
        UrlData {
            url: RefCell::new(repr),
            params: HeapRefCell::new(None),
        },
    )?;
    Ok(object.into())
}

#[inline]
fn with_url<R>(this: &JsValue, f: impl FnOnce(&UrlRepr) -> R) -> JsResult<R> {
    this.with_object(|object| {
        object
            .downcast_ref::<UrlData>()
            .map(|data| f(&data.url.borrow()))
    })
    .flatten()
    .ok_or_else(|| type_error("not a URL"))
}

/// The underlying parsed URL of a `URL` instance, or `None` for any other value.
pub(crate) fn url_of(value: &JsValue) -> Option<url::Url> {
    let object = value.as_object()?;
    let data = object.downcast_ref::<UrlData>()?;
    Some(data.url.borrow().to_url_clone())
}

/// Changes the URL, and — when `sync_query` is true and `searchParams` exists — refreshes its pairs.
fn change_url(this: &JsValue, sync_query: bool, f: impl FnOnce(&mut url::Url)) -> JsResult<()> {
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    let params = {
        let data = object
            .downcast_ref::<UrlData>()
            .ok_or_else(|| type_error("not a URL"))?;
        let mut repr = data.url.borrow_mut();
        f(repr.as_parsed_mut());
        if sync_query {
            data.params.borrow().as_ref().map(HeapObj::to_js_object)
        } else {
            None
        }
    };
    if let Some(params) = params
        && let Some(params) = params.downcast_ref::<ParamsData>()
    {
        *params.storage.borrow_mut() = ParamsStorage::LazyOwner;
    }
    Ok(())
}

fn get_href(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.href(),
        UrlRepr::Parsed(u) => js_ascii_or_text(u.as_str()),
    })
}

fn set_href(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let value = FastText::from_arg(args, 0, cx)?;
    let url = parse(value.as_str(), None).map_err(type_error)?;
    change_url(this, true, |u| *u = url)?;
    Ok(JsValue::undefined())
}

fn get_origin(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.origin(),
        UrlRepr::Parsed(u) => js_ascii_or_text(&u.origin().ascii_serialization()),
    })
}

fn get_protocol(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.protocol(),
        UrlRepr::Parsed(u) => {
            let scheme = u.scheme().as_bytes();
            if scheme.len() < 64 && scheme.is_ascii() {
                let mut buf = [0u8; 64];
                buf[..scheme.len()].copy_from_slice(scheme);
                buf[scheme.len()] = b':';
                js_ascii_bytes(&buf[..=scheme.len()])
            } else {
                js_text(&format!("{}:", u.scheme()))
            }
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.username(),
        UrlRepr::Parsed(u) => js_ascii_or_text(u.username()),
    })
}

fn set_username(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let v = FastText::from_arg(args, 0, cx)?;
    change_url(this, false, |u| {
        let _ = u.set_username(v.as_str());
    })?;
    Ok(JsValue::undefined())
}

fn get_password(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.password(),
        UrlRepr::Parsed(u) => match u.password() {
            Some(p) if !p.is_empty() => js_ascii_or_text(p),
            _ => js_string!("").into(),
        },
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.host(),
        UrlRepr::Parsed(u) => match (u.host_str(), u.port()) {
            (Some(h), None) => js_ascii_or_text(h),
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
        },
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.hostname(),
        UrlRepr::Parsed(u) => match u.host_str() {
            Some(h) if !h.is_empty() => js_ascii_or_text(h),
            _ => js_string!("").into(),
        },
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.port(),
        UrlRepr::Parsed(u) => match u.port() {
            Some(p) => {
                let mut buf = [0u8; 5];
                js_ascii_bytes(format_u16_ascii(p, &mut buf))
            }
            None => js_string!("").into(),
        },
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.pathname(),
        UrlRepr::Parsed(u) => js_ascii_or_text(u.path()),
    })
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.search(),
        UrlRepr::Parsed(u) => match u.query() {
            Some(q) if !q.is_empty() => js_prefixed(b'?', q),
            _ => js_string!("").into(),
        },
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
    with_url(this, |r| match r {
        UrlRepr::Fast(f) => f.hash(),
        UrlRepr::Parsed(u) => match u.fragment() {
            Some(f) if !f.is_empty() => js_prefixed(b'#', f),
            _ => js_string!("").into(),
        },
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

fn search_params(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let existing = this
        .with_object(|object| {
            object
                .downcast_ref::<UrlData>()
                .map(|data| data.params.borrow().as_ref().map(HeapObj::to_js_object))
        })
        .flatten()
        .ok_or_else(|| type_error("not a URL"))?;
    if let Some(existing) = existing {
        return Ok(existing.into());
    }
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    let params = alloc_params_cached(
        context,
        ParamsData {
            storage: RefCell::new(ParamsStorage::LazyOwner),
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

fn url_parse(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    if args.is_empty() {
        return Err(type_error("The \"url\" argument must be specified"));
    }
    let Ok(repr) = parse_url_repr_args(args, cx)? else {
        return Ok(JsValue::null());
    };
    let object = alloc_url_cached(
        cx,
        UrlData {
            url: RefCell::new(repr),
            params: HeapRefCell::new(None),
        },
    );
    Ok(object.into())
}

const URL_STATICS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("canParse", 2, |_, args, cx| {
        Ok(parse_url_repr_args(args, cx)?.is_ok().into())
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
        let caller = crate::origin::current_origin(cx);
        crate::shared(cx)
            .blobs
            .borrow()
            .remove_for_origin(url.as_str(), caller.as_ref());
        Ok(JsValue::undefined())
    }),
];

fn blob_origin(cx: &mut Context) -> String {
    let global = cx.global_object();
    if let Ok(location) = global.get(js_string!("location"), cx)
        && let Some(obj) = location.as_object()
        && let Ok(origin) = obj.get(js_string!("origin"), cx)
        && let Some(text) = origin.as_string()
    {
        let value = text.to_std_string_escaped();
        if !value.is_empty() && value != "null" {
            return value;
        }
    }
    #[cfg(feature = "web-worker")]
    {
        let state = crate::shared(cx);
        let host = state.worker_host.borrow().clone();
        if let Some(host) = host
            && let Some(doc) = crate::worker::worker_document_url(cx)
        {
            let origin = (host.origin)(&doc);
            if !origin.is_empty() && origin != "null" {
                return origin;
            }
        }
    }
    "null".to_owned()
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
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URLSearchParams cannot be invoked without 'new'",
        ));
    }
    // Fast path for the overwhelmingly common `new URLSearchParams("a=1&b=2")` case: keep the
    // immutable ASCII `JsString` lazily without parsing or allocating any inline/heap backing.
    if let Some(init) = args.first()
        && let Some(s) = init.as_string()
        && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
        && bytes.is_ascii()
    {
        let storage = if bytes.is_empty() || bytes == b"?" {
            ParamsStorage::empty_inline()
        } else {
            ParamsStorage::LazyAscii(s)
        };
        let obj = alloc_params_with_target(
            new_target,
            context,
            ParamsData {
                storage: RefCell::new(storage),
                owner: HeapRefCell::new(None),
            },
        )?;
        return Ok(obj.into());
    }
    let init = args.first();
    let mut storage = ParamsStorage::empty_inline();
    if let Some(init) = init {
        if let Some(object) = init.as_object().filter(|_| !init.is_string()) {
            if let Some(other) = object.downcast_ref::<ParamsData>() {
                storage = other.clone_materialized();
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
                    storage.push_str(name.as_str(), value.as_str());
                }
            } else {
                for key in object.own_property_keys(context)? {
                    let PropertyKey::String(name) = &key else {
                        continue;
                    };
                    let value = object.get(key.clone(), context)?;
                    let val_text = FastText::from_value(&value, context)?;
                    let name_text = FastText::from_js_string(name.clone());
                    storage.push_str(name_text.as_str(), val_text.as_str());
                }
            }
        } else if !init.is_undefined() {
            if let Some(s) = init.as_string()
                && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
                && bytes.is_ascii()
                && let Ok(raw) = std::str::from_utf8(bytes)
            {
                let raw = raw.strip_prefix('?').unwrap_or(raw);
                if !raw.is_empty() {
                    parse_query_storage_into(raw, &mut storage);
                }
            } else {
                let text = FastText::from_value(init, context)?;
                let raw = text.as_str().strip_prefix('?').unwrap_or(text.as_str());
                if !raw.is_empty() {
                    parse_query_storage_into(raw, &mut storage);
                }
            }
        }
    }
    let obj = alloc_params_with_target(
        new_target,
        context,
        ParamsData {
            storage: RefCell::new(storage),
            owner: HeapRefCell::new(None),
        },
    )?;
    Ok(obj.into())
}

#[inline]
fn with_params_data<R>(this: &JsValue, f: impl FnOnce(&ParamsData) -> R) -> JsResult<R> {
    this.with_object(|object| object.downcast_ref::<ParamsData>().map(|data| f(&data)))
        .flatten()
        .ok_or_else(|| type_error("not a URLSearchParams"))
}

#[inline]
fn with_params_storage<R>(this: &JsValue, f: impl FnOnce(&ParamsStorage) -> R) -> JsResult<R> {
    with_params_data(this, |data| {
        data.materialize_if_lazy();
        f(&data.storage.borrow())
    })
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
fn change_pairs(this: &JsValue, f: impl FnOnce(&mut ParamsStorage)) -> JsResult<()> {
    let owner_update = this
        .with_object(|object| {
            let data = object.downcast_ref::<ParamsData>()?;
            data.materialize_if_lazy();
            f(&mut data.storage.borrow_mut());
            Some(
                data.owner
                    .borrow()
                    .as_ref()
                    .map(|o| (data.storage.borrow().serialize(), o.to_js_object())),
            )
        })
        .flatten()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    if let Some((query, owner)) = owner_update
        && let Some(url) = owner.downcast_ref::<UrlData>()
    {
        url.url
            .borrow_mut()
            .as_parsed_mut()
            .set_query(if query.is_empty() { None } else { Some(&query) });
    }
    Ok(())
}

fn pair_list(context: &mut Context, storage: &ParamsStorage, which: u8) -> JsValue {
    let n = storage.len();
    let mut values = Vec::with_capacity(n);
    for idx in 0..n {
        let (k, v) = storage.get_pair(idx).unwrap_or(("", ""));
        values.push(match which {
            0 => js_ascii_or_text(k),
            1 => js_ascii_or_text(v),
            _ => JsArray::from_iter([js_ascii_or_text(k), js_ascii_or_text(v)], context).into(),
        });
    }
    let list = JsArray::from_iter(values, context);
    let values = list.values(context);
    values.unwrap_or_else(|_| list.into())
}

const PARAMS_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("append", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = FastText::from_arg(args, 1, cx)?;
        change_pairs(this, |p| p.push_str(name.as_str(), value.as_str()))?;
        Ok(JsValue::undefined())
    }),
    ("set", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = FastText::from_arg(args, 1, cx)?;
        change_pairs(this, |p| p.set_str(name.as_str(), value.as_str()))?;
        Ok(JsValue::undefined())
    }),
    ("delete", 2, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let value = match args.get(1) {
            Some(v) if !v.is_undefined() => Some(FastText::from_value(v, cx)?),
            _ => None,
        };
        change_pairs(this, |p| {
            p.delete_str(name.as_str(), value.as_ref().map(FastText::as_str))
        })?;
        Ok(JsValue::undefined())
    }),
    ("get", 1, |this, args, cx| {
        if let Some(first) = args.first()
            && let Some(s) = first.as_string()
            && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
            && bytes.is_ascii()
            && let Ok(name) = std::str::from_utf8(bytes)
        {
            return with_params_data(this, |data| {
                let storage = data.storage.borrow();
                if matches!(*storage, ParamsStorage::LazyOwner) {
                    return data
                        .owner
                        .borrow()
                        .as_ref()
                        .and_then(|o| {
                            let obj = o.to_js_object();
                            let u = obj.downcast_ref::<UrlData>()?;
                            let repr = u.url.borrow();
                            Some(scan_query_get(repr.query_str().unwrap_or(""), name))
                        })
                        .unwrap_or(JsValue::null());
                }
                storage.get_first(name)
            });
        }
        let name = FastText::from_arg(args, 0, cx)?;
        let name = name.as_str();
        with_params_data(this, |data| {
            let storage = data.storage.borrow();
            if matches!(*storage, ParamsStorage::LazyOwner) {
                return data
                    .owner
                    .borrow()
                    .as_ref()
                    .and_then(|o| {
                        let obj = o.to_js_object();
                        let u = obj.downcast_ref::<UrlData>()?;
                        let repr = u.url.borrow();
                        Some(scan_query_get(repr.query_str().unwrap_or(""), name))
                    })
                    .unwrap_or(JsValue::null());
            }
            storage.get_first(name)
        })
    }),
    ("getAll", 1, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let name = name.as_str();
        let values = with_params_storage(this, |p| p.get_all_values(name))?;
        Ok(JsArray::from_iter(values, cx).into())
    }),
    ("has", 2, |this, args, cx| {
        if args.get(1).is_none_or(JsValue::is_undefined)
            && let Some(first) = args.first()
            && let Some(s) = first.as_string()
            && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
            && bytes.is_ascii()
            && let Ok(name) = std::str::from_utf8(bytes)
        {
            return with_params_data(this, |data| {
                let storage = data.storage.borrow();
                if matches!(*storage, ParamsStorage::LazyOwner) {
                    return data
                        .owner
                        .borrow()
                        .as_ref()
                        .and_then(|o| {
                            let obj = o.to_js_object();
                            let u = obj.downcast_ref::<UrlData>()?;
                            let repr = u.url.borrow();
                            Some(scan_query_has(repr.query_str().unwrap_or(""), name, None))
                        })
                        .unwrap_or(false)
                        .into();
                }
                storage.has_entry(name, None).into()
            });
        }
        let name = FastText::from_arg(args, 0, cx)?;
        let value = match args.get(1) {
            Some(v) if !v.is_undefined() => Some(FastText::from_value(v, cx)?),
            _ => None,
        };
        let name = name.as_str();
        let want = value.as_ref().map(FastText::as_str);
        let found = with_params_data(this, |data| {
            let storage = data.storage.borrow();
            if matches!(*storage, ParamsStorage::LazyOwner) {
                return data
                    .owner
                    .borrow()
                    .as_ref()
                    .and_then(|o| {
                        let obj = o.to_js_object();
                        let u = obj.downcast_ref::<UrlData>()?;
                        let repr = u.url.borrow();
                        Some(scan_query_has(repr.query_str().unwrap_or(""), name, want))
                    })
                    .unwrap_or(false);
            }
            storage.has_entry(name, want)
        })?;
        Ok(found.into())
    }),
    ("sort", 0, |this, _, _| {
        change_pairs(this, ParamsStorage::sort_utf16)?;
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |this, _, _| {
        with_params_data(this, |data| {
            let fast = match &*data.storage.borrow() {
                ParamsStorage::LazyOwner => data.owner.borrow().as_ref().and_then(|o| {
                    let obj = o.to_js_object();
                    let u = obj.downcast_ref::<UrlData>()?;
                    let repr = u.url.borrow();
                    let q = repr.query_str().unwrap_or("");
                    if q.is_empty() {
                        Some(js_string!("").into())
                    } else if is_canonical_form_query(q) {
                        Some(js_ascii_bytes(q.as_bytes()))
                    } else {
                        None
                    }
                }),
                ParamsStorage::LazyAscii(raw) => {
                    let q = ParamsStorage::lazy_ascii_query(raw);
                    if q.is_empty() {
                        Some(js_string!("").into())
                    } else if is_canonical_form_query(q) {
                        Some(js_ascii_bytes(q.as_bytes()))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(val) = fast {
                return val;
            }
            data.materialize_if_lazy();
            data.storage.borrow().serialize_to_js()
        })
    }),
    ("keys", 0, |this, _, cx| {
        with_params_storage(this, |p| pair_list(cx, p, 0))
    }),
    ("values", 0, |this, _, cx| {
        with_params_storage(this, |p| pair_list(cx, p, 1))
    }),
    ("entries", 0, |this, _, cx| {
        with_params_storage(this, |p| pair_list(cx, p, 2))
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
                data.materialize_if_lazy();
                data.storage
                    .borrow()
                    .get_pair(index)
                    .map(|(k, v)| (js_ascii_or_text(v), js_ascii_or_text(k)))
            };
            let Some((val_js, key_js)) = entry else {
                break;
            };
            callable.call(&this_arg, &[val_js, key_js, this.clone()], cx)?;
            index += 1;
        }
        Ok(JsValue::undefined())
    }),
];

// ─── Installing them ────────────────────────────────────────────────────────────────────────

/// Builds a realm-local global class backed by a plain [`NativeFunctionPointer`] constructor.
fn install_cached_global_class(
    context: &mut Context,
    name: &str,
    construct: NativeFunctionPointer,
    list: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<(JsObject, JsObject)> {
    let prototype = crate::native::prototype_object(context, None);
    let class = constructor(context, name, 1, construct);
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
    if let Some(mut nf) =
        url_class.downcast_mut::<boa_engine::native_function::NativeFunctionObject>()
    {
        nf.set_fast_cell_ctor(fast_construct_url_cell);
    }
    let (params_class, params_proto) =
        install_cached_global_class(context, "URLSearchParams", construct_params, PARAMS_METHODS)?;
    if let Some(mut nf) =
        params_class.downcast_mut::<boa_engine::native_function::NativeFunctionObject>()
    {
        nf.set_fast_cell_ctor(fast_construct_params_cell);
    }
    let url_shape = JsObject::<UrlData>::shared_shape_for_proto_in(
        &context.root_shape,
        url_proto.clone(),
        &mut context.heap,
    );
    let params_shape = JsObject::<ParamsData>::shared_shape_for_proto_in(
        &context.root_shape,
        params_proto.clone(),
        &mut context.heap,
    );
    {
        let shared = crate::shared(context);
        *shared.url_class.borrow_mut() = Some(url_class.clone());
        *shared.url_proto.borrow_mut() = Some(url_proto.clone());
        *shared.url_instance_shape.borrow_mut() = url_shape;
        *shared.url_params_class.borrow_mut() = Some(params_class);
        *shared.url_params_proto.borrow_mut() = Some(params_proto.clone());
        *shared.url_params_instance_shape.borrow_mut() = params_shape;
    }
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
    let sp_getter = function(context, "get searchParams", 0, search_params);
    url_proto.define_property_or_throw(
        js_string!("searchParams"),
        PropertyDescriptor::builder()
            .get(sp_getter)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    let parse_static = function(context, "parse", 1, url_parse);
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
        with_params_data(this, |data| {
            let storage = data.storage.borrow();
            if matches!(*storage, ParamsStorage::LazyOwner) {
                let len = data
                    .owner
                    .borrow()
                    .as_ref()
                    .and_then(|o| {
                        let obj = o.to_js_object();
                        let u = obj.downcast_ref::<UrlData>()?;
                        let repr = u.url.borrow();
                        Some(scan_query_len(repr.query_str().unwrap_or("")))
                    })
                    .unwrap_or(0);
                return len.into();
            }
            storage.len().into()
        })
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

    #[test]
    fn fast_ascii_url_and_compact_params_edge_cases() {
        let mut rt = Runtime::new();
        let passed = rt
            .eval(
                r##"(() => {
                    const u1 = new URL("https://example.com:8443/a/b?foo=bar&baz=123#top");
                    const u2 = new URL("https://example.com:443/a/b");
                    const u3 = new URL("http://example.com:80/a/../b");
                    const u4 = new URL("http://127.0.0.1:8080/x");
                    const u5 = new URL("https://example.com/?");
                    const ua = new URL("https://user:pass@example.com:8443/api/v2/items?foo=bar#sec");
                    const ub = new URL("https://alice@example.com/p");
                    const uc = new URL("https://alice:@example.com/p");
                    const ud = new URL("https://:@example.com/p");
                    u1.searchParams.set("foo", "qux");
                    const p = new URLSearchParams("a=1&b=2&c=3&d=4&e=5&f=6&g=7&h=8");
                    p.set("i", "9");
                    p.set("b", "22");
                    p.delete("c");
                    p.sort();
                    return Boolean(
                        u1.origin === "https://example.com:8443" &&
                        u1.protocol === "https:" &&
                        u1.host === "example.com:8443" &&
                        u1.hostname === "example.com" &&
                        u1.port === "8443" &&
                        u1.pathname === "/a/b" &&
                        u1.search === "?foo=qux&baz=123" &&
                        u1.hash === "#top" &&
                        ua.href === "https://user:pass@example.com:8443/api/v2/items?foo=bar#sec" &&
                        ua.origin === "https://example.com:8443" &&
                        ua.username === "user" &&
                        ua.password === "pass" &&
                        ua.host === "example.com:8443" &&
                        ua.hostname === "example.com" &&
                        ua.port === "8443" &&
                        ua.pathname === "/api/v2/items" &&
                        ua.searchParams.get("foo") === "bar" &&
                        ub.username === "alice" &&
                        ub.password === "" &&
                        ub.origin === "https://example.com" &&
                        uc.href === "https://alice@example.com/p" &&
                        uc.username === "alice" &&
                        uc.password === "" &&
                        ud.href === "https://example.com/p" &&
                        u2.port === "" &&
                        u2.href === "https://example.com/a/b" &&
                        u3.pathname === "/b" &&
                        u3.port === "" &&
                        u4.hostname === "127.0.0.1" &&
                        u5.search === "" &&
                        u5.href === "https://example.com/?" &&
                        URL.canParse("https://example.com/ok?x=1") &&
                        !URL.canParse("http://example.com:99999/bad") &&
                        p.size === 8 &&
                        p.get("b") === "22" &&
                        p.get("i") === "9" &&
                        p.toString() === "a=1&b=22&d=4&e=5&f=6&g=7&h=8&i=9"
                    );
                })()"##,
            )
            .expect("eval fast url edge cases");
        assert_eq!(crate::print(&passed), "true");
    }
}

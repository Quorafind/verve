//! `URL` and `URLSearchParams`, as the WHATWG URL standard has them — parsed by the `url`
//! crate, which implements that standard.
//!
//! A URL's `searchParams` is its own `URLSearchParams`, kept in step both ways: setting
//! `url.search` changes the params, and changing the params changes `url.search`.

use std::cell::RefCell;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsStr, JsString, JsValue,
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
    const EMPTY: Self = Self::Inline {
        len: 0,
        buf: [0u8; 22],
    };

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

/// Inline-or-heap storage for `URLSearchParams` pairs, plus a zero-allocation `LazyOwner` state
/// for unmodified `url.searchParams` views so `url.searchParams.get(...)` / `.has(...)` scan
/// `url.query()` directly without eager parsing or `Vec` heap allocation.
#[derive(Clone)]
enum ParamsStorage {
    LazyOwner,
    Inline {
        len: u8,
        items: [(ParamText, ParamText); 4],
    },
    Heap(Vec<(ParamText, ParamText)>),
}

impl ParamsStorage {
    #[inline]
    const fn empty_inline() -> Self {
        Self::Inline {
            len: 0,
            items: [const { (ParamText::EMPTY, ParamText::EMPTY) }; 4],
        }
    }

    #[inline]
    fn as_slice(&self) -> &[(ParamText, ParamText)] {
        match self {
            Self::LazyOwner => &[],
            Self::Inline { len, items } => &items[..usize::from(*len)],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    fn push(&mut self, pair: (ParamText, ParamText)) {
        match self {
            Self::Inline { len, items } => {
                let n = usize::from(*len);
                if n < 4 {
                    items[n] = pair;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(8);
                    for item in items.iter_mut() {
                        v.push(std::mem::replace(
                            item,
                            (ParamText::EMPTY, ParamText::EMPTY),
                        ));
                    }
                    v.push(pair);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(pair),
            Self::LazyOwner => {
                let mut s = Self::empty_inline();
                s.push(pair);
                *self = s;
            }
        }
    }

    #[inline]
    fn set(&mut self, name: &str, val: ParamText) {
        match self {
            Self::Inline { len, items } => {
                let n = usize::from(*len);
                if let Some(first) = items[..n].iter().position(|(k, _)| k.as_str() == name) {
                    items[first].1 = val;
                    let mut write = first + 1;
                    for read in (first + 1)..n {
                        if items[read].0.as_str() != name {
                            if write != read {
                                items.swap(write, read);
                            }
                            write += 1;
                        }
                    }
                    for slot in &mut items[write..n] {
                        *slot = (ParamText::EMPTY, ParamText::EMPTY);
                    }
                    *len = write as u8;
                } else {
                    self.push((ParamText::from_str(name), val));
                }
            }
            Self::Heap(p) => match p.iter().position(|(k, _)| k.as_str() == name) {
                Some(first) => {
                    p[first].1 = val;
                    let mut write = first + 1;
                    for read in (first + 1)..p.len() {
                        if p[read].0.as_str() != name {
                            if write != read {
                                p.swap(write, read);
                            }
                            write += 1;
                        }
                    }
                    p.truncate(write);
                }
                None => p.push((ParamText::from_str(name), val)),
            },
            Self::LazyOwner => {
                let mut s = Self::empty_inline();
                s.push((ParamText::from_str(name), val));
                *self = s;
            }
        }
    }

    #[inline]
    fn retain(&mut self, mut keep: impl FnMut(&(ParamText, ParamText)) -> bool) {
        match self {
            Self::Inline { len, items } => {
                let n = usize::from(*len);
                let mut write = 0usize;
                for read in 0..n {
                    if keep(&items[read]) {
                        if write != read {
                            items.swap(write, read);
                        }
                        write += 1;
                    }
                }
                for slot in &mut items[write..n] {
                    *slot = (ParamText::EMPTY, ParamText::EMPTY);
                }
                *len = write as u8;
            }
            Self::Heap(p) => p.retain(keep),
            Self::LazyOwner => {}
        }
    }

    #[inline]
    fn sort_utf16(&mut self) {
        let slice = match self {
            Self::Inline { len, items } => &mut items[..usize::from(*len)],
            Self::Heap(p) => p.as_mut_slice(),
            Self::LazyOwner => return,
        };
        slice.sort_by(|a, b| a.0.as_str().encode_utf16().cmp(b.0.as_str().encode_utf16()));
    }
}

/// Parses an `application/x-www-form-urlencoded` query string (without leading `?`) into compact
/// inline-or-heap [`ParamsStorage`] (zero heap `Vec` allocation for up to 4 pairs).
fn parse_query_storage(raw: &str) -> ParamsStorage {
    if raw.is_empty() {
        return ParamsStorage::empty_inline();
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        let mut storage = ParamsStorage::empty_inline();
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                Some((k, v)) => storage.push((ParamText::from_str(k), ParamText::from_str(v))),
                None => storage.push((ParamText::from_str(part), ParamText::EMPTY)),
            }
        }
        return storage;
    }
    let mut storage = ParamsStorage::empty_inline();
    for (k, v) in form_urlencoded::parse(bytes) {
        storage.push((ParamText::from_str(&k), ParamText::from_str(&v)));
    }
    storage
}

/// Zero-allocation lookup of the first value for `name` directly in a raw query string.
#[inline]
fn scan_query_get(raw: &str, name: &str) -> JsValue {
    if raw.is_empty() {
        return JsValue::null();
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if k == name {
                return js_ascii_or_text(v);
            }
        }
        return JsValue::null();
    }
    for (k, v) in form_urlencoded::parse(bytes) {
        if k == name {
            return js_ascii_or_text(&v);
        }
    }
    JsValue::null()
}

/// Zero-allocation existence check for `(name, want)` directly in a raw query string.
#[inline]
fn scan_query_has(raw: &str, name: &str, want: Option<&str>) -> bool {
    if raw.is_empty() {
        return false;
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        for part in raw.split('&') {
            if part.is_empty() {
                continue;
            }
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            if k == name && want.is_none_or(|w| w == v) {
                return true;
            }
        }
        return false;
    }
    form_urlencoded::parse(bytes).any(|(k, v)| k == name && want.is_none_or(|w| w == v))
}

/// Zero-allocation pair count directly in a raw query string.
#[inline]
fn scan_query_len(raw: &str) -> usize {
    if raw.is_empty() {
        return 0;
    }
    let bytes = raw.as_bytes();
    if !bytes.contains(&b'%') && !bytes.contains(&b'+') {
        return raw.split('&').filter(|p| !p.is_empty()).count();
    }
    form_urlencoded::parse(bytes).count()
}

/// Returns `true` when `raw` is already in canonical `application/x-www-form-urlencoded` form
/// (every segment non-empty, containing `=` with only form-safe bytes on both sides).
#[inline]
fn is_canonical_form_query(raw: &str) -> bool {
    if raw.is_empty() {
        return true;
    }
    for part in raw.split('&') {
        if part.is_empty() {
            return false;
        }
        let Some((k, v)) = part.split_once('=') else {
            return false;
        };
        if !k.as_bytes().iter().all(|&b| is_form_safe(b))
            || !v.as_bytes().iter().all(|&b| is_form_safe(b))
        {
            return false;
        }
    }
    true
}

#[derive(Trace, JsData)]
struct ParamsData {
    #[boa_heap(ignore)]
    storage: RefCell<ParamsStorage>,
    /// The URL these are the query of, if they are one's.
    owner: HeapRefCell<Option<HeapObj>>,
}

impl ParamsData {
    /// Materializes `LazyOwner` into owned `Inline`/`Heap` storage from `owner.url.query()`.
    fn materialize_if_lazy(&self) {
        if !matches!(*self.storage.borrow(), ParamsStorage::LazyOwner) {
            return;
        }
        let parsed = self
            .owner
            .borrow()
            .as_ref()
            .and_then(|o| {
                let obj = o.to_js_object();
                let u = obj.downcast_ref::<UrlData>()?;
                Some(
                    u.url
                        .borrow()
                        .query()
                        .map_or_else(ParamsStorage::empty_inline, parse_query_storage),
                )
            })
            .unwrap_or_else(ParamsStorage::empty_inline);
        *self.storage.borrow_mut() = parsed;
    }

    fn clone_materialized(&self) -> ParamsStorage {
        if matches!(*self.storage.borrow(), ParamsStorage::LazyOwner) {
            return self
                .owner
                .borrow()
                .as_ref()
                .and_then(|o| {
                    let obj = o.to_js_object();
                    let u = obj.downcast_ref::<UrlData>()?;
                    Some(
                        u.url
                            .borrow()
                            .query()
                            .map_or_else(ParamsStorage::empty_inline, parse_query_storage),
                    )
                })
                .unwrap_or_else(ParamsStorage::empty_inline);
        }
        self.storage.borrow().clone()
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
fn fast_url_proto(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    if let Some(target) = new_target.as_object() {
        let shared = crate::shared(context);
        let is_own = shared
            .url_class
            .borrow()
            .as_ref()
            .is_some_and(|c| c.cell_ptr().addr() == target.cell_ptr().addr());
        if is_own && let Some(proto) = shared.url_proto.borrow().as_ref() {
            return Ok(proto.clone());
        }
    }
    prototype_of(new_target, "URL", context)
}

#[inline]
fn fast_params_proto(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    if let Some(target) = new_target.as_object() {
        let shared = crate::shared(context);
        let is_own = shared
            .url_params_class
            .borrow()
            .as_ref()
            .is_some_and(|c| c.cell_ptr().addr() == target.cell_ptr().addr());
        if is_own && let Some(proto) = shared.url_params_proto.borrow().as_ref() {
            return Ok(proto.clone());
        }
    }
    prototype_of(new_target, "URLSearchParams", context)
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
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URL cannot be invoked without 'new'",
        ));
    }
    let url = parse_url_args(args, context)?.map_err(type_error)?;
    let prototype = fast_url_proto(new_target, context)?;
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
        // Reset back to lazy view so subsequent reads see the updated `url.query()` without
        // paying for eager reparsing when `searchParams` is never read again.
        *params.storage.borrow_mut() = ParamsStorage::LazyOwner;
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

fn search_params(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let object = this.as_object().ok_or_else(|| type_error("not a URL"))?;
    {
        let data = object
            .downcast_ref::<UrlData>()
            .ok_or_else(|| type_error("not a URL"))?;
        if let Some(existing) = data.params.borrow().as_ref() {
            return Ok(existing.to_js_object().into());
        }
    }
    let params_proto = crate::shared(context)
        .url_params_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    let params = crate::native::native_object(
        context,
        params_proto,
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
    let Ok(url) = parse_url_args(args, cx)? else {
        return Ok(JsValue::null());
    };
    let url_proto = crate::shared(cx)
        .url_proto
        .borrow()
        .clone()
        .unwrap_or_else(|| cx.intrinsics().constructors().object().prototype());
    let object = crate::native::native_object(
        cx,
        url_proto,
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
    context: &mut Context,
) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Class constructor URLSearchParams cannot be invoked without 'new'",
        ));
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
                    storage.push((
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
                    storage.push((
                        ParamText::from_string(name.to_std_string_escaped()),
                        ParamText::from_str(val_text.as_str()),
                    ));
                }
            }
        } else if !init.is_undefined() {
            let text = FastText::from_value(init, context)?;
            let raw = text.as_str().strip_prefix('?').unwrap_or(text.as_str());
            if !raw.is_empty() {
                storage = parse_query_storage(raw);
            }
        }
    }
    let prototype = fast_params_proto(new_target, context)?;
    Ok(crate::native::native_object(
        context,
        prototype,
        ParamsData {
            storage: RefCell::new(storage),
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
fn with_params_data<R>(this: &JsValue, f: impl FnOnce(&ParamsData) -> R) -> JsResult<R> {
    let object = this
        .as_object()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    let data = object
        .downcast_ref::<ParamsData>()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    Ok(f(&data))
}

#[inline]
fn with_params<R>(this: &JsValue, f: impl FnOnce(&[(ParamText, ParamText)]) -> R) -> JsResult<R> {
    with_params_data(this, |data| {
        data.materialize_if_lazy();
        f(data.storage.borrow().as_slice())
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
    let object = this
        .as_object()
        .ok_or_else(|| type_error("not a URLSearchParams"))?;
    let owner_update = {
        let data = object
            .downcast_ref::<ParamsData>()
            .ok_or_else(|| type_error("not a URLSearchParams"))?;
        data.materialize_if_lazy();
        f(&mut data.storage.borrow_mut());
        data.owner.borrow().as_ref().map(|o| {
            (
                serialize(data.storage.borrow().as_slice()),
                o.to_js_object(),
            )
        })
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
            0 => js_ascii_or_text(k.as_str()),
            1 => js_ascii_or_text(v.as_str()),
            _ => JsArray::from_iter(
                [js_ascii_or_text(k.as_str()), js_ascii_or_text(v.as_str())],
                context,
            )
            .into(),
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
        let val = ParamText::from_str(value.as_str());
        change_pairs(this, |p| p.set(name.as_str(), val))?;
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
                        let url = u.url.borrow();
                        Some(scan_query_get(url.query().unwrap_or(""), name))
                    })
                    .unwrap_or(JsValue::null());
            }
            storage
                .as_slice()
                .iter()
                .find(|(k, _)| k.as_str() == name)
                .map_or(JsValue::null(), |(_, v)| js_ascii_or_text(v.as_str()))
        })
    }),
    ("getAll", 1, |this, args, cx| {
        let name = FastText::from_arg(args, 0, cx)?;
        let name = name.as_str();
        let values = with_params(this, |p| {
            p.iter()
                .filter(|(k, _)| k.as_str() == name)
                .map(|(_, v)| js_ascii_or_text(v.as_str()))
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
                        let url = u.url.borrow();
                        Some(scan_query_has(url.query().unwrap_or(""), name, want))
                    })
                    .unwrap_or(false);
            }
            storage
                .as_slice()
                .iter()
                .any(|(k, v)| k.as_str() == name && want.is_none_or(|w| w == v.as_str()))
        })?;
        Ok(found.into())
    }),
    ("sort", 0, |this, _, _| {
        change_pairs(this, ParamsStorage::sort_utf16)?;
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |this, _, _| {
        with_params_data(this, |data| {
            if matches!(*data.storage.borrow(), ParamsStorage::LazyOwner) {
                let fast = data.owner.borrow().as_ref().and_then(|o| {
                    let obj = o.to_js_object();
                    let u = obj.downcast_ref::<UrlData>()?;
                    let url = u.url.borrow();
                    let q = url.query().unwrap_or("");
                    if q.is_empty() {
                        Some(js_string!("").into())
                    } else if is_canonical_form_query(q) {
                        Some(js_ascii_bytes(q.as_bytes()))
                    } else {
                        None
                    }
                });
                if let Some(val) = fast {
                    return val;
                }
                data.materialize_if_lazy();
            }
            serialize_to_js(data.storage.borrow().as_slice())
        })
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
                data.materialize_if_lazy();
                data.storage.borrow().as_slice().get(index).cloned()
            };
            let Some((k, v)) = entry else {
                break;
            };
            callable.call(
                &this_arg,
                &[
                    js_ascii_or_text(v.as_str()),
                    js_ascii_or_text(k.as_str()),
                    this.clone(),
                ],
                cx,
            )?;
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
    let (params_class, params_proto) =
        install_cached_global_class(context, "URLSearchParams", construct_params, PARAMS_METHODS)?;
    {
        let shared = crate::shared(context);
        *shared.url_class.borrow_mut() = Some(url_class.clone());
        *shared.url_proto.borrow_mut() = Some(url_proto.clone());
        *shared.url_params_class.borrow_mut() = Some(params_class);
        *shared.url_params_proto.borrow_mut() = Some(params_proto.clone());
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
                        let url = u.url.borrow();
                        Some(scan_query_len(url.query().unwrap_or("")))
                    })
                    .unwrap_or(0);
                return len.into();
            }
            storage.as_slice().len().into()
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
}

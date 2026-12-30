//! What a dedicated worker's global scope is beyond its messages: its classes
//! (`WorkerGlobalScope`, `DedicatedWorkerGlobalScope`, which `self` is an instance of), its
//! `location`, and `importScripts()`, which fetches scripts as the worker's own was fetched
//! and runs them in its global scope.

use std::rc::Rc;

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer, property::Attribute,
};

use super::Fetcher;
use crate::dom_events::{dom_exception_error, illegal, web_class};
use crate::origin::{OriginValue, fresh_opaque_id};
use crate::shared;

/// What the worker's global scope keeps: its address, whether it is a module worker, and how it
/// fetches what it imports.
pub(crate) struct Scope {
    /// The worker's own address, which `location` reads and what it imports resolves against:
    /// `None` for one made from a path (a `file:` module worker).
    pub base: Option<url::Url>,
    pub module: bool,
    pub fetcher: Option<Rc<Fetcher>>,
    /// Stable opaque origin identity used when the worker has an opaque origin (e.g. `data:`).
    pub opaque_id: u64,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            base: None,
            module: false,
            fetcher: None,
            opaque_id: fresh_opaque_id(),
        }
    }
}

/// Returns the worker global scope's origin if `object` is the running worker's global object.
pub(crate) fn origin_value_of(object: &JsObject, context: &Context) -> Option<OriginValue> {
    if !JsObject::equals(object, &context.global_object()) {
        return None;
    }
    let state = shared(context);
    let port = state.port.borrow();
    let port = port.as_ref()?;
    if let Some(base) = &port.scope.base
        && let url::Origin::Tuple(scheme, host, port_num) = base.origin()
    {
        return Some(OriginValue::Tuple {
            scheme,
            host: host.to_string(),
            port: port_num,
        });
    }
    Some(OriginValue::Opaque(port.scope.opaque_id))
}

/// Whether the worker's global scope runs in a WHATWG potentially trustworthy (secure) context.
fn is_secure_context(context: &Context) -> bool {
    // 页面 Worker 与 navigator 共用宿主判定，包含创建者和祖先文档的限制。
    // 独立 Runtime 没有页面上下文，继续按脚本地址判断。
    if crate::browser_net::web_page(context) {
        return crate::navigator::is_secure_context(context);
    }
    let Some(url) = base(context) else {
        return false;
    };
    match url.scheme() {
        "https" | "wss" | "file" | "app" => true,
        "http" => is_trustworthy_host(url.host_str()),
        "blob" => match url.origin() {
            url::Origin::Tuple(scheme, host, _) => {
                scheme == "https" || is_trustworthy_host(Some(&host.to_string()))
            }
            url::Origin::Opaque(_) => false,
        },
        _ => false,
    }
}

fn is_trustworthy_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "::1" | "[::1]"))
        || host.is_some_and(|h| h.ends_with(".localhost"))
}

const SCOPE_ACCESSORS: &[Accessor] = &[
    (
        "origin",
        |_, _, cx| {
            let origin = origin_value_of(&cx.global_object(), cx)
                .map(|o| o.serialize())
                .unwrap_or_else(|| "null".to_owned());
            Ok(JsString::from(origin).into())
        },
        None,
    ),
    (
        "isSecureContext",
        |_, _, cx| Ok(is_secure_context(cx).into()),
        None,
    ),
];

/// Gives the worker's global object its classes and `location`.
pub(super) fn install(context: &mut Context) -> JsResult<()> {
    let global = context.global_object();
    let target = global.get(js_string!("EventTarget"), context)?;
    let parent = match target.as_object() {
        Some(constructor) => {
            let prototype = constructor.get(js_string!("prototype"), context)?;
            prototype
                .as_object()
                .map(|prototype| (constructor.clone(), prototype.clone()))
        }
        None => None,
    };
    let (scope, scope_proto) = web_class(
        context,
        "WorkerGlobalScope",
        0,
        illegal,
        parent.as_ref().map(|(c, p)| (c, p)),
        &[],
        SCOPE_ACCESSORS,
    )?;
    let (dedicated, dedicated_proto) = web_class(
        context,
        "DedicatedWorkerGlobalScope",
        0,
        illegal,
        Some((&scope, &scope_proto)),
        &[],
        &[],
    )?;
    crate::dom_events::handler_accessors(
        context,
        &dedicated_proto,
        &["message", "error", "messageerror"],
    )?;
    global.set_prototype_in(Some(dedicated_proto), context.heap_mut());
    let (location_class, location_proto) = web_class(
        context,
        "WorkerLocation",
        0,
        illegal,
        None,
        LOCATION_METHODS,
        LOCATION_ACCESSORS,
    )?;
    let location = crate::native::object(context);
    location.set_prototype_in(Some(location_proto), context.heap_mut());
    let hidden = Attribute::WRITABLE | Attribute::CONFIGURABLE;
    for (name, class) in [
        ("WorkerGlobalScope", scope),
        ("DedicatedWorkerGlobalScope", dedicated),
        ("WorkerLocation", location_class),
    ] {
        context.register_global_property(JsString::from(name), class, hidden)?;
    }
    context.register_global_property(js_string!("location"), location, Attribute::CONFIGURABLE)?;
    Ok(())
}

/// The worker's address, as its `location` reads it.
fn base(context: &Context) -> Option<url::Url> {
    shared(context).port.borrow().as_ref()?.scope.base.clone()
}

/// A part of the worker's address: what `part` makes of it, or the empty string.
fn part(context: &Context, part: fn(&url::Url) -> String) -> JsResult<JsValue> {
    Ok(JsString::from(base(context).as_ref().map(part).unwrap_or_default()).into())
}

fn href(url: &url::Url) -> String {
    url.as_str().to_owned()
}

/// What a part with a mark before it is: `?` and `#` only before what is there.
fn marked(mark: char, part: Option<&str>) -> String {
    part.filter(|p| !p.is_empty())
        .map(|p| format!("{mark}{p}"))
        .unwrap_or_default()
}

const LOCATION_METHODS: &[(&str, usize, NativeFunctionPointer)] =
    &[("toString", 0, |_, _, cx| part(cx, href))];

type Accessor = (
    &'static str,
    NativeFunctionPointer,
    Option<NativeFunctionPointer>,
);

const LOCATION_ACCESSORS: &[Accessor] = &[
    ("href", |_, _, cx| part(cx, href), None),
    (
        "origin",
        |_, _, cx| part(cx, |u| u.origin().ascii_serialization()),
        None,
    ),
    (
        "protocol",
        |_, _, cx| part(cx, |u| format!("{}:", u.scheme())),
        None,
    ),
    (
        "host",
        |_, _, cx| {
            part(cx, |u| match (u.host_str(), u.port()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (host, None) => host.unwrap_or_default().to_owned(),
                (None, Some(_)) => String::new(),
            })
        },
        None,
    ),
    (
        "hostname",
        |_, _, cx| part(cx, |u| u.host_str().unwrap_or_default().to_owned()),
        None,
    ),
    (
        "port",
        |_, _, cx| part(cx, |u| u.port().map(|p| p.to_string()).unwrap_or_default()),
        None,
    ),
    (
        "pathname",
        |_, _, cx| part(cx, |u| u.path().to_owned()),
        None,
    ),
    (
        "search",
        |_, _, cx| part(cx, |u| marked('?', u.query())),
        None,
    ),
    (
        "hash",
        |_, _, cx| part(cx, |u| marked('#', u.fragment())),
        None,
    ),
];

/// `importScripts(...urls)`: refused in a module worker (`TypeError`); otherwise every address
/// is resolved against the worker's own (`SyntaxError` for one that is none), then each is
/// fetched (`data:`, `blob:`, same-origin or cross-origin `no-cors`) and run in the worker's
/// global scope in order (`NetworkError` for one that cannot be had; earlier ones stay run).
pub(super) fn import_scripts(args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (base, fetcher, module) = shared(context)
        .port
        .borrow()
        .as_ref()
        .map(|port| {
            (
                port.scope.base.clone(),
                port.scope.fetcher.clone(),
                port.scope.module,
            )
        })
        .unwrap_or_default();
    if module {
        return Err(crate::native::type_error(
            "Failed to execute 'importScripts' on 'WorkerGlobalScope': Module scripts don't support importScripts().",
        ));
    }
    let mut urls = Vec::with_capacity(args.len());
    for value in args {
        let text = value.to_string(context)?.to_std_string_escaped();
        let parsed = match &base {
            Some(base) => base.join(&text),
            None => url::Url::parse(&text),
        };
        match parsed {
            Ok(parsed) => urls.push(parsed),
            Err(_) => {
                return Err(dom_exception_error(
                    context,
                    &format!(
                        "Failed to execute 'importScripts' on 'WorkerGlobalScope': The URL '{text}' is invalid."
                    ),
                    "SyntaxError",
                ));
            }
        }
    }
    for url in urls {
        let fetched = match url.scheme() {
            "data" => crate::encoding::data_url(&url)
                .map(|(_, bytes)| String::from_utf8_lossy(&bytes).into_owned()),
            "blob" => {
                let caller = crate::origin::current_origin(context);
                shared(context)
                    .blobs
                    .borrow()
                    .bytes_for_origin(url.as_str(), caller.as_ref())
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .ok_or_else(|| format!("blob URL '{url}' not found"))
            }
            _ => match &fetcher {
                Some(fetcher) => fetcher.fetch_classic(&url),
                None => Err("the worker has no way to fetch it".to_owned()),
            },
        };
        let Ok(text) = fetched else {
            return Err(dom_exception_error(
                context,
                &format!(
                    "Failed to execute 'importScripts' on 'WorkerGlobalScope': The script at '{url}' failed to load."
                ),
                "NetworkError",
            ));
        };
        context.eval(
            boa_engine::Source::from_bytes(&text).with_path(std::path::Path::new(url.as_str())),
        )?;
    }
    Ok(JsValue::undefined())
}

//! The window: the global object made a `Window` (an `EventTarget` at the top of every
//! event's path), with what a page reads of it — its size, `location` and `history`,
//! `localStorage` and `sessionStorage`, `requestAnimationFrame` and `requestIdleCallback`,
//! `matchMedia`, `getComputedStyle`, `scrollTo`, `screen`, `postMessage`, `alert`…
//!
//! What only the embedder can do — navigate, open a window, show an alert — is a
//! [`crate::Request`] it reads with [`crate::Document::take_requests`].

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue,
    heap::HeapVal,
    js_string,
    object::LegacyPlatformObject,
    property::{Attribute, PropertyDescriptor},
};
use verve::browser_net::RequestSource;
use verve::native::{
    self, arg, arg_text, closure, function, get, illegal_constructor, js_text, text_of, type_error,
};

use super::node::read_dom;
use super::{
    Accessor, Kind, Method, WebIdlClass, dom_error, extend_prototype, handle_of, native_instance,
    opt_string, set, webidl_class,
};
use crate::css::MediaQuery;
use crate::dom::NodeId;
use crate::state::{FrameClock, shared};
use crate::storage::{StorageChange, StorageOperation, StorageRead, StorageReply};

// ─── Location and history ───────────────────────────────────────────────────────────────────

/// Where a link or a form goes.
pub(crate) enum Place {
    /// The page's own window.
    Window,
    Frame(NodeId),
    /// The top-level browser tab window, requested from inside an out-of-process iframe.
    RemoteTop,
    /// A window of its own, by its name; empty for a new one.
    Elsewhere(String),
}

/// Where `target` sends what `from` (a link, a form) names, its document's `<base target>` when
/// it has none: its own frame, one around it, one of that name, or a window of its own.
pub(crate) fn place_of(state: &crate::state::State, from: NodeId, target: Option<&str>) -> Place {
    let doc = state.dom.node_document(from);
    let base = match target {
        Some(_) => None,
        None => state.base_target(doc),
    };
    let target = target.or(base.as_deref()).unwrap_or_default().trim_ascii();
    let own = state.dom.iframe_host(doc);
    let frame = |iframe: Option<NodeId>| iframe.map_or(Place::Window, Place::Frame);
    match target.to_ascii_lowercase().as_str() {
        "" | "_self" => frame(own),
        "_parent" => {
            if own.is_none()
                && let Some(ctx) = &state.remote_frame
                && ctx.parent_frame == ctx.top_frame
            {
                return Place::RemoteTop;
            }
            frame(own.and_then(|host| state.dom.iframe_host(state.dom.node_document(host))))
        }
        "_top" => {
            if state.remote_frame.is_some() {
                Place::RemoteTop
            } else {
                Place::Window
            }
        }
        "_blank" => Place::Elsewhere(String::new()),
        _ => match state.frame_named(target) {
            Some(iframe) => Place::Frame(iframe),
            None => Place::Elsewhere(target.to_owned()),
        },
    }
}

/// 在派发导航事件前记录发起文档，避免回调或宿主取队列时读到新的来源或激活状态。
/// `from` 是发起的元素，或没有具体元素时的文档。
pub(super) fn navigation_source(context: &Context, from: NodeId, trusted: bool) -> RequestSource {
    let state = shared(context);
    let state = state.borrow();
    RequestSource {
        origin: Some(state.document_origin(state.dom.node_document(from))),
        user_activated: trusted || state.has_activation(),
        referrer: state.page_referrer(from),
    }
}

pub(super) fn script_source(context: &Context) -> RequestSource {
    navigation_source(context, super::frames::window_document(context), false)
}

/// Whether the document of `from` (a link, a form) may send the page's window away: the page's
/// own may, and a frame's of its origin, or with a person's gesture; a sandboxed frame's only as
/// its `sandbox` lets it. The console hears of a refusal.
pub(super) fn may_leave(context: &Context, from: NodeId, url: &url::Url, activated: bool) -> bool {
    let state = shared(context);
    let state = state.borrow();
    let doc = state.dom.node_document(from);
    if doc == state.dom.document {
        return true;
    }
    let gesture = "allow-top-navigation-by-user-activation";
    let allowed = if state.sandboxed(doc, "allow-top-navigation") {
        activated && !state.sandboxed(doc, gesture)
    } else {
        activated || state.document_origin(doc) == state.document_origin(state.dom.document)
    };
    if !allowed {
        let origin = state.document_origin(doc);
        drop(state);
        let said = format!(
            "Unsafe attempt to navigate the page's window to '{url}' from a frame of origin \
             '{origin}': the frame may not send the page elsewhere."
        );
        verve::console_line(context, verve::Level::Error, said);
    }
    allowed
}

/// Asks the embedder to open `url` in the window `name`: a link with a `target` is a
/// `window.open` and must reach the embedder's say, not load into this window.
pub(super) fn open_window(context: &Context, url: &str, name: String, source: RequestSource) {
    let caller_doc = super::frames::window_document(context);
    if shared(context)
        .borrow()
        .sandboxed(caller_doc, "allow-popups")
    {
        verve::console_line(
            context,
            verve::Level::Error,
            "Blocked opening a new window because the frame is sandboxed and lacks 'allow-popups'."
                .to_owned(),
        );
        return;
    }
    let open = crate::Request::Open {
        url: url.to_owned(),
        name,
        features: String::new(),
    };
    shared(context)
        .borrow_mut()
        .requests
        .push_from(open, source);
}

/// Validates and forwards a top-level navigation requested from inside an out-of-process iframe
/// (`target="_top"` or `window.top.location = ...`). Always re-validated by the host as well.
pub(super) fn navigate_remote_top(context: &mut Context, url: &url::Url, activated: bool) {
    if !refuse(context, url) {
        return;
    }
    let (allowed, bridge, origin) = {
        let state = shared(context);
        let state = state.borrow();
        let doc = super::frames::window_document(context);
        let sandbox = state.inherited_sandbox;
        let allowed = if sandbox.is_active() {
            sandbox.allows_top_navigation(activated)
                && !state.sandboxed(doc, "allow-top-navigation")
                || (activated && !state.sandboxed(doc, "allow-top-navigation-by-user-activation"))
        } else {
            // Cross-origin frame navigating top requires user activation (HTML "allowed to navigate").
            activated
        };
        (
            allowed,
            state.frame_bridge.clone(),
            state.document_origin(doc),
        )
    };
    if !allowed {
        let said = format!(
            "Unsafe attempt to navigate top frame to '{url}' from cross-origin iframe '{origin}': \
             missing user activation or sandbox permission."
        );
        verve::console_line(context, verve::Level::Error, said);
        return;
    }
    if let Some(bridge) = bridge {
        bridge.navigate_top(url.to_string(), activated);
    }
}

/// What a page's own navigation to an address it may not go to comes to: Chromium throws
/// nothing, it says why on the console and the page stays. Answers whether the address is the
/// network's, which goes on.
fn refuse(context: &mut Context, url: &url::Url) -> bool {
    let message = match url.scheme() {
        "http" | "https" => return true,
        "data" => format!("Not allowed to navigate top frame to data URL: {url}"),
        "file" => format!("Not allowed to load local resource: {url}"),
        // `blob:` and the schemes left to other programs: Chromium says nothing.
        _ => return false,
    };
    verve::console_line(context, verve::Level::Error, message);
    false
}

/// Goes to `href`: within the page (only the fragment differs) the address changes and
/// `hashchange` is heard; anywhere else, the embedder is asked.
pub fn navigate(context: &mut Context, href: &str, replace: bool) -> JsResult<()> {
    let source = script_source(context);
    navigate_from(context, href, replace, source)
}

fn navigate_from(
    context: &mut Context,
    href: &str,
    replace: bool,
    source: RequestSource,
) -> JsResult<()> {
    let doc = super::frames::window_document(context);
    let resolved = shared(context).borrow().parse_url_for(doc, href).ok();
    let Some(new) = resolved else {
        return Err(dom_error(context, "目标地址无效", "SyntaxError"));
    };
    // A frame's window goes elsewhere in its frame; a fragment of its own address only moves it.
    if let Some(iframe) = read_dom(context, |dom| dom.iframe_host(doc)) {
        let old = window_url(context);
        let (mut a, mut b) = (old.clone(), new.clone());
        a.set_fragment(None);
        b.set_fragment(None);
        if a == b && new.fragment().is_some() {
            shared(context).borrow_mut().load.frames.move_to(doc, new);
        } else {
            crate::load::frame_go(context, iframe, new);
        }
        return Ok(());
    }
    navigate_window(context, &new, replace, source)
}

/// Sends the page's own window to `new`: within the page when only the fragment differs.
pub(super) fn navigate_window(
    context: &mut Context,
    new: &url::Url,
    replace: bool,
    source: RequestSource,
) -> JsResult<()> {
    let old = shared(context).borrow().url.clone();
    let same_page = {
        let mut a = old.clone();
        let mut b = new.clone();
        a.set_fragment(None);
        b.set_fragment(None);
        a == b && new.fragment().is_some()
    };
    let nav_type = if replace { "replace" } else { "push" };
    let hash_change = same_page && old != *new;
    if !super::navigation::fire_navigate(
        context,
        new.as_str(),
        nav_type,
        same_page,
        hash_change,
        JsValue::undefined(),
    )? {
        return Ok(());
    }
    if !same_page {
        if !crate::load::navigable(context, new) && !refuse(context, new) {
            return Ok(());
        }
        let state = shared(context);
        let mut state = state.borrow_mut();
        let request = crate::Request::Navigate {
            url: new.to_string(),
            replace,
        };
        state.requests.push_from(request, source);
        state.touch();
        return Ok(());
    }
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.move_to(new.clone());
        if old != *new {
            state.load.in_page_url(new);
        }
        if replace {
            let at = state.history_at;
            state.history[at] = (JsValue::null(), new.to_string());
        } else {
            let at = state.history_at + 1;
            state.history.truncate(at);
            state.history.push((JsValue::null(), new.to_string()));
            state.history_at = at;
        }
        state.touch();
    }
    if old != *new {
        let global: JsValue = context.global_object().into();
        super::events::fire(
            context,
            &global,
            "HashChangeEvent",
            "hashchange",
            &[
                ("oldURL", js_text(old.as_str())),
                ("newURL", js_text(new.as_str())),
                ("bubbles", false.into()),
            ],
        )?;
    }
    Ok(())
}

/// The address of the document of the running world's window: a frame's own in a frame's realm.
fn window_url(context: &Context) -> url::Url {
    let doc = super::frames::window_document(context);
    shared(context).borrow().document_url(doc)
}

fn location_part(part: &str, context: &Context) -> String {
    let url = window_url(context);
    if part == "origin" {
        return shared(context).borrow().schemes.origin_of(&url);
    }
    super::element::url_parts()
        .iter()
        .find(|(name, _)| *name == part)
        .map(|(_, f)| f(&url))
        .unwrap_or_default()
}

macro_rules! location_accessor {
    ($name:literal, $set:expr) => {
        (
            $name,
            Some(|_, _, cx| Ok(js_text(&location_part($name, cx)))),
            Some(|_, args, cx| {
                let value = arg_text(args, 0, cx)?;
                let mut url = window_url(cx);
                let change: fn(&mut url::Url, &str) = $set;
                change(&mut url, &value);
                navigate(cx, url.as_str(), false)?;
                Ok(JsValue::undefined())
            }),
        )
    };
}

const LOCATION_ACCESSORS: &[Accessor] = &[
    (
        "href",
        Some(|_, _, cx| Ok(js_text(window_url(cx).as_str()))),
        Some(|_, args, cx| {
            let href = arg_text(args, 0, cx)?;
            navigate(cx, &href, false)?;
            Ok(JsValue::undefined())
        }),
    ),
    location_accessor!("protocol", |u, v| {
        let _ = u.set_scheme(v.trim_end_matches(':'));
    }),
    location_accessor!("host", |u, v| {
        let (h, p) = v
            .split_once(':')
            .map_or((v, None), |(h, p)| (h, p.parse().ok()));
        let _ = u.set_host(Some(h));
        let _ = u.set_port(p);
    }),
    location_accessor!("hostname", |u, v| {
        let _ = u.set_host(Some(v));
    }),
    location_accessor!("port", |u, v| {
        let _ = u.set_port(v.parse().ok());
    }),
    location_accessor!("pathname", |u, v| u.set_path(v)),
    location_accessor!("search", |u, v| u
        .set_query(Some(v.trim_start_matches('?')).filter(|q| !q.is_empty()))),
    location_accessor!("hash", |u, v| u
        .set_fragment(Some(v.trim_start_matches('#')))),
    (
        "origin",
        Some(|_, _, cx| Ok(js_text(&location_part("origin", cx)))),
        None,
    ),
    (
        "ancestorOrigins",
        Some(|_, _, cx| Ok(native::array(cx, Vec::new()))),
        None,
    ),
];

const LOCATION_METHODS: &[Method] = &[
    ("assign", 1, |_, args, cx| {
        let href = arg_text(args, 0, cx)?;
        navigate(cx, &href, false)?;
        Ok(JsValue::undefined())
    }),
    ("replace", 1, |_, args, cx| {
        let href = arg_text(args, 0, cx)?;
        navigate(cx, &href, true)?;
        Ok(JsValue::undefined())
    }),
    ("reload", 0, |_, _, cx| {
        let doc = super::frames::window_document(cx);
        let frame = read_dom(cx, |dom| dom.iframe_host(doc));
        if let Some(iframe) = frame {
            let url = window_url(cx);
            crate::load::frame_go(cx, iframe, url);
            return Ok(JsValue::undefined());
        }
        let source = navigation_source(cx, doc, false);
        shared(cx)
            .borrow_mut()
            .requests
            .push_from(crate::Request::Reload, source);
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |_, _, cx| {
        Ok(js_text(window_url(cx).as_str()))
    }),
];

/// Whether `a` is `b` but for its query and fragment: what a document whose origin is opaque or
/// local (`file:`, `data:`) may rewrite its address to, as Chromium's
/// `CanChangeToUrlForHistoryApi` allows. Any other document must stay in its origin.
fn same_but_query_and_fragment(a: &url::Url, b: &url::Url) -> bool {
    let bare = |url: &url::Url| {
        let mut url = url.clone();
        url.set_query(None);
        url.set_fragment(None);
        url
    };
    bare(a) == bare(b)
}

fn change_history(context: &mut Context, args: &[JsValue], replace: bool) -> JsResult<JsValue> {
    let state_value = arg(args, 0);
    let url = opt_string(args, 2, context)?;
    if super::frames::in_frame(context) {
        return change_frame_address(context, url.as_deref());
    }
    let state = shared(context);
    let mut state = state.borrow_mut();
    let new = match url {
        Some(url) => match state.parse_url(&url) {
            Ok(new)
                if state.schemes.same_origin(&new, &state.url)
                    || same_but_query_and_fragment(&new, &state.url) =>
            {
                new
            }
            _ => {
                drop(state);
                return Err(dom_error(
                    context,
                    "Failed to execute 'pushState' on 'History': A history state object with URL cannot be created in a document with a different origin.",
                    "SecurityError",
                ));
            }
        },
        None => state.url.clone(),
    };
    state.move_to(new.clone());
    // SPA 可以连续压入地址相同、状态不同的历史项，不能仅按最终 URL 去重。
    state.load.in_page_url(&new);
    if replace {
        let at = state.history_at;
        state.history[at] = (state_value, new.to_string());
    } else {
        let at = state.history_at + 1;
        state.history.truncate(at);
        state.history.push((state_value, new.to_string()));
        state.history_at = at;
    }
    state.touch();
    Ok(JsValue::undefined())
}

/// `pushState` and `replaceState` in a frame's window: its document's address changes, within its
/// origin. A frame keeps no history of its own yet.
fn change_frame_address(context: &mut Context, url: Option<&str>) -> JsResult<JsValue> {
    let Some(url) = url else {
        return Ok(JsValue::undefined());
    };
    let doc = super::frames::window_document(context);
    let state = shared(context);
    let mut state = state.borrow_mut();
    let old = state.document_url(doc);
    match state.parse_url_for(doc, url) {
        Ok(new)
            if state.schemes.same_origin(&new, &old) || same_but_query_and_fragment(&new, &old) =>
        {
            state.load.frames.move_to(doc, new);
            Ok(JsValue::undefined())
        }
        _ => {
            drop(state);
            Err(dom_error(
                context,
                "Failed to execute 'pushState' on 'History': A history state object with URL cannot be created in a document with a different origin.",
                "SecurityError",
            ))
        }
    }
}

/// Moves `delta` through the history, as `history.go` does: the address and state of the entry
/// gone to, and `popstate`, a task later.
pub(crate) fn traverse(context: &mut Context, delta: i64) -> JsResult<JsValue> {
    let moved = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let to = state.history_at as i64 + delta;
        if delta == 0 || to < 0 || to as usize >= state.history.len() {
            None
        } else {
            state.history_at = to as usize;
            let (value, url) = state.history[to as usize].clone();
            if let Ok(url) = url::Url::parse(&url) {
                state.load.in_page_url(&url);
                state.set_url(url);
            }
            state.touch();
            Some(value)
        }
    };
    if let Some(value) = moved {
        let fire = closure(
            context,
            "popstate",
            0,
            |_, _, value: &HeapVal, cx| {
                let global: JsValue = cx.global_object().into();
                super::events::fire(
                    cx,
                    &global,
                    "PopStateEvent",
                    "popstate",
                    &[("state", value.to_js_value()), ("bubbles", false.into())],
                )?;
                Ok(JsValue::undefined())
            },
            HeapVal::from_js_value(value),
        );
        verve::set_timeout(context, fire.into(), 0., false, Vec::new());
    }
    Ok(JsValue::undefined())
}

const HISTORY_METHODS: &[Method] = &[
    ("pushState", 3, |_, args, cx| {
        change_history(cx, args, false)
    }),
    ("replaceState", 3, |_, args, cx| {
        change_history(cx, args, true)
    }),
    ("back", 0, |_, _, cx| traverse(cx, -1)),
    ("forward", 0, |_, _, cx| traverse(cx, 1)),
    ("go", 1, |_, args, cx| {
        let delta = arg(args, 0).to_number(cx)? as i64;
        traverse(cx, delta)
    }),
];

const HISTORY_ACCESSORS: &[Accessor] = &[
    (
        "length",
        Some(|_, _, cx| Ok(shared(cx).borrow().history.len().into())),
        None,
    ),
    (
        "state",
        Some(|_, _, cx| {
            let state = shared(cx);
            let state = state.borrow();
            Ok(state.history[state.history_at].0.clone())
        }),
        None,
    ),
    (
        "scrollRestoration",
        Some(|_, _, _| Ok(js_text("auto"))),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
];

// ─── Storage ────────────────────────────────────────────────────────────────────────────────

/// Which storage a `Storage` object is: 0 local, 1 session.
fn storage_of(this: &JsValue) -> JsResult<u32> {
    handle_of(this, Kind::Plain).ok_or_else(|| type_error("Illegal invocation: not a Storage"))
}

fn access_storage(context: &Context, which: u32, op: StorageOperation) -> StorageReply {
    let state = shared(context);
    let op = if state.borrow().storage.is_some() {
        // 页面初装时仍是 about:blank。每次操作使用当前 realm 的源，包含重定向、子帧和沙箱。
        let doc = super::frames::window_document(context);
        let mut state = state.borrow_mut();
        let origin = state.document_origin_value(doc);
        let url = state.document_url(doc);
        match state
            .storage
            .as_ref()
            .expect("installed storage")
            .access_with_url(origin, which != 0, url.as_str(), op)
        {
            Ok(reply) => return reply,
            Err(op) => op,
        }
    } else {
        op
    };
    let mut state = state.borrow_mut();
    let items = if which == 0 {
        &mut state.local
    } else {
        &mut state.session
    };
    match op {
        StorageOperation::Read(read) => read.read(items),
        StorageOperation::Change(change) => {
            change.apply(items);
            if which == 0 {
                state.persist_storage();
            }
            StorageReply::Flag(true)
        }
    }
}

fn change_storage(context: &mut Context, which: u32, change: StorageChange) -> JsResult<()> {
    if matches!(
        access_storage(context, which, StorageOperation::Change(change)),
        StorageReply::Flag(true)
    ) {
        Ok(())
    } else {
        Err(dom_error(
            context,
            "The storage quota has been exceeded.",
            "QuotaExceededError",
        ))
    }
}

fn storage_value(context: &Context, which: u32, read: StorageRead) -> Option<JsValue> {
    match access_storage(context, which, StorageOperation::Read(read)) {
        StorageReply::Value(Some(value)) => Some(js_text(&value)),
        _ => None,
    }
}

const STORAGE_METHODS: &[Method] = &[
    ("getItem", 1, |this, args, cx| {
        let which = storage_of(this)?;
        let key = arg_text(args, 0, cx)?;
        Ok(storage_value(cx, which, StorageRead::Get(key)).unwrap_or_else(JsValue::null))
    }),
    ("setItem", 2, |this, args, cx| {
        let which = storage_of(this)?;
        let key = arg_text(args, 0, cx)?;
        let value = arg_text(args, 1, cx)?;
        change_storage(cx, which, StorageChange::Set(key, value))?;
        Ok(JsValue::undefined())
    }),
    ("removeItem", 1, |this, args, cx| {
        let which = storage_of(this)?;
        let key = arg_text(args, 0, cx)?;
        change_storage(cx, which, StorageChange::Remove(key))?;
        Ok(JsValue::undefined())
    }),
    ("clear", 0, |this, _, cx| {
        let which = storage_of(this)?;
        change_storage(cx, which, StorageChange::Clear)?;
        Ok(JsValue::undefined())
    }),
    ("key", 1, |this, args, cx| {
        let which = storage_of(this)?;
        let at = arg(args, 0).to_number(cx)? as usize;
        Ok(storage_value(cx, which, StorageRead::Key(at)).unwrap_or_else(JsValue::null))
    }),
];

const STORAGE_ACCESSORS: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| {
        let which = storage_of(this)?;
        let count = match access_storage(cx, which, StorageOperation::Read(StorageRead::Length)) {
            StorageReply::Length(n) => n,
            _ => 0,
        };
        Ok(count.into())
    }),
    None,
)];

struct StorageProperties;

fn storage_id(object: &JsObject) -> Option<u32> {
    let handle = object.downcast_ref::<super::Handle>()?;
    (handle.kind == Kind::Plain).then_some(handle.id)
}

impl LegacyPlatformObject for StorageProperties {
    const NAMED: bool = true;
    const NAMED_SETTER: bool = true;
    const NAMED_DELETER: bool = true;

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let Some(which) = storage_id(object) else {
            return Ok(false);
        };
        let key = name.to_std_string_escaped();
        Ok(matches!(
            access_storage(
                context,
                which,
                StorageOperation::Read(StorageRead::Has(key))
            ),
            StorageReply::Flag(true)
        ))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some(which) = storage_id(object) else {
            return Ok(None);
        };
        let key = name.to_std_string_escaped();
        Ok(storage_value(context, which, StorageRead::Get(key)))
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        let Some(which) = storage_id(object) else {
            return Ok(Vec::new());
        };
        match access_storage(context, which, StorageOperation::Read(StorageRead::Keys)) {
            StorageReply::Keys(keys) => {
                Ok(keys.iter().map(|k| JsString::from(k.as_str())).collect())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn set_named(
        object: &JsObject,
        name: &JsString,
        value: JsValue,
        context: &mut Context,
    ) -> JsResult<()> {
        let Some(which) = storage_id(object) else {
            return Ok(());
        };
        let key = name.to_std_string_escaped();
        let value = text_of(&value, context)?;
        change_storage(context, which, StorageChange::Set(key, value))
    }

    fn delete_named(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let Some(which) = storage_id(object) else {
            return Ok(true);
        };
        let key = name.to_std_string_escaped();
        change_storage(context, which, StorageChange::Remove(key))?;
        Ok(true)
    }
}

/// A storage, its items readable as properties too (`localStorage.theme`), backed directly by
/// [`LegacyPlatformObject`] without a `Proxy` wrapper or per-access method `.bind()`.
fn storage(context: &mut Context, which: u32) -> JsResult<JsValue> {
    let prototype = crate::state::class_prototype(context, "Storage");
    let object = JsObject::from_proto_and_data_legacy_platform_in::<StorageProperties, _, _>(
        prototype,
        super::Handle {
            kind: Kind::Plain,
            id: which,
            target: super::computed::Target::default(),
            serial: 0,
        },
        context.heap_mut(),
    );
    Ok(object.into())
}

// ─── Frames and idle callbacks ──────────────────────────────────────────────────────────────

/// Runs the frame's callbacks — every one queued before it began — with the frame's time.
pub fn run_frame(context: &mut Context, now: f64) -> usize {
    let callbacks = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.frame_timer = None;
        std::mem::take(&mut state.frames)
    };
    let count = callbacks.len();
    let _timed = verve::timing::span(verve::timing::Account::Frames);
    verve::timing::count(verve::timing::Counter::FramesFired, count);
    super::events::fixup_focus(context);
    for (_, callback) in callbacks {
        if let Err(error) = verve::call(context, &callback, &JsValue::undefined(), &[now.into()]) {
            verve::report(context, &error);
        }
    }
    count
}

pub(crate) fn schedule_frame(context: &mut Context) {
    let due = {
        let state = shared(context);
        let state = state.borrow();
        // A window that is not drawn runs no frames (Electron 39.8.10: a window with
        // `paintWhenInitiallyHidden: false` that was never shown ran 0 animation frames in 1.2 s);
        // they start again when it is.
        state.frame_clock == FrameClock::Timer && state.frame_timer.is_none() && !state.hidden
    };
    if !due {
        if shared(context).borrow().frame_clock == FrameClock::Host {
            shared(context)
                .borrow_mut()
                .requests
                .push(crate::Request::Frame);
        }
        return;
    }
    // The next frame on a 60 Hz beat.
    let now = verve::now(context);
    let delay = 16. - now.rem_euclid(16.);
    let tick = function(context, "frame", 0, |_, _, cx| {
        let now = verve::now(cx);
        {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            state.frame_timer = None;
            // A window that was hidden after the beat was set gets no frame; showing it asks again.
            if state.hidden {
                return Ok(JsValue::undefined());
            }
        }
        // Nothing draws the document on this clock, so a transition or animation is what
        // keeps the beat going; it moves before the callbacks run, as it does in a frame.
        crate::animation::tick(cx, now);
        run_frame(cx, now);
        Ok(JsValue::undefined())
    });
    let timer = verve::set_timeout(context, tick.into(), delay, false, Vec::new());
    shared(context).borrow_mut().frame_timer = Some(timer);
}

const FRAME_FUNCTIONS: &[Method] = &[
    ("requestAnimationFrame", 1, |_, args, cx| {
        let callback = arg(args, 0);
        if !callback.is_callable() {
            return Err(type_error(
                "Failed to execute 'requestAnimationFrame' on 'Window': The callback provided as parameter 1 is not a function.",
            ));
        }
        let id = {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            let id = state.id();
            state.frames.push((id, callback));
            id
        };
        schedule_frame(cx);
        Ok(id.into())
    }),
    ("cancelAnimationFrame", 1, |_, args, cx| {
        let id = arg(args, 0).to_number(cx)? as u32;
        let state = shared(cx);
        let mut state = state.borrow_mut();
        state.frames.retain(|(f, _)| *f != id);
        if state.frames.is_empty()
            && let Some(timer) = state.frame_timer.take()
        {
            drop(state);
            verve::clear_timer(cx, timer);
        }
        Ok(JsValue::undefined())
    }),
    // Cooperative background tasks (`requestIdleCallback`): defer while initial document loading
    // is in progress so background analytics/fingerprinting never preempt first paint or `load`,
    // honoring explicit `{ timeout }` deadlines per W3C Cooperative Scheduling of Background Tasks.
    ("requestIdleCallback", 2, |_, args, cx| {
        let callback = arg(args, 0);
        let timeout_ms = parse_idle_timeout(&arg(args, 1), cx);
        let (id, loading) = {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            let id = state.id();
            let loading = state.load.active && state.load.ready != crate::Ready::Complete;
            (id, loading)
        };
        if loading {
            let timer = timeout_ms.map(|ms| schedule_deferred_idle_timeout(cx, id, ms));
            shared(cx)
                .borrow_mut()
                .idle_callbacks
                .push(crate::state::IdleCallback {
                    id,
                    callback,
                    timer,
                });
        } else {
            let timer = schedule_idle_timer(cx, id, callback, 1., false);
            shared(cx).borrow_mut().idle_timers.insert(id, timer);
        }
        Ok(f64::from(id).into())
    }),
    ("cancelIdleCallback", 1, |_, args, cx| {
        if let Some(raw) = arg(args, 0).as_number() {
            let id = raw as u32;
            let timer = {
                let state = shared(cx);
                let mut state = state.borrow_mut();
                let queued = state
                    .idle_callbacks
                    .iter()
                    .position(|entry| entry.id == id)
                    .and_then(|pos| state.idle_callbacks.remove(pos).timer);
                queued.or_else(|| state.idle_timers.remove(&id))
            };
            if let Some(timer) = timer {
                verve::clear_timer(cx, timer);
            }
        }
        Ok(JsValue::undefined())
    }),
];

fn parse_idle_timeout(options: &JsValue, cx: &mut Context) -> Option<f64> {
    let obj = options.as_object()?;
    let val = obj.get(js_string!("timeout"), cx).ok()?;
    let ms = val.as_number()?;
    (ms.is_finite() && ms >= 0.).then_some(ms)
}

fn invoke_idle_callback(
    cx: &mut Context,
    callback: &JsValue,
    did_timeout: bool,
) -> JsResult<JsValue> {
    let deadline = native::object(cx);
    let start = verve::now(cx);
    set(&deadline, "didTimeout", did_timeout, cx)?;
    let remaining = closure(
        cx,
        "timeRemaining",
        0,
        |_, _, start: &f64, cx| Ok((50. - (verve::now(cx) - start)).max(0.).into()),
        start,
    );
    set(&deadline, "timeRemaining", remaining, cx)?;
    verve::call(cx, callback, &JsValue::undefined(), &[deadline.into()])
}

fn schedule_idle_timer(
    cx: &mut Context,
    id: u32,
    callback: JsValue,
    delay_ms: f64,
    did_timeout: bool,
) -> u32 {
    let run = closure(
        cx,
        "idle",
        0,
        |_, _, (id, did_timeout, callback): &(u32, bool, HeapVal), cx| {
            shared(cx).borrow_mut().idle_timers.remove(id);
            invoke_idle_callback(cx, &callback.to_js_value(), *did_timeout)
        },
        (id, did_timeout, HeapVal::from_js_value(callback)),
    );
    verve::set_timeout(cx, run.into(), delay_ms, false, Vec::new())
}

fn schedule_deferred_idle_timeout(cx: &mut Context, id: u32, timeout_ms: f64) -> u32 {
    let run = closure(
        cx,
        "idle",
        0,
        |_, _, id: &u32, cx| {
            let entry = {
                let state = shared(cx);
                let mut state = state.borrow_mut();
                state
                    .idle_callbacks
                    .iter()
                    .position(|item| item.id == *id)
                    .map(|pos| state.idle_callbacks.remove(pos))
            };
            if let Some(entry) = entry {
                invoke_idle_callback(cx, &entry.callback, true)?;
            }
            Ok(JsValue::undefined())
        },
        id,
    );
    verve::set_timeout(cx, run.into(), timeout_ms.max(1.), false, Vec::new())
}

/// Schedules any `requestIdleCallback` callbacks queued during initial document load once the
/// document reaches `Ready::Complete`, staggered gently past the initial post-load paint.
pub(crate) fn flush_idle_callbacks(cx: &mut Context) {
    let queued = std::mem::take(&mut shared(cx).borrow_mut().idle_callbacks);
    for (idx, entry) in queued.into_iter().enumerate() {
        if let Some(timeout_timer) = entry.timer {
            verve::clear_timer(cx, timeout_timer);
        }
        let delay = 16. + (idx as f64) * 4.;
        let timer = schedule_idle_timer(cx, entry.id, entry.callback, delay, false);
        shared(cx).borrow_mut().idle_timers.insert(entry.id, timer);
    }
}

// ─── matchMedia ─────────────────────────────────────────────────────────────────────────────

fn media_of(this: &JsValue, context: &mut Context) -> JsResult<String> {
    text_of(&get(this, "media", context)?, context)
}

const MEDIA_QUERY_ACCESSORS: &[Accessor] = &[(
    "matches",
    Some(|this, _, cx| {
        let media = media_of(this, cx)?;
        let env = shared(cx).borrow().env.clone();
        Ok(MediaQuery::new(&media).matches(&env).into())
    }),
    None,
)];

const MEDIA_QUERY_METHODS: &[Method] = &[
    ("addListener", 1, |this, args, cx| {
        let callback = arg(args, 0);
        if callback.is_callable() {
            super::call_method(this, "addEventListener", &[js_text("change"), callback], cx)?;
        }
        Ok(JsValue::undefined())
    }),
    ("removeListener", 1, |this, args, cx| {
        super::call_method(
            this,
            "removeEventListener",
            &[js_text("change"), arg(args, 0)],
            cx,
        )
    }),
];

/// `matchMedia(query)`: a list whose `matches` follows the viewport and colour scheme, and
/// which hears `change` when they move it.
fn match_media(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let query = arg_text(args, 0, context)?;
    let (target, list) = {
        let class = |name| crate::state::class_of(context, name).expect("made").0;
        (class("EventTarget"), class("MediaQueryList"))
    };
    let object = target.construct(&[], Some(&list), context)?;
    object.define_property_or_throw(
        js_string!("media"),
        PropertyDescriptor::builder()
            .value(js_text(&query))
            .writable(false)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    let env = shared(context).borrow().env.clone();
    let media = MediaQuery::new(&query);
    let matches = media.matches(&env);
    shared(context)
        .borrow_mut()
        .media_lists
        .push((object.downgrade(), media, matches));
    Ok(object.into())
}

/// The lists whose answer the environment changed hear `change`.
pub fn media_changed(context: &mut Context) -> JsResult<()> {
    let changed: Vec<(JsObject, String, bool)> = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let env = state.env.clone();
        state.media_lists.retain(|(weak, ..)| weak.is_alive());
        state
            .media_lists
            .iter_mut()
            .filter_map(|(weak, media, last)| {
                let now = media.matches(&env);
                if now == *last {
                    return None;
                }
                *last = now;
                weak.upgrade().map(|o| (o, media.text().to_owned(), now))
            })
            .collect()
    };
    for (list, media, matches) in changed {
        super::events::fire(
            context,
            &list.into(),
            "MediaQueryListEvent",
            "change",
            &[
                ("media", js_text(&media)),
                ("matches", matches.into()),
                ("bubbles", false.into()),
                ("cancelable", false.into()),
            ],
        )?;
    }
    Ok(())
}

// ─── The window's functions ─────────────────────────────────────────────────────────────────

const WINDOW_FUNCTIONS: &[Method] = &[
    ("matchMedia", 1, match_media),
    ("getComputedStyle", 2, |_, args, cx| {
        let id = super::node_arg(args, 0, "getComputedStyle", "Window")?;
        let pseudo = super::opt_string(args, 1, cx)?;
        super::computed::computed_style(cx, id, super::computed::Target::named(pseudo.as_deref()))
    }),
    ("scrollTo", 2, |_, args, cx| {
        let root = window_scroll_root(cx);
        super::element::scroll_to(root, args, cx, false)
    }),
    ("scroll", 2, |_, args, cx| {
        let root = window_scroll_root(cx);
        super::element::scroll_to(root, args, cx, false)
    }),
    ("scrollBy", 2, |_, args, cx| {
        let root = window_scroll_root(cx);
        super::element::scroll_to(root, args, cx, true)
    }),
    ("getSelection", 0, |_, _, cx| super::range::selection(cx)),
    ("postMessage", 2, super::messages::post_message),
    ("alert", 1, crate::request::js_alert),
    ("confirm", 1, crate::request::js_confirm),
    ("prompt", 2, crate::request::js_prompt),
    ("open", 3, |_, args, cx| {
        let url = opt_string(args, 0, cx)?.unwrap_or_default();
        let name = opt_string(args, 1, cx)?.unwrap_or_default();
        let features = opt_string(args, 2, cx)?.unwrap_or_default();
        let parsed = shared(cx).borrow().parse_url(&url);
        let Ok(resolved) = parsed else {
            let message = format!(
                "Failed to execute 'open' on 'Window': Unable to open a window with invalid URL '{url}'."
            );
            return Err(dom_error(cx, &message, "SyntaxError"));
        };
        if resolved.scheme() != "javascript" {
            let url = resolved.to_string();
            return super::remote_window::open_window(cx, url, name, features);
        }
        Ok(JsValue::null())
    }),
    ("close", 0, |_, _, cx| {
        super::remote_window::close_self(cx);
        Ok(JsValue::undefined())
    }),
    ("stop", 0, |_, _, cx| {
        // Of the loading it stops, the window's requests under way.
        let document = super::frames::window_document(cx);
        super::xhr::stop(cx, document)?;
        Ok(JsValue::undefined())
    }),
    ("focus", 0, |_, _, _| Ok(JsValue::undefined())),
    ("blur", 0, |_, _, _| Ok(JsValue::undefined())),
    ("print", 0, |_, _, _| Ok(JsValue::undefined())),
    ("moveTo", 2, |_, _, _| Ok(JsValue::undefined())),
    ("moveBy", 2, |_, _, _| Ok(JsValue::undefined())),
    ("resizeTo", 2, |_, _, _| Ok(JsValue::undefined())),
    ("resizeBy", 2, |_, _, _| Ok(JsValue::undefined())),
    ("captureEvents", 0, |_, _, _| Ok(JsValue::undefined())),
    ("releaseEvents", 0, |_, _, _| Ok(JsValue::undefined())),
];

/// The window's sizes and scroll, read from the environment each time. The sizes are whole
/// numbers, as in a browser, also when the page is zoomed or the window ends between two pixels.
const WINDOW_ACCESSORS: &[Accessor] = &[
    (
        "innerWidth",
        Some(|_, _, cx| Ok(f64::from(super::frames::frame_viewport_size(cx).0.round()).into())),
        None,
    ),
    (
        "innerHeight",
        Some(|_, _, cx| Ok(f64::from(super::frames::frame_viewport_size(cx).1.round()).into())),
        None,
    ),
    (
        "outerWidth",
        Some(|_, _, cx| Ok(f64::from(shared(cx).borrow().env.width.round()).into())),
        None,
    ),
    (
        "outerHeight",
        Some(|_, _, cx| Ok(f64::from(shared(cx).borrow().env.height.round()).into())),
        None,
    ),
    (
        "devicePixelRatio",
        Some(|_, _, cx| Ok(f64::from(shared(cx).borrow().env.device_pixel_ratio).into())),
        None,
    ),
    (
        "scrollX",
        Some(|_, _, cx| Ok(window_scroll(cx, 0).into())),
        None,
    ),
    (
        "scrollY",
        Some(|_, _, cx| Ok(window_scroll(cx, 1).into())),
        None,
    ),
    (
        "pageXOffset",
        Some(|_, _, cx| Ok(window_scroll(cx, 0).into())),
        None,
    ),
    (
        "pageYOffset",
        Some(|_, _, cx| Ok(window_scroll(cx, 1).into())),
        None,
    ),
    ("screenX", Some(|_, _, _| Ok(0.into())), None),
    ("screenY", Some(|_, _, _| Ok(0.into())), None),
    ("screenLeft", Some(|_, _, _| Ok(0.into())), None),
    ("screenTop", Some(|_, _, _| Ok(0.into())), None),
    // The origin of the window's document: a frame's `about:srcdoc` has its parent's, a
    // sandboxed frame's is opaque.
    (
        "origin",
        Some(|_, _, cx| {
            let doc = super::frames::window_document(cx);
            Ok(js_text(&shared(cx).borrow().document_origin(doc)))
        }),
        None,
    ),
];

fn window_scroll_root(context: &Context) -> crate::dom::NodeId {
    let doc = super::frames::window_document(context);
    read_dom(context, |dom| dom.document_element(doc).unwrap_or(dom.html))
}

fn window_scroll(context: &Context, axis: usize) -> f64 {
    let html = window_scroll_root(context);
    super::geometry::scroll_offset(context, html, axis)
}

fn install_screen(context: &mut Context) -> JsResult<()> {
    let screen = native::object(context);
    let (width, height) = {
        let state = shared(context);
        let state = state.borrow();
        (
            f64::from(state.env.width.max(1920.)),
            f64::from(state.env.height.max(1080.)),
        )
    };
    for (key, value) in [
        ("width", width),
        ("height", height),
        ("availWidth", width),
        ("availHeight", height - 40.),
        ("availLeft", 0.),
        ("availTop", 0.),
        ("colorDepth", 24.),
        ("pixelDepth", 24.),
    ] {
        set(&screen, key, value, context)?;
    }
    set(&screen, "isExtended", false, context)?;
    let target = crate::state::class_of(context, "EventTarget")
        .expect("made")
        .0;
    let orientation = target.construct(&[], None, context)?;
    set(&orientation, "type", js_text("landscape-primary"), context)?;
    set(&orientation, "angle", 0, context)?;
    let lock = function(context, "lock", 1, |_, _, cx| {
        native::settled(
            Err(type_error(
                "screen.orientation.lock() is not available on this device.",
            )),
            cx,
        )
    });
    set(&orientation, "lock", lock, context)?;
    let unlock = function(context, "unlock", 0, |_, _, _| Ok(JsValue::undefined()));
    set(&orientation, "unlock", unlock, context)?;
    set(&screen, "orientation", orientation, context)?;
    context.register_global_property(js_string!("screen"), screen, Attribute::all())?;
    // The visual viewport: the window's, unscaled.
    let viewport = target.construct(&[], None, context)?;
    let accessors: &[Accessor] = &[
        (
            "width",
            Some(|_, _, cx| Ok(f64::from(shared(cx).borrow().env.width.round()).into())),
            None,
        ),
        (
            "height",
            Some(|_, _, cx| Ok(f64::from(shared(cx).borrow().env.height.round()).into())),
            None,
        ),
        ("offsetLeft", Some(|_, _, _| Ok(0.into())), None),
        ("offsetTop", Some(|_, _, _| Ok(0.into())), None),
        (
            "pageLeft",
            Some(|_, _, cx| Ok(window_scroll(cx, 0).into())),
            None,
        ),
        (
            "pageTop",
            Some(|_, _, cx| Ok(window_scroll(cx, 1).into())),
            None,
        ),
        ("scale", Some(|_, _, _| Ok(1.into())), None),
    ];
    extend_prototype(context, &viewport, &[], accessors)?;
    context.register_global_property(js_string!("visualViewport"), viewport, Attribute::all())?;
    Ok(())
}

/// 运行时负责身份信息，窗口只安装宿主提供的剪贴板。
fn install_navigator(context: &mut Context) -> JsResult<()> {
    let navigator = context
        .global_object()
        .get(js_string!("navigator"), context)?;
    let Some(navigator) = navigator.as_object() else {
        return Ok(());
    };
    super::clipboard::install_clipboard(context, &navigator)
}

pub fn install(context: &mut Context) -> JsResult<()> {
    install_window_global(context)?;
    crate::load::timing::install(context)?;
    install_location_and_history(context)?;
    super::navigation::install(context)?;
    install_storage(context)?;
    install_media_query_list(context)?;
    install_screen(context)?;
    install_navigator(context)?;
    super::form_data::install(context)?;
    Ok(())
}

fn install_window_global(context: &mut Context) -> JsResult<()> {
    // `Window`, the window's class: `window instanceof Window`, and `EventTarget`'s methods
    // reached through it as a browser's window reaches them.
    let (_, window) = webidl_class(
        context,
        WebIdlClass {
            name: "Window",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: WINDOW_FUNCTIONS,
            accessors: WINDOW_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    extend_prototype(context, &window, FRAME_FUNCTIONS, &[])?;
    verve::dom_events::install_window_target(context)?;
    verve::dom_events::set_window_proxies(context, super::window_proxy::window_of_proxy);
    let global = context.global_object();
    global.set_prototype_in(Some(window), context.heap_mut());
    super::named::install(context)?;
    let remote_ctx = shared(context).borrow().remote_frame.clone();
    let parent_val: JsValue = match &remote_ctx {
        Some(ctx) => super::window_proxy::proxy(
            context,
            super::window_proxy::Browsing::Remote(ctx.parent_frame),
        )
        .into(),
        None => global.clone().into(),
    };
    let top_val: JsValue = match &remote_ctx {
        Some(ctx) => super::window_proxy::proxy(
            context,
            super::window_proxy::Browsing::Remote(ctx.top_frame),
        )
        .into(),
        None => global.clone().into(),
    };
    let initial_name = remote_ctx.as_ref().map_or("", |ctx| ctx.name.as_str());
    for (name, value) in [
        ("window", JsValue::from(global.clone())),
        ("self", JsValue::from(global.clone())),
        ("frames", JsValue::from(global.clone())),
        ("top", top_val),
        ("parent", parent_val),
    ] {
        global.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .value(value)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    for (name, value) in [
        ("opener", JsValue::null()),
        ("frameElement", JsValue::null()),
        ("closed", false.into()),
        ("crossOriginIsolated", false.into()),
        ("name", js_text(initial_name)),
        ("status", js_text("")),
        ("event", JsValue::undefined()),
    ] {
        global.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .value(value)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    // How many frames the window's document holds.
    let length = verve::native::function(context, "length", 0, super::frames::length);
    global.define_property_or_throw(
        js_string!("length"),
        PropertyDescriptor::builder()
            .get(length)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    define_secure_context(context, &global)?;
    Ok(())
}

fn install_location_and_history(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "Location",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: LOCATION_METHODS,
            accessors: LOCATION_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let location = native_instance(context, "Location", Kind::Plain, 0);
    context.register_global_property(
        js_string!("location"),
        location,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    webidl_class(
        context,
        WebIdlClass {
            name: "History",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: HISTORY_METHODS,
            accessors: HISTORY_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let history = native_instance(context, "History", Kind::Plain, 0);
    context.register_global_property(js_string!("history"), history, Attribute::all())?;
    Ok(())
}

fn install_storage(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "Storage",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: STORAGE_METHODS,
            accessors: STORAGE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let local = storage(context, 0)?;
    context.register_global_property(js_string!("localStorage"), local, Attribute::all())?;
    let session = storage(context, 1)?;
    context.register_global_property(js_string!("sessionStorage"), session, Attribute::all())?;
    Ok(())
}

fn install_media_query_list(context: &mut Context) -> JsResult<()> {
    webidl_class(
        context,
        WebIdlClass {
            name: "MediaQueryList",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: MEDIA_QUERY_METHODS,
            accessors: MEDIA_QUERY_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let media_proto = crate::state::class_prototype(context, "MediaQueryList");
    verve::dom_events::handler_accessors(context, &media_proto, &["change"])?;
    Ok(())
}

/// 导航后重新判断当前文档及所有祖先。安装尚未完成或 DOM 正在修改时不授予访问。
pub(crate) fn secure_context(context: &Context) -> bool {
    let Some(state) = crate::state::try_shared(context) else {
        return false;
    };
    let Ok(state) = state.try_borrow() else {
        return false;
    };
    let doc = super::frames::window_document(context);
    if doc == state.dom.document {
        return state.schemes.is_secure(&state.url);
    }
    // 验证祖先链完整后再按来源文档判定，兼顾 about:blank 和 srcdoc 的继承。
    state.fully_active(doc) && super::frames::is_secure_document(&state, doc)
}

fn define_secure_context(context: &mut Context, global: &JsObject) -> JsResult<()> {
    let secure = native::function(context, "get isSecureContext", 0, |_, _, cx| {
        Ok(secure_context(cx).into())
    });
    global.define_property_or_throw(
        js_string!("isSecureContext"),
        PropertyDescriptor::builder()
            .get(secure)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

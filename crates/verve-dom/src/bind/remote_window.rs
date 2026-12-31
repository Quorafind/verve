//! Cross-process `WindowProxy` handles for `window.open()` / `window.opener`, enabling OAuth
//! popups and sibling-window `postMessage` / `closed` / `close()` across OS renderer processes.

use std::sync::Arc;

use boa_engine::object::WeakJsObject;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsData, JsObject, JsResult, JsString, JsValue, js_string};
use boa_heap::Trace;
use verve::clone::Cloned;
use verve::native::{arg, function, type_error};
use verve::origin::OriginValue;

use super::messages;
use super::window::script_source;
use crate::state::shared;

/// Host bridge for cross-process `window.open`, `window.opener`, `postMessage`, and `close()`.
pub trait RemoteWindowBridge: Send + Sync {
    /// Allocates a fresh host-tracked window handle for a script-opened child window. Returning
    /// `None` keeps `window.open()` returning `null` (single-window / unlinked embedders).
    fn allocate_child(&self) -> Option<u64>;

    /// Forwards a structured-cloned `postMessage` payload (`Cloned::to_bytes`) to remote window
    /// `target`. `target_origin` is `None` for `"*"` or the serialized required recipient origin.
    fn post_message(&self, target: u64, target_origin: Option<String>, payload: Vec<u8>);

    /// Requests closing remote window `target`, or the current script-opened window when `0`.
    fn close_window(&self, target: u64);
}

#[derive(Trace, JsData)]
struct RemoteWindowData {
    #[boa_heap(ignore)]
    id: u64,
}

fn remote_id(this: &JsValue) -> JsResult<u64> {
    this.as_object()
        .and_then(|obj| obj.downcast_ref::<RemoteWindowData>().map(|d| d.id))
        .ok_or_else(|| type_error("Illegal invocation: not a WindowProxy"))
}

/// Parses HTML `window.open` `features` tokens and returns true when `noopener` or `noreferrer`
/// is requested.
pub(crate) fn features_has_noopener(features: &str) -> bool {
    for token in features.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let (name, value) = match token.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (token.trim(), None),
        };
        if !name.eq_ignore_ascii_case("noopener") && !name.eq_ignore_ascii_case("noreferrer") {
            continue;
        }
        let disabled = value.is_some_and(|v| {
            v.eq_ignore_ascii_case("no") || v == "0" || v.eq_ignore_ascii_case("false")
        });
        if !disabled {
            return true;
        }
    }
    false
}

/// Returns the cached cross-origin `WindowProxy` handle for remote window `id` in the current
/// world, preserving JS `===` identity between `window.open()`, `window.opener`, and `event.source`.
pub(crate) fn proxy_for(context: &mut Context, id: u64) -> JsResult<JsValue> {
    let world = verve::current_world(context);
    if let Some(existing) = shared(context)
        .borrow()
        .remote_window_proxies
        .get(&(world, id))
        .and_then(WeakJsObject::upgrade)
    {
        return Ok(existing.into());
    }
    let proto = context.intrinsics().constructors().object().prototype();
    let proxy =
        JsObject::from_proto_and_data_in(proto, RemoteWindowData { id }, context.heap_mut());

    let post_fn = function(context, "postMessage", 2, remote_post_message);
    let close_fn = function(context, "close", 0, remote_close);
    let focus_fn = function(context, "focus", 0, |this, _, _| {
        let _ = remote_id(this)?;
        Ok(JsValue::undefined())
    });
    let blur_fn = function(context, "blur", 0, |this, _, _| {
        let _ = remote_id(this)?;
        Ok(JsValue::undefined())
    });
    for (name, func) in [
        ("postMessage", post_fn),
        ("close", close_fn),
        ("focus", focus_fn),
        ("blur", blur_fn),
    ] {
        proxy.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .value(func)
                .writable(false)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }

    let closed_get = function(context, "get closed", 0, |this, _, cx| {
        let id = remote_id(this)?;
        let closed = shared(cx).borrow().closed_remote_windows.contains(&id);
        Ok(closed.into())
    });
    let self_get = function(context, "get self", 0, |this, _, _| {
        let _ = remote_id(this)?;
        Ok(this.clone())
    });
    let null_get = function(context, "get opener", 0, |this, _, _| {
        let _ = remote_id(this)?;
        Ok(JsValue::null())
    });
    let len_get = function(context, "get length", 0, |this, _, _| {
        let _ = remote_id(this)?;
        Ok(0.into())
    });
    for (name, getter) in [
        ("closed", closed_get),
        ("window", self_get.clone()),
        ("self", self_get.clone()),
        ("frames", self_get.clone()),
        ("top", self_get.clone()),
        ("parent", self_get),
        ("opener", null_get),
        ("length", len_get),
    ] {
        proxy.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .get(getter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }

    shared(context)
        .borrow_mut()
        .remote_window_proxies
        .insert((world, id), proxy.downgrade());
    Ok(proxy.into())
}

fn remote_post_message(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let target = remote_id(this)?;
    if args.is_empty() {
        return Err(type_error(
            "Failed to execute 'postMessage' on 'Window': 1 argument required, but only 0 present.",
        ));
    }
    let (wanted, transfer) = messages::options(args, context)?;
    let checked = messages::check_origin(context, &wanted)?;
    if !transfer.is_undefined() {
        let list = verve::native::list_from(&transfer, context)?;
        if !list.is_empty() {
            return Err(super::dom_error(
                context,
                "Transferring objects across windows is not supported.",
                "DataCloneError",
            ));
        }
    }
    let cloned = Cloned::from_value(&arg(args, 0), context)?;
    let payload = cloned.to_bytes().map_err(|_| {
        super::dom_error(
            context,
            "The message could not be serialized for cross-window postMessage.",
            "DataCloneError",
        )
    })?;
    let sender_doc = super::frames::window_document(context);
    let (bridge, sender_origin, closed) = {
        let state = shared(context);
        let state = state.borrow();
        (
            state.window_bridge.clone(),
            state.document_origin(sender_doc),
            state.closed_remote_windows.contains(&target),
        )
    };
    if closed {
        return Ok(JsValue::undefined());
    }
    let target_origin = match checked {
        Some(origin) if origin == "/" => Some(sender_origin),
        other => other,
    };
    if let Some(bridge) = bridge {
        bridge.post_message(target, target_origin, payload);
    }
    Ok(JsValue::undefined())
}

fn remote_close(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let target = remote_id(this)?;
    let bridge = shared(context).borrow().window_bridge.clone();
    if let Some(bridge) = bridge {
        bridge.close_window(target);
    }
    Ok(JsValue::undefined())
}

/// Handles `window.open(url, name, features)`, allocating a linked remote window handle when a
/// [`RemoteWindowBridge`] is attached and `noopener`/`noreferrer` was not requested.
pub(crate) fn open_window(
    context: &mut Context,
    url: String,
    name: String,
    features: String,
) -> JsResult<JsValue> {
    let caller_doc = crate::bind::frames::window_document(context);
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
        return Ok(JsValue::null());
    }
    let source = script_source(context);
    let noopener = features_has_noopener(&features);
    let bridge = (!noopener)
        .then(|| shared(context).borrow().window_bridge.clone())
        .flatten();
    if let Some(bridge) = bridge
        && let Some(handle) = bridge.allocate_child()
    {
        shared(context).borrow_mut().requests.push_from(
            crate::Request::OpenLinked {
                url,
                name,
                features,
                handle,
            },
            source,
        );
        return proxy_for(context, handle);
    }
    shared(context).borrow_mut().requests.push_from(
        crate::Request::Open {
            url,
            name,
            features,
        },
        source,
    );
    Ok(JsValue::null())
}

/// Handles `window.close()` for script-opened tabs (those with an active opener handle).
pub(crate) fn close_self(context: &mut Context) {
    let (has_opener, bridge) = {
        let state = shared(context);
        let state = state.borrow();
        (state.opener_window.is_some(), state.window_bridge.clone())
    };
    if has_opener && let Some(bridge) = bridge {
        bridge.close_window(0);
    }
}

/// Sets or clears `window.opener` on the top-level realm's global object.
pub(crate) fn set_opener(context: &mut Context, opener_id: Option<u64>) {
    shared(context).borrow_mut().opener_window = opener_id;
    let value = match opener_id {
        Some(id) => proxy_for(context, id).unwrap_or_else(|_| JsValue::null()),
        None => JsValue::null(),
    };
    let global = context.global_object();
    let _ = global.set(js_string!("opener"), value, false, context);
}

/// Dispatches an incoming cross-process `MessageEvent` on the top-level `window`, verifying
/// `target_origin` against the document's current origin and binding `event.source` to the
/// sender's [`RemoteWindowProxy`].
pub(crate) fn dispatch_remote_message(
    context: &mut Context,
    source_id: u64,
    source_origin: &OriginValue,
    target_origin: Option<&str>,
    payload: &[u8],
) {
    let (main_doc, current_origin) = {
        let state = shared(context);
        let state = state.borrow();
        (
            state.dom.document,
            state.document_origin(state.dom.document),
        )
    };
    let _ = main_doc;
    if let Some(wanted) = target_origin
        && (wanted != current_origin || current_origin == "null")
    {
        let message = format!(
            "Failed to execute 'postMessage' on 'DOMWindow': The target origin provided ('{wanted}') does not match the recipient window's origin ('{current_origin}')."
        );
        verve::console_line(context, verve::Level::Error, message);
        return;
    }
    let Ok(cloned) = Cloned::from_bytes(payload) else {
        return;
    };
    let Ok(data) = cloned.to_value(context) else {
        return;
    };
    let source = proxy_for(context, source_id).unwrap_or_else(|_| JsValue::null());
    if let Err(error) = verve::messaging::fire_window_message(
        context,
        data,
        &source_origin.serialize(),
        Some(source_origin.clone()),
        source,
        Vec::new(),
    ) {
        verve::report(context, &error);
    }
}

/// Serializes and sends a cross-process `postMessage` to another frame in the same tab's
/// `FrameTree` (either a child OOPIF or an ancestor frame).
pub(crate) fn post_remote_frame_message(
    context: &mut Context,
    target: crate::RemoteFrameTarget,
    args: &[JsValue],
) -> JsResult<()> {
    if args.is_empty() {
        return Err(type_error(
            "Failed to execute 'postMessage' on 'Window': 1 argument required, but only 0 present.",
        ));
    }
    let (wanted, transfer) = messages::options(args, context)?;
    let checked = messages::check_origin(context, &wanted)?;
    if !transfer.is_undefined() {
        let list = verve::native::list_from(&transfer, context)?;
        if !list.is_empty() {
            return Err(super::dom_error(
                context,
                "Failed to execute 'postMessage' on 'Window': Transferring objects across processes is not supported.",
                "DataCloneError",
            ));
        }
    }
    let cloned = Cloned::from_value(&arg(args, 0), context)?;
    let payload = cloned.to_bytes().map_err(|_| {
        super::dom_error(
            context,
            "The message could not be serialized for cross-frame postMessage.",
            "DataCloneError",
        )
    })?;
    let sender_doc = super::frames::window_document(context);
    let (bridge, resolved_target) = {
        let state = shared(context);
        let state = state.borrow();
        let resolved = match checked {
            Some(origin) if origin == "/" => Some(state.document_origin(sender_doc)),
            other => other,
        };
        (state.frame_bridge.clone(), resolved)
    };
    if let Some(bridge) = bridge {
        bridge.post_message(target, resolved_target, payload);
    }
    Ok(())
}

/// Dispatches an incoming host-verified cross-process frame `MessageEvent` on the top-level
/// window of this document, binding `event.source` to the exact `WindowProxy` (`iframe.contentWindow`
/// or `window.parent`/`window.top`).
pub(crate) fn dispatch_remote_frame_message(
    context: &mut Context,
    source: crate::RemoteFrameSource,
    source_origin: &OriginValue,
    target_origin: Option<&str>,
    payload: &[u8],
) {
    let current_origin = {
        let state = shared(context);
        let state = state.borrow();
        state.document_origin(state.dom.document)
    };
    if let Some(wanted) = target_origin
        && (wanted != current_origin || current_origin == "null")
    {
        let message = format!(
            "Failed to execute 'postMessage' on 'DOMWindow': The target origin provided ('{wanted}') does not match the recipient window's origin ('{current_origin}')."
        );
        verve::console_line(context, verve::Level::Error, message);
        return;
    }
    let Ok(cloned) = Cloned::from_bytes(payload) else {
        return;
    };
    let Ok(data) = cloned.to_value(context) else {
        return;
    };
    let source_proxy: JsValue = match source {
        crate::RemoteFrameSource::Child(owner_node) => {
            super::window_proxy::proxy(context, super::window_proxy::Browsing::Frame(owner_node))
                .into()
        }
        crate::RemoteFrameSource::Frame(token) => {
            super::window_proxy::proxy(context, super::window_proxy::Browsing::Remote(token)).into()
        }
    };
    if let Err(error) = verve::messaging::fire_window_message(
        context,
        data,
        &source_origin.serialize(),
        Some(source_origin.clone()),
        source_proxy,
        Vec::new(),
    ) {
        verve::report(context, &error);
    }
}

pub(crate) fn set_window_bridge(
    state: &crate::state::Shared,
    bridge: Option<Arc<dyn RemoteWindowBridge>>,
) {
    state.borrow_mut().window_bridge = bridge;
}

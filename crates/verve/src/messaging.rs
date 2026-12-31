//! Messages within the realm: `MessageChannel` and its two `MessagePort`s, `BroadcastChannel`
//! — and the permissioned native `WebSocket` transport.
//!
//! A message is copied as `structuredClone` copies it, and heard as a task of its own: on the
//! runtime's clock, at the next [`crate::Runtime::run_due`], as a page hears it after the
//! script that sent it has finished. Bundles schedule work this way — React's scheduler posts
//! itself a message to yield — so it is a timer, not a microtask, that delivers it.
//!
//! `WebSocket` uses the realm's HTTP/TLS reactor when outbound access is granted. Without a
//! matching capability it retains the original asynchronous `error`, then `close` (1006),
//! refusal. The host's `requestUrl` remains independent of these capabilities.

mod broadcast;
mod remote;

use std::sync::Arc;

use boa_engine::{
    Context, JsObject, JsResult, JsValue,
    heap::{HeapBox, HeapObj, HeapRefCell, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
};

use boa_heap::Trace;

use crate::clone::Cloned;
use crate::dom_events::{
    Kind, TargetData, dispatch, dom, dom_exception_error, handler_accessors, new_event_of,
    set_handler, web_class, with_target,
};
use crate::native::{arg, arg_text, closure, get, hidden, js_text, object, type_error};
#[cfg(feature = "websocket")]
use crate::{dom_events::new_event, native::text_of};
pub(crate) use broadcast::{BroadcastHub, next_isolate_id};
pub use broadcast::{BroadcastRelay, RealmActiveCheck, set_realm_active_check};
pub use remote::{PortEnd, PortEvent, remote_port_pair};

/// The classes, and the broadcast channels open in this realm.
#[derive(Trace)]
pub(crate) struct Messaging {
    pub(crate) message_channel: HeapObj,
    pub(crate) message_port: HeapObj,
    port_proto: HeapObj,
    pub(crate) broadcast_channel: HeapObj,
    #[cfg(feature = "websocket")]
    pub(crate) websocket: HeapObj,
    channels: HeapRefCell<Vec<(u64, HeapObj)>>,
    /// The ports driven by an end that lives in another isolate; see [`adopt_port`].
    remotes: HeapRefCell<Vec<(HeapObj, PortEnd)>>,
}

pub(crate) fn make_classes(
    context: &mut Context,
    event_target: &JsObject,
    event_target_proto: &JsObject,
) -> JsResult<Messaging> {
    let parent = Some((event_target, event_target_proto));
    let (message_port, port_proto) = web_class(
        context,
        "MessagePort",
        0,
        crate::dom_events::illegal,
        parent,
        PORT_METHODS,
        &[],
    )?;
    handler_accessors(context, &port_proto, &["messageerror"])?;
    // Setting `onmessage` starts the port, as in a page.
    let get_handler = crate::native::function(context, "get onmessage", 0, |this, _, _| {
        crate::dom_events::handler_of(this, "message")
    });
    let set = crate::native::function(context, "set onmessage", 1, |this, args, cx| {
        set_handler(this, "message", arg(args, 0), cx)?;
        start_port(this, cx)?;
        Ok(JsValue::undefined())
    });
    port_proto.define_property_or_throw(
        js_string!("onmessage"),
        boa_engine::property::PropertyDescriptor::builder()
            .get(get_handler)
            .set(set)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    let (message_channel, _) = web_class(
        context,
        "MessageChannel",
        0,
        |prototype, _, cx| {
            let port_proto = dom(cx)?.messaging.port_proto.to_js_object();
            let (one, two) = (new_port(&port_proto, cx), new_port(&port_proto, cx));
            entangle(&one, &two)?;
            entangle(&two, &one)?;
            let channel = object(cx);
            channel.set_prototype_in(Some(prototype.clone()), cx.heap_mut());
            hidden(&channel, js_string!("__port1"), one, cx)?;
            hidden(&channel, js_string!("__port2"), two, cx)?;
            Ok(channel)
        },
        None,
        &[],
        &[
            ("port1", |this, _, cx| get(this, "__port1", cx), None),
            ("port2", |this, _, cx| get(this, "__port2", cx), None),
        ],
    )?;
    let (broadcast_channel, channel_proto) = web_class(
        context,
        "BroadcastChannel",
        1,
        make_channel,
        parent,
        CHANNEL_METHODS,
        CHANNEL_ACCESSORS,
    )?;
    handler_accessors(context, &channel_proto, &["message", "messageerror"])?;
    #[cfg(feature = "websocket")]
    let (websocket, socket_proto) = web_class(
        context,
        "WebSocket",
        1,
        make_socket,
        parent,
        SOCKET_METHODS,
        SOCKET_ACCESSORS,
    )?;
    #[cfg(feature = "websocket")]
    handler_accessors(
        context,
        &socket_proto,
        &["open", "message", "error", "close"],
    )?;
    #[cfg(feature = "websocket")]
    for target in [&websocket, &socket_proto] {
        for (name, value) in [
            ("CONNECTING", 0),
            ("OPEN", 1),
            ("CLOSING", 2),
            ("CLOSED", 3),
        ] {
            target.define_property_or_throw(
                boa_engine::JsString::from(name),
                boa_engine::property::PropertyDescriptor::builder()
                    .value(value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(Messaging {
        message_channel: HeapObj::from_js_object(message_channel),
        message_port: HeapObj::from_js_object(message_port),
        port_proto: HeapObj::from_js_object(port_proto),
        broadcast_channel: HeapObj::from_js_object(broadcast_channel),
        #[cfg(feature = "websocket")]
        websocket: HeapObj::from_js_object(websocket),
        channels: HeapRefCell::new(Vec::new()),
        remotes: HeapRefCell::new(Vec::new()),
    })
}

// ─── MessagePort ────────────────────────────────────────────────────────────────────────────

pub(crate) fn frozen_ports(ports: Vec<JsObject>, context: &mut Context) -> JsValue {
    let arr = crate::native::array(context, ports.into_iter().map(JsValue::from).collect());
    if let Some(obj) = arr.as_object() {
        let _ = obj.set_integrity_level(boa_engine::object::IntegrityLevel::Frozen, context);
    }
    arr
}

fn make_trusted_message_event(
    context: &mut Context,
    data: JsValue,
    origin: &str,
    origin_value: Option<crate::origin::OriginValue>,
    source: JsValue,
    ports: JsValue,
) -> JsResult<JsObject> {
    let class = dom(context)?.message_event.to_js_object();
    let ports = if ports.is_undefined() {
        frozen_ports(Vec::new(), context)
    } else {
        ports
    };
    let fields = [
        ("origin", js_text(origin)),
        ("source", source),
        ("ports", ports),
    ];
    let event = new_event_of(context, &class, "message", &fields)?;
    crate::dom_events::set_event_field(&event, "data", data);
    crate::dom_events::set_event_trusted(&event, true);
    if let Some(origin_value) = origin_value {
        crate::dom_events::set_event_origin(&event, origin_value);
    }
    Ok(event)
}

fn new_port(proto: &JsObject, context: &mut Context) -> JsObject {
    let data = TargetData::new(
        Kind::Port {
            other: None,
            started: false,
            closed: false,
            detached: false,
            world: crate::world::current_world(context),
            transferred_to: None,
            queue: std::collections::VecDeque::new(),
        },
        context.heap_mut(),
    );
    JsObject::from_proto_and_data_in(proto.clone(), data, context.heap_mut())
}

/// Allocates a fresh `MessagePort` inside `target_world`.
pub(crate) fn make_port_in_world(
    target_world: crate::WorldId,
    context: &mut Context,
) -> JsResult<JsObject> {
    if target_world == crate::world::current_world(context) {
        let proto = dom(context)?.messaging.port_proto.to_js_object();
        return Ok(new_port(&proto, context));
    }
    crate::world::in_world(context, target_world, |cx| {
        let proto = dom(cx)?.messaging.port_proto.to_js_object();
        Ok(new_port(&proto, cx))
    })
}

/// Whether `port` has already been detached by a transfer.
pub(crate) fn is_port_detached(port: &JsObject) -> bool {
    port.downcast_ref::<TargetData>()
        .is_some_and(|data| match &*data.kind.borrow() {
            Kind::Port { detached, .. } => *detached,
            _ => false,
        })
}

fn port_world(port: &JsObject) -> crate::WorldId {
    port.downcast_ref::<TargetData>()
        .and_then(|data| match &*data.kind.borrow() {
            Kind::Port { world, .. } => Some(*world),
            _ => None,
        })
        .unwrap_or(crate::MAIN_WORLD)
}

/// Follows any in-isolate transfer chain from `port` to the active replacement port.
fn resolve_transferred(port: &JsObject) -> JsObject {
    let mut current = port.clone();
    for _ in 0..1024 {
        let next =
            current
                .downcast_ref::<TargetData>()
                .and_then(|data| match &*data.kind.borrow() {
                    Kind::Port { transferred_to, .. } => {
                        transferred_to.as_ref().map(HeapObj::to_js_object)
                    }
                    _ => None,
                });
        match next {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

/// Atomically transfers `old_port`'s entanglement, pending queue, and any remote [`PortEnd`]
/// onto `new_port`, marking `old_port` detached and forwarding in-flight messages to `new_port`.
pub(crate) fn complete_port_transfer(
    old_port: &JsObject,
    new_port: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    let (old_world, peer, queued) = with_target(&old_port.clone().into(), |data| match &mut *data
        .kind
        .borrow_mut()
    {
        Kind::Port {
            other,
            detached,
            world,
            transferred_to,
            queue,
            ..
        } => {
            *detached = true;
            *transferred_to = Some(HeapObj::from_js_object(new_port.clone()));
            (*world, other.take(), std::mem::take(queue))
        }
        _ => (crate::MAIN_WORLD, None, std::collections::VecDeque::new()),
    })?;
    let new_world = port_world(new_port);
    with_target(&new_port.clone().into(), |data| {
        if let Kind::Port { queue, .. } = &mut *data.kind.borrow_mut() {
            queue.extend(queued);
        }
    })?;
    let remote = if old_world == crate::world::current_world(context) {
        take_end(&old_port.clone().into(), context)
    } else {
        crate::world::in_world(context, old_world, |cx| {
            take_end(&old_port.clone().into(), cx)
        })
    };
    if let Some(end) = remote {
        if new_world == crate::world::current_world(context) {
            attach(new_port, end, context)?;
        } else {
            crate::world::in_world(context, new_world, |cx| attach(new_port, end, cx))?;
        }
        return Ok(());
    }
    if let Some(peer) = peer {
        let peer_obj = peer.to_js_object();
        entangle(new_port, &peer_obj)?;
        entangle(&peer_obj, new_port)?;
    }
    Ok(())
}

fn entangle(port: &JsObject, with: &JsObject) -> JsResult<()> {
    with_target(&port.clone().into(), |data| {
        if let Kind::Port { other, .. } = &mut *data.kind.borrow_mut() {
            *other = Some(HeapObj::from_js_object(with.clone()));
        }
    })
}

/// Parses `MessagePort.postMessage`'s second argument (`sequence<object>` or
/// `StructuredSerializeOptions { transfer }`) per WebIDL.
fn parse_port_transfer(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    if value.is_null_or_undefined() {
        return Ok(Vec::new());
    }
    let Some(obj) = value.as_object() else {
        return Err(type_error(
            "Failed to execute 'postMessage' on 'MessagePort': parameter 2 is not of type 'StructuredSerializeOptions'.",
        ));
    };
    let iter = obj.get(boa_engine::JsSymbol::iterator(), context)?;
    if !iter.is_null_or_undefined() {
        return crate::dom_events::iterate_sequence(value, context);
    }
    let transfer = obj.get(js_string!("transfer"), context)?;
    if transfer.is_undefined() {
        return Ok(Vec::new());
    }
    crate::dom_events::iterate_sequence(&transfer, context)
}

/// Dispatches the single oldest queued message from `port`'s FIFO port message queue (following
/// any transfer chain) as a task of its own.
fn drain_one(
    _: &JsValue,
    _: &[JsValue],
    port: &HeapObj,
    context: &mut Context,
) -> JsResult<JsValue> {
    let port = resolve_transferred(&port.to_js_object());
    let target_world = port_world(&port);
    let dispatch_here = |cx: &mut Context| -> JsResult<()> {
        let next = with_target(&port.clone().into(), |target| {
            match &mut *target.kind.borrow_mut() {
                Kind::Port {
                    closed: false,
                    detached: false,
                    started: true,
                    queue,
                    ..
                } => queue.pop_front(),
                _ => None,
            }
        })?;
        if let Some((data, ports)) = next {
            let event = make_trusted_message_event(
                cx,
                data.into_js_value(),
                "",
                None,
                JsValue::null(),
                ports.into_js_value(),
            )?;
            dispatch(&port, &event, cx)?;
        }
        Ok(())
    };
    if target_world == crate::world::current_world(context) {
        dispatch_here(context)?;
    } else {
        crate::world::in_world(context, target_world, dispatch_here)?;
    }
    Ok(JsValue::undefined())
}

fn schedule_drain(context: &mut Context, port: &JsObject) {
    let fire = closure(
        context,
        "",
        0,
        drain_one,
        HeapObj::from_js_object(port.clone()),
    );
    crate::set_timeout(context, fire.into(), 0., false, Vec::new());
}

/// Appends `(data, ports)` to `port`'s FIFO message queue and, if `port` is already started,
/// schedules one task to drain the next message in order.
fn enqueue_port(
    context: &mut Context,
    port: &JsObject,
    data: JsValue,
    ports: JsValue,
) -> JsResult<()> {
    let port = resolve_transferred(port);
    let started = with_target(&port.clone().into(), |target| {
        match &mut *target.kind.borrow_mut() {
            Kind::Port { closed: true, .. } | Kind::Port { detached: true, .. } => false,
            Kind::Port { started, queue, .. } => {
                queue.push_back((HeapVal::from_js_value(data), HeapVal::from_js_value(ports)));
                *started
            }
            _ => false,
        }
    })?;
    if started {
        schedule_drain(context, &port);
    }
    Ok(())
}

fn start_port(this: &JsValue, context: &mut Context) -> JsResult<()> {
    let pending = with_target(this, |data| match &mut *data.kind.borrow_mut() {
        Kind::Port { started, queue, .. } if !*started => {
            *started = true;
            queue.len()
        }
        _ => 0,
    })?;
    if pending > 0 {
        let port = this.as_object().expect("a port");
        for _ in 0..pending {
            schedule_drain(context, &port);
        }
    }
    Ok(())
}

const PORT_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("postMessage", 2, |this, args, cx| {
        if args.is_empty() {
            return Err(type_error(
                "Failed to execute 'postMessage' on 'MessagePort': 1 argument required, but only 0 present.",
            ));
        }
        let me = this
            .as_object()
            .ok_or_else(|| type_error("Illegal invocation"))?;
        let (closed_or_detached, peer) = with_target(this, |data| match &*data.kind.borrow() {
            Kind::Port {
                other,
                closed,
                detached,
                ..
            } => Ok((
                *closed || *detached,
                other.as_ref().map(HeapObj::to_js_object),
            )),
            _ => Err(type_error("Illegal invocation")),
        })??;
        let transfer_items = parse_port_transfer(&arg(args, 1), cx)?;
        if post_remote(this, &arg(args, 0), &transfer_items, cx)? {
            return Ok(JsValue::undefined());
        }
        let doomed = peer.as_ref().is_some_and(|p| {
            transfer_items
                .iter()
                .filter_map(JsValue::as_object)
                .any(|item| JsObject::equals(&item, p))
        });
        let target_world = match &peer {
            Some(p) if !closed_or_detached && !doomed => port_world(p),
            _ => crate::world::current_world(cx),
        };
        let (data, new_ports) = crate::web::structured_clone_transfer(
            &arg(args, 0),
            &transfer_items,
            target_world,
            Some(&me),
            cx,
        )?;
        if !closed_or_detached
            && !doomed
            && let Some(peer) = peer
        {
            let ports = if target_world == crate::world::current_world(cx) {
                frozen_ports(new_ports, cx)
            } else {
                crate::world::in_world(cx, target_world, |cx| frozen_ports(new_ports, cx))
            };
            enqueue_port(cx, &peer, data, ports)?;
        }
        Ok(JsValue::undefined())
    }),
    ("start", 0, |this, _, cx| {
        start_port(this, cx)?;
        Ok(JsValue::undefined())
    }),
    ("close", 0, |this, _, cx| {
        let other = with_target(this, |data| match &mut *data.kind.borrow_mut() {
            Kind::Port { other, closed, .. } => {
                *closed = true;
                other.take().map(HeapObj::into_js_object)
            }
            _ => None,
        })?;
        with_end(this, cx, PortEnd::close);
        if let Some(other) = other {
            with_target(&other.into(), |data| {
                if let Kind::Port { other, .. } = &mut *data.kind.borrow_mut() {
                    *other = None;
                }
            })?;
        }
        Ok(JsValue::undefined())
    }),
];

// ─── A window's messages ────────────────────────────────────────────────────────────────────

/// What `window.postMessage` sends, made now in the running realm (the window posted to): a copy
/// of `message` with `transfer` (a transfer list, or `undefined`) moved, as `structuredClone`
/// makes it, and the `MessagePort`s that list moves with it, for the event's `ports`.
///
/// # Errors
///
/// A `DataCloneError` for what cannot be copied or moved, and what reading `transfer` threw.
pub fn window_message(
    message: &JsValue,
    transfer: &JsValue,
    context: &mut Context,
) -> JsResult<(JsValue, Vec<JsObject>)> {
    let target = crate::world::current_world(context);
    window_message_for_world(message, transfer, target, context)
}

/// Like [`window_message`], running transfer-list validation in the caller's (current) realm and
/// producing the cloned value and replacement `MessagePort`s inside `target_world`.
///
/// # Errors
///
/// `TypeError` for a non-iterable transfer list, or `DataCloneError` for untransferable/unclonable
/// values.
pub fn window_message_for_world(
    message: &JsValue,
    transfer: &JsValue,
    target_world: crate::WorldId,
    context: &mut Context,
) -> JsResult<(JsValue, Vec<JsObject>)> {
    let list = if transfer.is_undefined() {
        Vec::new()
    } else {
        crate::dom_events::iterate_sequence(transfer, context)?
    };
    crate::web::structured_clone_transfer(message, &list, target_world, None, context)
}

/// Fires `message` at the running realm's window: a `MessageEvent` of the realm's own class with
/// `data`, `origin`, `source` and `ports`, as HTML's "window post message steps" end.
///
/// # Errors
///
/// What making the event threw; a listener's error is reported, not thrown.
pub fn fire_window_message(
    context: &mut Context,
    data: JsValue,
    origin: &str,
    origin_value: Option<crate::origin::OriginValue>,
    source: JsValue,
    ports: Vec<JsObject>,
) -> JsResult<()> {
    let ports = frozen_ports(ports, context);
    let event = make_trusted_message_event(context, data, origin, origin_value, source, ports)?;
    let window: JsValue = context.global_object().into();
    crate::dom_events::dispatch_value(&window, &event, context)?;
    Ok(())
}

// ─── Ports whose other end is in another isolate ────────────────────────────────────────────

/// A `MessagePort` in this realm driven by `end`: the way a page holds one half of a channel
/// whose other half is in the main process. What the other end sends is heard on the host's
/// beat ([`crate::Runtime::run_workers`]), each message as an event of its own with the
/// microtasks it leaves behind; the realm's waker is what the other end calls when one arrives.
///
/// # Errors
///
/// The realm's classes could not be made.
pub fn adopt_port(end: PortEnd, context: &mut Context) -> JsResult<JsValue> {
    let proto = dom(context)?.messaging.port_proto.to_js_object();
    let port = new_port(&proto, context);
    attach(&port, end, context)?;
    Ok(port.into())
}

/// Has `port` driven by the remote `end`.
fn attach(port: &JsObject, end: PortEnd, context: &mut Context) -> JsResult<()> {
    let wake = Arc::clone(&crate::shared(context).wake);
    end.set_waker(Arc::new(move || wake.wake()));
    let dom = dom(context)?;
    dom.messaging
        .remotes
        .borrow_mut()
        .push((HeapObj::from_js_object(port.clone()), end));
    dom.mark_dirty();
    Ok(())
}

/// Runs `use_end` on the remote end driving `port`, if one does.
fn with_end<T>(
    port: &JsValue,
    context: &mut Context,
    use_end: impl FnOnce(&PortEnd) -> T,
) -> Option<T> {
    let object = port.as_object()?;
    let messaging = &dom(context).ok()?.messaging;
    let remotes = messaging.remotes.borrow();
    let (_, end) = remotes
        .iter()
        .find(|(driven, _)| driven.equals_js_object(&object))?;
    Some(use_end(end))
}

/// The remote end that drove `port`, if one did, now taken from it.
fn take_end(port: &JsValue, context: &mut Context) -> Option<PortEnd> {
    let object = port.as_object()?;
    let messaging = &dom(context).ok()?.messaging;
    let mut remotes = messaging.remotes.borrow_mut();
    let at = remotes
        .iter()
        .position(|(driven, _)| driven.equals_js_object(&object))?;
    Some(remotes.remove(at).1)
}

/// Takes the `MessagePort` `port` out of this realm to send it to another isolate, and answers
/// the end that carries it there; the port is closed from now on, as a transferred one is. A
/// port driven by a remote end gives that end up. One that is half of a channel in this realm
/// is cut from it: its partner becomes driven by a new remote pair's other end, and the answer
/// is this one.
///
/// # Errors
///
/// `port` is not a `MessagePort`, or was transferred or closed already (`DataCloneError`).
pub fn release_port(port: &JsValue, context: &mut Context) -> JsResult<PortEnd> {
    if !port
        .as_object()
        .is_some_and(|o| crate::dom_events::is_port(&o))
    {
        return Err(type_error("Value is not a MessagePort"));
    }
    let open = with_target(port, |data| match &mut *data.kind.borrow_mut() {
        Kind::Port {
            closed,
            detached,
            other,
            ..
        } if !*detached && !*closed => {
            *closed = true;
            *detached = true;
            Some(other.take())
        }
        _ => None,
    })?;
    let Some(peer) = open else {
        return Err(dom_exception_error(
            context,
            "A MessagePort in the transfer list has already been transferred or closed.",
            "DataCloneError",
        ));
    };
    if let Some(held) = take_end(port, context) {
        return Ok(held);
    }
    let (kept, sent) = remote_port_pair();
    if let Some(peer) = peer {
        attach(&peer.to_js_object(), kept, context)?;
    }
    Ok(sent)
}

/// The first of `items` that cannot be given away with [`release_port`] — not a port, a port that
/// is closed or already given away, the port `except` is posting on, or one listed twice — and
/// why. A transfer list is checked whole before any port in it is taken, so one that is refused
/// leaves every port as it was.
fn unreleasable(items: &[JsValue], except: Option<&JsValue>) -> Option<(usize, &'static str)> {
    for (at, item) in items.iter().enumerate() {
        let Some(port) = item.as_object().filter(crate::dom_events::is_port) else {
            return Some((at, "does not have a transferable type"));
        };
        let open = with_target(item, |data| {
            matches!(
                &*data.kind.borrow(),
                Kind::Port {
                    closed: false,
                    detached: false,
                    ..
                }
            )
        });
        if !open.unwrap_or(false) {
            return Some((at, "has already been transferred or closed"));
        }
        if except
            .and_then(JsValue::as_object)
            .is_some_and(|me| JsObject::equals(&me, &port))
        {
            return Some((at, "is the port it is posted on"));
        }
        if items[..at]
            .iter()
            .filter_map(JsValue::as_object)
            .any(|earlier| JsObject::equals(&earlier, &port))
        {
            return Some((at, "is a duplicate of an earlier port"));
        }
    }
    None
}

/// Whether every one of `items` can be given away with [`release_port`] together: all ports, open,
/// and no port twice.
pub fn can_release(items: &[JsValue]) -> bool {
    unreleasable(items, None).is_none()
}

/// `postMessage` on a port driven by a remote end: the message cloned out and sent with the
/// ports of the transfer list. `false` when the port is not one.
fn post_remote(
    this: &JsValue,
    message: &JsValue,
    items: &[JsValue],
    context: &mut Context,
) -> JsResult<bool> {
    if with_end(this, context, |_| ()).is_none() {
        return Ok(false);
    }
    let data = Cloned::from_value(message, context)?;
    if let Some((at, why)) = unreleasable(items, Some(this)) {
        let message = format!("Value at index {at} {why}.");
        return Err(dom_exception_error(context, &message, "DataCloneError"));
    }
    let mut ports = Vec::new();
    for item in items {
        ports.push(release_port(item, context)?);
    }
    with_end(this, context, |end| end.send(data, ports));
    Ok(true)
}

/// Whether any port of this realm is driven by a remote end, or a cross-isolate broadcast waits.
pub(crate) fn active(context: &Context) -> bool {
    has_pending(context)
        || crate::world::every_world::<HeapBox<crate::dom_events::Dom>>(context)
            .iter()
            .any(|dom| !dom.messaging.remotes.borrow().is_empty())
}

pub(crate) fn has_external_channels(context: &Context) -> bool {
    has_pending(context)
        || crate::world::every_world::<HeapBox<crate::dom_events::Dom>>(context)
            .iter()
            .any(|dom| {
                !dom.messaging.remotes.borrow().is_empty()
                    || !dom.messaging.channels.borrow().is_empty()
            })
}

/// Whether a cross-isolate broadcast message is queued for this isolate right now.
pub(crate) fn has_pending(context: &Context) -> bool {
    let state = crate::shared(context);
    state.broadcast.borrow().has_pending(state.isolate_id)
}

/// Hears what remote port ends and cross-isolate `BroadcastChannel`s sent to this isolate.
/// Answers whether any message came.
pub(crate) fn poll(context: &mut Context) -> bool {
    let mut any = false;
    for world in crate::world::live_worlds(context) {
        any |= crate::world::in_world(context, world, poll_world);
    }
    any |= poll_broadcasts(context);
    any
}

/// [`poll`] for the ports of the world that is running.
fn poll_world(context: &mut Context) -> bool {
    let Some(dom) = crate::world::realm_data::<HeapBox<crate::dom_events::Dom>>(context) else {
        return false;
    };
    let mut heard = Vec::new();
    dom.messaging.remotes.borrow_mut().retain(|(port, end)| {
        while let Some(event) = end.receive() {
            let closed = matches!(event, PortEvent::Closed);
            heard.push((port.to_js_object(), event));
            if closed {
                return false;
            }
        }
        !end.is_closed()
    });
    let any = !heard.is_empty();
    for (port, event) in heard {
        match event {
            PortEvent::Message(data, ends) => hear(&port, &data, ends, context),
            PortEvent::Closed => close_port(&port),
        }
    }
    any
}

/// Delivers queued cross-isolate `BroadcastChannel` messages to this isolate's worlds.
fn poll_broadcasts(context: &mut Context) -> bool {
    let pending = {
        let state = crate::shared(context);
        state.broadcast.borrow().drain_for(state.isolate_id)
    };
    if pending.is_empty() {
        return false;
    }
    let live = crate::world::live_worlds(context);
    for (channel_id, world, msg) in pending {
        if !live.contains(&world) {
            continue;
        }
        crate::world::in_world(context, world, |cx| {
            let Some(channel) = find_channel(cx, channel_id) else {
                return;
            };
            if let Err(error) = dispatch_broadcast(&channel, &msg.data, &msg.origin, cx) {
                crate::report(cx, &error);
            }
            let _ = cx.run_jobs();
        });
    }
    true
}

/// The other end closed: nothing comes through this port again.
fn close_port(port: &JsObject) {
    with_target(&port.clone().into(), |data| {
        if let Kind::Port { closed, .. } = &mut *data.kind.borrow_mut() {
            *closed = true;
        }
    })
    .expect("a port is an event target");
}

/// `data` and the ports that came with it, heard on `port`.
fn hear(port: &JsObject, data: &Cloned, ends: Vec<PortEnd>, context: &mut Context) {
    let heard = (|| {
        let data = data.to_value(context)?;
        let mut ports = Vec::new();
        for end in ends {
            if let Some(obj) = adopt_port(end, context)?.as_object() {
                ports.push(obj);
            }
        }
        let ports = frozen_ports(ports, context);
        let port = resolve_transferred(port);
        let ready = with_target(&port.clone().into(), |target| {
            match &mut *target.kind.borrow_mut() {
                Kind::Port { closed: true, .. } | Kind::Port { detached: true, .. } => false,
                Kind::Port {
                    started: false,
                    queue,
                    ..
                } => {
                    queue.push_back((
                        HeapVal::from_js_value(data.clone()),
                        HeapVal::from_js_value(ports.clone()),
                    ));
                    false
                }
                Kind::Port {
                    started: true,
                    queue,
                    ..
                } if !queue.is_empty() => {
                    queue.push_back((
                        HeapVal::from_js_value(data.clone()),
                        HeapVal::from_js_value(ports.clone()),
                    ));
                    schedule_drain(context, &port);
                    false
                }
                _ => true,
            }
        })?;
        if ready {
            let event =
                make_trusted_message_event(context, data, "", None, JsValue::null(), ports)?;
            dispatch(&port, &event, context)?;
        }
        Ok::<(), boa_engine::JsError>(())
    })();
    if let Err(error) = heard {
        crate::report(context, &error);
    }
    // The microtasks the message left, as `Runtime::run_microtasks` runs them: the job executor
    // reports a job that threw itself, so there is no error left to do anything with.
    let _ = context.run_jobs();
}

// ─── BroadcastChannel ───────────────────────────────────────────────────────────────────────

fn broadcast_origin(context: &mut Context) -> crate::origin::OriginValue {
    crate::origin::current_origin(context).unwrap_or(crate::origin::OriginValue::Opaque(0))
}

fn find_channel(context: &Context, id: u64) -> Option<JsObject> {
    let dom = crate::world::realm_data::<HeapBox<crate::dom_events::Dom>>(context)?;
    dom.messaging
        .channels
        .borrow()
        .iter()
        .find(|(cid, _)| *cid == id)
        .map(|(_, obj)| obj.to_js_object())
}

fn make_channel(
    prototype: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsObject> {
    if args.is_empty() {
        return Err(type_error(
            "Failed to construct 'BroadcastChannel': 1 argument required, but only 0 present.",
        ));
    }
    let name = arg_text(args, 0, context)?;
    let origin = broadcast_origin(context);
    let world = crate::world::current_world(context);
    let id = {
        let state = crate::shared(context);
        state.broadcast.borrow().register(
            name.clone(),
            origin,
            state.isolate_id,
            world,
            Arc::clone(&state.wake),
        )
    };
    let data = TargetData::new(
        Kind::Channel {
            id,
            name,
            closed: false,
        },
        context.heap_mut(),
    );
    let channel = JsObject::from_proto_and_data_in(prototype.clone(), data, context.heap_mut());
    let dom = dom(context)?;
    dom.messaging
        .channels
        .borrow_mut()
        .push((id, HeapObj::from_js_object(channel.clone())));
    dom.mark_dirty();
    Ok(channel)
}

fn channel_state(this: &JsValue) -> JsResult<(u64, String, bool)> {
    with_target(this, |data| match &*data.kind.borrow() {
        Kind::Channel { id, name, closed } => Ok((*id, name.clone(), *closed)),
        _ => Err(type_error("Illegal invocation")),
    })?
}

fn dispatch_broadcast(
    channel: &JsObject,
    data: &Cloned,
    origin: &crate::origin::OriginValue,
    context: &mut Context,
) -> JsResult<()> {
    if channel_state(&channel.clone().into())?.2 || !broadcast::is_realm_active(context) {
        return Ok(());
    }
    let value = data.to_value(context)?;
    let origin_text = origin.serialize();
    let ports = frozen_ports(Vec::new(), context);
    let event = make_trusted_message_event(
        context,
        value,
        &origin_text,
        Some(origin.clone()),
        JsValue::null(),
        ports,
    )?;
    dispatch(channel, &event, context)?;
    Ok(())
}

#[derive(Clone, Trace)]
struct LocalBroadcast {
    channel: HeapObj,
    #[boa_heap(ignore)]
    world: crate::WorldId,
    #[boa_heap(ignore)]
    data: Cloned,
    #[boa_heap(ignore)]
    origin: crate::origin::OriginValue,
}

fn deliver_broadcast(
    _: &JsValue,
    _: &[JsValue],
    local: &LocalBroadcast,
    context: &mut Context,
) -> JsResult<JsValue> {
    let channel = local.channel.to_js_object();
    if local.world == crate::world::current_world(context) {
        dispatch_broadcast(&channel, &local.data, &local.origin, context)?;
    } else if crate::world::live_worlds(context).contains(&local.world) {
        crate::world::in_world(context, local.world, |cx| {
            dispatch_broadcast(&channel, &local.data, &local.origin, cx)
        })?;
    }
    Ok(JsValue::undefined())
}

const CHANNEL_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("postMessage", 1, |this, args, cx| {
        let (id, name, closed) = channel_state(this)?;
        if args.is_empty() {
            return Err(type_error(
                "Failed to execute 'postMessage' on 'BroadcastChannel': 1 argument required, but only 0 present.",
            ));
        }
        if closed {
            return Err(dom_exception_error(
                cx,
                "Failed to execute 'postMessage' on 'BroadcastChannel': Channel is closed",
                "InvalidStateError",
            ));
        }
        let cloned = Cloned::from_value(&arg(args, 0), cx)?;
        if !broadcast::is_realm_active(cx) {
            return Ok(JsValue::undefined());
        }
        let origin = broadcast_origin(cx);
        let local_targets = {
            let state = crate::shared(cx);
            state
                .broadcast
                .borrow()
                .post(id, &name, &origin, state.isolate_id, cloned.clone())
        };
        let here = crate::world::current_world(cx);
        let live = crate::world::live_worlds(cx);
        for (target_id, target_world) in local_targets {
            if !live.contains(&target_world) {
                continue;
            }
            let channel = if target_world == here {
                find_channel(cx, target_id)
            } else {
                crate::world::in_world(cx, target_world, |cx| find_channel(cx, target_id))
            };
            let Some(channel) = channel else {
                continue;
            };
            let payload = LocalBroadcast {
                channel: HeapObj::from_js_object(channel),
                world: target_world,
                data: cloned.clone(),
                origin: origin.clone(),
            };
            let fire = closure(cx, "", 0, deliver_broadcast, payload);
            crate::set_timeout(cx, fire.into(), 0., false, Vec::new());
        }
        Ok(JsValue::undefined())
    }),
    ("close", 0, |this, _, cx| {
        let id = with_target(this, |data| match &mut *data.kind.borrow_mut() {
            Kind::Channel { id, closed, .. } => {
                *closed = true;
                Some(*id)
            }
            _ => None,
        })?;
        if let Some(id) = id {
            crate::shared(cx).broadcast.borrow().unregister(id);
            dom(cx)?
                .messaging
                .channels
                .borrow_mut()
                .retain(|(cid, _)| *cid != id);
        }
        Ok(JsValue::undefined())
    }),
];

const CHANNEL_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[(
    "name",
    |this, _, _| Ok(js_text(&channel_state(this)?.1)),
    None,
)];

// ─── WebSocket ──────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "websocket")]
fn make_socket(
    prototype: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsObject> {
    if args.is_empty() {
        return Err(type_error(
            "Failed to construct 'WebSocket': 1 argument required, but only 0 present.",
        ));
    }
    let given = arg_text(args, 0, context)?;
    let mut url = url::Url::parse(&given).map_err(|_| {
        dom_exception_error(
            context,
            &format!("Failed to construct 'WebSocket': The URL '{given}' is invalid."),
            "SyntaxError",
        )
    })?;
    let scheme = url.scheme().to_owned();
    match scheme.as_str() {
        "ws" | "wss" => {}
        "http" => {
            let _ = url.set_scheme("ws");
        }
        "https" => {
            let _ = url.set_scheme("wss");
        }
        other => {
            return Err(dom_exception_error(
                context,
                &format!(
                    "Failed to construct 'WebSocket': The URL's scheme must be either 'http', 'https', 'ws', or 'wss'. '{other}:' is not allowed."
                ),
                "SyntaxError",
            ));
        }
    }
    if url.fragment().is_some() {
        return Err(dom_exception_error(
            context,
            &format!(
                "Failed to construct 'WebSocket': The URL contains a fragment identifier ('{}'). Fragment identifiers are not allowed in WebSocket URLs.",
                url.fragment().unwrap_or("")
            ),
            "SyntaxError",
        ));
    }
    let href = url.to_string();
    let data = TargetData::new(
        Kind::Socket {
            url: href.clone(),
            state: 0,
            binary_type: "blob".into(),
            buffered: 0.,
        },
        context.heap_mut(),
    );
    let socket = JsObject::from_proto_and_data_in(prototype.clone(), data, context.heap_mut());
    if crate::network::websocket::connect(&socket, &url, &arg(args, 1), context)? {
        return Ok(socket);
    }
    let fail = closure(
        context,
        "",
        0,
        fail_socket,
        HeapObj::from_js_object(socket.clone()),
    );
    crate::set_timeout(context, fail.into(), 0., false, Vec::new());
    Ok(socket)
}

/// The connection failing: `error`, then `close` with code 1006.
#[cfg(feature = "websocket")]
fn fail_socket(
    _: &JsValue,
    _: &[JsValue],
    socket: &HeapObj,
    context: &mut Context,
) -> JsResult<JsValue> {
    let socket = &socket.to_js_object();
    let url = with_target(&socket.clone().into(), |data| {
        match &mut *data.kind.borrow_mut() {
            Kind::Socket { state, url, .. } if *state != 3 => {
                *state = 3;
                Some(url.clone())
            }
            _ => None,
        }
    })?;
    let Some(url) = url else {
        return Ok(JsValue::undefined());
    };
    crate::console_line(
        context,
        crate::Level::Warn,
        format!(
            "WebSocket connection to '{url}' failed: this runtime does not open WebSocket connections"
        ),
    );
    let error = new_event(context, "error")?;
    dispatch(socket, &error, context)?;
    let class = dom(context)?.close_event.to_js_object();
    let close = new_event_of(
        context,
        &class,
        "close",
        &[
            ("code", 1006.into()),
            ("reason", js_text("")),
            ("wasClean", false.into()),
        ],
    )?;
    dispatch(socket, &close, context)?;
    Ok(JsValue::undefined())
}

#[cfg(feature = "websocket")]
pub(crate) fn socket_part<R>(
    this: &JsValue,
    f: impl FnOnce(&mut String, &mut u16, &mut String, &mut f64) -> R,
) -> JsResult<R> {
    with_target(this, |data| match &mut *data.kind.borrow_mut() {
        Kind::Socket {
            url,
            state,
            binary_type,
            buffered,
        } => Ok(f(url, state, binary_type, buffered)),
        _ => Err(type_error("Illegal invocation")),
    })?
}

#[cfg(feature = "websocket")]
const SOCKET_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("send", 1, |this, args, cx| {
        let state = socket_part(this, |_, state, _, _| *state)?;
        if state == 0 {
            return Err(dom_exception_error(
                cx,
                "Failed to execute 'send' on 'WebSocket': Still in CONNECTING state.",
                "InvalidStateError",
            ));
        }
        // Sent after closing: counted, as a browser counts it, and never sent.
        let data = arg(args, 0);
        if state == 1 && crate::network::websocket::send(this, &data, cx)? {
            return Ok(JsValue::undefined());
        }
        let size = match crate::encoding::bytes_of(&data, cx)? {
            Some(bytes) => bytes.len(),
            None => text_of(&data, cx)?.len(),
        };
        socket_part(this, |_, _, _, buffered| *buffered += size as f64)?;
        Ok(JsValue::undefined())
    }),
    ("close", 2, |this, args, cx| {
        let code = arg(args, 0);
        if !code.is_undefined() {
            let code = code.to_number(cx)?;
            if code != 1000. && !(3000. ..=4999.).contains(&code) {
                return Err(dom_exception_error(
                    cx,
                    &format!(
                        "Failed to execute 'close' on 'WebSocket': The close code must be either 1000, or between 3000 and 4999. {code} is neither."
                    ),
                    "InvalidAccessError",
                ));
            }
        }
        let reason = arg(args, 1);
        if !reason.is_undefined() && text_of(&reason, cx)?.len() > 123 {
            return Err(dom_exception_error(
                cx,
                "Failed to execute 'close' on 'WebSocket': The close reason must not be greater than 123 UTF-8 bytes.",
                "SyntaxError",
            ));
        }
        let close_code = arg(args, 0).as_number().unwrap_or(1000.) as u16;
        let close_reason = if reason.is_undefined() {
            String::new()
        } else {
            text_of(&reason, cx)?
        };
        if crate::network::websocket::close(this, close_code, close_reason, cx)? {
            return Ok(JsValue::undefined());
        }
        socket_part(this, |_, state, _, _| {
            if *state < 2 {
                *state = 2;
            }
        })?;
        Ok(JsValue::undefined())
    }),
];

#[cfg(feature = "websocket")]
const SOCKET_ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    (
        "url",
        |this, _, _| socket_part(this, |url, _, _, _| js_text(url)),
        None,
    ),
    (
        "readyState",
        |this, _, _| socket_part(this, |_, state, _, _| u32::from(*state).into()),
        None,
    ),
    (
        "protocol",
        |this, _, cx| {
            let value = get(this, "__wsProtocol", cx)?;
            Ok(if value.is_undefined() {
                js_text("")
            } else {
                value
            })
        },
        None,
    ),
    ("extensions", |_, _, _| Ok(js_text("")), None),
    (
        "bufferedAmount",
        |this, _, _| socket_part(this, |_, _, _, buffered| (*buffered).into()),
        None,
    ),
    (
        "binaryType",
        |this, _, _| socket_part(this, |_, _, kind, _| js_text(kind)),
        Some(|this, args, cx| {
            let kind = arg_text(args, 0, cx)?;
            if kind == "blob" || kind == "arraybuffer" {
                socket_part(this, |_, _, own, _| *own = kind)?;
            }
            Ok(JsValue::undefined())
        }),
    ),
];

// ─── Installing them ────────────────────────────────────────────────────────────────────────

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    let globals: &[(&str, crate::native::GlobalMaker)] = &[
        ("MessageChannel", |cx| {
            Ok(dom(cx)?.messaging.message_channel.to_js_object().into())
        }),
        ("MessagePort", |cx| {
            Ok(dom(cx)?.messaging.message_port.to_js_object().into())
        }),
        ("BroadcastChannel", |cx| {
            Ok(dom(cx)?.messaging.broadcast_channel.to_js_object().into())
        }),
        #[cfg(feature = "websocket")]
        ("WebSocket", |cx| {
            Ok(dom(cx)?.messaging.websocket.to_js_object().into())
        }),
    ];
    for (name, make) in globals {
        crate::native::lazy_global(context, name, *make)?;
    }
    Ok(())
}

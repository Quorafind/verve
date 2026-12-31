//! `window.postMessage` (`docs/frames.md`, step 4): HTML's "window post message steps" between
//! the page's windows. The window posted to is the realm whose method was called; the window
//! that posts is the realm that called it (`Context::caller_realm`). The message is copied at
//! once in the realm it goes to and heard there as a task of its own: its `origin` is the
//! poster's document's origin, its `source` the poster's window as the window posted to sees it
//! (the object its `contentWindow`, its `parent` or its own `window` is: a frame's `WindowProxy`,
//! see `window_proxy`). A `targetOrigin` other
//! than `*` is checked when the message arrives, against the origin the window has then: a
//! message meant for another origin is dropped, and the console names both origins.

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::{Context, JsResult, JsValue};
use boa_heap::Trace;
use verve::WorldId;
use verve::native::{arg, closure, get, text_of};

use super::dom_error;
use crate::dom::NodeId;
use crate::state::shared;

/// `postMessage` of the running realm's window, called by the realm that posts.
pub(super) fn post_message(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let target = verve::current_world(context);
    let sender = sender_world(context);
    post(context, target, sender, args)?;
    Ok(JsValue::undefined())
}

/// The world of the realm that called the running native function.
fn sender_world(context: &Context) -> WorldId {
    verve::caller_world(context)
}

/// `postMessage` of a window of another origin, called through its `WindowProxy`: posted to the
/// window of `target`, by the realm that called. A frame whose realm was never made, or that is
/// gone, has no listener to hear it, but what is posted is still read.
pub(super) fn post_across(
    context: &mut Context,
    target: Option<WorldId>,
    args: &[JsValue],
) -> JsResult<()> {
    let sender = sender_world(context);
    match target {
        Some(target) => post(context, target, sender, args),
        None => {
            if args.is_empty() {
                return Err(verve::native::type_error(
                    "Failed to execute 'postMessage' on 'Window': 1 argument required, but only 0 present.",
                ));
            }
            let (wanted, transfer) = options(args, context)?;
            check_origin(context, &wanted)?;
            let message = arg(args, 0);
            let _ = verve::messaging::window_message(&message, &transfer, context)?;
            Ok(())
        }
    }
}

/// What is posted, on its way: the copy of the message, who posted it, and the origin it is for
/// (`None` for any).
#[derive(Clone, Trace)]
struct Posted {
    data: HeapVal,
    origin: String,
    #[boa_heap(ignore)]
    origin_value: verve::origin::OriginValue,
    source: HeapVal,
    ports: Vec<HeapObj>,
    wanted: Option<String>,
    #[boa_heap(ignore)]
    from: NodeId,
}

/// Posts `args` (the message, then `targetOrigin` and `transfer`, or a dictionary of them) from
/// the window of the world `sender` to the window of the world `target`.
fn post(context: &mut Context, target: WorldId, sender: WorldId, args: &[JsValue]) -> JsResult<()> {
    if args.is_empty() {
        return Err(verve::native::type_error(
            "Failed to execute 'postMessage' on 'Window': 1 argument required, but only 0 present.",
        ));
    }
    let (wanted, transfer) = options(args, context)?;
    let checked = check_origin(context, &wanted)?;
    let message = arg(args, 0);
    let (data, ports) =
        verve::messaging::window_message_for_world(&message, &transfer, target, context)?;
    let from = window_document(context, sender);
    let to = window_document(context, target);
    let (origin, origin_value) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        (
            state.document_origin(from),
            state.document_origin_value(from),
        )
    };
    let wanted = match checked {
        Some(wanted) if wanted == "/" => Some(origin.clone()),
        wanted => wanted,
    };
    let source = super::window_proxy::seen_by(context, to, from);
    verve::in_world(context, target, |context| {
        let posted = Posted {
            data: HeapVal::from_js_value(data),
            origin,
            origin_value,
            source: HeapVal::from_js_value(source),
            ports: ports.into_iter().map(HeapObj::from).collect(),
            wanted,
            from,
        };
        let deliver = closure(context, "message", 0, deliver, posted);
        verve::set_timeout(context, deliver.into(), 0., false, Vec::new());
        Ok(())
    })
}

/// `targetOrigin` read: `None` for `*`, `/` as it is, else the origin the address it is has.
pub(super) fn check_origin(context: &mut Context, wanted: &str) -> JsResult<Option<String>> {
    match wanted {
        "*" => Ok(None),
        "/" => Ok(Some("/".to_owned())),
        text => match url::Url::parse(text) {
            Ok(url) => Ok(Some(shared(context).borrow().origin_text(&url))),
            Err(_) => Err(dom_error(
                context,
                &format!(
                    "Failed to execute 'postMessage' on 'Window': Invalid target origin '{text}' in a call to 'postMessage'."
                ),
                "SyntaxError",
            )),
        },
    }
}

/// `targetOrigin` and `transfer`, from `postMessage(message, targetOrigin, transfer)` or
/// `postMessage(message, options)`, told apart as WebIDL tells the two overloads apart.
pub(super) fn options(args: &[JsValue], context: &mut Context) -> JsResult<(String, JsValue)> {
    let second = arg(args, 1);
    let dictionary = args.len() < 3 && (second.is_null_or_undefined() || second.is_object());
    if !dictionary {
        return Ok((text_of(&second, context)?, arg(args, 2)));
    }
    if second.is_null_or_undefined() {
        return Ok(("/".to_owned(), JsValue::undefined()));
    }
    let origin = get(&second, "targetOrigin", context)?;
    let origin = if origin.is_undefined() {
        "/".to_owned()
    } else {
        text_of(&origin, context)?
    };
    Ok((origin, get(&second, "transfer", context)?))
}

/// The document of the window of `world`: a frame's own, else the window's (an isolated world's
/// is the window's too).
fn window_document(context: &Context, world: WorldId) -> NodeId {
    let state = shared(context);
    let state = state.borrow();
    state
        .load
        .frames
        .document_of_world(world)
        .unwrap_or(state.dom.document)
}

/// Hears what was posted, unless it was meant for an origin the window does not have.
fn deliver(
    _: &JsValue,
    _: &[JsValue],
    posted: &Posted,
    context: &mut Context,
) -> JsResult<JsValue> {
    let here = window_document(context, verve::current_world(context));
    let has = shared(context).borrow().document_origin(here);
    // An opaque origin is the same as none but itself.
    let opaque = has == "null" && here != posted.from;
    if let Some(wanted) = &posted.wanted
        && (*wanted != has || opaque)
    {
        let message = format!(
            "Failed to execute 'postMessage' on 'DOMWindow': The target origin provided ('{wanted}') does not match the recipient window's origin ('{has}')."
        );
        verve::console_line(context, verve::Level::Error, message);
        return Ok(JsValue::undefined());
    }
    verve::messaging::fire_window_message(
        context,
        posted.data.to_js_value(),
        &posted.origin,
        Some(posted.origin_value.clone()),
        posted.source.to_js_value(),
        posted.ports.iter().map(HeapObj::to_js_object).collect(),
    )?;
    Ok(JsValue::undefined())
}

//! `window.postMessage` (`docs/frames.md`, step 4): HTML's "window post message steps" between
//! the page's windows. The window posted to is the realm whose method was called; the window
//! that posts is the realm that called it (`Context::caller_realm`). The message is copied at
//! once in the realm it goes to and heard there as a task of its own: its `origin` is the
//! poster's document's origin, its `source` the poster's window as the window posted to sees it
//! (the object its `contentWindow`, its `parent` or its own `window` is). A `targetOrigin` other
//! than `*` is checked when the message arrives, against the origin the window has then: a
//! message meant for another origin is dropped, and the console names both origins.

use boa_engine::{Context, Finalize, JsObject, JsResult, JsValue, Trace};
use verve::native::{arg, closure, get, text_of};
use verve::{MAIN_WORLD, WorldId};

use super::dom_error;
use super::node::read_dom;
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

/// A frame's document, kept by a function made for it.
#[derive(Clone, Trace, Finalize)]
struct Frame(#[unsafe_ignore_trace] NodeId);

/// The `postMessage` of the stand-in window of a frame of another origin: what is posted goes to
/// the frame's own window.
pub(crate) fn forwarder(context: &mut Context, doc: NodeId) -> JsObject {
    closure(context, "postMessage", 2, forward, Frame(doc))
}

fn forward(
    _: &JsValue,
    args: &[JsValue],
    frame: &Frame,
    context: &mut Context,
) -> JsResult<JsValue> {
    let sender = sender_world(context);
    // A frame whose realm was never made has no listener to hear it.
    let target = shared(context).borrow().load.frames.world_of(frame.0);
    let shown = read_dom(context, |dom| dom.iframe_host(frame.0).is_some());
    match target {
        Some(target) if shown => post(context, target, sender, args)?,
        // What the frame then shows is still to answer for what is posted to it.
        _ => {
            let (wanted, _) = options(args, context)?;
            check_origin(context, &wanted)?;
        }
    }
    Ok(JsValue::undefined())
}

/// What is posted, on its way: the copy of the message, who posted it, and the origin it is for
/// (`None` for any).
#[derive(Clone, Trace, Finalize)]
struct Posted {
    data: JsValue,
    origin: String,
    source: JsValue,
    ports: Vec<JsObject>,
    wanted: Option<String>,
    #[unsafe_ignore_trace]
    from: NodeId,
}

/// Posts `args` (the message, then `targetOrigin` and `transfer`, or a dictionary of them) from
/// the window of the world `sender` to the window of the world `target`.
fn post(context: &mut Context, target: WorldId, sender: WorldId, args: &[JsValue]) -> JsResult<()> {
    let (wanted, transfer) = options(args, context)?;
    let from = window_document(context, sender);
    let to = window_document(context, target);
    let origin = shared(context).borrow().document_origin(from);
    let wanted = match check_origin(context, &wanted)? {
        Some(wanted) if wanted == "/" => Some(origin.clone()),
        wanted => wanted,
    };
    let source = seen_window(context, from, to)?;
    let message = arg(args, 0);
    verve::in_world(context, target, |context| {
        let (data, ports) = verve::messaging::window_message(&message, &transfer, context)?;
        let posted = Posted {
            data,
            origin,
            source,
            ports,
            wanted,
            from,
        };
        let deliver = closure(context, "message", 0, deliver, posted);
        verve::set_timeout(context, deliver.into(), 0., false, Vec::new());
        Ok(())
    })
}

/// `targetOrigin` read: `None` for `*`, `/` as it is, else the origin the address it is has.
fn check_origin(context: &mut Context, wanted: &str) -> JsResult<Option<String>> {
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
fn options(args: &[JsValue], context: &mut Context) -> JsResult<(String, JsValue)> {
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

/// The window of the document `from` as the code of the window of `to` sees it: its own global
/// object, for the window's document and for a document of `to`'s origin; for a frame of another
/// origin, what its `<iframe>`'s `contentWindow` is.
fn seen_window(context: &mut Context, from: NodeId, to: NodeId) -> JsResult<JsValue> {
    let (main, reach, world) = {
        let state = shared(context);
        let state = state.borrow();
        (
            from == state.dom.document,
            state.same_origin_documents(from, to),
            state.load.frames.world_of(from),
        )
    };
    let world = if main { Some(MAIN_WORLD) } else { world };
    if let Some(world) = world.filter(|_| main || reach) {
        return Ok(verve::world_global(context, world).map_or(JsValue::null(), JsValue::from));
    }
    super::iframe::window_for_iframe_doc(from, context)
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
        posted.data.clone(),
        &posted.origin,
        posted.source.clone(),
        posted.ports.clone(),
    )?;
    Ok(JsValue::undefined())
}

//! A dispatch's turn at one target: the listeners for the event's type called in the order they
//! were added, each in the world that added it, an `on…` attribute's value among them.

use boa_engine::heap::HeapBox;
use boa_engine::{Context, JsData, JsError, JsObject, JsResult, JsValue};
use boa_heap::Trace;

use super::{EventData, Listener, TargetData, cancel, take_off, worlds};
use crate::native::{arg, get, type_error};

/// The listeners for `kind` on `holder` (the object `this` keeps its listeners on) called with
/// `event`: only the capturing ones or only the others when `capture` says, both — capturing
/// first — at the target. Answers whether `stopImmediatePropagation` was called.
pub(super) fn invoke_listeners(
    holder: &JsObject,
    this: &JsValue,
    kind: &str,
    event: &JsObject,
    capture: Option<bool>,
    ours: bool,
    context: &mut Context,
) -> JsResult<bool> {
    let listeners: Vec<HeapBox<Listener>> = match holder.downcast_ref::<TargetData>() {
        Some(data) => data
            .listeners
            .borrow()
            .iter()
            .filter(|l| l.kind == kind && capture.is_none_or(|c| c == l.capture))
            .cloned()
            .collect(),
        None => return Ok(false),
    };
    if listeners.is_empty() {
        return Ok(false);
    }
    let count = listeners.len();
    // Nothing runs script between taking the listeners and rooting them.
    let snapshot = JsObject::from_proto_and_data_in(None, Snapshot(listeners), context.heap_mut());
    let world = crate::world::current_world(context);
    for pass in [true, false] {
        for index in 0..count {
            let Some(call) = take_call(&snapshot, index, pass, holder) else {
                continue;
            };
            if ours {
                let data = event.downcast_ref::<EventData>().expect("an event");
                data.0.borrow_mut().passive = call.passive;
            }
            let outcome = if ours && !worlds::same_objects(context, call.world, world) {
                worlds::call_in_world(&call, this, kind, event, context)
            } else {
                call_listener(&call, holder, this, kind, event, context)
            };
            match outcome {
                Err(error) => crate::report(context, &error),
                // An `async` listener that fails says so, as one that throws does.
                Ok(value) => report_rejection(context, &value),
            }
            if ours {
                let data = event.downcast_ref::<EventData>().expect("an event");
                let mut state = data.0.borrow_mut();
                state.passive = false;
                if state.stop_now {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// The listeners one dispatch calls, as they were when it began, kept by a rooted object.
/// Listeners run script, the collector can run then, and it neither sees nor updates the heap
/// references Rust code holds: a `Vec<HeapBox<Listener>>` kept across a call is left pointing at
/// listeners the collector moved or freed.
#[derive(Trace, JsData)]
struct Snapshot(Vec<HeapBox<Listener>>);

/// What calling a listener needs, taken out of it before the call, as rooted values.
pub(super) struct ListenerCall {
    callback: JsValue,
    handler: bool,
    passive: bool,
    pub(super) world: crate::WorldId,
}

/// The listener at `index` of `snapshot` when it is of this `pass` and still on: taken off
/// `holder` first if it is a `once` listener.
fn take_call(
    snapshot: &JsObject,
    index: usize,
    pass: bool,
    holder: &JsObject,
) -> Option<ListenerCall> {
    let listener = snapshot.downcast_ref::<Snapshot>()?.0.get(index)?.clone();
    if listener.capture != pass || listener.removed.get() {
        return None;
    }
    if listener.once {
        take_off(holder, &listener);
    }
    Some(ListenerCall {
        callback: listener.callback.to_js_value(),
        handler: listener.handler,
        passive: listener.passive,
        world: listener.world,
    })
}

/// `call` made with `event` as the target `this` hears it, `holder` keeping its listeners.
pub(super) fn call_listener(
    call: &ListenerCall,
    holder: &JsObject,
    this: &JsValue,
    kind: &str,
    event: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    if call.handler {
        call_handler(holder, this, kind, event, context)
    } else if call.callback.is_callable() {
        crate::call(context, &call.callback, this, &[event.clone().into()])
    } else {
        // An object with `handleEvent`, called on that object.
        let cb = &call.callback;
        match get(cb, "handleEvent", context) {
            Ok(handle) if handle.is_callable() => {
                crate::call(context, &handle, cb, &[event.clone().into()])
            }
            Ok(_) => Err(type_error("The listener's handleEvent is not a function")),
            Err(error) => Err(error),
        }
    }
}

/// When `value` is a promise, its rejection reported as an uncaught error.
fn report_rejection(context: &mut Context, value: &JsValue) {
    let Some(object) = value.as_object() else {
        return;
    };
    let Ok(promise) = boa_engine::object::builtins::JsPromise::from_object(object.clone()) else {
        return;
    };
    let report = crate::native::function(context, "report", 1, |_, args, cx| {
        crate::report(cx, &JsError::from_opaque(arg(args, 0)));
        Ok(JsValue::undefined())
    });
    let _ = promise.then(
        None,
        Some(boa_engine::object::builtins::JsFunction::from_object(report).expect("a function")),
        context,
    );
}

/// An `on…` attribute's turn in a dispatch: its value now called, a `false` it answers
/// cancelling the event — for `beforeunload`, any answer but `null` or `undefined`.
fn call_handler(
    holder: &JsObject,
    this: &JsValue,
    kind: &str,
    event: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let handler = match holder.downcast_ref::<TargetData>() {
        Some(data) => data
            .handlers
            .borrow()
            .iter()
            .find(|(k, _)| k == kind)
            .map(|(_, h)| h.to_js_value()),
        None => None,
    };
    let Some(handler) = handler.filter(JsValue::is_callable) else {
        return Ok(JsValue::undefined());
    };
    let answer = crate::call(context, &handler, this, &[event.clone().into()])?;
    let cancelled = answer == JsValue::from(false)
        || (kind == "beforeunload" && !answer.is_null_or_undefined());
    if cancelled && let Some(data) = event.downcast_ref::<EventData>() {
        cancel(&mut data.0.borrow_mut());
    }
    Ok(answer)
}

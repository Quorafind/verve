//! Cross-thread message serialization with Transferables (`ArrayBuffer` detach + `MessagePort`
//! transfer) and standard `EventTarget` dispatch helpers for Web Workers.

use boa_engine::object::builtins::JsArrayBuffer;
use boa_engine::{Context, JsObject, JsResult, JsSymbol, JsValue, js_string};

use crate::clone::Cloned;
use crate::dom_events::{dom_exception_error, is_port, new_event, new_event_of, set_event_field};
use crate::messaging::{PortEnd, adopt_port, can_release, frozen_ports, release_port};
use crate::native::{get, iterate_sequence, js_text};
use crate::shared;

/// Extracts the transfer list from the optional 2nd argument of `postMessage(message, transfer)`
/// or `postMessage(message, { transfer })`.
fn extract_transfer_list(second: &JsValue, cx: &mut Context) -> JsResult<Vec<JsValue>> {
    if second.is_undefined() {
        return Ok(Vec::new());
    }
    if let Some(obj) = second.as_object() {
        let iter = obj.get(JsSymbol::iterator(), cx)?;
        if !iter.is_null_or_undefined() {
            return iterate_sequence(second, cx);
        }
        let transfer = get(second, "transfer", cx)?;
        if transfer.is_undefined() {
            return Ok(Vec::new());
        }
        return iterate_sequence(&transfer, cx);
    }
    iterate_sequence(second, cx)
}

/// Validates `transfer` atomically, clones `message` (resolving transferred `MessagePort`
/// references inside `message`), detaches transferred `ArrayBuffer`s, and releases transferred
/// `MessagePort`s into cross-isolate [`PortEnd`]s.
pub(super) fn serialize_message(
    message: &JsValue,
    second: &JsValue,
    cx: &mut Context,
) -> JsResult<(Cloned, Vec<PortEnd>)> {
    let list = extract_transfer_list(second, cx)?;
    let mut seen: Vec<JsObject> = Vec::with_capacity(list.len());
    let mut buffers: Vec<JsArrayBuffer> = Vec::new();
    let mut port_values: Vec<JsValue> = Vec::new();
    let mut port_objects: Vec<JsObject> = Vec::new();

    for (index, item) in list.into_iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(dom_exception_error(
                cx,
                &format!("Value at index {index} does not have a transferable type."),
                "DataCloneError",
            ));
        };
        if seen.iter().any(|prev| JsObject::equals(prev, &obj)) {
            return Err(dom_exception_error(
                cx,
                &format!("Value at index {index} is a duplicate transferable."),
                "DataCloneError",
            ));
        }
        if let Ok(buffer) = JsArrayBuffer::from_object(obj.clone()) {
            if buffer.to_vec().is_none() {
                return Err(dom_exception_error(
                    cx,
                    &format!("ArrayBuffer at index {index} is already detached."),
                    "DataCloneError",
                ));
            }
            buffers.push(buffer);
        } else if is_port(&obj) {
            if !can_release(std::slice::from_ref(&item)) {
                return Err(dom_exception_error(
                    cx,
                    &format!(
                        "MessagePort at index {index} has already been transferred or closed."
                    ),
                    "DataCloneError",
                ));
            }
            port_objects.push(obj.clone());
            port_values.push(item);
        } else {
            return Err(dom_exception_error(
                cx,
                &format!("Value at index {index} does not have a transferable type."),
                "DataCloneError",
            ));
        }
        seen.push(obj);
    }

    let cloned = Cloned::from_value_with_ports(message, &port_objects, cx)?;
    for buffer in buffers {
        buffer.detach(&JsValue::undefined())?;
    }
    let mut ends = Vec::with_capacity(port_values.len());
    for port in port_values {
        ends.push(release_port(&port, cx)?);
    }
    Ok((cloned, ends))
}

/// Adopts transferred [`PortEnd`]s in the receiving realm and materializes `(data, frozen_ports)`.
pub(super) fn deserialize_message(
    cloned: &Cloned,
    ends: Vec<PortEnd>,
    cx: &mut Context,
) -> JsResult<(JsValue, JsValue)> {
    let mut adopted = Vec::with_capacity(ends.len());
    for end in ends {
        if let Some(obj) = adopt_port(end, cx)?.as_object() {
            adopted.push(obj);
        }
    }
    let data = cloned.to_value_with_ports(&adopted, cx)?;
    let ports = frozen_ports(adopted, cx);
    Ok((data, ports))
}

/// Dispatches a trusted `MessageEvent` with `data` and `ports` through standard `EventTarget`
/// dispatch on `target` (`Worker` or `DedicatedWorkerGlobalScope`).
pub(super) fn dispatch_message(target: &JsObject, data: JsValue, ports: JsValue, cx: &mut Context) {
    let Ok(dom) = crate::dom_events::dom(cx) else {
        return;
    };
    let class = dom.message_event.to_js_object();
    let Ok(event) = new_event_of(cx, &class, "message", &[("ports", ports)]) else {
        return;
    };
    set_event_field(&event, "data", data);
    crate::dom_events::set_event_trusted(&event, true);
    if let Err(err) = crate::dom_events::dispatch(target, &event, cx) {
        crate::report(cx, &err);
    }
}

/// Dispatches a trusted plain `Event("error")` on `target` (e.g. failed script fetch).
pub(super) fn dispatch_error(target: &JsObject, cx: &mut Context) {
    let Ok(event) = new_event(cx, "error") else {
        return;
    };
    crate::dom_events::set_event_trusted(&event, true);
    if let Err(err) = crate::dom_events::dispatch(target, &event, cx) {
        crate::report(cx, &err);
    }
}

/// Dispatches a trusted `ErrorEvent("error")` for an uncaught runtime exception inside a worker.
pub(super) fn dispatch_runtime_error(
    target: &JsObject,
    message: &str,
    filename: &str,
    cx: &mut Context,
) {
    let Ok(dom) = crate::dom_events::dom(cx) else {
        return;
    };
    let class = dom.error_event.to_js_object();
    let fields = [
        ("message", js_text(message)),
        ("filename", js_text(filename)),
        ("lineno", 0.into()),
        ("colno", 0.into()),
        ("cancelable", true.into()),
    ];
    let Ok(event) = new_event_of(cx, &class, "error", &fields) else {
        return;
    };
    crate::dom_events::set_event_trusted(&event, true);
    if let Err(err) = crate::dom_events::dispatch(target, &event, cx) {
        crate::report(cx, &err);
    }
}

/// Resolves the active document URL for `new Worker(...)` in the running world (frame-aware when
/// the embedder installed [`crate::Runtime::set_worker_world_document`], falling back to
/// `WorkerHost::document`).
pub(crate) fn worker_document(cx: &Context) -> Option<url::Url> {
    let world = crate::world::current_world(cx);
    let state = shared(cx);
    let world_doc = state.worker_world_document.borrow().clone();
    if let Some(f) = world_doc
        && let Some(url) = f(world)
    {
        return Some(url);
    }
    let host = state.worker_host.borrow().clone();
    host.and_then(|h| (h.document)())
}

/// Copies the `EventTarget` prototype from `global` if installed so `Worker` inherits from it.
pub(super) fn event_target_prototype(cx: &mut Context) -> Option<JsObject> {
    let ctor = cx
        .global_object()
        .get(js_string!("EventTarget"), cx)
        .ok()?
        .as_object()?;
    ctor.get(js_string!("prototype"), cx).ok()?.as_object()
}

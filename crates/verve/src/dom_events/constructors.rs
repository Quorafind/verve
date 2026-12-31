//! Build the event constructors and their prototype chains once per realm.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, heap::HeapObj, js_string,
    property::PropertyDescriptor,
};

use super::abort::{SIGNAL_ACCESSORS, SIGNAL_METHODS, SIGNAL_STATICS};
use super::{
    Dom, EVENT_ACCESSORS, EVENT_METHODS, Kind, LEGACY_CONSTANTS, TARGET_METHODS, TargetData, abort,
    exception_code, exception_part, field, handler_accessors, illegal, make_dom_exception,
    make_event, make_event_as, message_event_member, new_signal, progress_member, set_field,
    web_class, with_event,
};
use crate::native::{arg, arg_text, get, hidden, js_text, object};

/// Constants on a class and its prototype, as `Event.AT_TARGET` and `event.AT_TARGET` both are.
fn constants(context: &mut Context, targets: &[&JsObject], list: &[(&str, u32)]) -> JsResult<()> {
    for target in targets {
        for (name, value) in list {
            target.define_property_or_throw(
                JsString::from(*name),
                PropertyDescriptor::builder()
                    .value(*value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(())
}

pub(super) fn make_classes(context: &mut Context) -> JsResult<Dom> {
    let (event_target, event_target_proto) = web_class(
        context,
        "EventTarget",
        0,
        |prototype, _, cx| {
            let data = TargetData::new(Kind::Plain, cx.heap_mut());
            Ok(JsObject::from_proto_and_data_in(
                prototype.clone(),
                data,
                cx.heap_mut(),
            ))
        },
        None,
        TARGET_METHODS,
        &[],
    )?;
    let (event, event_proto) = web_class(
        context,
        "Event",
        1,
        |p, a, cx| make_event(p, a, &[], cx),
        None,
        EVENT_METHODS,
        EVENT_ACCESSORS,
    )?;
    constants(
        context,
        &[&event, &event_proto],
        &[
            ("NONE", 0),
            ("CAPTURING_PHASE", 1),
            ("AT_TARGET", 2),
            ("BUBBLING_PHASE", 3),
        ],
    )?;
    let base = Some((&event, &event_proto));
    let (custom_event, _) = web_class(
        context,
        "CustomEvent",
        1,
        |p, a, cx| make_event(p, a, &[("detail", JsValue::null())], cx),
        base,
        &[("initCustomEvent", 4, |this, args, cx| {
            let kind = arg_text(args, 0, cx)?;
            with_event(this, |state| {
                if !state.dispatching {
                    state.kind = kind;
                    state.bubbles = arg(args, 1).to_boolean();
                    state.cancelable = arg(args, 2).to_boolean();
                    set_field(state, "detail", arg(args, 3));
                }
            })?;
            Ok(JsValue::undefined())
        })],
        &[("detail", |this, _, _| field(this, "detail"), None)],
    )?;
    let (message_event, _) = web_class(
        context,
        "MessageEvent",
        1,
        |p, a, cx| {
            let empty = crate::native::array(cx, Vec::new());
            if let Some(obj) = empty.as_object() {
                let _ = obj.set_integrity_level(boa_engine::object::IntegrityLevel::Frozen, cx);
            }
            make_event_as(
                p,
                a,
                &[
                    ("data", JsValue::null()),
                    ("origin", js_text("")),
                    ("lastEventId", js_text("")),
                    ("source", JsValue::null()),
                    ("ports", empty),
                ],
                message_event_member,
                cx,
            )
        },
        base,
        &[],
        &[
            ("data", |this, _, _| field(this, "data"), None),
            ("origin", |this, _, _| field(this, "origin"), None),
            ("lastEventId", |this, _, _| field(this, "lastEventId"), None),
            ("source", |this, _, _| field(this, "source"), None),
            ("ports", |this, _, _| field(this, "ports"), None),
        ],
    )?;
    let (error_event, _) = web_class(
        context,
        "ErrorEvent",
        1,
        |p, a, cx| {
            make_event(
                p,
                a,
                &[
                    ("message", js_text("")),
                    ("filename", js_text("")),
                    ("lineno", 0.into()),
                    ("colno", 0.into()),
                    ("error", JsValue::undefined()),
                ],
                cx,
            )
        },
        base,
        &[],
        &[
            ("message", |this, _, _| field(this, "message"), None),
            ("filename", |this, _, _| field(this, "filename"), None),
            ("lineno", |this, _, _| field(this, "lineno"), None),
            ("colno", |this, _, _| field(this, "colno"), None),
            ("error", |this, _, _| field(this, "error"), None),
        ],
    )?;
    let (close_event, _) = web_class(
        context,
        "CloseEvent",
        1,
        |p, a, cx| {
            make_event(
                p,
                a,
                &[
                    ("wasClean", false.into()),
                    ("code", 0.into()),
                    ("reason", js_text("")),
                ],
                cx,
            )
        },
        base,
        &[],
        &[
            ("wasClean", |this, _, _| field(this, "wasClean"), None),
            ("code", |this, _, _| field(this, "code"), None),
            ("reason", |this, _, _| field(this, "reason"), None),
        ],
    )?;
    let (progress_event, _) = web_class(
        context,
        "ProgressEvent",
        1,
        |p, a, cx| {
            make_event_as(
                p,
                a,
                &[
                    ("lengthComputable", false.into()),
                    ("loaded", 0.into()),
                    ("total", 0.into()),
                ],
                progress_member,
                cx,
            )
        },
        base,
        &[],
        &[
            (
                "lengthComputable",
                |this, _, _| field(this, "lengthComputable"),
                None,
            ),
            ("loaded", |this, _, _| field(this, "loaded"), None),
            ("total", |this, _, _| field(this, "total"), None),
        ],
    )?;
    let (rejection_event, _) = web_class(
        context,
        "PromiseRejectionEvent",
        2,
        |p, a, cx| {
            make_event(
                p,
                a,
                &[
                    ("promise", JsValue::undefined()),
                    ("reason", JsValue::undefined()),
                ],
                cx,
            )
        },
        base,
        &[],
        &[
            ("promise", |this, _, _| field(this, "promise"), None),
            ("reason", |this, _, _| field(this, "reason"), None),
        ],
    )?;

    // DOMException: an Error, as far as `instanceof` and the console can tell.
    let error = context.intrinsics().constructors().error().constructor();
    let error_proto = context.intrinsics().constructors().error().prototype();
    let (dom_exception, dom_exception_proto) = web_class(
        context,
        "DOMException",
        0,
        make_dom_exception,
        Some((&error, &error_proto)),
        &[],
        &[
            (
                "name",
                |this, _, _| exception_part(this, |d| js_text(&d.name)),
                None,
            ),
            (
                "message",
                |this, _, _| exception_part(this, |d| js_text(&d.message)),
                None,
            ),
            (
                "code",
                |this, _, _| exception_part(this, |d| exception_code(&d.name).into()),
                None,
            ),
        ],
    )?;
    let codes: Vec<(&str, u32)> = LEGACY_CONSTANTS.to_vec();
    constants(context, &[&dom_exception, &dom_exception_proto], &codes)?;

    let target = Some((&event_target, &event_target_proto));
    let (abort_signal, abort_signal_proto) = web_class(
        context,
        "AbortSignal",
        0,
        illegal,
        target,
        SIGNAL_METHODS,
        SIGNAL_ACCESSORS,
    )?;
    handler_accessors(context, &abort_signal_proto, &["abort"])?;
    crate::native::methods(context, &abort_signal, SIGNAL_STATICS)?;
    let (abort_controller, _) = web_class(
        context,
        "AbortController",
        0,
        |prototype, _, cx| {
            let controller = object(cx);
            controller.set_prototype_in(Some(prototype.clone()), cx.heap_mut());
            let signal = new_signal(cx)?;
            hidden(&controller, js_string!("__signal"), signal, cx)?;
            Ok(controller)
        },
        None,
        &[("abort", 1, |this, args, cx| {
            if let Some(signal) = get(this, "__signal", cx)?.as_object() {
                abort(&signal, arg(args, 0), cx)?;
            }
            Ok(JsValue::undefined())
        })],
        &[("signal", |this, _, cx| get(this, "__signal", cx), None)],
    )?;
    let messaging = crate::messaging::make_classes(context, &event_target, &event_target_proto)?;
    let o = HeapObj::from;
    Ok(Dom {
        event_target: o(event_target),
        event: o(event),
        custom_event: o(custom_event),
        message_event: o(message_event),
        error_event: o(error_event),
        close_event: o(close_event),
        progress_event: o(progress_event),
        rejection_event: o(rejection_event),
        dom_exception: o(dom_exception),
        abort_controller: o(abort_controller),
        abort_signal: o(abort_signal),
        abort_signal_proto: o(abort_signal_proto),
        messaging,
    })
}

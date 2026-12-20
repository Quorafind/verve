//! `TransformStream`, `TransformStreamDefaultController`, the reusable [`Pair`] /
//! [`native_transform`] builders (shared with `CompressionStream`), and `TextEncoderStream` /
//! `TextDecoderStream`.

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsValue, NativeFunction,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
    object::FunctionObjectBuilder,
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, arg, get, js_text, object, settled, type_error};

use super::infra::{
    Controlled, classes, controlled, error_value, method_of, native, obj, pending, pending_heap,
    promise_call, prototype_for, resolve, rethrow, type_error_value, u8array, web_class, when,
};
use super::readable::{
    Phase, can_close_or_enqueue, controller_close, desired_size, enqueue, new_readable,
    readable_error, with_readable,
};
use super::writable::{WPhase, new_writable, start_erroring, with_writable};

// ─── TransformStream ────────────────────────────────────────────────────────────────────────

/// A `TransformStream`: its two sides, the transformer, and the backpressure between them.
#[derive(Trace, JsData)]
struct Transform {
    readable: Option<HeapObj>,
    writable: Option<HeapObj>,
    #[boa_heap(ignore)]
    backpressure: bool,
    backpressure_changed: Option<(HeapObj, HeapResolvers)>,
    controller: Option<HeapObj>,
    transformer: HeapVal,
    transform: HeapVal,
    flush: HeapVal,
    cancel: HeapVal,
}

fn with_transform<R>(stream: &JsObject, f: impl FnOnce(&mut Transform) -> R) -> R {
    f(&mut stream
        .downcast_mut::<Transform>()
        .expect("a TransformStream"))
}

fn transform_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Transform>())
        .ok_or_else(|| type_error("not a TransformStream"))
}

fn controlled_transform(this: &JsValue) -> JsResult<JsObject> {
    controlled::<Transform>(this, "not a TransformStream controller")
}

fn transform_prop(this: &JsValue, pick: fn(&Transform) -> &Option<HeapObj>) -> JsResult<JsValue> {
    Ok(transform_of(this)?
        .downcast_ref::<Transform>()
        .and_then(|t| obj(pick(&t)))
        .map(JsValue::from)
        .unwrap_or_default())
}

pub(super) fn transform_readable(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    transform_prop(this, |t| &t.readable)
}

pub(super) fn transform_writable(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    transform_prop(this, |t| &t.writable)
}

pub(super) fn transform_controller_desired_size(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    let transform = controlled_transform(this)?;
    let readable = with_transform(&transform, |t| obj(&t.readable)).expect("a readable side");
    Ok(desired_size(&readable).map_or(JsValue::null(), JsValue::from))
}

pub(super) fn construct_transform(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(context)?.transform_proto.to_js_object();
    let proto = prototype_for(this, "TransformStream", proto, context)?;
    Ok(make_transform(context, proto, &arg(args, 0), &arg(args, 1), &arg(args, 2))?.into())
}

/// A `TransformStream` of `transformer` — an object whose `start`, `transform`, `flush` and
/// `cancel` may be native functions — as `new TransformStream(transformer)`. A
/// `CompressionStream`, say, is one of these with a transformer holding a codec.
fn new_transform(context: &mut Context, transformer: &JsValue) -> JsResult<JsObject> {
    let proto = classes(context)?.transform_proto.to_js_object();
    make_transform(
        context,
        proto,
        transformer,
        &JsValue::undefined(),
        &JsValue::undefined(),
    )
}

fn make_transform(
    context: &mut Context,
    proto: JsObject,
    transformer: &JsValue,
    writable_strategy: &JsValue,
    readable_strategy: &JsValue,
) -> JsResult<JsObject> {
    let transformer = if transformer.is_null() {
        JsValue::undefined()
    } else {
        transformer.clone()
    };
    if !get(&transformer, "readableType", context)?.is_undefined()
        || !get(&transformer, "writableType", context)?.is_undefined()
    {
        return Err(crate::native::range_error(
            "Invalid readableType or writableType for a transformer",
        ));
    }
    let start = method_of(&transformer, "start", context)?;
    let transform_fn = method_of(&transformer, "transform", context)?;
    let flush = method_of(&transformer, "flush", context)?;
    let cancel = method_of(&transformer, "cancel", context)?;
    let data = Transform {
        readable: None,
        writable: None,
        backpressure: false,
        backpressure_changed: None,
        controller: None,
        transformer: HeapVal::from(transformer.clone()),
        transform: HeapVal::from(transform_fn),
        flush: HeapVal::from(flush),
        cancel: HeapVal::from(cancel),
    };
    let stream = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    let stream_slot = HeapObj::from(stream.clone());
    let (start_promise, start_resolvers) = pending(context);
    let sink = JsObject::with_null_proto_in(context.heap_mut());
    let starting = native(
        context,
        "start",
        0,
        HeapObj::from(start_promise),
        |_, _, promise, _| Ok(promise.to_js_object().into()),
    );
    sink.set(js_string!("start"), starting.clone(), false, context)?;
    let write = native(
        context,
        "write",
        1,
        stream_slot.clone(),
        |_, args, s, cx| sink_write(cx, &s.to_js_object(), arg(args, 0)),
    );
    sink.set(js_string!("write"), write, false, context)?;
    let close = native(context, "close", 0, stream_slot.clone(), |_, _, s, cx| {
        sink_close(cx, &s.to_js_object())
    });
    sink.set(js_string!("close"), close, false, context)?;
    let abort = native(
        context,
        "abort",
        1,
        stream_slot.clone(),
        |_, args, s, cx| sink_abort(cx, &s.to_js_object(), arg(args, 0)),
    );
    sink.set(js_string!("abort"), abort, false, context)?;
    let source = JsObject::with_null_proto_in(context.heap_mut());
    source.set(js_string!("start"), starting, false, context)?;
    let pull = native(context, "pull", 0, stream_slot.clone(), |_, _, s, cx| {
        set_backpressure(cx, &s.to_js_object(), false);
        let changed = with_transform(&s.to_js_object(), |t| {
            t.backpressure_changed
                .as_ref()
                .map(|(p, _)| p.to_js_object())
        });
        Ok(changed.map(JsValue::from).unwrap_or_default())
    });
    source.set(js_string!("pull"), pull, false, context)?;
    let cancel = native(context, "cancel", 1, stream_slot, |_, args, s, cx| {
        source_cancel(cx, &s.to_js_object(), arg(args, 0))
    });
    source.set(js_string!("cancel"), cancel, false, context)?;
    let writable = new_writable(context, &sink.into(), writable_strategy)?;
    let readable_strategy = if readable_strategy.is_undefined() {
        let strategy = JsObject::with_null_proto_in(context.heap_mut());
        strategy.set(js_string!("highWaterMark"), 0, false, context)?;
        strategy.into()
    } else {
        readable_strategy.clone()
    };
    let readable = new_readable(context, &source.into(), &readable_strategy)?;
    let proto = classes(context)?.transform_controller_proto.to_js_object();
    let data = Controlled {
        stream: HeapObj::from(stream.clone()),
    };
    let controller = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    with_transform(&stream, |t| {
        t.readable = Some(HeapObj::from(readable));
        t.writable = Some(HeapObj::from(writable));
        t.controller = Some(HeapObj::from(controller.clone()));
    });
    set_backpressure(context, &stream, true);
    let started = if start.is_undefined() {
        JsValue::undefined()
    } else {
        crate::call(context, &start, &transformer, &[controller.into()])?
    };
    resolve(&start_resolvers, started, context);
    Ok(stream)
}

fn transform_sides(stream: &JsObject) -> (JsObject, JsObject) {
    with_transform(stream, |t| {
        (
            t.readable.as_ref().expect("a readable side").to_js_object(),
            t.writable.as_ref().expect("a writable side").to_js_object(),
        )
    })
}

fn set_backpressure(context: &mut Context, stream: &JsObject, value: bool) {
    let old = with_transform(stream, |t| t.backpressure_changed.take());
    if let Some((_, resolvers)) = old {
        let _ = resolvers.resolve(JsValue::undefined(), context);
    }
    let (p, r) = pending_heap(context);
    with_transform(stream, |t| {
        t.backpressure_changed = Some((HeapObj::from(p), r));
        t.backpressure = value;
    });
}

/// The writable side fails with `reason`, and a write waiting on backpressure is let go.
fn error_writable_and_unblock(context: &mut Context, stream: &JsObject, reason: JsValue) {
    let (_, writable) = transform_sides(stream);
    if with_writable(&writable, |w| w.phase) == WPhase::Writable {
        start_erroring(context, &writable, reason);
    }
    if with_transform(stream, |t| t.backpressure) {
        set_backpressure(context, stream, false);
    }
}

fn transform_error(context: &mut Context, stream: &JsObject, reason: JsValue) {
    let (readable, _) = transform_sides(stream);
    readable_error(context, &readable, reason.clone());
    error_writable_and_unblock(context, stream, reason);
}

/// The controller's `enqueue(chunk)`, from Rust: what a native transformer calls.
pub(crate) fn transform_enqueue(
    context: &mut Context,
    controller: &JsValue,
    chunk: JsValue,
) -> JsResult<()> {
    let stream = controlled_transform(controller)?;
    let (readable, _) = transform_sides(&stream);
    if !can_close_or_enqueue(&readable) {
        return Err(type_error(
            "The readable side is not in a state that permits enqueue",
        ));
    }
    if let Err(error) = enqueue(context, &readable, chunk) {
        let reason = error_value(error, context);
        error_writable_and_unblock(context, &stream, reason);
        let stored = with_readable(&readable, |r| r.error.to_js_value());
        return Err(JsError::from_opaque(stored));
    }
    let full = desired_size(&readable).is_none_or(|d| d <= 0.);
    if full && !with_transform(&stream, |t| t.backpressure) {
        set_backpressure(context, &stream, true);
    }
    Ok(())
}

fn perform_transform(
    context: &mut Context,
    stream: &JsObject,
    chunk: JsValue,
) -> JsResult<JsValue> {
    let (transformer, transform, controller) = with_transform(stream, |t| {
        (
            t.transformer.to_js_value(),
            t.transform.to_js_value(),
            t.controller.as_ref().map(HeapObj::to_js_object),
        )
    });
    let controller: JsValue = controller.map(JsValue::from).unwrap_or_default();
    let promise = if transform.is_undefined() {
        // No transformer: what is written is what is read.
        match transform_enqueue(context, &controller, chunk) {
            Ok(()) => settled(Ok(JsValue::undefined()), context)?,
            Err(error) => {
                let reason = error_value(error, context);
                settled(Err(JsError::from_opaque(reason)), context)?
            }
        }
    } else {
        promise_call(&transformer, &transform, &[chunk, controller], context)?
    };
    Ok(when(
        context,
        promise,
        HeapObj::from(stream.clone()),
        |_, _, _| Ok(JsValue::undefined()),
        |stream, reason, cx| {
            transform_error(cx, &stream.to_js_object(), reason.clone());
            Err(JsError::from_opaque(reason))
        },
    )?
    .into())
}

fn sink_write(context: &mut Context, stream: &JsObject, chunk: JsValue) -> JsResult<JsValue> {
    let (backpressure, changed) = with_transform(stream, |t| {
        (
            t.backpressure,
            t.backpressure_changed
                .as_ref()
                .map(|(p, _)| p.to_js_object()),
        )
    });
    if backpressure && let Some(changed) = changed {
        return Ok(when(
            context,
            changed.into(),
            (HeapObj::from(stream.clone()), HeapVal::from(chunk)),
            |(stream, chunk), _, cx| {
                let (_, writable) = transform_sides(&stream.to_js_object());
                let (phase, error) = with_writable(&writable, |w| (w.phase, w.error.to_js_value()));
                if phase == WPhase::Erroring {
                    return Err(JsError::from_opaque(error));
                }
                perform_transform(cx, &stream.to_js_object(), chunk.to_js_value())
            },
            rethrow,
        )?
        .into());
    }
    perform_transform(context, stream, chunk)
}

fn sink_close(context: &mut Context, stream: &JsObject) -> JsResult<JsValue> {
    let (transformer, flush, controller) = with_transform(stream, |t| {
        (
            t.transformer.to_js_value(),
            t.flush.to_js_value(),
            obj(&t.controller),
        )
    });
    let controller: JsValue = controller.map(JsValue::from).unwrap_or_default();
    let promise = promise_call(&transformer, &flush, &[controller], context)?;
    Ok(when(
        context,
        promise,
        HeapObj::from(stream.clone()),
        |stream, _, cx| {
            let (readable, _) = transform_sides(&stream.to_js_object());
            let (phase, error) = with_readable(&readable, |r| (r.phase, r.error.to_js_value()));
            if phase == Phase::Errored {
                return Err(JsError::from_opaque(error));
            }
            if can_close_or_enqueue(&readable) {
                controller_close(cx, &readable)?;
            }
            Ok(JsValue::undefined())
        },
        |stream, reason, cx| {
            let (readable, _) = transform_sides(&stream.to_js_object());
            readable_error(cx, &readable, reason.clone());
            Err(JsError::from_opaque(reason))
        },
    )?
    .into())
}

fn cancel_transformer(cx: &mut Context, stream: &JsObject, reason: &JsValue) -> JsResult<JsValue> {
    let (transformer, cancel) = with_transform(stream, |t| {
        (t.transformer.to_js_value(), t.cancel.to_js_value())
    });
    promise_call(&transformer, &cancel, std::slice::from_ref(reason), cx)
}

fn sink_abort(context: &mut Context, stream: &JsObject, reason: JsValue) -> JsResult<JsValue> {
    let promise = cancel_transformer(context, stream, &reason)?;
    let cap = (HeapObj::from(stream.clone()), HeapVal::from(reason));
    Ok(when(
        context,
        promise,
        cap,
        |(stream, reason), _, cx| {
            readable_error(
                cx,
                &transform_sides(&stream.to_js_object()).0,
                reason.to_js_value(),
            );
            Ok(JsValue::undefined())
        },
        |(stream, _), error, cx| {
            readable_error(
                cx,
                &transform_sides(&stream.to_js_object()).0,
                error.clone(),
            );
            Err(JsError::from_opaque(error))
        },
    )?
    .into())
}

fn source_cancel(context: &mut Context, stream: &JsObject, reason: JsValue) -> JsResult<JsValue> {
    let promise = cancel_transformer(context, stream, &reason)?;
    let cap = (HeapObj::from(stream.clone()), HeapVal::from(reason));
    Ok(when(
        context,
        promise,
        cap,
        |(stream, reason), _, cx| {
            error_writable_and_unblock(cx, &stream.to_js_object(), reason.to_js_value());
            Ok(JsValue::undefined())
        },
        |(stream, _), error, cx| {
            error_writable_and_unblock(cx, &stream.to_js_object(), error.clone());
            Err(JsError::from_opaque(error))
        },
    )?
    .into())
}

pub(super) const TRANSFORM_CONTROLLER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("enqueue", 1, |this, args, cx| {
        transform_enqueue(cx, this, arg(args, 0))?;
        Ok(JsValue::undefined())
    }),
    ("error", 1, |this, args, cx| {
        let stream = controlled_transform(this)?;
        transform_error(cx, &stream, arg(args, 0));
        Ok(JsValue::undefined())
    }),
    ("terminate", 0, |this, _, cx| {
        let stream = controlled_transform(this)?;
        let (readable, _) = transform_sides(&stream);
        if can_close_or_enqueue(&readable) {
            controller_close(cx, &readable)?;
        }
        let reason = type_error_value("The TransformStream was terminated", cx);
        error_writable_and_unblock(cx, &stream, reason);
        Ok(JsValue::undefined())
    }),
];

// ─── A transform with two sides, as a class of its own ──────────────────────────────────────

/// What a `TextEncoderStream`-like class holds: the `TransformStream` doing the work, and
/// whatever else its getters answer.
#[derive(Trace, JsData)]
struct Pair {
    transform: HeapObj,
    extra: HeapVal,
}

fn pair_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Pair>())
        .ok_or_else(|| type_error("Illegal invocation"))
}

pub(super) fn pair_extra(this: &JsValue, key: &str, context: &mut Context) -> JsResult<JsValue> {
    let pair = pair_of(this)?;
    let extra = pair
        .downcast_ref::<Pair>()
        .map(|p| p.extra.to_js_value())
        .unwrap_or_default();
    get(&extra, key, context)
}

/// A class whose instances have a `readable` and a `writable` side — `TextDecoderStream`,
/// `CompressionStream` — made by `construct`, which makes them with [`pair_instance`].
pub(crate) fn pair_class(
    context: &mut Context,
    name: &str,
    length: usize,
    construct: NativeFunctionPointer,
    accessors: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)],
) -> JsResult<(JsObject, JsObject)> {
    let mut all: Vec<(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)> = vec![
        (
            "readable",
            |this, _, _| {
                let pair = pair_of(this)?;
                let transform = pair
                    .downcast_ref::<Pair>()
                    .map(|p| p.transform.to_js_object())
                    .expect("a pair");
                Ok(transform_sides(&transform).0.into())
            },
            None,
        ),
        (
            "writable",
            |this, _, _| {
                let pair = pair_of(this)?;
                let transform = pair
                    .downcast_ref::<Pair>()
                    .map(|p| p.transform.to_js_object())
                    .expect("a pair");
                Ok(transform_sides(&transform).1.into())
            },
            None,
        ),
    ];
    all.extend_from_slice(accessors);
    web_class(context, name, length, construct, &[], &all, &[])
}

/// An instance of a [`pair_class`]: on `new.target`'s prototype (`fallback` when it has none),
/// with the transform doing the work and `extra` for its own getters.
pub(crate) fn pair_instance(
    cx: &mut Context,
    new_target: &JsValue,
    name: &str,
    fallback: JsObject,
    transform: JsObject,
    extra: JsValue,
) -> JsResult<JsObject> {
    let proto = prototype_for(new_target, name, fallback, cx)?;
    let data = Pair {
        transform: HeapObj::from(transform),
        extra: HeapVal::from(extra),
    };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        cx.heap_mut(),
    ))
}

/// A `TransformStream` whose transformer is native: `transform` is called with each chunk and
/// the controller (enqueue with [`transform_enqueue`]), `flush` once at the end; both are
/// handed `state`.
pub(crate) fn native_transform<T: Trace + Clone + 'static>(
    context: &mut Context,
    state: T,
    transform: fn(&T, JsValue, &JsValue, &mut Context) -> JsResult<()>,
    flush: fn(&T, &JsValue, &mut Context) -> JsResult<()>,
) -> JsResult<JsObject> {
    let transformer = object(context);
    let realm = context.realm().clone();
    let on_chunk = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            move |_, args, state: &T, cx| {
                transform(state, arg(args, 0), &arg(args, 1), cx)?;
                Ok(JsValue::undefined())
            },
            state.clone(),
        ),
    )
    .name(js_string!("transform"))
    .length(2)
    .build_in(context.heap_mut());
    let on_end = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            move |_, args, state: &T, cx| {
                flush(state, &arg(args, 0), cx)?;
                Ok(JsValue::undefined())
            },
            state,
        ),
    )
    .name(js_string!("flush"))
    .length(1)
    .build_in(context.heap_mut());
    transformer.set(js_string!("transform"), on_chunk, false, context)?;
    transformer.set(js_string!("flush"), on_end, false, context)?;
    new_transform(context, &transformer.into())
}

// ─── TextEncoderStream and TextDecoderStream ────────────────────────────────────────────────

/// A `TextEncoderStream`'s carry-over between chunks: a high surrogate waiting for its pair.
#[derive(Trace, JsData, Default)]
struct TextCarry {
    #[boa_heap(ignore)]
    high_surrogate: Option<u16>,
}

pub(super) fn construct_text_encoder_stream(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let fallback = classes(context)?.text_encoder_proto.to_js_object();
    let _ = prototype_for(this, "TextEncoderStream", fallback.clone(), context)?;
    let carry = JsObject::from_proto_and_data_in(None, TextCarry::default(), context.heap_mut());
    let transform = native_transform(
        context,
        HeapObj::from(carry),
        |carry, chunk, controller, cx| {
            let carry = &carry.to_js_object();
            let text = chunk.to_string(cx)?;
            let mut units = text.to_vec();
            if let Some(high) = carry
                .downcast_mut::<TextCarry>()
                .and_then(|mut c| c.high_surrogate.take())
            {
                units.insert(0, high);
            }
            if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
                let high = units.pop();
                carry
                    .downcast_mut::<TextCarry>()
                    .expect("a carry")
                    .high_surrogate = high;
            }
            let text: String = char::decode_utf16(units)
                .map(|c| c.unwrap_or('\u{FFFD}'))
                .collect();
            if !text.is_empty() {
                let bytes = u8array(text.into_bytes(), cx)?;
                transform_enqueue(cx, controller, bytes)?;
            }
            Ok(())
        },
        |carry, controller, cx| {
            if carry
                .downcast_mut::<TextCarry>()
                .and_then(|mut c| c.high_surrogate.take())
                .is_some()
            {
                let bytes = u8array("\u{FFFD}".as_bytes().to_vec(), cx)?;
                transform_enqueue(cx, controller, bytes)?;
            }
            Ok(())
        },
    )?;
    Ok(pair_instance(
        context,
        this,
        "TextEncoderStream",
        fallback,
        transform,
        JsValue::undefined(),
    )?
    .into())
}

pub(super) fn construct_text_decoder_stream(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let fallback = classes(context)?.text_decoder_proto.to_js_object();
    if this.is_undefined() {
        return Err(type_error(
            "Class constructor TextDecoderStream cannot be invoked without 'new'",
        ));
    }
    let decoding =
        crate::encoding::decoding_from("TextDecoderStream", &arg(args, 0), &arg(args, 1), context)?;
    let (encoding, fatal, ignore_bom) = (decoding.name(), decoding.fatal(), decoding.ignore_bom());
    let carry = JsObject::from_proto_and_data_in(
        None,
        crate::encoding::DecoderState(std::cell::RefCell::new(decoding)),
        context.heap_mut(),
    );
    fn decode(carry: &HeapObj, bytes: &[u8], stream: bool) -> JsResult<String> {
        let state = carry
            .downcast_ref::<crate::encoding::DecoderState>()
            .expect("a decoder");
        let text = state.0.borrow_mut().decode(bytes, stream);
        text.map_err(|()| type_error("TextDecoderStream: The encoded data was not valid."))
    }
    let transform = native_transform(
        context,
        HeapObj::from(carry),
        |carry, chunk, controller, cx| {
            let bytes = crate::encoding::bytes_of(&chunk, cx)?.ok_or_else(|| {
                type_error("TextDecoderStream: a chunk must be an ArrayBuffer or a view of one")
            })?;
            let text = decode(carry, &bytes, true)?;
            if !text.is_empty() {
                transform_enqueue(cx, controller, js_text(&text))?;
            }
            Ok(())
        },
        |carry, controller, cx| {
            let text = decode(carry, &[], false)?;
            if !text.is_empty() {
                transform_enqueue(cx, controller, js_text(&text))?;
            }
            Ok(())
        },
    )?;
    let extra = object(context);
    extra.set(js_string!("encoding"), js_text(&encoding), false, context)?;
    extra.set(js_string!("fatal"), fatal, false, context)?;
    extra.set(js_string!("ignoreBOM"), ignore_bom, false, context)?;
    Ok(pair_instance(
        context,
        this,
        "TextDecoderStream",
        fallback,
        transform,
        extra.into(),
    )?
    .into())
}

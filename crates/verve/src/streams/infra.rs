//! Shared Web Streams infrastructure: Promise helpers, byte-view utilities, the per-realm
//! [`Classes`] table, web-class prototype builders, and queuing strategy helpers.

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsSymbol, JsValue, NativeFunction,
    builtins::promise::ResolvingFunctions,
    heap::{HeapBox, HeapObj},
    js_string,
    native_function::NativeFunctionPointer,
    object::{
        FunctionObjectBuilder,
        builtins::{JsArrayBuffer, JsFunction, JsPromise, JsUint8Array},
    },
    property::PropertyDescriptor,
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, arg, get, hidden, js_text, object, settled, type_error};

use super::readable::{
    CONTROLLER_METHODS, READABLE_METHODS, construct_readable, controller_desired_size,
    readable_locked,
};
use super::readers::{
    BYOB_READER_METHODS, ITERATOR_METHODS, READER_METHODS, construct_reader, readable_from,
    readable_values, reader_closed,
};
use super::transform::{
    TRANSFORM_CONTROLLER_METHODS, construct_text_decoder_stream, construct_text_encoder_stream,
    construct_transform, pair_class, pair_extra, transform_controller_desired_size,
    transform_readable, transform_writable,
};
use super::writable::{
    WRITABLE_CONTROLLER_METHODS, WRITABLE_METHODS, WRITER_METHODS, construct_writable,
    construct_writer, writable_controller_signal, writable_locked, writer_closed,
    writer_desired_size, writer_ready,
};

// ─── Promises from Rust ─────────────────────────────────────────────────────────────────────

/// A promise not yet settled, and the functions that settle it.
pub(crate) fn pending(context: &mut Context) -> (JsObject, ResolvingFunctions) {
    let (promise, resolvers) = JsPromise::new_pending(context);
    (promise.into(), resolvers)
}

pub(super) fn pending_heap(context: &mut Context) -> (JsObject, HeapResolvers) {
    let (p, r) = pending(context);
    (p, HeapResolvers::from_resolvers(r))
}

pub(super) fn obj(o: &Option<HeapObj>) -> Option<JsObject> {
    o.as_ref().map(HeapObj::to_js_object)
}

pub(super) fn settle_heap(r: &HeapResolvers, outcome: Result<(), JsValue>, cx: &mut Context) {
    let _ = match outcome {
        Ok(()) => r.resolve(JsValue::undefined(), cx),
        Err(reason) => r.reject(reason, cx),
    };
}

/// What a controller holds: the stream it controls.
#[derive(Trace, JsData)]
pub(super) struct Controlled {
    pub(super) stream: HeapObj,
}

pub(super) fn controlled<T: boa_engine::object::NativeObject>(
    this: &JsValue,
    what: &str,
) -> JsResult<JsObject> {
    this.as_object()
        .and_then(|o| {
            o.downcast_ref::<Controlled>()
                .map(|c| c.stream.to_js_object())
        })
        .filter(|s| s.is::<T>())
        .ok_or_else(|| type_error(what))
}

pub(crate) fn resolve(resolvers: &ResolvingFunctions, value: JsValue, context: &mut Context) {
    let _ = resolvers
        .resolve
        .call(&JsValue::undefined(), &[value], context);
}

pub(crate) fn reject(resolvers: &ResolvingFunctions, reason: JsValue, context: &mut Context) {
    let _ = resolvers
        .reject
        .call(&JsValue::undefined(), &[reason], context);
}

/// An error as the value a promise is rejected with.
pub(crate) fn error_value(error: JsError, context: &mut Context) -> JsValue {
    error.into_opaque(context).unwrap_or_default()
}

pub(crate) fn type_error_value(message: &str, context: &mut Context) -> JsValue {
    error_value(type_error(message), context)
}

/// What a reader's `read()` answers: `{ value, done }`.
pub(super) fn step_result(value: JsValue, done: bool, context: &mut Context) -> JsValue {
    let result = object(context);
    let _ = result.set(js_string!("value"), value, false, context);
    let _ = result.set(js_string!("done"), done, false, context);
    result.into()
}

pub(super) type Reaction<T> = fn(&T, JsValue, &mut Context) -> JsResult<JsValue>;

/// `Promise.resolve(value).then(ok, err)`, with native reactions that are handed `captures`:
/// answers the promise `then` makes.
pub(crate) fn when<T: Trace + Clone + 'static>(
    context: &mut Context,
    value: JsValue,
    captures: T,
    ok: Reaction<T>,
    err: Reaction<T>,
) -> JsResult<JsObject> {
    let promise = JsPromise::resolve(value, context)?;
    let on_ok = reaction(context, captures.clone(), ok);
    let on_err = reaction(context, captures, err);
    Ok(promise.then(Some(on_ok), Some(on_err), context)?.into())
}

fn reaction<T: Trace + 'static>(context: &mut Context, captures: T, f: Reaction<T>) -> JsFunction {
    let realm = context.realm().clone();
    FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            move |_, args, captures: &T, context| f(captures, arg(args, 0), context),
            captures,
        ),
    )
    .length(1)
    .build_in(context.heap_mut())
}

/// A reaction that rethrows: a rejection kept a rejection.
pub(crate) fn rethrow<T>(_: &T, reason: JsValue, _: &mut Context) -> JsResult<JsValue> {
    Err(JsError::from_opaque(reason))
}

pub(super) fn ignore<T>(_: &T, _: JsValue, _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

/// Sets `promise`'s [[PromiseIsHandled]], as the standard does for the promises a stream
/// rejects of its own accord (a reader's `closed`, a writer's `ready` and `closed`): nobody has
/// to listen to them to keep the host from reporting an unhandled rejection. Boa has no
/// setter for the flag, so a reaction that ignores the reason is attached, which sets it.
pub(super) fn mark_handled(context: &mut Context, promise: &JsObject) {
    if let Ok(promise) = JsPromise::from_object(promise.clone()) {
        let ignore = crate::native::function(context, "", 1, |_, _, _| Ok(JsValue::undefined()));
        let _ = promise.then(None, JsFunction::from_object(ignore), context);
    }
}

/// Calls `method` of an underlying source, sink or transformer with it as `this`, and answers a
/// promise of what it answered — rejected if it threw, resolved with nothing if there is no such
/// method.
pub(super) fn promise_call(
    target: &JsValue,
    method: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if method.is_undefined() {
        return settled(Ok(JsValue::undefined()), context);
    }
    match crate::call(context, method, target, args) {
        Ok(value) => settled(Ok(value), context),
        Err(error) => {
            let reason = error_value(error, context);
            settled(Err(JsError::from_opaque(reason)), context)
        }
    }
}

/// The method `name` of `target`, which must be a function or absent.
pub(super) fn method_of(target: &JsValue, name: &str, context: &mut Context) -> JsResult<JsValue> {
    let method = get(target, name, context)?;
    if !method.is_undefined() && !method.is_callable() {
        return Err(type_error(format!("'{name}' must be a function")));
    }
    Ok(method)
}

/// A native function holding `captures`.
pub(super) fn native<T: Trace + 'static>(
    context: &mut Context,
    name: &str,
    length: usize,
    captures: T,
    f: fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue>,
) -> JsValue {
    crate::native::closure(context, name, length, f, captures).into()
}

pub(super) fn reject_type(message: &str, cx: &mut Context) -> JsResult<JsValue> {
    let reason = type_error_value(message, cx);
    settled(Err(JsError::from_opaque(reason)), cx)
}

// ─── Bytes ──────────────────────────────────────────────────────────────────────────────────

pub(crate) fn u8array(bytes: Vec<u8>, context: &mut Context) -> JsResult<JsValue> {
    Ok(JsUint8Array::from_iter(bytes, context)?.into())
}

/// Whether `value` is an `ArrayBuffer` view — a typed array or a `DataView`.
pub(super) fn is_view(value: &JsValue, context: &mut Context) -> JsResult<bool> {
    let Some(object) = value.as_object() else {
        return Ok(false);
    };
    if JsArrayBuffer::from_object(object.clone()).is_ok() {
        return Ok(false);
    }
    let buffer = object.get(js_string!("buffer"), context)?;
    Ok(buffer
        .as_object()
        .is_some_and(|b| JsArrayBuffer::from_object(b.clone()).is_ok()))
}

/// Writes `bytes` into the memory `view` looks at, from its start.
pub(super) fn write_into(view: &JsObject, bytes: &[u8], context: &mut Context) -> JsResult<()> {
    let buffer = view.get(js_string!("buffer"), context)?;
    let offset = view
        .get(js_string!("byteOffset"), context)?
        .to_length(context)? as usize;
    let buffer = buffer
        .as_object()
        .and_then(|b| JsArrayBuffer::from_object(b.clone()).ok())
        .ok_or_else(|| type_error("the view's buffer is detached"))?;
    let mut data = buffer
        .data_mut()
        .ok_or_else(|| type_error("the view's buffer is detached"))?;
    let end = (offset + bytes.len()).min(data.len());
    data[offset..end].copy_from_slice(&bytes[..end - offset]);
    Ok(())
}

/// A view of the first `count` bytes `view` looks at, of `view`'s own kind.
pub(super) fn view_of_first(
    view: &JsObject,
    count: usize,
    context: &mut Context,
) -> JsResult<JsValue> {
    let constructor = view.get(js_string!("constructor"), context)?;
    let buffer = view.get(js_string!("buffer"), context)?;
    let offset = view.get(js_string!("byteOffset"), context)?;
    let per = view.get(js_string!("BYTES_PER_ELEMENT"), context)?;
    let per = if per.is_undefined() {
        1
    } else {
        per.to_length(context)?.max(1) as usize
    };
    match constructor.as_object().filter(|c| c.is_constructor()) {
        Some(constructor) => Ok(constructor
            .construct(&[buffer, offset, (count / per).into()], None, context)?
            .into()),
        None => {
            let uint8 = context
                .intrinsics()
                .constructors()
                .typed_uint8_array()
                .constructor();
            Ok(uint8
                .construct(&[buffer, offset, count.into()], None, context)?
                .into())
        }
    }
}

// ─── The classes, made once ─────────────────────────────────────────────────────────────────

/// Every class of the standard, for the realm: made at the first touch of any of them.
#[derive(Trace)]
pub(super) struct Classes {
    pub(super) readable: HeapObj,
    pub(super) readable_proto: HeapObj,
    pub(super) default_reader: HeapObj,
    pub(super) reader_proto: HeapObj,
    pub(super) byob_reader: HeapObj,
    pub(super) byob_reader_proto: HeapObj,
    pub(super) default_controller: HeapObj,
    pub(super) controller_proto: HeapObj,
    pub(super) byte_controller: HeapObj,
    pub(super) byte_controller_proto: HeapObj,
    pub(super) writable: HeapObj,
    pub(super) writable_proto: HeapObj,
    pub(super) writer: HeapObj,
    pub(super) writer_proto: HeapObj,
    pub(super) writable_controller: HeapObj,
    pub(super) writable_controller_proto: HeapObj,
    pub(super) transform: HeapObj,
    pub(super) transform_proto: HeapObj,
    pub(super) transform_controller: HeapObj,
    pub(super) transform_controller_proto: HeapObj,
    pub(super) iterator_proto: HeapObj,
    pub(super) count_strategy: HeapObj,
    pub(super) byte_strategy: HeapObj,
    pub(super) text_encoder_stream: HeapObj,
    pub(super) text_encoder_proto: HeapObj,
    pub(super) text_decoder_stream: HeapObj,
    pub(super) text_decoder_proto: HeapObj,
}

pub(super) fn classes(context: &mut Context) -> JsResult<HeapBox<Classes>> {
    if let Some(classes) = crate::world::realm_data::<HeapBox<Classes>>(context) {
        return Ok(classes);
    }
    let classes = HeapBox::new_in(make_classes(context)?, context.heap_mut());
    crate::world::set_realm_data(context, classes.clone());
    Ok(classes)
}

/// A web class: a constructor that must be called with `new` (`construct` is handed
/// `new.target` as `this`), its prototype with `methods` and `accessors`, and `statics`.
pub(crate) fn web_class(
    context: &mut Context,
    name: &str,
    length: usize,
    construct: NativeFunctionPointer,
    methods: &[(&str, usize, NativeFunctionPointer)],
    accessors: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)],
    statics: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<(JsObject, JsObject)> {
    let constructor = crate::native::constructor(context, name, length, construct);
    let prototype = object(context);
    crate::native::interface_members(context, &prototype, methods, accessors)?;
    hidden(
        &prototype,
        js_string!("constructor"),
        constructor.clone(),
        context,
    )?;
    prototype.define_property_or_throw(
        JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(js_text(name))
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    constructor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype.clone())
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    crate::native::methods(context, &constructor, statics)?;
    Ok((constructor, prototype))
}

/// A web class's own method under a symbol: `[Symbol.asyncIterator]`.
pub(crate) fn symbol_method(
    context: &mut Context,
    target: &JsObject,
    symbol: JsSymbol,
    name: &str,
    f: NativeFunctionPointer,
) -> JsResult<()> {
    let method = crate::native::function(context, name, 0, f);
    target.define_property_or_throw(
        symbol,
        PropertyDescriptor::builder()
            .value(method)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// The prototype the object a constructor makes is made on: `new.target`'s, which `new` (or a
/// subclass's `super()`) hands a native constructor as `this`.
pub(crate) fn prototype_for(
    new_target: &JsValue,
    name: &str,
    fallback: JsObject,
    context: &mut Context,
) -> JsResult<JsObject> {
    let Some(new_target) = new_target.as_object() else {
        return Err(type_error(format!(
            "Class constructor {name} cannot be invoked without 'new'"
        )));
    };
    Ok(new_target
        .get(js_string!("prototype"), context)?
        .as_object()
        .unwrap_or(fallback))
}

fn make_classes(context: &mut Context) -> JsResult<Classes> {
    let (readable, readable_proto) = web_class(
        context,
        "ReadableStream",
        0,
        construct_readable,
        READABLE_METHODS,
        &[("locked", readable_locked, None)],
        &[("from", 1, readable_from)],
    )?;
    symbol_method(
        context,
        &readable_proto,
        JsSymbol::async_iterator(),
        "[Symbol.asyncIterator]",
        readable_values,
    )?;
    let (default_reader, reader_proto) = web_class(
        context,
        "ReadableStreamDefaultReader",
        1,
        |this, args, cx| construct_reader(this, args, cx, false),
        READER_METHODS,
        &[("closed", reader_closed, None)],
        &[],
    )?;
    let (byob_reader, byob_reader_proto) = web_class(
        context,
        "ReadableStreamBYOBReader",
        1,
        |this, args, cx| construct_reader(this, args, cx, true),
        BYOB_READER_METHODS,
        &[("closed", reader_closed, None)],
        &[],
    )?;
    let (default_controller, controller_proto) = web_class(
        context,
        "ReadableStreamDefaultController",
        0,
        crate::native::illegal_constructor,
        CONTROLLER_METHODS,
        &[("desiredSize", controller_desired_size, None)],
        &[],
    )?;
    let (byte_controller, byte_controller_proto) = web_class(
        context,
        "ReadableByteStreamController",
        0,
        crate::native::illegal_constructor,
        CONTROLLER_METHODS,
        &[
            ("desiredSize", controller_desired_size, None),
            ("byobRequest", |_, _, _| Ok(JsValue::null()), None),
        ],
        &[],
    )?;
    let (writable, writable_proto) = web_class(
        context,
        "WritableStream",
        0,
        construct_writable,
        WRITABLE_METHODS,
        &[("locked", writable_locked, None)],
        &[],
    )?;
    let (writer, writer_proto) = web_class(
        context,
        "WritableStreamDefaultWriter",
        1,
        construct_writer,
        WRITER_METHODS,
        &[
            ("ready", writer_ready, None),
            ("closed", writer_closed, None),
            ("desiredSize", writer_desired_size, None),
        ],
        &[],
    )?;
    let (writable_controller, writable_controller_proto) = web_class(
        context,
        "WritableStreamDefaultController",
        0,
        crate::native::illegal_constructor,
        WRITABLE_CONTROLLER_METHODS,
        &[("signal", writable_controller_signal, None)],
        &[],
    )?;
    let (transform, transform_proto) = web_class(
        context,
        "TransformStream",
        0,
        construct_transform,
        &[],
        &[
            ("readable", transform_readable, None),
            ("writable", transform_writable, None),
        ],
        &[],
    )?;
    let (transform_controller, transform_controller_proto) = web_class(
        context,
        "TransformStreamDefaultController",
        0,
        crate::native::illegal_constructor,
        TRANSFORM_CONTROLLER_METHODS,
        &[("desiredSize", transform_controller_desired_size, None)],
        &[],
    )?;
    let iterator_proto = object(context);
    let async_iterator = context
        .intrinsics()
        .objects()
        .iterator_prototypes()
        .async_iterator();
    iterator_proto.set_prototype_in(Some(async_iterator), context.heap_mut());
    crate::native::methods(context, &iterator_proto, ITERATOR_METHODS)?;
    let (count_strategy, _) = web_class(
        context,
        "CountQueuingStrategy",
        1,
        |this, args, cx| construct_strategy(this, args, cx, "CountQueuingStrategy"),
        &[("size", 0, |_, _, _| Ok(1.into()))],
        &[],
        &[],
    )?;
    let (byte_strategy, _) = web_class(
        context,
        "ByteLengthQueuingStrategy",
        1,
        |this, args, cx| construct_strategy(this, args, cx, "ByteLengthQueuingStrategy"),
        &[("size", 1, |_, args, cx| {
            get(&arg(args, 0), "byteLength", cx)
        })],
        &[],
        &[],
    )?;
    let (text_encoder_stream, text_encoder_proto) = pair_class(
        context,
        "TextEncoderStream",
        0,
        construct_text_encoder_stream,
        &[("encoding", |_, _, _| Ok(js_text("utf-8")), None)],
    )?;
    let (text_decoder_stream, text_decoder_proto) = pair_class(
        context,
        "TextDecoderStream",
        0,
        construct_text_decoder_stream,
        &[
            (
                "encoding",
                |this, _, cx| pair_extra(this, "encoding", cx),
                None,
            ),
            ("fatal", |this, _, cx| pair_extra(this, "fatal", cx), None),
            (
                "ignoreBOM",
                |this, _, cx| pair_extra(this, "ignoreBOM", cx),
                None,
            ),
        ],
    )?;
    let o = HeapObj::from;
    Ok(Classes {
        readable: o(readable),
        readable_proto: o(readable_proto),
        default_reader: o(default_reader),
        reader_proto: o(reader_proto),
        byob_reader: o(byob_reader),
        byob_reader_proto: o(byob_reader_proto),
        default_controller: o(default_controller),
        controller_proto: o(controller_proto),
        byte_controller: o(byte_controller),
        byte_controller_proto: o(byte_controller_proto),
        writable: o(writable),
        writable_proto: o(writable_proto),
        writer: o(writer),
        writer_proto: o(writer_proto),
        writable_controller: o(writable_controller),
        writable_controller_proto: o(writable_controller_proto),
        transform: o(transform),
        transform_proto: o(transform_proto),
        transform_controller: o(transform_controller),
        transform_controller_proto: o(transform_controller_proto),
        iterator_proto: o(iterator_proto),
        count_strategy: o(count_strategy),
        byte_strategy: o(byte_strategy),
        text_encoder_stream: o(text_encoder_stream),
        text_encoder_proto: o(text_encoder_proto),
        text_decoder_stream: o(text_decoder_stream),
        text_decoder_proto: o(text_decoder_proto),
    })
}

/// A queuing strategy: its `highWaterMark`, which it must be given, as its own.
fn construct_strategy(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    name: &str,
) -> JsResult<JsValue> {
    let Some(new_target) = this.as_object() else {
        return Err(type_error(format!(
            "Class constructor {name} cannot be invoked without 'new'"
        )));
    };
    let init = arg(args, 0);
    if !init.is_object() {
        return Err(type_error(format!(
            "{name}: the argument must be an object with a highWaterMark"
        )));
    }
    let mark = get(&init, "highWaterMark", context)?;
    if mark.is_undefined() {
        return Err(type_error(format!("{name}: highWaterMark is required")));
    }
    let mark = mark.to_number(context)?;
    let strategy = object(context);
    if let Some(prototype) = new_target
        .get(js_string!("prototype"), context)?
        .as_object()
    {
        strategy.set_prototype_in(Some(prototype), context.heap_mut());
    }
    strategy.define_property_or_throw(
        js_string!("highWaterMark"),
        PropertyDescriptor::builder()
            .value(mark)
            .writable(false)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(strategy.into())
}

/// A strategy's high-water mark (`default` when it names none) and its `size`.
pub(super) fn strategy_of(
    strategy: &JsValue,
    default: f64,
    context: &mut Context,
) -> JsResult<(f64, JsValue)> {
    let mark = get(strategy, "highWaterMark", context)?;
    let mark = if mark.is_undefined() {
        default
    } else {
        mark.to_number(context)?
    };
    if mark.is_nan() || mark < 0. {
        return Err(crate::native::range_error("Invalid highWaterMark"));
    }
    let size = get(strategy, "size", context)?;
    if !size.is_undefined() && !size.is_callable() {
        return Err(type_error("'size' must be a function"));
    }
    Ok((mark, size))
}

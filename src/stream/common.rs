//! Shared helpers for Node's `stream` module: reading/writing state fields, byte/buffer
//! conversions, high-water-mark resolution, error/destroy lifecycle, and deferred `_construct`.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
    object::{
        FunctionObjectBuilder,
        builtins::{JsPromise, JsUint8Array},
    },
};

use crate::native::{
    arg, array, closure, coded_error_value, coded_type_error, function, get, hidden, invoke,
    js_text, list_of, object,
};

use super::readable::maybe_read_more;
use super::writable::clear_buffer;
use super::writable_finish::{finish_maybe, need_finish};

// ─── Small things ────────────────────────────────────────────────────────────────────────────

pub(super) fn sget(state: &JsObject, key: &str, context: &mut Context) -> JsResult<JsValue> {
    let key = crate::native::intern_key(key);
    if state.is_ordinary() {
        let pkey = boa_engine::property::PropertyKey::String(key.clone());
        if let Some(desc) = state.borrow().properties().get(&pkey)
            && desc.is_data_descriptor()
        {
            return Ok(desc.value().cloned().unwrap_or_default());
        }
    }
    state.get(key, context)
}

pub(super) fn flag(state: &JsObject, key: &str, context: &mut Context) -> JsResult<bool> {
    Ok(sget(state, key, context)?.to_boolean())
}

pub(super) fn num(state: &JsObject, key: &str, context: &mut Context) -> JsResult<f64> {
    let value = sget(state, key, context)?;
    match value.as_number() {
        Some(n) => Ok(n),
        None if value.is_null_or_undefined() => Ok(0.),
        None => value.to_number(context),
    }
}

pub(super) fn put(
    state: &JsObject,
    key: &str,
    value: impl Into<JsValue>,
    context: &mut Context,
) -> JsResult<()> {
    state.set(crate::native::intern_key(key), value, false, context)?;
    Ok(())
}

/// A stream's `_readableState`, when it has one.
pub(super) fn rstate(stream: &JsValue, context: &mut Context) -> JsResult<Option<JsObject>> {
    let Some(obj) = stream.as_object() else {
        return Ok(None);
    };
    Ok(sget(&obj, "_readableState", context)?.as_object())
}

/// A stream's `_writableState`, when it has one.
pub(super) fn wstate(stream: &JsValue, context: &mut Context) -> JsResult<Option<JsObject>> {
    let Some(obj) = stream.as_object() else {
        return Ok(None);
    };
    Ok(sget(&obj, "_writableState", context)?.as_object())
}

pub(super) fn emit(stream: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    invoke(stream, "emit", args, context)
}

pub(super) fn listener_count(stream: &JsValue, name: &str, context: &mut Context) -> JsResult<f64> {
    let lc = get(stream, "listenerCount", context)?;
    if !lc.is_callable() {
        return Ok(0.);
    }
    crate::call(
        context,
        &lc,
        stream,
        &[crate::native::intern_key(name).into()],
    )?
    .to_number(context)
}

/// `f` with `args` a tick from now, as Node's `process.nextTick`.
pub(super) fn next_tick(context: &mut Context, f: NativeFunctionPointer, args: Vec<JsValue>) {
    let f = function(context, "", 0, f);
    crate::next_tick(context, f.into(), args);
}

/// Calls the method `name` of any value, a string's included.
pub(super) fn call_method(
    value: &JsValue,
    name: &str,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let method = value
        .to_object(context)?
        .get(JsString::from(name), context)?;
    crate::call(context, &method, value, args)
}

pub(super) fn error_value(context: &mut Context, message: &str, code: &str) -> JsValue {
    coded_error_value(context, message, code)
}

pub(super) fn type_error_value(context: &mut Context, message: &str, code: &str) -> JsValue {
    coded_type_error(context, message, code)
        .into_opaque(context)
        .unwrap_or_default()
}

/// A native function holding a state object: the handlers `pipe`, `finished` and `pipeline`
/// make share one each.
pub(super) type Handler = fn(&JsValue, &[JsValue], &JsObject, &mut Context) -> JsResult<JsValue>;

/// Like [`closure`], capturing a state [`JsObject`] in a GC-traced [`HeapObj`] slot.
pub(super) fn state_closure(
    context: &mut Context,
    name: &str,
    length: usize,
    f: Handler,
    state: &JsObject,
) -> JsObject {
    let realm = context.realm().clone();
    let f = NativeFunction::from_copy_closure_with_captures(
        move |this, args, s: &HeapObj, cx| f(this, args, &s.to_js_object(), cx),
        HeapObj::from(state.clone()),
    );
    FunctionObjectBuilder::new(&realm, f)
        .name(JsString::from(name))
        .length(length)
        .build_in(context.heap_mut())
        .into()
}

pub(super) fn nop() -> NativeFunctionPointer {
    |_, _, _| Ok(JsValue::undefined())
}

/// Realm-shared no-op callback reused by `Writable.write` when no callback is passed.
pub(super) fn shared_nop(context: &mut Context) -> JsObject {
    if let Some(cached) = crate::shared(context).stream_nop.borrow().clone() {
        return cached;
    }
    let f = function(context, "nop", 0, nop());
    *crate::shared(context).stream_nop.borrow_mut() = Some(f.clone());
    f
}

/// Whether `value` is the realm-shared `nop` callback.
pub(super) fn is_shared_nop(value: &JsValue, context: &Context) -> bool {
    value.as_object().is_some_and(|obj| {
        crate::shared(context)
            .stream_nop
            .borrow()
            .as_ref()
            .is_some_and(|nop_fn| JsObject::equals(&obj, nop_fn))
    })
}

/// Whether `value` is a `Uint8Array` — a `Buffer` is one.
pub(super) fn is_bytes(value: &JsValue) -> bool {
    value
        .as_object()
        .is_some_and(|o| JsUint8Array::from_object(o.clone()).is_ok())
}

pub(super) fn buffer_class(context: &mut Context) -> JsResult<JsValue> {
    crate::native::buffer_class(context).map(Into::into)
}

pub(super) fn is_buffer(value: &JsValue, context: &mut Context) -> JsResult<bool> {
    crate::buffer::is_buffer(value, context)
}

/// `Buffer.from(value, encoding)`.
pub(super) fn to_buffer(
    value: &JsValue,
    encoding: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let class = buffer_class(context)?;
    let mut args = vec![value.clone()];
    if !encoding.is_null_or_undefined() && !is_empty_text(encoding) {
        args.push(encoding.clone());
    }
    invoke(&class, "from", &args, context)
}

pub(super) fn is_empty_text(value: &JsValue) -> bool {
    value.as_string().is_some_and(|s| s.is_empty())
}

/// A chunk's length as a stream counts it: one in object mode, its `length` otherwise.
pub(super) fn chunk_length(
    chunk: &JsValue,
    object_mode: bool,
    context: &mut Context,
) -> JsResult<f64> {
    if object_mode {
        return Ok(1.);
    }
    if let Some(text) = chunk.as_string() {
        return Ok(text.len() as f64);
    }
    get(chunk, "length", context)?.to_number(context)
}

/// The stream module itself, from inside: its classes and its settings.
pub(super) fn module_value(context: &mut Context) -> JsResult<JsValue> {
    crate::modules::node_module(context, "stream")
}

pub(super) fn module_class(context: &mut Context, name: &str) -> JsResult<JsObject> {
    let module = module_value(context)?;
    get(&module, name, context)?
        .as_object()
        .ok_or_else(|| crate::native::type_error(format!("stream.{name} is not a class")))
}

pub(super) fn class_prototype(context: &mut Context, name: &str) -> JsResult<JsObject> {
    module_class(context, name)?
        .get(js_string!("prototype"), context)?
        .as_object()
        .ok_or_else(|| crate::native::type_error(format!("stream.{name} has no prototype")))
}

/// The prototype the module gives a stream's state objects: `Readable.ReadableState`'s and
/// `Writable.WritableState`'s.
pub(super) fn state_prototype(context: &mut Context, name: &str) -> JsResult<JsObject> {
    let module = module_value(context)?;
    let owner = if name == "ReadableState" {
        "Readable"
    } else {
        "Writable"
    };
    let class = get(&get(&module, owner, context)?, name, context)?;
    get(&class, "prototype", context)?
        .as_object()
        .ok_or_else(|| crate::native::type_error(format!("{name} has no prototype")))
}

/// The high-water mark a stream gets when its options give none: 16 objects, or 64 KiB.
pub(super) fn default_high_water_mark(object_mode: bool, context: &mut Context) -> JsResult<f64> {
    let module = module_value(context)?;
    let key = if object_mode {
        "__defaultObjectHighWaterMark"
    } else {
        "__defaultHighWaterMark"
    };
    let value = get(&module, key, context)?;
    Ok(value
        .as_number()
        .unwrap_or(if object_mode { 16. } else { 65536. }))
}

pub(super) fn high_water_mark(
    options: &JsValue,
    duplex_key: &str,
    is_duplex: bool,
    object_mode: bool,
    context: &mut Context,
) -> JsResult<f64> {
    let mut given = get(options, "highWaterMark", context)?;
    if given.is_null_or_undefined() && is_duplex {
        given = get(options, duplex_key, context)?;
    }
    if given.is_null_or_undefined() {
        return default_high_water_mark(object_mode, context);
    }
    let n = given.to_number(context)?;
    if !n.is_finite() || n < 0. {
        let message = format!(
            "The value of \"options.highWaterMark\" is invalid. Received {}",
            crate::print(&given)
        );
        return Err(coded_type_error(context, &message, "ERR_INVALID_ARG_VALUE"));
    }
    Ok(n.floor())
}

/// What the legacy `Stream` constructor does: an `EventEmitter`'s set-up.
pub(super) fn stream_setup(
    target: &JsObject,
    options: &JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let emitter = crate::events::emitter_class(context)?;
    let init = emitter.get(js_string!("init"), context)?;
    crate::call(
        context,
        &init,
        &target.clone().into(),
        std::slice::from_ref(options),
    )?;
    Ok(())
}

/// `Promise.resolve(value).then(fulfilled, rejected)`.
pub(super) fn then(
    value: &JsValue,
    fulfilled: JsValue,
    rejected: JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let promise = JsPromise::resolve(value.clone(), context)?;
    let promise: JsValue = promise.into();
    invoke(&promise, "then", &[fulfilled, rejected], context)?;
    Ok(())
}

// ─── Destroying, and errors ──────────────────────────────────────────────────────────────────

/// Keeps `error` as the first error of each side.
fn note_error(
    error: &JsValue,
    w: &Option<JsObject>,
    r: &Option<JsObject>,
    context: &mut Context,
) -> JsResult<()> {
    if error.is_null_or_undefined() {
        return Ok(());
    }
    for state in [w, r].into_iter().flatten() {
        if sget(state, "errored", context)?.is_null_or_undefined() {
            put(state, "errored", error.clone(), context)?;
        }
    }
    Ok(())
}

/// `destroy(error, callback)`: both sides marked destroyed, `_destroy` asked to let go, then
/// `error` (if any) and `close` heard a tick later.
pub(super) fn destroy(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (error, callback) = (arg(args, 0), arg(args, 1));
    let r = rstate(this, context)?;
    let w = wstate(this, context)?;
    let already = [&w, &r]
        .into_iter()
        .flatten()
        .map(|s| flag(s, "destroyed", context))
        .collect::<JsResult<Vec<_>>>()?
        .into_iter()
        .any(|d| d);
    if already {
        if callback.is_callable() {
            crate::call(context, &callback, &JsValue::undefined(), &[])?;
        }
        return Ok(this.clone());
    }
    note_error(&error, &w, &r, context)?;
    for state in [&w, &r].into_iter().flatten() {
        put(state, "destroyed", true, context)?;
    }
    let constructed = [&w, &r]
        .into_iter()
        .flatten()
        .map(|s| flag(s, "constructed", context))
        .collect::<JsResult<Vec<_>>>()?
        .into_iter()
        .all(|c| c);
    if !constructed {
        // `_construct` has not called back: destroyed once it does.
        let pending = array(context, vec![error, callback]);
        if let Some(target) = this.as_object() {
            hidden(
                &target,
                js_string!("__destroyAfterConstruct"),
                pending,
                context,
            )?;
        }
        return Ok(this.clone());
    }
    run_destroy(this, error, callback, context)?;
    Ok(this.clone())
}

fn run_destroy(
    this: &JsValue,
    error: JsValue,
    callback: JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let state = object(context);
    put(&state, "stream", this.clone(), context)?;
    put(&state, "callback", callback, context)?;
    put(&state, "called", false, context)?;
    let on_destroy = state_closure(
        context,
        "onDestroy",
        1,
        |_, args, state, cx| {
            if flag(state, "called", cx)? {
                return Ok(JsValue::undefined());
            }
            put(state, "called", true, cx)?;
            let stream = sget(state, "stream", cx)?;
            let error = arg(args, 0);
            let r = rstate(&stream, cx)?;
            let w = wstate(&stream, cx)?;
            note_error(&error, &w, &r, cx)?;
            for s in [&w, &r].into_iter().flatten() {
                put(s, "closed", true, cx)?;
            }
            let callback = sget(state, "callback", cx)?;
            if callback.is_callable() {
                crate::call(cx, &callback, &stream, std::slice::from_ref(&error))?;
            }
            if error.is_null_or_undefined() {
                next_tick(
                    cx,
                    |_, args, cx| emit_close(&arg(args, 0), cx),
                    vec![stream],
                );
            } else {
                next_tick(
                    cx,
                    |_, args, cx| {
                        emit_error(&arg(args, 0), &arg(args, 1), cx)?;
                        emit_close(&arg(args, 0), cx)
                    },
                    vec![stream, error],
                );
            }
            Ok(JsValue::undefined())
        },
        &state,
    );
    let error = if error.is_undefined() {
        JsValue::null()
    } else {
        error
    };
    if let Err(thrown) = invoke(
        this,
        "_destroy",
        &[error, on_destroy.clone().into()],
        context,
    ) {
        let thrown = thrown.into_opaque(context)?;
        crate::call(
            context,
            &on_destroy.into(),
            &JsValue::undefined(),
            &[thrown],
        )?;
    }
    Ok(())
}

fn emit_close(stream: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let r = rstate(stream, context)?;
    let w = wstate(stream, context)?;
    let mut wants = false;
    for state in [&w, &r].into_iter().flatten() {
        put(state, "closeEmitted", true, context)?;
        wants |= flag(state, "emitClose", context)?;
    }
    if wants {
        emit(stream, &[js_text("close")], context)?;
    }
    Ok(JsValue::undefined())
}

fn emit_error(stream: &JsValue, error: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let r = rstate(stream, context)?;
    let w = wstate(stream, context)?;
    for state in [&w, &r].into_iter().flatten() {
        if flag(state, "errorEmitted", context)? {
            return Ok(JsValue::undefined());
        }
    }
    for state in [&w, &r].into_iter().flatten() {
        put(state, "errorEmitted", true, context)?;
    }
    emit(stream, &[js_text("error"), error.clone()], context)?;
    Ok(JsValue::undefined())
}

/// An error a stream ran into: it destroys itself with it when it destroys itself on its own
/// (`autoDestroy`), and is only told of it otherwise.
pub(super) fn error_or_destroy(
    stream: &JsValue,
    error: JsValue,
    sync: bool,
    context: &mut Context,
) -> JsResult<()> {
    let r = rstate(stream, context)?;
    let w = wstate(stream, context)?;
    let mut auto = false;
    for state in [&w, &r].into_iter().flatten() {
        if flag(state, "destroyed", context)? {
            return Ok(());
        }
        auto |= flag(state, "autoDestroy", context)?;
    }
    if auto {
        invoke(stream, "destroy", &[error], context)?;
    } else if !error.is_null_or_undefined() {
        note_error(&error, &w, &r, context)?;
        if sync {
            next_tick(
                context,
                |_, args, cx| emit_error(&arg(args, 0), &arg(args, 1), cx),
                vec![stream.clone(), error],
            );
        } else {
            emit_error(stream, &error, context)?;
        }
    }
    Ok(())
}

/// `_undestroy`: a destroyed stream made new again, as Node's `Duplex` sometimes needs.
pub(super) fn undestroy(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let r = rstate(this, context)?;
    let w = wstate(this, context)?;
    for state in [&w, &r].into_iter().flatten() {
        for key in ["destroyed", "closed", "closeEmitted", "errorEmitted"] {
            put(state, key, false, context)?;
        }
        put(state, "errored", JsValue::null(), context)?;
    }
    if let Some(r) = &r {
        for key in ["ended", "endEmitted"] {
            put(r, key, false, context)?;
        }
    }
    if let Some(w) = &w {
        for key in ["ended", "ending", "finalCalled", "prefinished", "finished"] {
            put(w, key, false, context)?;
        }
    }
    Ok(JsValue::undefined())
}

/// `_construct`, when the stream has one: called a tick from now, and the stream waits —
/// no `_read`, `_write` or `_destroy` — until it calls back.
pub(super) fn construct_later(stream: &JsValue, context: &mut Context) -> JsResult<()> {
    if !get(stream, "_construct", context)?.is_callable() {
        return Ok(());
    }
    for state in [rstate(stream, context)?, wstate(stream, context)?]
        .into_iter()
        .flatten()
    {
        put(&state, "constructed", false, context)?;
    }
    next_tick(
        context,
        |_, args, cx| {
            let stream = arg(args, 0);
            let done = closure(
                cx,
                "onConstruct",
                1,
                |_, args, stream: &HeapVal, cx| {
                    on_constructed(&stream.to_js_value(), arg(args, 0), cx)?;
                    Ok(JsValue::undefined())
                },
                HeapVal::from(stream.clone()),
            );
            if let Err(error) = invoke(&stream, "_construct", &[done.into()], cx) {
                let error = error.into_opaque(cx)?;
                on_constructed(&stream, error, cx)?;
            }
            Ok(JsValue::undefined())
        },
        vec![stream.clone()],
    );
    Ok(())
}

fn on_constructed(stream: &JsValue, error: JsValue, context: &mut Context) -> JsResult<()> {
    let r = rstate(stream, context)?;
    let w = wstate(stream, context)?;
    for state in [&w, &r].into_iter().flatten() {
        put(state, "constructed", true, context)?;
    }
    if let Some(target) = stream.as_object() {
        let pending = target.get(js_string!("__destroyAfterConstruct"), context)?;
        if pending.is_object() {
            let pending = list_of(&pending, context)?;
            run_destroy(stream, arg(&pending, 0), arg(&pending, 1), context)?;
            return Ok(());
        }
    }
    if !error.is_null_or_undefined() {
        invoke(stream, "destroy", &[error], context)?;
        return Ok(());
    }
    if let Some(r) = &r
        && flag(r, "needReadable", context)?
    {
        maybe_read_more(stream, r, context)?;
    }
    if let Some(w) = &w {
        if num(w, "pendingcb", context)? == 0. && need_finish(w, context)? {
            finish_maybe(stream, w, false, context)?;
        } else {
            clear_buffer(stream, w, context)?;
        }
    }
    Ok(())
}

//! `Readable.toWeb` and `fromWeb`, `Writable.toWeb` and `fromWeb`, `Duplex.toWeb` and `fromWeb`:
//! the bridges between Node's streams and the web's, the way Node builds them.
//!
//! A Node stream seen as a web stream is a `ReadableStream` or `WritableStream` whose source or
//! sink drives the Node stream: a readable is paused until the web stream pulls and again once
//! its queue is full, a writable answers a write with a promise that waits for `drain` when
//! `write` said "full". A web stream seen as a Node stream is a `Readable`, `Writable` or `Duplex`
//! made with the `read`, `write`, `final` and `destroy` options, each of which reads or writes
//! the web stream's reader or writer and tells the Node stream when it is done.
//!
//! Ending goes both ways. A Node stream that ends, finishes or fails (`finished` tells which)
//! closes or errors the web stream built over it, and a premature close is an `AbortError`;
//! cancelling or aborting the web stream destroys the Node stream, and a web stream that closes
//! or errors first destroys the Node stream built over it.
//!
//! All state lives on a plain object each adapter makes, which its native handlers capture: a
//! handler is a function pointer, so the controller, the reader or writer, the flags and a
//! pending promise's resolvers are fields of that object, as the closure variables of Node's own
//! code are.

use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer, object::builtins::JsPromise,
};

use crate::native::{
    arg, construct_global, function, get, invalid_arg_type, invalid_arg_value, invoke, js_text,
    list_of, object,
};
use crate::streams;

use super::{
    Handler, buffer_class, eos, error_value, flag, is_buffer, module_class, next_tick, put, rstate,
    sget, state_closure, then, wstate,
};

// ─── What Node asks of a stream ──────────────────────────────────────────────────────────────

fn handler(
    context: &mut Context,
    name: &str,
    length: usize,
    f: Handler,
    state: &JsObject,
) -> JsValue {
    state_closure(context, name, length, f, state).into()
}

fn noop(context: &mut Context) -> JsValue {
    function(context, "", 0, |_, _, _| Ok(JsValue::undefined())).into()
}

/// Whether the stream is destroyed, as `stream.destroyed` or its state say.
fn is_destroyed(stream: &JsValue, context: &mut Context) -> JsResult<bool> {
    if get(stream, "destroyed", context)?.to_boolean() {
        return Ok(true);
    }
    let state = match wstate(stream, context)? {
        Some(state) => Some(state),
        None => rstate(stream, context)?,
    };
    match state {
        Some(state) => flag(&state, "destroyed", context),
        None => Ok(false),
    }
}

/// Whether the stream still has data to give: it says it is `readable`, and is not destroyed.
fn is_readable(stream: &JsValue, context: &mut Context) -> JsResult<bool> {
    Ok(get(stream, "readable", context)?.as_boolean() == Some(true)
        && !is_destroyed(stream, context)?)
}

/// Whether `end()` was called on the stream (or it has finished).
fn is_writable_ended(stream: &JsValue, context: &mut Context) -> JsResult<bool> {
    if get(stream, "writableEnded", context)?.as_boolean() == Some(true) {
        return Ok(true);
    }
    let Some(state) = wstate(stream, context)? else {
        return Ok(false);
    };
    if !sget(&state, "errored", context)?.is_null_or_undefined() {
        return Ok(false);
    }
    flag(&state, "ended", context)
}

/// Whether the stream takes writes: it says it is `writable`, is not destroyed, was not ended.
fn is_writable(stream: &JsValue, context: &mut Context) -> JsResult<bool> {
    Ok(get(stream, "writable", context)?.as_boolean() == Some(true)
        && !is_destroyed(stream, context)?
        && !is_writable_ended(stream, context)?)
}

/// Whether nothing more is to come from the stream or go into it.
fn is_finished(stream: &JsValue, context: &mut Context) -> JsResult<bool> {
    Ok(is_destroyed(stream, context)?
        || !(is_readable(stream, context)? || is_writable(stream, context)?))
}

/// `stream.destroy(error)`, as `stream.destroy` of Node's module does it: a stream already
/// destroyed is left alone, and one destroyed with no reason while it is not done is destroyed
/// with an `AbortError`; a thing that cannot `destroy` is `close`d.
fn destroy_stream(stream: &JsValue, error: JsValue, context: &mut Context) -> JsResult<()> {
    if !stream.is_object() || is_destroyed(stream, context)? {
        return Ok(());
    }
    let mut error = error;
    if !error.to_boolean() && !is_finished(stream, context)? {
        error = crate::events::abort_error(context, JsValue::undefined());
    }
    if get(stream, "destroy", context)?.is_callable() {
        invoke(stream, "destroy", &[error], context)?;
    } else if get(stream, "close", context)?.is_callable() {
        invoke(stream, "close", &[], context)?;
    }
    Ok(())
}

/// What a stream's error becomes for the web stream built over it: a premature close is an
/// `AbortError` that has it as its cause, and a zlib failure is a `TypeError` with the same code.
fn known_error(cause: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let code = get(&cause, "code", context)?;
    let Some(code) = code.as_string().map(|c| c.to_std_string_escaped()) else {
        return Ok(cause);
    };
    if code == "ERR_STREAM_PREMATURE_CLOSE" {
        return Ok(crate::events::abort_error(context, cause));
    }
    const ZLIB: [&str; 7] = [
        "Z_NEED_DICT",
        "Z_ERRNO",
        "Z_STREAM_ERROR",
        "Z_DATA_ERROR",
        "Z_MEM_ERROR",
        "Z_BUF_ERROR",
        "Z_VERSION_ERROR",
    ];
    if !ZLIB.contains(&code.as_str()) {
        return Ok(cause);
    }
    let error = crate::native::coded_type_error(context, "", &code).into_opaque(context)?;
    if let Some(object) = error.as_object() {
        object.set(js_string!("cause"), cause, false, context)?;
    }
    Ok(error)
}

fn premature_close(context: &mut Context) -> JsValue {
    error_value(context, "Premature close", "ERR_STREAM_PREMATURE_CLOSE")
}

/// A promise's resolvers, kept on `state` under `{name}Resolve` and `{name}Reject`; the promise
/// itself is answered.
fn pending_on(state: &JsObject, name: &str, context: &mut Context) -> JsResult<JsValue> {
    let (promise, resolvers) = streams::pending(context);
    put(state, &format!("{name}Resolve"), resolvers.resolve, context)?;
    put(state, &format!("{name}Reject"), resolvers.reject, context)?;
    Ok(promise.into())
}

/// Calls the function kept on `state` as `key`, if there is one, with `args`.
fn settle(state: &JsObject, key: &str, args: &[JsValue], context: &mut Context) -> JsResult<()> {
    let f = sget(state, key, context)?;
    if f.is_callable() {
        crate::call(context, &f, &JsValue::undefined(), args)?;
    }
    Ok(())
}

/// Throws `error` from the next tick, out of a promise's reach: a failure the stream has no
/// place to report becomes an uncaught exception, as in Node.
fn throw_later(error: JsError, context: &mut Context) -> JsResult<()> {
    let value = error.into_opaque(context)?;
    next_tick(
        context,
        |_, args, _| Err(JsError::from_opaque(arg(args, 0))),
        vec![value],
    );
    Ok(())
}

/// Destroys `stream` from the next tick, with `error`.
fn destroy_later(stream: JsValue, error: JsValue, context: &mut Context) {
    next_tick(
        context,
        |_, args, cx| {
            destroy_stream(&arg(args, 0), arg(args, 1), cx)?;
            Ok(JsValue::undefined())
        },
        vec![stream, error],
    );
}

/// A promise of the outcome of a call: what `async` code would make of it.
fn promise_of(outcome: JsResult<JsValue>, context: &mut Context) -> JsResult<JsPromise> {
    match outcome {
        Ok(value) => JsPromise::resolve(value, context),
        Err(error) => JsPromise::reject(error, context),
    }
}

// ─── Options ─────────────────────────────────────────────────────────────────────────────────

/// `validateObject(options, 'options')`, with `{}` for what is not given.
fn options_of(value: &JsValue, name: &str, context: &mut Context) -> JsResult<JsValue> {
    if value.is_undefined() {
        return Ok(object(context).into());
    }
    match value.as_object() {
        Some(o) if !o.is_array() && !o.is_callable() => Ok(value.clone()),
        _ => Err(invalid_arg_type(context, name, "of type object", value)),
    }
}

/// `validateBoolean(options.name, 'options.name')`, `default` when not given.
fn boolean_option(
    options: &JsValue,
    name: &str,
    default: bool,
    context: &mut Context,
) -> JsResult<bool> {
    let value = get(options, name, context)?;
    if value.is_undefined() {
        return Ok(default);
    }
    value.as_boolean().ok_or_else(|| {
        invalid_arg_type(
            context,
            &format!("options.{name}"),
            "of type boolean",
            &value,
        )
    })
}

/// The encoding option, which must be one `Buffer` knows when given. Node's message has the
/// name and the value the wrong way round (`The argument 'bad' is invalid. Received
/// 'options.encoding'`), and so has this one.
fn encoding_option(options: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let encoding = get(options, "encoding", context)?;
    if encoding.is_undefined() {
        return Ok(encoding);
    }
    let buffer = buffer_class(context)?;
    if !invoke(
        &buffer,
        "isEncoding",
        std::slice::from_ref(&encoding),
        context,
    )?
    .to_boolean()
    {
        return Err(invalid_arg_value(
            context,
            &crate::print(&encoding),
            &js_text("options.encoding"),
            "is invalid",
        ));
    }
    Ok(encoding)
}

/// A `Readable`, `Writable` or `Duplex` made with `options`.
fn node_stream(class: &str, options: JsObject, context: &mut Context) -> JsResult<JsValue> {
    let class = module_class(context, class)?;
    Ok(class.construct(&[options.into()], None, context)?.into())
}

/// A queuing strategy of the web: `name` is `CountQueuingStrategy` or
/// `ByteLengthQueuingStrategy`.
fn strategy_of(name: &str, high_water_mark: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let init = object(context);
    put(&init, "highWaterMark", high_water_mark, context)?;
    Ok(construct_global(context, name, &[init.into()])?.into())
}

/// A web readable that is already cancelled, and a writable that is already closed: what a Node
/// stream with nothing more to give or take becomes.
fn cancelled_readable(context: &mut Context) -> JsResult<JsValue> {
    let stream: JsValue =
        streams::new_readable(context, &JsValue::undefined(), &JsValue::undefined())?.into();
    invoke(&stream, "cancel", &[], context)?;
    Ok(stream)
}

fn closed_writable(context: &mut Context) -> JsResult<JsValue> {
    let stream: JsValue =
        streams::new_writable(context, &JsValue::undefined(), &JsValue::undefined())?.into();
    invoke(&stream, "close", &[], context)?;
    Ok(stream)
}

// ─── Readable.toWeb ──────────────────────────────────────────────────────────────────────────

/// `Readable.toWeb(streamReadable, { strategy })`: a `ReadableStream` of the stream's chunks. The
/// stream is paused whenever the web stream's queue is full, and resumed when it pulls.
fn readable_to_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (stream, options) = (arg(args, 0), arg(args, 1));
    if !get(&stream, "_readableState", context)?.is_object() {
        return Err(invalid_arg_type(
            context,
            "streamReadable",
            "an stream.Readable",
            &stream,
        ));
    }
    if is_destroyed(&stream, context)? || !is_readable(&stream, context)? {
        return cancelled_readable(context);
    }
    let object_mode = get(&stream, "readableObjectMode", context)?.to_boolean();
    let mut strategy = get(&options, "strategy", context)?;
    if !strategy.to_boolean() {
        let mark = get(&stream, "readableHighWaterMark", context)?;
        let name = if object_mode {
            "CountQueuingStrategy"
        } else {
            "ByteLengthQueuingStrategy"
        };
        strategy = strategy_of(name, mark, context)?;
    }
    let state = object(context);
    put(&state, "stream", stream.clone(), context)?;
    put(&state, "objectMode", object_mode, context)?;
    put(&state, "wasCanceled", false, context)?;

    invoke(&stream, "pause", &[], context)?;
    let ended = handler(context, "", 1, readable_ended, &state);
    let cleanup = eos(&stream, &JsValue::undefined(), ended, context)?;
    put(&state, "cleanup", cleanup, context)?;
    let on_data = handler(context, "onData", 1, readable_data, &state);
    invoke(&stream, "on", &[js_text("data"), on_data], context)?;

    let source = object(context);
    let start = handler(
        context,
        "start",
        1,
        |_, args, state, cx| {
            put(state, "controller", arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let pull = handler(
        context,
        "pull",
        0,
        |_, _, state, cx| invoke(&sget(state, "stream", cx)?, "resume", &[], cx),
        &state,
    );
    let cancel = handler(
        context,
        "cancel",
        1,
        |_, args, state, cx| {
            put(state, "wasCanceled", true, cx)?;
            destroy_stream(&sget(state, "stream", cx)?, arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    put(&source, "start", start, context)?;
    put(&source, "pull", pull, context)?;
    put(&source, "cancel", cancel, context)?;
    Ok(streams::new_readable(context, &source.into(), &strategy)?.into())
}

/// A chunk of the Node stream: queued as a copy (a `Buffer` may be a view of a pool), and the
/// stream paused once the web stream wants no more.
fn readable_data(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut chunk = arg(args, 0);
    if !flag(state, "objectMode", context)? && is_buffer(&chunk, context)? {
        chunk = construct_global(context, "Uint8Array", &[chunk])?.into();
    }
    let controller = sget(state, "controller", context)?;
    invoke(&controller, "enqueue", &[chunk], context)?;
    let wanted = get(&controller, "desiredSize", context)?.to_number(context)?;
    if wanted <= 0. {
        invoke(&sget(state, "stream", context)?, "pause", &[], context)?;
    }
    Ok(JsValue::undefined())
}

/// The Node readable is done: the web stream ends the way it did, unless the web stream was
/// cancelled, which is what ended the Node stream.
fn readable_ended(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let error = known_error(arg(args, 0), context)?;
    settle(state, "cleanup", &[], context)?;
    let stream = sget(state, "stream", context)?;
    // A legacy stream may still say `error` once more.
    let guard = noop(context);
    invoke(&stream, "on", &[js_text("error"), guard], context)?;
    let controller = sget(state, "controller", context)?;
    if error.to_boolean() {
        return invoke(&controller, "error", &[error], context);
    }
    if flag(state, "wasCanceled", context)? {
        return Ok(JsValue::undefined());
    }
    invoke(&controller, "close", &[], context)
}

// ─── Writable.toWeb ──────────────────────────────────────────────────────────────────────────

/// `Writable.toWeb(streamWritable)`: a `WritableStream` that writes to the stream. A write that
/// the stream will not take yet waits for `drain`, and so holds back the web stream's next one.
fn writable_to_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let stream = arg(args, 0);
    // Not `isWritableNodeStream`: a `Duplex` that is not writable passes, to give a closed stream.
    let shaped =
        get(&stream, "write", context)?.is_callable() && get(&stream, "on", context)?.is_callable();
    if !shaped {
        return Err(invalid_arg_type(
            context,
            "streamWritable",
            "an stream.Writable",
            &stream,
        ));
    }
    if is_destroyed(&stream, context)? || !is_writable(&stream, context)? {
        return closed_writable(context);
    }
    let mark = get(&stream, "writableHighWaterMark", context)?;
    let strategy = if get(&stream, "writableObjectMode", context)?.to_boolean() {
        strategy_of("CountQueuingStrategy", mark, context)?
    } else {
        let plain = object(context);
        put(&plain, "highWaterMark", mark, context)?;
        plain.into()
    };
    let state = object(context);
    put(&state, "stream", stream.clone(), context)?;
    put(&state, "closing", false, context)?;

    let finished = handler(context, "", 1, writable_finished, &state);
    let cleanup = eos(&stream, &JsValue::undefined(), finished, context)?;
    put(&state, "cleanup", cleanup, context)?;
    let on_drain = handler(
        context,
        "onDrain",
        0,
        |_, _, state, cx| {
            settle(state, "backpressureResolve", &[], cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    invoke(&stream, "on", &[js_text("drain"), on_drain], context)?;

    let sink = object(context);
    let start = handler(
        context,
        "start",
        1,
        |_, args, state, cx| {
            put(state, "controller", arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let write = handler(context, "write", 1, writable_write, &state);
    let abort = handler(
        context,
        "abort",
        1,
        |_, args, state, cx| {
            destroy_stream(&sget(state, "stream", cx)?, arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let close = handler(context, "close", 0, writable_close, &state);
    put(&sink, "start", start, context)?;
    put(&sink, "write", write, context)?;
    put(&sink, "abort", abort, context)?;
    put(&sink, "close", close, context)?;
    Ok(streams::new_writable(context, &sink.into(), &strategy)?.into())
}

/// A chunk for the Node stream. The write is always made: a stream that is over its mark
/// because something else filled it still takes the chunk into its buffer, and the web stream
/// waits for `drain` before the next.
fn writable_write(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let stream = sget(state, "stream", context)?;
    let needed_drain = get(&stream, "writableNeedDrain", context)?.to_boolean();
    let accepted = invoke(&stream, "write", &[arg(args, 0)], context)?.to_boolean();
    if accepted && !needed_drain {
        return Ok(JsValue::undefined());
    }
    let promise = pending_on(state, "backpressure", context)?;
    let forget = handler(
        context,
        "",
        0,
        |_, _, state, cx| {
            put(state, "backpressureResolve", JsValue::undefined(), cx)?;
            put(state, "backpressureReject", JsValue::undefined(), cx)?;
            Ok(JsValue::undefined())
        },
        state,
    );
    invoke(&promise, "finally", &[forget], context)
}

/// Closing the web stream ends the Node stream, and is done when the Node stream says so.
fn writable_close(
    _: &JsValue,
    _: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let stream = sget(state, "stream", context)?;
    if !flag(state, "closing", context)? && !is_writable_ended(&stream, context)? {
        put(state, "closing", true, context)?;
        let promise = pending_on(state, "closing", context)?;
        invoke(&stream, "end", &[], context)?;
        return Ok(promise);
    }
    put(state, "controller", JsValue::undefined(), context)?;
    Ok(JsValue::undefined())
}

/// The Node writable is done: a failure rejects what the web stream waits for and errors it; a
/// finish settles the close; a finish nobody asked for is an abort.
fn writable_finished(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let error = known_error(arg(args, 0), context)?;
    settle(state, "cleanup", &[], context)?;
    let stream = sget(state, "stream", context)?;
    let guard = noop(context);
    invoke(&stream, "on", &[js_text("error"), guard], context)?;
    let controller = sget(state, "controller", context)?;
    if !error.is_null_or_undefined() {
        settle(
            state,
            "backpressureReject",
            std::slice::from_ref(&error),
            context,
        )?;
        if flag(state, "closing", context)? {
            settle(
                state,
                "closingReject",
                std::slice::from_ref(&error),
                context,
            )?;
            put(state, "closing", false, context)?;
        }
        if controller.is_object() {
            invoke(&controller, "error", &[error], context)?;
        }
        put(state, "controller", JsValue::undefined(), context)?;
        return Ok(JsValue::undefined());
    }
    if flag(state, "closing", context)? {
        settle(state, "closingResolve", &[], context)?;
        put(state, "closing", false, context)?;
        return Ok(JsValue::undefined());
    }
    if controller.is_object() {
        let aborted = crate::events::abort_error(context, JsValue::undefined());
        invoke(&controller, "error", &[aborted], context)?;
    }
    put(state, "controller", JsValue::undefined(), context)?;
    Ok(JsValue::undefined())
}

// ─── Duplex.toWeb ────────────────────────────────────────────────────────────────────────────

/// `Duplex.toWeb(duplex)`: `{ readable, writable }` over the two sides, a side the stream does
/// not have being a stream already closed.
fn duplex_to_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let duplex = arg(args, 0);
    if !get(&duplex, "_writableState", context)?.is_object()
        || !get(&duplex, "_readableState", context)?.is_object()
    {
        return Err(invalid_arg_type(
            context,
            "duplex",
            "an stream.Duplex",
            &duplex,
        ));
    }
    let pair = object(context);
    if is_destroyed(&duplex, context)? {
        let writable = closed_writable(context)?;
        let readable = cancelled_readable(context)?;
        put(&pair, "readable", readable, context)?;
        put(&pair, "writable", writable, context)?;
        return Ok(pair.into());
    }
    let writable = if is_writable(&duplex, context)? {
        writable_to_web(
            &JsValue::undefined(),
            std::slice::from_ref(&duplex),
            context,
        )?
    } else {
        closed_writable(context)?
    };
    let readable = if is_readable(&duplex, context)? {
        readable_to_web(
            &JsValue::undefined(),
            std::slice::from_ref(&duplex),
            context,
        )?
    } else {
        cancelled_readable(context)?
    };
    put(&pair, "writable", writable, context)?;
    put(&pair, "readable", readable, context)?;
    Ok(pair.into())
}

// ─── The Node stream's callbacks, over a web stream's reader and writer ─────────────────────

/// What one `write`, `writev`, `final` or `destroy` of an adapter needs to answer: the adapter's
/// state, the Node callback, and what it was asked to do.
fn call_of(state: &JsObject, callback: JsValue, context: &mut Context) -> JsResult<JsObject> {
    let call = object(context);
    put(&call, "state", state.clone(), context)?;
    put(&call, "callback", callback, context)?;
    Ok(call)
}

fn state_of(call: &JsObject, context: &mut Context) -> JsResult<JsObject> {
    sget(call, "state", context)?
        .as_object()
        .ok_or_else(|| crate::native::type_error("an adapter without its state"))
}

/// Answers the Node stream's callback with `error`. A callback that throws is not for the
/// promise it was called from: the stream is destroyed with what it threw, a tick later.
fn answer(call: &JsObject, error: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let callback = sget(call, "callback", context)?;
    if let Err(thrown) = crate::call(context, &callback, &JsValue::undefined(), &[error]) {
        let thrown = thrown.into_opaque(context)?;
        let stream = sget(&state_of(call, context)?, "stream", context)?;
        destroy_later(stream, thrown, context);
    }
    Ok(JsValue::undefined())
}

/// `then(done, done)` for a call: its callback is answered with nothing, or with the reason.
fn answered_by(promise: &JsValue, call: &JsObject, context: &mut Context) -> JsResult<()> {
    let ok = handler(
        context,
        "",
        0,
        |_, _, call, cx| answer(call, JsValue::undefined(), cx),
        call,
    );
    let failed = handler(
        context,
        "",
        1,
        |_, args, call, cx| answer(call, arg(args, 0), cx),
        call,
    );
    then(promise, ok, failed, context)
}

/// The same for a `destroy`, whose callback is answered with the reason it was given whatever
/// became of the reader or writer, and whose callback's throwing is an uncaught exception.
fn destroyed_by(promise: &JsValue, call: &JsObject, context: &mut Context) -> JsResult<()> {
    let done = handler(context, "", 0, destroy_answer, call);
    then(promise, done.clone(), done, context)
}

fn destroy_answer(
    _: &JsValue,
    _: &[JsValue],
    call: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let (callback, error) = (
        sget(call, "callback", context)?,
        sget(call, "error", context)?,
    );
    if let Err(thrown) = crate::call(context, &callback, &JsValue::undefined(), &[error]) {
        throw_later(thrown, context)?;
    }
    Ok(JsValue::undefined())
}

/// `write(chunk, encoding, callback)`: written to the writer once it is ready.
fn adapter_write(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 2), context)?;
    put(&call, "chunk", arg(args, 0), context)?;
    let ready = get(&sget(state, "writer", context)?, "ready", context)?;
    let write = handler(
        context,
        "",
        0,
        |_, _, call, cx| {
            let writer = sget(&state_of(call, cx)?, "writer", cx)?;
            let written = invoke(&writer, "write", &[sget(call, "chunk", cx)?], cx)?;
            answered_by(&written, call, cx)?;
            Ok(JsValue::undefined())
        },
        &call,
    );
    let failed = handler(
        context,
        "",
        1,
        |_, args, call, cx| answer(call, arg(args, 0), cx),
        &call,
    );
    then(&ready, write, failed, context)?;
    Ok(JsValue::undefined())
}

/// `writev(chunks, callback)`: every chunk written to the writer once it is ready, answered
/// when all are.
fn adapter_writev(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 1), context)?;
    put(&call, "chunks", arg(args, 0), context)?;
    let ready = get(&sget(state, "writer", context)?, "ready", context)?;
    let write_all = handler(
        context,
        "",
        0,
        |_, _, call, cx| {
            let writer = sget(&state_of(call, cx)?, "writer", cx)?;
            let mut written = Vec::new();
            for item in list_of(&sget(call, "chunks", cx)?, cx)? {
                let chunk = get(&item, "chunk", cx)?;
                let outcome = invoke(&writer, "write", &[chunk], cx);
                written.push(promise_of(outcome, cx)?);
            }
            let all = JsPromise::all(written, cx)?;
            answered_by(&all.into(), call, cx)?;
            Ok(JsValue::undefined())
        },
        &call,
    );
    let failed = handler(
        context,
        "",
        1,
        |_, args, call, cx| answer(call, arg(args, 0), cx),
        &call,
    );
    then(&ready, write_all, failed, context)?;
    Ok(JsValue::undefined())
}

/// `final(callback)`: the writer closed, unless the web stream closed before the Node stream.
fn adapter_final(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 0), context)?;
    if flag(state, "writableClosed", context)? {
        answer(&call, JsValue::undefined(), context)?;
        return Ok(JsValue::undefined());
    }
    let closed = invoke(&sget(state, "writer", context)?, "close", &[], context)?;
    answered_by(&closed, &call, context)?;
    Ok(JsValue::undefined())
}

/// `read()`: one read of the reader, pushed when it comes; a failed read destroys the stream.
fn adapter_read(
    _: &JsValue,
    _: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let read = invoke(&sget(state, "reader", context)?, "read", &[], context)?;
    let pushed = handler(
        context,
        "",
        1,
        |_, args, state, cx| {
            let stream = sget(state, "stream", cx)?;
            let result = arg(args, 0);
            let chunk = if get(&result, "done", cx)?.to_boolean() {
                JsValue::null()
            } else {
                get(&result, "value", cx)?
            };
            if let Err(error) = invoke(&stream, "push", &[chunk], cx) {
                let error = error.into_opaque(cx)?;
                destroy_stream(&stream, error, cx)?;
            }
            Ok(JsValue::undefined())
        },
        state,
    );
    let failed = handler(
        context,
        "",
        1,
        |_, args, state, cx| {
            destroy_stream(&sget(state, "stream", cx)?, arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        state,
    );
    then(&read, pushed, failed, context)?;
    Ok(JsValue::undefined())
}

/// `destroy(error, callback)` of a stream with a writer: the writer aborted with the error, or
/// closed when there is none, unless the web stream is closed already.
fn adapter_destroy_writable(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 1), context)?;
    put(&call, "error", arg(args, 0), context)?;
    let writer = sget(state, "writer", context)?;
    if flag(state, "writableClosed", context)? {
        destroy_answer(&JsValue::undefined(), &[], &call, context)?;
    } else if arg(args, 0).is_null_or_undefined() {
        let closed = invoke(&writer, "close", &[], context)?;
        destroyed_by(&closed, &call, context)?;
    } else {
        let aborted = invoke(&writer, "abort", &[arg(args, 0)], context)?;
        destroyed_by(&aborted, &call, context)?;
    }
    Ok(JsValue::undefined())
}

/// `destroy(error, callback)` of a stream with a reader: the reader cancelled with the error,
/// unless the web stream is closed already.
fn adapter_destroy_readable(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 1), context)?;
    put(&call, "error", arg(args, 0), context)?;
    if flag(state, "readableClosed", context)? {
        destroy_answer(&JsValue::undefined(), &[], &call, context)?;
    } else {
        let cancelled = invoke(
            &sget(state, "reader", context)?,
            "cancel",
            &[arg(args, 0)],
            context,
        )?;
        destroyed_by(&cancelled, &call, context)?;
    }
    Ok(JsValue::undefined())
}

/// `destroy(error, callback)` of a duplex: the writer aborted and the reader cancelled, both
/// with the error, those of them that are not closed already.
fn adapter_destroy_duplex(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let call = call_of(state, arg(args, 1), context)?;
    put(&call, "error", arg(args, 0), context)?;
    let (writable_closed, readable_closed) = (
        flag(state, "writableClosed", context)?,
        flag(state, "readableClosed", context)?,
    );
    if writable_closed && readable_closed {
        destroy_answer(&JsValue::undefined(), &[], &call, context)?;
        return Ok(JsValue::undefined());
    }
    let mut sides = Vec::new();
    for (closed, key, method) in [
        (writable_closed, "writer", "abort"),
        (readable_closed, "reader", "cancel"),
    ] {
        let outcome = if closed {
            Ok(JsValue::undefined())
        } else {
            invoke(
                &sget(state, key, context)?,
                method,
                &[arg(args, 0)],
                context,
            )
        };
        sides.push(promise_of(outcome, context)?);
    }
    let both = JsPromise::all(sides, context)?;
    destroyed_by(&both.into(), &call, context)?;
    Ok(JsValue::undefined())
}

// ─── What the web stream's ending does to the Node stream ───────────────────────────────────

/// Watches the writer's `closed`: closing before the Node stream was ended is a premature close.
fn watch_writer(state: &JsObject, context: &mut Context) -> JsResult<()> {
    let closed = get(&sget(state, "writer", context)?, "closed", context)?;
    let ok = handler(
        context,
        "",
        0,
        |_, _, state, cx| {
            put(state, "writableClosed", true, cx)?;
            let stream = sget(state, "stream", cx)?;
            if !is_writable_ended(&stream, cx)? {
                let error = premature_close(cx);
                destroy_stream(&stream, error, cx)?;
            }
            Ok(JsValue::undefined())
        },
        state,
    );
    then(
        &closed,
        ok,
        handler(context, "", 1, side_failed, state),
        context,
    )
}

/// Watches the reader's `closed`: an error of the web stream destroys the Node stream.
fn watch_reader(state: &JsObject, context: &mut Context) -> JsResult<()> {
    let closed = get(&sget(state, "reader", context)?, "closed", context)?;
    let ok = handler(
        context,
        "",
        0,
        |_, _, state, cx| {
            put(state, "readableClosed", true, cx)?;
            Ok(JsValue::undefined())
        },
        state,
    );
    then(
        &closed,
        ok,
        handler(context, "", 1, side_failed, state),
        context,
    )
}

/// A web stream errored: both sides are over, and the Node stream is destroyed with the error.
fn side_failed(
    _: &JsValue,
    args: &[JsValue],
    state: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    put(state, "writableClosed", true, context)?;
    put(state, "readableClosed", true, context)?;
    destroy_stream(&sget(state, "stream", context)?, arg(args, 0), context)?;
    Ok(JsValue::undefined())
}

// ─── Readable.fromWeb, Writable.fromWeb, Duplex.fromWeb ──────────────────────────────────────

fn function_option(
    options: &JsObject,
    name: &str,
    length: usize,
    f: Handler,
    state: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    let f = handler(context, name, length, f, state);
    put(options, name, f, context)
}

/// `Readable.fromWeb(readableStream, options)`: a `Readable` that reads the stream one chunk at
/// a time, as it is asked for more.
fn readable_from_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let web = arg(args, 0);
    if !streams::is_readable(&web) {
        return Err(invalid_arg_type(
            context,
            "readableStream",
            "an instance of ReadableStream",
            &web,
        ));
    }
    let options = options_of(&arg(args, 1), "options", context)?;
    let encoding = encoding_option(&options, context)?;
    let object_mode = boolean_option(&options, "objectMode", false, context)?;
    let reader = invoke(&web, "getReader", &[], context)?;

    let state = object(context);
    put(&state, "reader", reader, context)?;
    put(&state, "readableClosed", false, context)?;
    let given = object(context);
    put(&given, "objectMode", object_mode, context)?;
    let mark = get(&options, "highWaterMark", context)?;
    put(&given, "highWaterMark", mark, context)?;
    put(&given, "encoding", encoding, context)?;
    let signal = get(&options, "signal", context)?;
    put(&given, "signal", signal, context)?;
    function_option(&given, "read", 0, adapter_read, &state, context)?;
    function_option(
        &given,
        "destroy",
        2,
        adapter_destroy_readable,
        &state,
        context,
    )?;
    let stream = node_stream("Readable", given, context)?;
    put(&state, "stream", stream.clone(), context)?;
    watch_reader(&state, context)?;
    Ok(stream)
}

/// `Writable.fromWeb(writableStream, options)`: a `Writable` that writes to the stream, a chunk
/// when the writer is ready for it.
fn writable_from_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let web = arg(args, 0);
    if !streams::is_writable(&web) {
        return Err(invalid_arg_type(
            context,
            "writableStream",
            "an instance of WritableStream",
            &web,
        ));
    }
    let options = options_of(&arg(args, 1), "options", context)?;
    let object_mode = boolean_option(&options, "objectMode", false, context)?;
    let decode_strings = boolean_option(&options, "decodeStrings", true, context)?;
    let writer = invoke(&web, "getWriter", &[], context)?;

    let state = object(context);
    put(&state, "writer", writer, context)?;
    put(&state, "writableClosed", false, context)?;
    let given = object(context);
    let mark = get(&options, "highWaterMark", context)?;
    put(&given, "highWaterMark", mark, context)?;
    put(&given, "objectMode", object_mode, context)?;
    put(&given, "decodeStrings", decode_strings, context)?;
    let signal = get(&options, "signal", context)?;
    put(&given, "signal", signal, context)?;
    function_option(&given, "writev", 2, adapter_writev, &state, context)?;
    function_option(&given, "write", 3, adapter_write, &state, context)?;
    function_option(
        &given,
        "destroy",
        2,
        adapter_destroy_writable,
        &state,
        context,
    )?;
    function_option(&given, "final", 1, adapter_final, &state, context)?;
    let stream = node_stream("Writable", given, context)?;
    put(&state, "stream", stream.clone(), context)?;
    watch_writer(&state, context)?;
    Ok(stream)
}

/// `Duplex.fromWeb({ readable, writable }, options)`: a `Duplex` that reads one stream and
/// writes the other.
fn duplex_from_web(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pair = options_of(&arg(args, 0), "pair", context)?;
    let readable = get(&pair, "readable", context)?;
    let writable = get(&pair, "writable", context)?;
    if !streams::is_readable(&readable) {
        return Err(invalid_arg_type(
            context,
            "pair.readable",
            "an instance of ReadableStream",
            &readable,
        ));
    }
    if !streams::is_writable(&writable) {
        return Err(invalid_arg_type(
            context,
            "pair.writable",
            "an instance of WritableStream",
            &writable,
        ));
    }
    let options = options_of(&arg(args, 1), "options", context)?;
    let allow_half_open = match get(&options, "allowHalfOpen", context)? {
        v if v.is_undefined() => JsValue::from(false),
        v => v,
    };
    let object_mode = boolean_option(&options, "objectMode", false, context)?;
    let encoding = encoding_option(&options, context)?;
    let decode_strings = match get(&options, "decodeStrings", context)? {
        v if v.is_undefined() => JsValue::from(true),
        v => v,
    };
    let writer = invoke(&writable, "getWriter", &[], context)?;
    let reader = invoke(&readable, "getReader", &[], context)?;

    let state = object(context);
    put(&state, "writer", writer, context)?;
    put(&state, "reader", reader, context)?;
    put(&state, "writableClosed", false, context)?;
    put(&state, "readableClosed", false, context)?;
    let given = object(context);
    put(&given, "allowHalfOpen", allow_half_open, context)?;
    let mark = get(&options, "highWaterMark", context)?;
    put(&given, "highWaterMark", mark, context)?;
    put(&given, "objectMode", object_mode, context)?;
    put(&given, "encoding", encoding, context)?;
    put(&given, "decodeStrings", decode_strings, context)?;
    let signal = get(&options, "signal", context)?;
    put(&given, "signal", signal, context)?;
    function_option(&given, "writev", 2, adapter_writev, &state, context)?;
    function_option(&given, "write", 3, adapter_write, &state, context)?;
    function_option(&given, "final", 1, adapter_final, &state, context)?;
    function_option(&given, "read", 0, adapter_read, &state, context)?;
    function_option(
        &given,
        "destroy",
        2,
        adapter_destroy_duplex,
        &state,
        context,
    )?;
    let stream = node_stream("Duplex", given, context)?;
    put(&state, "stream", stream.clone(), context)?;
    watch_writer(&state, context)?;
    watch_reader(&state, context)?;
    Ok(stream)
}

// ─── The statics ─────────────────────────────────────────────────────────────────────────────

/// `fromWeb` and `toWeb` on the three classes, where `Readable.from` is.
pub(super) fn install(
    context: &mut Context,
    readable: &JsObject,
    writable: &JsObject,
    duplex: &JsObject,
) -> JsResult<()> {
    let statics: [(&JsObject, &str, usize, NativeFunctionPointer); 6] = [
        (readable, "fromWeb", 2, readable_from_web),
        (readable, "toWeb", 2, readable_to_web),
        (writable, "fromWeb", 2, writable_from_web),
        (writable, "toWeb", 1, writable_to_web),
        (duplex, "fromWeb", 2, duplex_from_web),
        (duplex, "toWeb", 1, duplex_to_web),
    ];
    for (class, name, length, f) in statics {
        let f = function(context, name, length, f);
        class.set(JsString::from(name), f, false, context)?;
    }
    Ok(())
}

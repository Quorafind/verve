//! `Writable` core: `WritableState`, `write`, write buffering, `_write`/`_writev`,
//! `drain`, and `cork`/`uncork`.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, heap::HeapVal, js_string,
    object::builtins::JsArray,
};

use crate::native::{
    arg, array, closure, coded_type_error, function, get, hidden, invoke, js_text, list_of, object,
};

use super::common::{
    chunk_length, construct_later, emit, error_or_destroy, error_value, flag, high_water_mark,
    is_buffer, is_bytes, is_empty_text, next_tick, nop, num, put, rstate, sget, state_closure,
    state_prototype, stream_setup, to_buffer, wstate,
};
use super::compose::add_abort_signal;
use super::writable_finish::{error_buffer, finish_maybe};

// ─── Writable ────────────────────────────────────────────────────────────────────────────────

fn writable_state(
    stream: &JsObject,
    options: &JsValue,
    is_duplex: bool,
    context: &mut Context,
) -> JsResult<JsObject> {
    let state = object(context);
    if let Ok(prototype) = state_prototype(context, "WritableState") {
        state.set_prototype_in(Some(prototype), context.heap_mut());
    }
    let object_mode = get(options, "objectMode", context)?.to_boolean()
        || (is_duplex && get(options, "writableObjectMode", context)?.to_boolean());
    let hwm = high_water_mark(
        options,
        "writableHighWaterMark",
        is_duplex,
        object_mode,
        context,
    )?;
    put(&state, "objectMode", object_mode, context)?;
    state.create_data_property_or_throw(js_string!("highWaterMark"), hwm, context)?;
    for key in [
        "finalCalled",
        "needDrain",
        "ending",
        "ended",
        "finished",
        "destroyed",
        "writing",
        "bufferProcessing",
        "prefinished",
        "errorEmitted",
        "closed",
        "closeEmitted",
    ] {
        put(&state, key, false, context)?;
    }
    put(
        &state,
        "decodeStrings",
        !get(options, "decodeStrings", context)?.strict_equals(&false.into()),
        context,
    )?;
    let default_encoding = get(options, "defaultEncoding", context)?;
    put(
        &state,
        "defaultEncoding",
        if default_encoding.is_null_or_undefined() {
            js_text("utf8")
        } else {
            default_encoding
        },
        context,
    )?;
    put(&state, "length", 0, context)?;
    put(&state, "corked", 0, context)?;
    put(&state, "sync", true, context)?;
    let onwrite = state_closure(
        context,
        "onwrite",
        1,
        |_, args, stream, cx| {
            on_write(&stream.clone().into(), arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        },
        stream,
    );
    put(&state, "onwrite", onwrite, context)?;
    put(&state, "writecb", JsValue::null(), context)?;
    put(&state, "writelen", 0, context)?;
    put(&state, "afterWriteTickInfo", JsValue::null(), context)?;
    put(&state, "buffered", JsArray::new(context)?, context)?;
    put(&state, "bufferedIndex", 0, context)?;
    put(&state, "allBuffers", true, context)?;
    put(&state, "allNoop", true, context)?;
    put(&state, "pendingcb", 0, context)?;
    put(&state, "constructed", true, context)?;
    put(
        &state,
        "emitClose",
        !get(options, "emitClose", context)?.strict_equals(&false.into()),
        context,
    )?;
    put(
        &state,
        "autoDestroy",
        !get(options, "autoDestroy", context)?.strict_equals(&false.into()),
        context,
    )?;
    put(&state, "errored", JsValue::null(), context)?;
    hidden(
        &state,
        js_string!("__onFinished"),
        JsArray::new(context)?,
        context,
    )?;
    Ok(state)
}

pub(super) fn writable_setup(
    target: &JsObject,
    options: &JsValue,
    is_duplex: bool,
    context: &mut Context,
) -> JsResult<()> {
    let state = writable_state(target, options, is_duplex, context)?;
    target.set(js_string!("_writableState"), state, false, context)?;
    if options.is_object() {
        for (option, method) in [
            ("write", "_write"),
            ("writev", "_writev"),
            ("destroy", "_destroy"),
            ("final", "_final"),
            ("construct", "_construct"),
        ] {
            let f = get(options, option, context)?;
            if f.is_callable() {
                target.set(JsString::from(method), f, false, context)?;
            }
        }
    }
    Ok(())
}

pub(super) fn writable_init(
    target: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<()> {
    let options = arg(args, 0);
    writable_setup(target, &options, false, context)?;
    stream_setup(target, &options, context)?;
    let signal = get(&options, "signal", context)?;
    if signal.is_object() {
        add_abort_signal(&signal, &target.clone().into(), context)?;
    }
    construct_later(&target.clone().into(), context)
}

/// `write(chunk, encoding, callback)`: written at once when nothing is being written, kept in
/// order otherwise; answers whether the buffer is still under the high-water mark.
pub(super) fn write(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state =
        wstate(this, context)?.ok_or_else(|| crate::native::type_error("not a writable stream"))?;
    let mut chunk = arg(args, 0);
    let (mut encoding, mut callback) = (arg(args, 1), arg(args, 2));
    if encoding.is_callable() {
        callback = encoding;
        encoding = JsValue::null();
    }
    if encoding.is_null_or_undefined() || is_empty_text(&encoding) {
        encoding = sget(&state, "defaultEncoding", context)?;
    }
    if !callback.is_callable() {
        callback = function(context, "nop", 0, nop()).into();
    }
    if chunk.is_null() {
        return Err(coded_type_error(
            context,
            "May not write null values to stream",
            "ERR_STREAM_NULL_VALUES",
        ));
    }
    if !flag(&state, "objectMode", context)? {
        if chunk.is_string() {
            if flag(&state, "decodeStrings", context)? {
                chunk = to_buffer(&chunk, &encoding, context)?;
                encoding = js_text("buffer");
            }
        } else if is_bytes(&chunk) {
            if !is_buffer(&chunk, context)? {
                chunk = to_buffer(&chunk, &JsValue::undefined(), context)?;
            }
            encoding = js_text("buffer");
        } else {
            return Err(coded_type_error(
                context,
                "The \"chunk\" argument must be of type string or an instance of Buffer, TypedArray, or DataView.",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
    }
    let error = if flag(&state, "ending", context)? {
        Some(error_value(
            context,
            "write after end",
            "ERR_STREAM_WRITE_AFTER_END",
        ))
    } else if flag(&state, "destroyed", context)? {
        Some(error_value(
            context,
            "Cannot call write after a stream was destroyed",
            "ERR_STREAM_DESTROYED",
        ))
    } else {
        None
    };
    if let Some(error) = error {
        crate::next_tick(context, callback, vec![error.clone()]);
        error_or_destroy(this, error.clone(), true, context)?;
        return Ok(error);
    }
    let pending = num(&state, "pendingcb", context)? + 1.;
    put(&state, "pendingcb", pending, context)?;
    Ok(write_or_buffer(this, &state, chunk, encoding, callback, context)?.into())
}

fn write_or_buffer(
    stream: &JsValue,
    state: &JsObject,
    chunk: JsValue,
    encoding: JsValue,
    callback: JsValue,
    context: &mut Context,
) -> JsResult<bool> {
    let object_mode = flag(state, "objectMode", context)?;
    let len = chunk_length(&chunk, object_mode, context)?;
    let length = num(state, "length", context)? + len;
    put(state, "length", length, context)?;
    let ok = length < num(state, "highWaterMark", context)?;
    if !ok {
        put(state, "needDrain", true, context)?;
    }
    if flag(state, "writing", context)?
        || num(state, "corked", context)? > 0.
        || !sget(state, "errored", context)?.is_null_or_undefined()
        || !flag(state, "constructed", context)?
    {
        let entry = object(context);
        put(&entry, "chunk", chunk, context)?;
        put(&entry, "encoding", encoding.clone(), context)?;
        put(&entry, "callback", callback.clone(), context)?;
        invoke(
            &sget(state, "buffered", context)?,
            "push",
            &[entry.into()],
            context,
        )?;
        if flag(state, "allBuffers", context)?
            && encoding
                .as_string()
                .is_none_or(|e| e.to_std_string_escaped() != "buffer")
        {
            put(state, "allBuffers", false, context)?;
        }
        if flag(state, "allNoop", context)?
            && get(&callback, "name", context)?
                .as_string()
                .is_none_or(|n| n.to_std_string_escaped() != "nop")
        {
            put(state, "allNoop", false, context)?;
        }
    } else {
        do_write(
            stream,
            state,
            WriteRequest {
                writev: false,
                len,
                chunk,
                encoding,
                callback,
            },
            context,
        )?;
    }
    Ok(ok
        && sget(state, "errored", context)?.is_null_or_undefined()
        && !flag(state, "destroyed", context)?)
}

/// One write as `_write` is given it: the chunk, how it is counted, and what to call back.
struct WriteRequest {
    writev: bool,
    len: f64,
    chunk: JsValue,
    encoding: JsValue,
    callback: JsValue,
}

fn do_write(
    stream: &JsValue,
    state: &JsObject,
    request: WriteRequest,
    context: &mut Context,
) -> JsResult<()> {
    let WriteRequest {
        writev,
        len,
        chunk,
        encoding,
        callback,
    } = request;
    put(state, "writelen", len, context)?;
    put(state, "writecb", callback, context)?;
    put(state, "writing", true, context)?;
    put(state, "sync", true, context)?;
    let onwrite = sget(state, "onwrite", context)?;
    if flag(state, "destroyed", context)? {
        let error = error_value(
            context,
            "Cannot call write after a stream was destroyed",
            "ERR_STREAM_DESTROYED",
        );
        crate::call(context, &onwrite, &JsValue::undefined(), &[error])?;
    } else if writev {
        invoke(stream, "_writev", &[chunk, onwrite], context)?;
    } else {
        invoke(stream, "_write", &[chunk, encoding, onwrite], context)?;
    }
    put(state, "sync", false, context)?;
    Ok(())
}

/// What `_write` calls back with: the next buffered chunk written, `drain` and the write's
/// callback a tick later when it called back at once.
fn on_write(stream: &JsValue, error: JsValue, context: &mut Context) -> JsResult<()> {
    let Some(state) = wstate(stream, context)? else {
        return Ok(());
    };
    let sync = flag(&state, "sync", context)?;
    let callback = sget(&state, "writecb", context)?;
    if !callback.is_callable() {
        let error = error_value(
            context,
            "Callback called multiple times",
            "ERR_MULTIPLE_CALLBACK",
        );
        return error_or_destroy(stream, error, false, context);
    }
    put(&state, "writing", false, context)?;
    put(&state, "writecb", JsValue::null(), context)?;
    let length = num(&state, "length", context)? - num(&state, "writelen", context)?;
    put(&state, "length", length, context)?;
    put(&state, "writelen", 0, context)?;
    if !error.is_null_or_undefined() {
        if sget(&state, "errored", context)?.is_null_or_undefined() {
            put(&state, "errored", error.clone(), context)?;
        }
        if let Some(r) = rstate(stream, context)?
            && sget(&r, "errored", context)?.is_null_or_undefined()
        {
            put(&r, "errored", error.clone(), context)?;
        }
        let args = vec![stream.clone(), error, callback];
        if sync {
            next_tick(context, on_write_error, args);
        } else {
            on_write_error(&JsValue::undefined(), &args, context)?;
        }
        return Ok(());
    }
    let buffered = sget(&state, "buffered", context)?;
    if get(&buffered, "length", context)?.to_number(context)?
        > num(&state, "bufferedIndex", context)?
    {
        clear_buffer(stream, &state, context)?;
    }
    if sync {
        // Callbacks of writes that called back at once are called together, a tick later.
        let info = sget(&state, "afterWriteTickInfo", context)?;
        if let Some(info) = info.as_object()
            && info.get(js_string!("cb"), context)? == callback
        {
            let count = num(&info, "count", context)? + 1.;
            put(&info, "count", count, context)?;
        } else {
            let info = object(context);
            put(&info, "count", 1, context)?;
            put(&info, "cb", callback, context)?;
            put(&info, "stream", stream.clone(), context)?;
            put(&state, "afterWriteTickInfo", info.clone(), context)?;
            next_tick(
                context,
                |_, args, cx| {
                    let info = arg(args, 0);
                    let stream = get(&info, "stream", cx)?;
                    if let Some(state) = wstate(&stream, cx)? {
                        put(&state, "afterWriteTickInfo", JsValue::null(), cx)?;
                        let count = get(&info, "count", cx)?.to_number(cx)?;
                        let cb = get(&info, "cb", cx)?;
                        after_write(&stream, &state, count, cb, cx)?;
                    }
                    Ok(JsValue::undefined())
                },
                vec![info.into()],
            );
        }
    } else {
        after_write(stream, &state, 1., callback, context)?;
    }
    Ok(())
}

fn on_write_error(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (stream, error, callback) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if let Some(state) = wstate(&stream, context)? {
        let pending = num(&state, "pendingcb", context)? - 1.;
        put(&state, "pendingcb", pending, context)?;
        crate::call(
            context,
            &callback,
            &JsValue::undefined(),
            std::slice::from_ref(&error),
        )?;
        error_buffer(&state, context)?;
    }
    error_or_destroy(&stream, error, false, context)?;
    Ok(JsValue::undefined())
}

fn after_write(
    stream: &JsValue,
    state: &JsObject,
    count: f64,
    callback: JsValue,
    context: &mut Context,
) -> JsResult<()> {
    let need_drain = !flag(state, "ending", context)?
        && !flag(state, "destroyed", context)?
        && num(state, "length", context)? == 0.
        && flag(state, "needDrain", context)?;
    if need_drain {
        put(state, "needDrain", false, context)?;
        emit(stream, &[js_text("drain")], context)?;
    }
    for _ in 0..count as usize {
        let pending = num(state, "pendingcb", context)? - 1.;
        put(state, "pendingcb", pending, context)?;
        crate::call(
            context,
            &callback,
            &JsValue::undefined(),
            &[JsValue::null()],
        )?;
    }
    if flag(state, "destroyed", context)? {
        error_buffer(state, context)?;
    }
    finish_maybe(stream, state, false, context)
}

/// Writes what was buffered while a write was under way (or the stream corked): all at once
/// through `_writev` when the stream has one, one by one otherwise.
pub(super) fn clear_buffer(
    stream: &JsValue,
    state: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    if num(state, "corked", context)? > 0.
        || flag(state, "bufferProcessing", context)?
        || flag(state, "destroyed", context)?
        || !flag(state, "constructed", context)?
    {
        return Ok(());
    }
    let buffered = sget(state, "buffered", context)?;
    let index = num(state, "bufferedIndex", context)? as usize;
    let entries = list_of(&buffered, context)?;
    let count = entries.len().saturating_sub(index);
    if count == 0 {
        return Ok(());
    }
    put(state, "bufferProcessing", true, context)?;
    let object_mode = flag(state, "objectMode", context)?;
    if count > 1 && get(stream, "_writev", context)?.is_callable() {
        let pending = num(state, "pendingcb", context)? - (count as f64 - 1.);
        put(state, "pendingcb", pending, context)?;
        let chunks: Vec<JsValue> = entries[index..].to_vec();
        // Rooted while `get` can run script; heap references only once nothing runs.
        let callbacks: Vec<JsValue> = chunks
            .iter()
            .map(|entry| get(entry, "callback", context))
            .collect::<JsResult<_>>()?;
        let callbacks: Vec<HeapVal> = callbacks.into_iter().map(HeapVal::from).collect();
        let all = closure(
            context,
            "callback",
            1,
            |_, args, callbacks: &Vec<HeapVal>, cx| {
                for callback in callbacks {
                    crate::call(
                        cx,
                        &callback.to_js_value(),
                        &JsValue::undefined(),
                        &[arg(args, 0)],
                    )?;
                }
                Ok(JsValue::undefined())
            },
            callbacks,
        );
        let length = num(state, "length", context)?;
        let list = array(context, chunks);
        if let Some(list) = list.as_object() {
            list.set(
                js_string!("allBuffers"),
                flag(state, "allBuffers", context)?,
                false,
                context,
            )?;
        }
        invoke(&buffered, "splice", &[0.into()], context)?;
        put(state, "bufferedIndex", 0, context)?;
        put(state, "allBuffers", true, context)?;
        put(state, "allNoop", true, context)?;
        do_write(
            stream,
            state,
            WriteRequest {
                writev: true,
                len: length,
                chunk: list,
                encoding: js_text(""),
                callback: all.into(),
            },
            context,
        )?;
    } else {
        let mut at = index;
        loop {
            let entry = entries[at].clone();
            at += 1;
            let chunk = get(&entry, "chunk", context)?;
            let encoding = get(&entry, "encoding", context)?;
            let callback = get(&entry, "callback", context)?;
            let len = chunk_length(&chunk, object_mode, context)?;
            do_write(
                stream,
                state,
                WriteRequest {
                    writev: false,
                    len,
                    chunk,
                    encoding,
                    callback,
                },
                context,
            )?;
            if at >= entries.len() || flag(state, "writing", context)? {
                break;
            }
        }
        if at >= entries.len() {
            invoke(&buffered, "splice", &[0.into()], context)?;
            put(state, "bufferedIndex", 0, context)?;
            put(state, "allBuffers", true, context)?;
            put(state, "allNoop", true, context)?;
        } else {
            put(state, "bufferedIndex", at, context)?;
        }
    }
    put(state, "bufferProcessing", false, context)?;
    Ok(())
}

pub(super) fn cork(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(state) = wstate(this, context)? {
        let corked = num(&state, "corked", context)? + 1.;
        put(&state, "corked", corked, context)?;
    }
    Ok(JsValue::undefined())
}

pub(super) fn uncork(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(state) = wstate(this, context)? {
        let corked = num(&state, "corked", context)?;
        if corked > 0. {
            put(&state, "corked", corked - 1., context)?;
            if !flag(&state, "writing", context)? {
                clear_buffer(this, &state, context)?;
            }
        }
    }
    Ok(JsValue::undefined())
}

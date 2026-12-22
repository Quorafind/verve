//! `Readable` core: `ReadableState`, buffering, `push`/`unshift`/`read`, flowing/paused modes,
//! `data`/`readable`/`end` events, and `setEncoding`.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, js_string, object::builtins::JsArray,
};

use crate::native::{arg, array, get, invoke, js_text, list_of, text_of};

use super::common::{
    buffer_class, call_method, chunk_length, class_prototype, construct_later, emit,
    error_or_destroy, error_value, flag, high_water_mark, is_buffer, is_bytes, is_empty_text,
    listener_count, next_tick, num, put, rstate, sget, state_prototype, stream_setup, to_buffer,
    type_error_value, wstate,
};
use super::compose::add_abort_signal;

// ─── Readable ────────────────────────────────────────────────────────────────────────────────

/// A readable side's state, Node's `ReadableState`.
fn readable_state(options: &JsValue, is_duplex: bool, context: &mut Context) -> JsResult<JsObject> {
    let proto = state_prototype(context, "ReadableState")
        .unwrap_or_else(|_| context.intrinsics().constructors().object().prototype());
    let state = crate::native::object_with_proto(context, proto);
    let object_mode = get(options, "objectMode", context)?.to_boolean()
        || (is_duplex && get(options, "readableObjectMode", context)?.to_boolean());
    let hwm = high_water_mark(
        options,
        "readableHighWaterMark",
        is_duplex,
        object_mode,
        context,
    )?;
    put(&state, "objectMode", object_mode, context)?;
    state.create_data_property_or_throw(js_string!("highWaterMark"), hwm, context)?;
    let buffer = JsArray::new(context)?;
    put(&state, "buffer", buffer, context)?;
    put(&state, "length", 0, context)?;
    let pipes = JsArray::new(context)?;
    put(&state, "pipes", pipes, context)?;
    put(&state, "flowing", JsValue::null(), context)?;
    for key in [
        "ended",
        "endEmitted",
        "reading",
        "needReadable",
        "emittedReadable",
        "readableListening",
        "resumeScheduled",
        "errorEmitted",
        "destroyed",
        "closed",
        "closeEmitted",
        "multiAwaitDrain",
        "readingMore",
        "dataEmitted",
    ] {
        put(&state, key, false, context)?;
    }
    put(&state, "constructed", true, context)?;
    put(&state, "sync", true, context)?;
    put(&state, "paused", JsValue::null(), context)?;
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
    put(&state, "awaitDrainWriters", JsValue::null(), context)?;
    put(&state, "decoder", JsValue::null(), context)?;
    put(&state, "encoding", JsValue::null(), context)?;
    let encoding = get(options, "encoding", context)?;
    if !encoding.is_null_or_undefined() {
        let decoder = crate::string_decoder::new_decoder(context, &encoding)?;
        let normalized = get(&decoder, "encoding", context)?;
        put(&state, "decoder", decoder, context)?;
        put(&state, "encoding", normalized, context)?;
    }
    Ok(state)
}

/// What `Readable`'s constructor does, on a stream made by `new` or handed to it by
/// `Readable.call(this, options)`.
pub(super) fn readable_setup(
    target: &JsObject,
    options: &JsValue,
    is_duplex: bool,
    context: &mut Context,
) -> JsResult<()> {
    let state = readable_state(options, is_duplex, context)?;
    target.set(js_string!("_readableState"), state, false, context)?;
    if options.is_object() {
        for (option, method) in [
            ("read", "_read"),
            ("destroy", "_destroy"),
            ("construct", "_construct"),
        ] {
            let f = get(options, option, context)?;
            if f.is_callable() {
                target.set(JsString::from(method), f, false, context)?;
            }
        }
    }
    stream_setup(target, options, context)?;
    let signal = get(options, "signal", context)?;
    if signal.is_object() {
        add_abort_signal(&signal, &target.clone().into(), context)?;
    }
    Ok(())
}

pub(super) fn readable_init(
    target: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<()> {
    let options = arg(args, 0);
    let duplex = class_prototype(context, "Duplex")?;
    let is_duplex = crate::native::is_instance(&target.clone().into(), &duplex);
    readable_setup(target, &options, is_duplex, context)?;
    construct_later(&target.clone().into(), context)
}

pub(super) fn readable_add_chunk(
    stream: &JsValue,
    chunk: JsValue,
    encoding: JsValue,
    add_to_front: bool,
    context: &mut Context,
) -> JsResult<bool> {
    let state = rstate(stream, context)?
        .ok_or_else(|| crate::native::type_error("not a readable stream"))?;
    let object_mode = flag(&state, "objectMode", context)?;
    let mut chunk = chunk;
    let mut encoding = encoding;
    let mut error = JsValue::undefined();
    if !object_mode {
        if chunk.is_string() {
            let wanted = if encoding.is_null_or_undefined() || is_empty_text(&encoding) {
                sget(&state, "defaultEncoding", context)?
            } else {
                encoding.clone()
            };
            let state_encoding = sget(&state, "encoding", context)?;
            if !state_encoding.strict_equals(&wanted) {
                if add_to_front && !state_encoding.is_null_or_undefined() {
                    let bytes = to_buffer(&chunk, &wanted, context)?;
                    chunk = invoke(&bytes, "toString", &[state_encoding], context)?;
                    encoding = wanted;
                } else {
                    chunk = to_buffer(&chunk, &wanted, context)?;
                    encoding = js_text("");
                }
            } else {
                encoding = wanted;
            }
        } else if is_bytes(&chunk) {
            if !is_buffer(&chunk, context)? {
                chunk = to_buffer(&chunk, &JsValue::undefined(), context)?;
            }
            encoding = js_text("");
        } else if !chunk.is_null_or_undefined() {
            error = type_error_value(
                context,
                "The \"chunk\" argument must be of type string or an instance of Buffer, TypedArray, or DataView.",
                "ERR_INVALID_ARG_TYPE",
            );
        }
    }
    if !error.is_undefined() {
        error_or_destroy(stream, error, false, context)?;
    } else if chunk.is_null() {
        put(&state, "reading", false, context)?;
        on_eof_chunk(stream, &state, context)?;
    } else if object_mode || chunk_length(&chunk, false, context)? > 0. {
        if add_to_front {
            if flag(&state, "endEmitted", context)? {
                let error = error_value(
                    context,
                    "stream.unshift() after end event",
                    "ERR_STREAM_UNSHIFT_AFTER_END_EVENT",
                );
                error_or_destroy(stream, error, false, context)?;
            } else if flag(&state, "destroyed", context)?
                || !sget(&state, "errored", context)?.is_null_or_undefined()
            {
                return Ok(false);
            } else {
                add_chunk(stream, &state, chunk, true, context)?;
            }
        } else if flag(&state, "ended", context)? {
            let error = error_value(
                context,
                "stream.push() after EOF",
                "ERR_STREAM_PUSH_AFTER_EOF",
            );
            error_or_destroy(stream, error, false, context)?;
        } else if flag(&state, "destroyed", context)?
            || !sget(&state, "errored", context)?.is_null_or_undefined()
        {
            return Ok(false);
        } else {
            put(&state, "reading", false, context)?;
            let decoder = sget(&state, "decoder", context)?;
            if !decoder.is_null_or_undefined()
                && (encoding.is_null_or_undefined() || is_empty_text(&encoding))
            {
                chunk = invoke(&decoder, "write", &[chunk], context)?;
                if object_mode || chunk_length(&chunk, false, context)? != 0. {
                    add_chunk(stream, &state, chunk, false, context)?;
                } else {
                    maybe_read_more(stream, &state, context)?;
                }
            } else {
                add_chunk(stream, &state, chunk, false, context)?;
            }
        }
    } else if !add_to_front {
        put(&state, "reading", false, context)?;
        maybe_read_more(stream, &state, context)?;
    }
    let length = num(&state, "length", context)?;
    let hwm = num(&state, "highWaterMark", context)?;
    Ok(!flag(&state, "ended", context)? && (length < hwm || length == 0.))
}

fn add_chunk(
    stream: &JsValue,
    state: &JsObject,
    chunk: JsValue,
    add_to_front: bool,
    context: &mut Context,
) -> JsResult<()> {
    let object_mode = flag(state, "objectMode", context)?;
    if sget(state, "flowing", context)?.to_boolean()
        && num(state, "length", context)? == 0.
        && !flag(state, "sync", context)?
        && listener_count(stream, "data", context)? > 0.
    {
        clear_await_drain(state, context)?;
        put(state, "dataEmitted", true, context)?;
        emit(stream, &[js_text("data"), chunk], context)?;
    } else {
        let length = num(state, "length", context)? + chunk_length(&chunk, object_mode, context)?;
        put(state, "length", length, context)?;
        let buffer = sget(state, "buffer", context)?;
        invoke(
            &buffer,
            if add_to_front { "unshift" } else { "push" },
            &[chunk],
            context,
        )?;
        if flag(state, "needReadable", context)? {
            emit_readable(stream, state, context)?;
        }
    }
    maybe_read_more(stream, state, context)
}

fn clear_await_drain(state: &JsObject, context: &mut Context) -> JsResult<()> {
    if flag(state, "multiAwaitDrain", context)? {
        let writers = sget(state, "awaitDrainWriters", context)?;
        if writers.is_object() {
            invoke(&writers, "clear", &[], context)?;
        }
    } else {
        put(state, "awaitDrainWriters", JsValue::null(), context)?;
    }
    Ok(())
}

fn on_eof_chunk(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    if flag(state, "ended", context)? {
        return Ok(());
    }
    let decoder = sget(state, "decoder", context)?;
    if !decoder.is_null_or_undefined() {
        let rest = invoke(&decoder, "end", &[], context)?;
        let object_mode = flag(state, "objectMode", context)?;
        if chunk_length(&rest, false, context)? > 0. {
            invoke(
                &sget(state, "buffer", context)?,
                "push",
                std::slice::from_ref(&rest),
                context,
            )?;
            let length =
                num(state, "length", context)? + chunk_length(&rest, object_mode, context)?;
            put(state, "length", length, context)?;
        }
    }
    put(state, "ended", true, context)?;
    if flag(state, "sync", context)? {
        emit_readable(stream, state, context)
    } else {
        put(state, "needReadable", false, context)?;
        put(state, "emittedReadable", true, context)?;
        emit_readable_now(stream, context)
    }
}

fn emit_readable(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    put(state, "needReadable", false, context)?;
    if !flag(state, "emittedReadable", context)? {
        put(state, "emittedReadable", true, context)?;
        next_tick(
            context,
            |_, args, cx| {
                emit_readable_now(&arg(args, 0), cx)?;
                Ok(JsValue::undefined())
            },
            vec![stream.clone()],
        );
    }
    Ok(())
}

fn emit_readable_now(stream: &JsValue, context: &mut Context) -> JsResult<()> {
    let Some(state) = rstate(stream, context)? else {
        return Ok(());
    };
    let length = num(&state, "length", context)?;
    let ended = flag(&state, "ended", context)?;
    if !flag(&state, "destroyed", context)?
        && sget(&state, "errored", context)?.is_null_or_undefined()
        && (length > 0. || ended)
    {
        emit(stream, &[js_text("readable")], context)?;
        put(&state, "emittedReadable", false, context)?;
    }
    let flowing = sget(&state, "flowing", context)?.to_boolean();
    let length = num(&state, "length", context)?;
    let hwm = num(&state, "highWaterMark", context)?;
    let ended = flag(&state, "ended", context)?;
    put(
        &state,
        "needReadable",
        !flowing && !ended && length <= hwm,
        context,
    )?;
    flow(stream, &state, context)
}

pub(super) fn maybe_read_more(
    stream: &JsValue,
    state: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    if !flag(state, "readingMore", context)? && flag(state, "constructed", context)? {
        put(state, "readingMore", true, context)?;
        next_tick(
            context,
            |_, args, cx| {
                let stream = arg(args, 0);
                let Some(state) = rstate(&stream, cx)? else {
                    return Ok(JsValue::undefined());
                };
                loop {
                    let reading = flag(&state, "reading", cx)?;
                    let ended = flag(&state, "ended", cx)?;
                    let length = num(&state, "length", cx)?;
                    let hwm = num(&state, "highWaterMark", cx)?;
                    let flowing = sget(&state, "flowing", cx)?.to_boolean();
                    if reading || ended || !(length < hwm || (flowing && length == 0.)) {
                        break;
                    }
                    invoke(&stream, "read", &[0.into()], cx)?;
                    if length == num(&state, "length", cx)? {
                        break;
                    }
                }
                put(&state, "readingMore", false, cx)?;
                Ok(JsValue::undefined())
            },
            vec![stream.clone()],
        );
    }
    Ok(())
}

fn how_much_to_read(n: f64, state: &JsObject, context: &mut Context) -> JsResult<f64> {
    let length = num(state, "length", context)?;
    let ended = flag(state, "ended", context)?;
    if n <= 0. || (length == 0. && ended) {
        return Ok(0.);
    }
    if flag(state, "objectMode", context)? {
        return Ok(1.);
    }
    if n.is_nan() {
        if sget(state, "flowing", context)?.to_boolean() && length > 0. {
            let first = sget(state, "buffer", context)?;
            let first = get(&first, "0", context)?;
            return chunk_length(&first, false, context);
        }
        return Ok(length);
    }
    if n <= length {
        return Ok(n);
    }
    Ok(if ended { length } else { 0. })
}

/// Takes `n` from the buffer: whole chunks, and part of one when `n` ends inside it.
fn from_list(n: f64, state: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    let length = num(state, "length", context)?;
    if length == 0. {
        return Ok(JsValue::null());
    }
    let buffer = sget(state, "buffer", context)?;
    if flag(state, "objectMode", context)? {
        return invoke(&buffer, "shift", &[], context);
    }
    let strings = !sget(state, "decoder", context)?.is_null_or_undefined();
    let chunks = list_of(&buffer, context)?;
    let all = n.is_nan() || n == 0. || n >= length;
    let mut taken = Vec::new();
    if all {
        taken = chunks;
        invoke(&buffer, "splice", &[0.into()], context)?;
    } else {
        let mut left = n;
        while left > 0. {
            let head = get(&buffer, "0", context)?;
            if head.is_undefined() {
                break;
            }
            let size = chunk_length(&head, false, context)?;
            if size <= left {
                taken.push(invoke(&buffer, "shift", &[], context)?);
                left -= size;
            } else {
                taken.push(call_method(
                    &head,
                    "slice",
                    &[0.into(), left.into()],
                    context,
                )?);
                let rest = call_method(&head, "slice", &[left.into()], context)?;
                if let Some(buffer) = buffer.as_object() {
                    buffer.set(0, rest, false, context)?;
                }
                left = 0.;
            }
        }
    }
    join_chunks(taken, strings, context)
}

fn join_chunks(chunks: Vec<JsValue>, strings: bool, context: &mut Context) -> JsResult<JsValue> {
    if chunks.len() == 1 {
        return Ok(chunks.into_iter().next().unwrap_or_default());
    }
    if strings || chunks.iter().all(JsValue::is_string) {
        let mut text = String::new();
        for chunk in &chunks {
            text.push_str(&text_of(chunk, context)?);
        }
        return Ok(js_text(&text));
    }
    let list = array(context, chunks);
    let class = buffer_class(context)?;
    invoke(&class, "concat", &[list], context)
}

fn end_readable(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    if !flag(state, "endEmitted", context)? {
        put(state, "ended", true, context)?;
        next_tick(
            context,
            |_, args, cx| {
                let stream = arg(args, 0);
                let Some(state) = rstate(&stream, cx)? else {
                    return Ok(JsValue::undefined());
                };
                if sget(&state, "errored", cx)?.is_null_or_undefined()
                    && !flag(&state, "closeEmitted", cx)?
                    && !flag(&state, "endEmitted", cx)?
                    && num(&state, "length", cx)? == 0.
                {
                    put(&state, "endEmitted", true, cx)?;
                    emit(&stream, &[js_text("end")], cx)?;
                    let w = wstate(&stream, cx)?;
                    let auto = match &w {
                        None => true,
                        Some(w) => {
                            flag(w, "autoDestroy", cx)?
                                && (flag(w, "finished", cx)?
                                    || sget(w, "writable", cx)?.strict_equals(&false.into()))
                        }
                    };
                    if flag(&state, "autoDestroy", cx)? && auto {
                        invoke(&stream, "destroy", &[], cx)?;
                    }
                }
                Ok(JsValue::undefined())
            },
            vec![stream.clone()],
        );
    }
    Ok(())
}

fn flow(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    while sget(state, "flowing", context)?.to_boolean() {
        if invoke(stream, "read", &[], context)?.is_null() {
            break;
        }
    }
    Ok(())
}

/// `read(n)`: Node's algorithm — asks `_read` for more when the buffer is under the high-water
/// mark, and answers what it can (all of it, when no `n`).
pub(super) fn read(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state =
        rstate(this, context)?.ok_or_else(|| crate::native::type_error("not a readable stream"))?;
    let given = arg(args, 0);
    let mut n = if given.is_undefined() {
        f64::NAN
    } else {
        let v = given.to_number(context)?;
        if v.is_finite() { v.trunc() } else { v }
    };
    let original = n;
    let mut hwm = num(&state, "highWaterMark", context)?;
    if n > hwm {
        // Raised to the next power of two, as Node does.
        let mut next = 1.;
        while next < n {
            next *= 2.;
        }
        hwm = next;
        put(&state, "highWaterMark", hwm, context)?;
    }
    if n != 0. {
        put(&state, "emittedReadable", false, context)?;
    }
    let length = num(&state, "length", context)?;
    let ended = flag(&state, "ended", context)?;
    if n == 0.
        && flag(&state, "needReadable", context)?
        && ((if hwm != 0. {
            length >= hwm
        } else {
            length > 0.
        }) || ended)
    {
        if length == 0. && ended {
            end_readable(this, &state, context)?;
        } else {
            emit_readable(this, &state, context)?;
        }
        return Ok(JsValue::null());
    }
    n = how_much_to_read(n, &state, context)?;
    if n == 0. && ended {
        if num(&state, "length", context)? == 0. {
            end_readable(this, &state, context)?;
        }
        return Ok(JsValue::null());
    }
    let mut do_read = flag(&state, "needReadable", context)?;
    let length = num(&state, "length", context)?;
    if length == 0. || length - n < hwm {
        do_read = true;
    }
    if ended
        || flag(&state, "reading", context)?
        || flag(&state, "destroyed", context)?
        || !sget(&state, "errored", context)?.is_null_or_undefined()
        || !flag(&state, "constructed", context)?
    {
        do_read = false;
    } else if do_read {
        put(&state, "reading", true, context)?;
        put(&state, "sync", true, context)?;
        if length == 0. {
            put(&state, "needReadable", true, context)?;
        }
        if let Err(error) = invoke(this, "_read", &[hwm.into()], context) {
            let error = error.into_opaque(context)?;
            error_or_destroy(this, error, false, context)?;
        }
        put(&state, "sync", false, context)?;
        if !flag(&state, "reading", context)? {
            n = how_much_to_read(original, &state, context)?;
        }
    }
    let _ = do_read;
    let mut out = if n > 0. {
        from_list(n, &state, context)?
    } else {
        JsValue::null()
    };
    if out.is_null() {
        let length = num(&state, "length", context)?;
        put(&state, "needReadable", length <= hwm, context)?;
        n = 0.;
    } else {
        let length = num(&state, "length", context)? - n;
        put(&state, "length", length, context)?;
        clear_await_drain(&state, context)?;
    }
    if num(&state, "length", context)? == 0. {
        if !flag(&state, "ended", context)? {
            put(&state, "needReadable", true, context)?;
        }
        if original != n && flag(&state, "ended", context)? {
            end_readable(this, &state, context)?;
        }
    }
    if !out.is_null()
        && !flag(&state, "errorEmitted", context)?
        && !flag(&state, "closeEmitted", context)?
    {
        put(&state, "dataEmitted", true, context)?;
        emit(this, &[js_text("data"), out.clone()], context)?;
    }
    if out.is_undefined() {
        out = JsValue::null();
    }
    Ok(out)
}

pub(super) fn resume(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(state) = rstate(this, context)? else {
        return Ok(this.clone());
    };
    if !sget(&state, "flowing", context)?.to_boolean() {
        // Flowing — unless someone listens for `readable`, which keeps it paused.
        let listening = flag(&state, "readableListening", context)?;
        put(&state, "flowing", !listening, context)?;
        if !flag(&state, "resumeScheduled", context)? {
            put(&state, "resumeScheduled", true, context)?;
            next_tick(
                context,
                |_, args, cx| {
                    let stream = arg(args, 0);
                    let Some(state) = rstate(&stream, cx)? else {
                        return Ok(JsValue::undefined());
                    };
                    if !flag(&state, "reading", cx)? {
                        invoke(&stream, "read", &[0.into()], cx)?;
                    }
                    put(&state, "resumeScheduled", false, cx)?;
                    emit(&stream, &[js_text("resume")], cx)?;
                    flow(&stream, &state, cx)?;
                    if sget(&state, "flowing", cx)?.to_boolean() && !flag(&state, "reading", cx)? {
                        invoke(&stream, "read", &[0.into()], cx)?;
                    }
                    Ok(JsValue::undefined())
                },
                vec![this.clone()],
            );
        }
    }
    put(&state, "paused", false, context)?;
    Ok(this.clone())
}

pub(super) fn pause(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(state) = rstate(this, context)? else {
        return Ok(this.clone());
    };
    if !sget(&state, "flowing", context)?.strict_equals(&false.into()) {
        put(&state, "flowing", false, context)?;
        emit(this, &[js_text("pause")], context)?;
    }
    put(&state, "paused", true, context)?;
    Ok(this.clone())
}

/// `on`, as a readable stream has it: a `data` listener sets it flowing, a `readable` listener
/// pauses it and has it say when there is something to read.
pub(super) fn readable_on(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = arg(args, 0);
    let out = crate::events::add_listener(this, &name, &arg(args, 1), false, context)?;
    let Some(state) = rstate(this, context)? else {
        return Ok(out);
    };
    let name = name
        .as_string()
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default();
    if name == "data" {
        let listening = listener_count(this, "readable", context)? > 0.;
        put(&state, "readableListening", listening, context)?;
        if !sget(&state, "flowing", context)?.strict_equals(&false.into()) {
            invoke(this, "resume", &[], context)?;
        }
    } else if name == "readable"
        && !flag(&state, "endEmitted", context)?
        && !flag(&state, "readableListening", context)?
    {
        put(&state, "readableListening", true, context)?;
        put(&state, "needReadable", true, context)?;
        put(&state, "flowing", false, context)?;
        put(&state, "emittedReadable", false, context)?;
        if num(&state, "length", context)? > 0. {
            emit_readable(this, &state, context)?;
        } else if !flag(&state, "reading", context)? {
            next_tick(
                context,
                |_, args, cx| invoke(&arg(args, 0), "read", &[0.into()], cx),
                vec![this.clone()],
            );
        }
    }
    Ok(out)
}

pub(super) fn readable_remove_listener(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = arg(args, 0);
    let out = crate::events::remove_listener(this, &name, &arg(args, 1), context)?;
    if name
        .as_string()
        .is_some_and(|n| n.to_std_string_escaped() == "readable")
    {
        next_tick(context, update_readable_listening, vec![this.clone()]);
    }
    Ok(out)
}

pub(super) fn update_readable_listening(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let stream = arg(args, 0);
    let Some(state) = rstate(&stream, context)? else {
        return Ok(JsValue::undefined());
    };
    let listening = listener_count(&stream, "readable", context)? > 0.;
    put(&state, "readableListening", listening, context)?;
    if flag(&state, "resumeScheduled", context)?
        && sget(&state, "paused", context)?.strict_equals(&false.into())
    {
        put(&state, "flowing", true, context)?;
    } else if listener_count(&stream, "data", context)? > 0. {
        invoke(&stream, "resume", &[], context)?;
    } else if !listening {
        put(&state, "flowing", JsValue::null(), context)?;
    }
    Ok(JsValue::undefined())
}

pub(super) fn set_encoding(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(state) = rstate(this, context)? else {
        return Ok(this.clone());
    };
    let decoder = crate::string_decoder::new_decoder(context, &arg(args, 0))?;
    let encoding = get(&decoder, "encoding", context)?;
    put(&state, "decoder", decoder.clone(), context)?;
    put(&state, "encoding", encoding, context)?;
    // What is buffered already is text from now on.
    let buffer = sget(&state, "buffer", context)?;
    let mut text = String::new();
    for chunk in list_of(&buffer, context)? {
        let piece = invoke(&decoder, "write", &[chunk], context)?;
        text.push_str(&text_of(&piece, context)?);
    }
    invoke(&buffer, "splice", &[0.into()], context)?;
    if !text.is_empty() {
        invoke(&buffer, "push", &[js_text(&text)], context)?;
    }
    put(
        &state,
        "length",
        js_text(&text).as_string().map_or(0, |s| s.len()),
        context,
    )?;
    Ok(this.clone())
}

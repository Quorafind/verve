//! Stream composition utilities: `finished`, `pipeline`, their `stream/promises` counterparts,
//! and `addAbortSignal`.

use boa_engine::{
    Context, JsObject, JsResult, JsSymbol, JsValue,
    heap::{HeapObj, HeapVal},
    object::builtins::{JsArray, JsPromise},
};

use crate::events::abort_error;
use crate::native::{
    HeapResolvers, arg, closure, coded_type_error, get, invoke, js_text, list_of, object,
};

use super::common::{
    Handler, error_value, flag, num, put, rstate, sget, state_closure, then, wstate,
};
use super::readable_ext::readable_from;

// ─── finished, pipeline, addAbortSignal ──────────────────────────────────────────────────────

/// `finished(stream, options, callback)`: `callback` once the stream is done — ended, finished,
/// closed (and closed early is an error), or failed. Answers a function that stops listening.
pub(super) fn eos(
    stream: &JsValue,
    options: &JsValue,
    callback: JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let r = rstate(stream, context)?;
    let w = wstate(stream, context)?;
    let readable = match get(options, "readable", context)? {
        v if v.is_undefined() => r.is_some() || get(stream, "readable", context)?.is_boolean(),
        v => v.to_boolean(),
    };
    let writable = match get(options, "writable", context)? {
        v if v.is_undefined() => w.is_some() || get(stream, "writable", context)?.is_boolean(),
        v => v.to_boolean(),
    };
    let st = object(context);
    put(&st, "stream", stream.clone(), context)?;
    put(&st, "callback", callback, context)?;
    put(&st, "called", false, context)?;
    put(&st, "readable", readable, context)?;
    put(&st, "writable", writable, context)?;
    let readable_finished = match &r {
        Some(r) => flag(r, "endEmitted", context)?,
        None => !readable,
    };
    let writable_finished = match &w {
        Some(w) => flag(w, "finished", context)?,
        None => !writable,
    };
    put(&st, "readableFinished", readable_finished, context)?;
    put(&st, "writableFinished", writable_finished, context)?;
    // A stream that destroys itself and says `close` is done only then.
    let mut will_close = false;
    for state in [&r, &w].into_iter().flatten() {
        will_close |= flag(state, "autoDestroy", context)?
            && flag(state, "emitClose", context)?
            && !flag(state, "closed", context)?;
    }
    put(&st, "willEmitClose", will_close, context)?;

    let handlers: [(&str, usize, Handler); 4] = [
        ("onend", 0, |_, _, st, cx| {
            put(st, "readableFinished", true, cx)?;
            if flag(st, "willEmitClose", cx)?
                && !get(&sget(st, "stream", cx)?, "destroyed", cx)?.to_boolean()
            {
                let w = wstate(&sget(st, "stream", cx)?, cx)?;
                if w.is_none() || flag(st, "writableFinished", cx)? || !flag(st, "writable", cx)? {
                    return Ok(JsValue::undefined());
                }
            }
            if !flag(st, "writable", cx)? || flag(st, "writableFinished", cx)? {
                eos_done(st, JsValue::undefined(), cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("onfinish", 0, |_, _, st, cx| {
            put(st, "writableFinished", true, cx)?;
            if flag(st, "willEmitClose", cx)?
                && !get(&sget(st, "stream", cx)?, "destroyed", cx)?.to_boolean()
            {
                let r = rstate(&sget(st, "stream", cx)?, cx)?;
                if r.is_none() || flag(st, "readableFinished", cx)? || !flag(st, "readable", cx)? {
                    return Ok(JsValue::undefined());
                }
            }
            if !flag(st, "readable", cx)? || flag(st, "readableFinished", cx)? {
                eos_done(st, JsValue::undefined(), cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("onerror", 1, |_, args, st, cx| {
            eos_done(st, arg(args, 0), cx)?;
            Ok(JsValue::undefined())
        }),
        ("onclose", 0, |_, _, st, cx| eos_close(st, cx)),
    ];
    for (name, length, f) in handlers {
        let handler = state_closure(context, name, length, f, &st);
        put(&st, name, handler, context)?;
    }
    for (event, handler) in [
        ("end", "onend"),
        ("finish", "onfinish"),
        ("error", "onerror"),
        ("close", "onclose"),
    ] {
        invoke(
            stream,
            "on",
            &[js_text(event), sget(&st, handler, context)?],
            context,
        )?;
    }
    // Done already: said a tick from now.
    let closed = [&r, &w]
        .into_iter()
        .flatten()
        .map(|s| flag(s, "closed", context))
        .collect::<JsResult<Vec<_>>>()?
        .into_iter()
        .any(|c| c);
    let error_emitted = [&r, &w]
        .into_iter()
        .flatten()
        .map(|s| flag(s, "errorEmitted", context))
        .collect::<JsResult<Vec<_>>>()?
        .into_iter()
        .any(|c| c);
    let done = (!readable || readable_finished) && (!writable || writable_finished);
    if closed || error_emitted || (done && !will_close && (r.is_some() || w.is_some())) {
        let onclose = sget(&st, "onclose", context)?;
        crate::next_tick(context, onclose, Vec::new());
    }
    let signal = get(options, "signal", context)?;
    if signal.is_object() {
        let on_abort = state_closure(
            context,
            "onabort",
            0,
            |_, _, st, cx| {
                let stream = sget(st, "stream", cx)?;
                let reason = crate::native::get(&sget(st, "signal", cx)?, "reason", cx)?;
                let error = abort_error(cx, reason);
                eos_done(st, error, cx)?;
                let _ = stream;
                Ok(JsValue::undefined())
            },
            &st,
        );
        put(&st, "signal", signal.clone(), context)?;
        if get(&signal, "aborted", context)?.to_boolean() {
            crate::next_tick(context, on_abort.into(), Vec::new());
        } else {
            put(&st, "onabort", on_abort.clone(), context)?;
            invoke(
                &signal,
                "addEventListener",
                &[js_text("abort"), on_abort.into()],
                context,
            )?;
        }
    }
    let cleanup = state_closure(
        context,
        "cleanup",
        0,
        |_, _, st, cx| {
            eos_cleanup(st, cx)?;
            Ok(JsValue::undefined())
        },
        &st,
    );
    Ok(cleanup.into())
}

fn eos_close(st: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    let stream = sget(st, "stream", context)?;
    let r = rstate(&stream, context)?;
    let w = wstate(&stream, context)?;
    for state in [&w, &r].into_iter().flatten() {
        let errored = sget(state, "errored", context)?;
        if !errored.is_null_or_undefined() && !errored.is_boolean() {
            eos_done(st, errored, context)?;
            return Ok(JsValue::undefined());
        }
    }
    let readable_done = match &r {
        Some(r) => flag(r, "endEmitted", context)?,
        None => true,
    } || flag(st, "readableFinished", context)?;
    let writable_done = match &w {
        Some(w) => flag(w, "finished", context)?,
        None => true,
    } || flag(st, "writableFinished", context)?;
    if (flag(st, "readable", context)? && !readable_done)
        || (flag(st, "writable", context)? && !writable_done)
    {
        let error = error_value(context, "Premature close", "ERR_STREAM_PREMATURE_CLOSE");
        eos_done(st, error, context)?;
    } else {
        eos_done(st, JsValue::undefined(), context)?;
    }
    Ok(JsValue::undefined())
}

fn eos_done(st: &JsObject, error: JsValue, context: &mut Context) -> JsResult<()> {
    if flag(st, "called", context)? {
        return Ok(());
    }
    put(st, "called", true, context)?;
    let onabort = sget(st, "onabort", context)?;
    if onabort.is_callable() {
        let signal = sget(st, "signal", context)?;
        invoke(
            &signal,
            "removeEventListener",
            &[js_text("abort"), onabort],
            context,
        )?;
    }
    let stream = sget(st, "stream", context)?;
    let callback = sget(st, "callback", context)?;
    let args = if error.is_undefined() {
        Vec::new()
    } else {
        vec![error]
    };
    crate::call(context, &callback, &stream, &args)?;
    Ok(())
}

fn eos_cleanup(st: &JsObject, context: &mut Context) -> JsResult<()> {
    let stream = sget(st, "stream", context)?;
    for (event, handler) in [
        ("end", "onend"),
        ("finish", "onfinish"),
        ("error", "onerror"),
        ("close", "onclose"),
    ] {
        let handler = sget(st, handler, context)?;
        invoke(
            &stream,
            "removeListener",
            &[js_text(event), handler],
            context,
        )?;
    }
    Ok(())
}

pub(super) fn finished(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let stream = arg(args, 0);
    let (options, callback) = if arg(args, 1).is_callable() {
        (JsValue::undefined(), arg(args, 1))
    } else {
        (arg(args, 1), arg(args, 2))
    };
    if !callback.is_callable() {
        return Err(coded_type_error(
            context,
            "The \"callback\" argument must be of type function.",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    eos(&stream, &options, callback, context)
}

/// Whether `value` is a Node stream (it can `pipe` or `write`, and listens with `on`).
fn is_node_stream(value: &JsValue, context: &mut Context) -> JsResult<bool> {
    Ok(value.is_object()
        && get(value, "on", context)?.is_callable()
        && (get(value, "pipe", context)?.is_callable()
            || get(value, "write", context)?.is_callable()))
}

/// `pipeline(source, ...transforms, destination, callback)`: each piped into the next; the
/// callback hears the first error (every stream then destroyed) or the end of the last.
/// A stage may be an async generator function, handed the stage before it; the source may be
/// any iterable.
pub(super) fn pipeline(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut stages: Vec<JsValue> = args.to_vec();
    let callback = match stages.last() {
        Some(last) if last.is_callable() && !is_node_stream(last, context)? && stages.len() > 1 => {
            stages.pop().unwrap_or_default()
        }
        _ => {
            return Err(coded_type_error(
                context,
                "The \"callback\" argument must be of type function.",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
    };
    if stages.len() == 1
        && stages[0].is_object()
        && stages[0].as_object().is_some_and(|o| o.is_array())
    {
        stages = list_of(&stages[0], context)?;
    }
    run_pipeline(stages, callback, JsValue::undefined(), context)
}

fn run_pipeline(
    stages: Vec<JsValue>,
    callback: JsValue,
    signal: JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    if stages.len() < 2 {
        return Err(coded_type_error(
            context,
            "The \"streams\" argument must be specified",
            "ERR_MISSING_ARGS",
        ));
    }
    let st = object(context);
    put(&st, "callback", callback, context)?;
    put(&st, "done", false, context)?;
    let streams = JsArray::new(context)?;
    put(&st, "streams", streams.clone(), context)?;
    put(&st, "remaining", 0, context)?;
    put(&st, "value", JsValue::undefined(), context)?;

    let last_index = stages.len() - 1;
    let mut previous = JsValue::undefined();
    let mut last_value_promise = JsValue::undefined();
    for (at, stage) in stages.into_iter().enumerate() {
        let current = if at == 0 {
            if is_node_stream(&stage, context)? {
                stage
            } else if stage.is_callable() {
                let produced = crate::call(context, &stage, &JsValue::undefined(), &[])?;
                readable_from(&JsValue::undefined(), &[produced], context)?
            } else {
                readable_from(&JsValue::undefined(), &[stage], context)?
            }
        } else if is_node_stream(&stage, context)? {
            invoke(&previous, "pipe", std::slice::from_ref(&stage), context)?;
            stage
        } else if stage.is_callable() {
            // An async generator function, given the stream before it.
            let produced =
                crate::call(context, &stage, &JsValue::undefined(), &[previous.clone()])?;
            if at == last_index {
                last_value_promise = produced;
                JsValue::undefined()
            } else {
                readable_from(&JsValue::undefined(), &[produced], context)?
            }
        } else {
            return Err(coded_type_error(
                context,
                "The \"streams\" argument must be a stream or a function",
                "ERR_INVALID_ARG_TYPE",
            ));
        };
        if current.is_object() {
            streams.push(current.clone(), context)?;
            let options = object(context);
            put(&options, "readable", at < last_index, context)?;
            put(&options, "writable", at > 0, context)?;
            let remaining = num(&st, "remaining", context)? + 1.;
            put(&st, "remaining", remaining, context)?;
            let on_done = closure(
                context,
                "onStreamDone",
                1,
                |_, args, (st, is_last): &(HeapObj, bool), cx| {
                    let st = &st.to_js_object();
                    let error = arg(args, 0);
                    if !error.is_null_or_undefined() {
                        pipeline_finish(st, error, cx)?;
                        return Ok(JsValue::undefined());
                    }
                    let remaining = num(st, "remaining", cx)? - 1.;
                    put(st, "remaining", remaining, cx)?;
                    if *is_last || remaining <= 0. {
                        pipeline_finish(st, JsValue::undefined(), cx)?;
                    }
                    Ok(JsValue::undefined())
                },
                (HeapObj::from(st.clone()), at == last_index),
            );
            eos(&current, &options.into(), on_done.into(), context)?;
            previous = current;
        }
    }
    if !last_value_promise.is_undefined() {
        let on_value = state_closure(
            context,
            "onValue",
            1,
            |_, args, st, cx| {
                put(st, "value", arg(args, 0), cx)?;
                pipeline_finish(st, JsValue::undefined(), cx)?;
                Ok(JsValue::undefined())
            },
            &st,
        );
        let on_error = state_closure(
            context,
            "onError",
            1,
            |_, args, st, cx| {
                pipeline_finish(st, arg(args, 0), cx)?;
                Ok(JsValue::undefined())
            },
            &st,
        );
        then(
            &last_value_promise,
            on_value.into(),
            on_error.into(),
            context,
        )?;
    }
    if signal.is_object() {
        put(&st, "signal", signal.clone(), context)?;
        let on_abort = state_closure(
            context,
            "onabort",
            0,
            |_, _, st, cx| {
                let reason = get(&sget(st, "signal", cx)?, "reason", cx)?;
                let error = abort_error(cx, reason);
                pipeline_finish(st, error, cx)?;
                Ok(JsValue::undefined())
            },
            &st,
        );
        if get(&signal, "aborted", context)?.to_boolean() {
            crate::next_tick(context, on_abort.into(), Vec::new());
        } else {
            invoke(
                &signal,
                "addEventListener",
                &[js_text("abort"), on_abort.into()],
                context,
            )?;
        }
    }
    Ok(previous)
}

fn pipeline_finish(st: &JsObject, error: JsValue, context: &mut Context) -> JsResult<()> {
    if flag(st, "done", context)? {
        return Ok(());
    }
    put(st, "done", true, context)?;
    if !error.is_null_or_undefined() {
        for stream in list_of(&sget(st, "streams", context)?, context)? {
            if get(&stream, "destroy", context)?.is_callable()
                && !get(&stream, "destroyed", context)?.to_boolean()
            {
                invoke(&stream, "destroy", std::slice::from_ref(&error), context)?;
            }
        }
    }
    let callback = sget(st, "callback", context)?;
    let value = sget(st, "value", context)?;
    let args = if error.is_null_or_undefined() {
        vec![JsValue::undefined(), value]
    } else {
        vec![error]
    };
    crate::next_tick(context, callback, args);
    Ok(())
}

/// `stream/promises`' `pipeline`: the same, as a promise; a last argument that is not a stream
/// or a function is its options (`{ signal, end }`).
pub(super) fn pipeline_promise(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut stages = args.to_vec();
    let mut signal = JsValue::undefined();
    if let Some(last) = stages.last()
        && last.is_object()
        && !last.is_callable()
        && !is_node_stream(last, context)?
        && !get(last, "next", context)?.is_callable()
        && last.as_object().is_some_and(|o| !o.is_array())
        && stages.len() > 1
    {
        let has_iterator = last
            .as_object()
            .map(|o| o.has_property(JsSymbol::iterator(), context))
            .transpose()?
            .unwrap_or(false)
            || last
                .as_object()
                .map(|o| o.has_property(JsSymbol::async_iterator(), context))
                .transpose()?
                .unwrap_or(false);
        if !has_iterator {
            let options = stages.pop().unwrap_or_default();
            signal = get(&options, "signal", context)?;
        }
    }
    if stages.len() == 1 && stages[0].as_object().is_some_and(|o| o.is_array()) {
        stages = list_of(&stages[0], context)?;
    }
    let (promise, resolvers) = JsPromise::new_pending(context);
    let resolvers = HeapResolvers::from_resolvers(resolvers);
    let callback = closure(
        context,
        "callback",
        2,
        |_, args, resolvers: &HeapResolvers, cx| {
            let error = arg(args, 0);
            if error.is_null_or_undefined() {
                resolvers.resolve(arg(args, 1), cx)
            } else {
                resolvers.reject(error, cx)
            }
        },
        resolvers.clone(),
    );
    if let Err(error) = run_pipeline(stages, callback.into(), signal, context) {
        let error = error.into_opaque(context)?;
        resolvers.reject(error, context)?;
    }
    Ok(promise.into())
}

pub(super) fn finished_promise(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (stream, options) = (arg(args, 0), arg(args, 1));
    let (promise, resolvers) = JsPromise::new_pending(context);
    let callback = closure(
        context,
        "callback",
        1,
        |_, args, resolvers: &HeapResolvers, cx| {
            let error = arg(args, 0);
            if error.is_null_or_undefined() {
                resolvers.resolve(JsValue::undefined(), cx)
            } else {
                resolvers.reject(error, cx)
            }
        },
        HeapResolvers::from_resolvers(resolvers),
    );
    eos(&stream, &options, callback.into(), context)?;
    Ok(promise.into())
}

/// `addAbortSignal(signal, stream)`: the stream destroyed with an `AbortError` when the
/// signal aborts.
pub(super) fn add_abort_signal(
    signal: &JsValue,
    stream: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    if get(signal, "aborted", context)?.to_boolean() {
        let reason = get(signal, "reason", context)?;
        let error = abort_error(context, reason);
        invoke(stream, "destroy", &[error], context)?;
        return Ok(stream.clone());
    }
    let on_abort = closure(
        context,
        "onAbort",
        0,
        |_, _, (signal, stream): &(HeapVal, HeapVal), cx| {
            let reason = get(&signal.to_js_value(), "reason", cx)?;
            let error = abort_error(cx, reason);
            invoke(&stream.to_js_value(), "destroy", &[error], cx)
        },
        (HeapVal::from(signal.clone()), HeapVal::from(stream.clone())),
    );
    if get(signal, "addEventListener", context)?.is_callable() {
        invoke(
            signal,
            "addEventListener",
            &[js_text("abort"), on_abort.into()],
            context,
        )?;
    }
    Ok(stream.clone())
}

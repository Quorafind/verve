//! `Readable` extensions: `pipe`, `unpipe`, `wrap`, async iteration (`[Symbol.asyncIterator]`,
//! `toArray`, `forEach`), and `Readable.from`.

use boa_engine::{
    Context, JsObject, JsResult, JsSymbol, JsValue,
    heap::HeapVal,
    js_string,
    object::builtins::{JsArray, JsPromise},
};

use crate::native::{
    arg, array, closure, coded_type_error, function, get, hidden, invoke, js_text, list_of, object,
};

use super::common::{
    Handler, emit, error_or_destroy, error_value, flag, is_bytes, listener_count, module_class,
    put, rstate, sget, state_closure, then, type_error_value, wstate,
};
use super::compose::eos;

// ─── pipe, unpipe, wrap ──────────────────────────────────────────────────────────────────────

/// `pipe(destination, { end })`: every chunk written to the destination, paused while it asks
/// for a `drain`, and ended with this stream unless `end` is `false`.
pub(super) fn readable_pipe(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let dest = arg(args, 0);
    let options = arg(args, 1);
    let state =
        rstate(this, context)?.ok_or_else(|| crate::native::type_error("not a readable stream"))?;
    let pipes = sget(&state, "pipes", context)?;
    if get(&pipes, "length", context)?.to_number(context)? == 1.
        && !flag(&state, "multiAwaitDrain", context)?
    {
        put(&state, "multiAwaitDrain", true, context)?;
        let writers = sget(&state, "awaitDrainWriters", context)?;
        let items = if writers.is_null_or_undefined() {
            Vec::new()
        } else {
            vec![writers]
        };
        let list = array(context, items);
        let set = crate::native::construct_global(context, "Set", &[list])?;
        put(&state, "awaitDrainWriters", set, context)?;
    }
    invoke(&pipes, "push", std::slice::from_ref(&dest), context)?;

    let process = crate::native::global(context, "process")?;
    let stdout = get(&process, "stdout", context)?;
    let stderr = get(&process, "stderr", context)?;
    let do_end = !get(&options, "end", context)?.strict_equals(&false.into())
        && dest != stdout
        && dest != stderr;

    let ps = object(context);
    put(&ps, "src", this.clone(), context)?;
    put(&ps, "dest", dest.clone(), context)?;
    put(&ps, "cleanedUp", false, context)?;
    let handlers: [(&str, usize, Handler); 7] = [
        ("onend", 0, |_, _, ps, cx| {
            let dest = sget(ps, "dest", cx)?;
            invoke(&dest, "end", &[], cx)
        }),
        ("unpipe", 0, |_, _, ps, cx| {
            let (src, dest) = (sget(ps, "src", cx)?, sget(ps, "dest", cx)?);
            invoke(&src, "unpipe", &[dest], cx)
        }),
        ("ondata", 1, |_, args, ps, cx| {
            let dest = sget(ps, "dest", cx)?;
            let written = invoke(&dest, "write", &[arg(args, 0)], cx)?;
            if written.strict_equals(&false.into()) {
                pipe_pause(ps, cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("onerror", 1, |_, args, ps, cx| {
            let error = arg(args, 0);
            let dest = sget(ps, "dest", cx)?;
            let unpipe = sget(ps, "unpipe", cx)?;
            crate::call(cx, &unpipe, &JsValue::undefined(), &[])?;
            let onerror = sget(ps, "onerror", cx)?;
            invoke(&dest, "removeListener", &[js_text("error"), onerror], cx)?;
            if listener_count(&dest, "error", cx)? == 0. {
                let s = match wstate(&dest, cx)? {
                    Some(w) => Some(w),
                    None => rstate(&dest, cx)?,
                };
                match s {
                    Some(s) if !flag(&s, "errorEmitted", cx)? => {
                        error_or_destroy(&dest, error, false, cx)?
                    }
                    _ => {
                        emit(&dest, &[js_text("error"), error], cx)?;
                    }
                }
            }
            Ok(JsValue::undefined())
        }),
        ("onclose", 0, |_, _, ps, cx| {
            let dest = sget(ps, "dest", cx)?;
            let onfinish = sget(ps, "onfinish", cx)?;
            invoke(&dest, "removeListener", &[js_text("finish"), onfinish], cx)?;
            let unpipe = sget(ps, "unpipe", cx)?;
            crate::call(cx, &unpipe, &JsValue::undefined(), &[])
        }),
        ("onfinish", 0, |_, _, ps, cx| {
            let dest = sget(ps, "dest", cx)?;
            let onclose = sget(ps, "onclose", cx)?;
            invoke(&dest, "removeListener", &[js_text("close"), onclose], cx)?;
            let unpipe = sget(ps, "unpipe", cx)?;
            crate::call(cx, &unpipe, &JsValue::undefined(), &[])
        }),
        ("onunpipe", 2, |_, args, ps, cx| {
            let (readable, info) = (arg(args, 0), arg(args, 1));
            if readable == sget(ps, "src", cx)?
                && let Some(info) = info.as_object()
                && info
                    .get(js_string!("hasUnpiped"), cx)?
                    .strict_equals(&false.into())
            {
                info.set(js_string!("hasUnpiped"), true, false, cx)?;
                pipe_cleanup(ps, cx)?;
            }
            Ok(JsValue::undefined())
        }),
    ];
    for (name, length, f) in handlers {
        let handler = state_closure(context, name, length, f, &ps);
        put(&ps, name, handler, context)?;
    }
    let end_handler = sget(&ps, if do_end { "onend" } else { "unpipe" }, context)?;
    put(&ps, "endFn", end_handler.clone(), context)?;
    if flag(&state, "endEmitted", context)? {
        crate::next_tick(context, end_handler, Vec::new());
    } else {
        invoke(this, "once", &[js_text("end"), end_handler], context)?;
    }
    invoke(
        &dest,
        "on",
        &[js_text("unpipe"), sget(&ps, "onunpipe", context)?],
        context,
    )?;
    invoke(
        this,
        "on",
        &[js_text("data"), sget(&ps, "ondata", context)?],
        context,
    )?;
    let onerror = sget(&ps, "onerror", context)?;
    if get(&dest, "prependListener", context)?.is_callable() {
        invoke(
            &dest,
            "prependListener",
            &[js_text("error"), onerror],
            context,
        )?;
    } else {
        invoke(&dest, "on", &[js_text("error"), onerror], context)?;
    }
    invoke(
        &dest,
        "once",
        &[js_text("close"), sget(&ps, "onclose", context)?],
        context,
    )?;
    invoke(
        &dest,
        "once",
        &[js_text("finish"), sget(&ps, "onfinish", context)?],
        context,
    )?;
    emit(&dest, &[js_text("pipe"), this.clone()], context)?;
    if get(&dest, "writableNeedDrain", context)?.strict_equals(&true.into()) {
        pipe_pause(&ps, context)?;
    } else if !sget(&state, "flowing", context)?.to_boolean() {
        invoke(this, "resume", &[], context)?;
    }
    Ok(dest)
}

/// The destination asked for a `drain`: the source pauses until it has one.
fn pipe_pause(ps: &JsObject, context: &mut Context) -> JsResult<()> {
    let (src, dest) = (sget(ps, "src", context)?, sget(ps, "dest", context)?);
    if !flag(ps, "cleanedUp", context)?
        && let Some(state) = rstate(&src, context)?
    {
        let pipes = list_of(&sget(&state, "pipes", context)?, context)?;
        if pipes.len() == 1 && pipes[0] == dest {
            put(&state, "awaitDrainWriters", dest.clone(), context)?;
            put(&state, "multiAwaitDrain", false, context)?;
        } else if pipes.len() > 1 && pipes.contains(&dest) {
            let writers = sget(&state, "awaitDrainWriters", context)?;
            if writers.is_object() {
                invoke(&writers, "add", std::slice::from_ref(&dest), context)?;
            }
        }
        invoke(&src, "pause", &[], context)?;
    }
    if sget(ps, "ondrain", context)?.is_undefined() {
        let ondrain = state_closure(
            context,
            "ondrain",
            0,
            |_, _, ps, cx| {
                let (src, dest) = (sget(ps, "src", cx)?, sget(ps, "dest", cx)?);
                let Some(state) = rstate(&src, cx)? else {
                    return Ok(JsValue::undefined());
                };
                let writers = sget(&state, "awaitDrainWriters", cx)?;
                if writers == dest {
                    put(&state, "awaitDrainWriters", JsValue::null(), cx)?;
                } else if flag(&state, "multiAwaitDrain", cx)? && writers.is_object() {
                    invoke(&writers, "delete", &[dest], cx)?;
                }
                let writers = sget(&state, "awaitDrainWriters", cx)?;
                let empty = writers.is_null_or_undefined()
                    || (flag(&state, "multiAwaitDrain", cx)?
                        && get(&writers, "size", cx)?.to_number(cx)? == 0.);
                if empty && listener_count(&src, "data", cx)? > 0. {
                    invoke(&src, "resume", &[], cx)?;
                }
                Ok(JsValue::undefined())
            },
            ps,
        );
        put(ps, "ondrain", ondrain.clone(), context)?;
        invoke(&dest, "on", &[js_text("drain"), ondrain.into()], context)?;
    }
    Ok(())
}

fn pipe_cleanup(ps: &JsObject, context: &mut Context) -> JsResult<()> {
    let (src, dest) = (sget(ps, "src", context)?, sget(ps, "dest", context)?);
    for (target, event, handler) in [
        (&dest, "close", "onclose"),
        (&dest, "finish", "onfinish"),
        (&dest, "drain", "ondrain"),
        (&dest, "error", "onerror"),
        (&dest, "unpipe", "onunpipe"),
        (&src, "end", "onend"),
        (&src, "end", "unpipe"),
        (&src, "data", "ondata"),
    ] {
        let handler = sget(ps, handler, context)?;
        if handler.is_callable() {
            invoke(
                target,
                "removeListener",
                &[js_text(event), handler],
                context,
            )?;
        }
    }
    put(ps, "cleanedUp", true, context)?;
    let ondrain = sget(ps, "ondrain", context)?;
    if ondrain.is_callable()
        && let Some(state) = rstate(&src, context)?
        && !sget(&state, "awaitDrainWriters", context)?.is_null_or_undefined()
    {
        let needs = match wstate(&dest, context)? {
            Some(w) => flag(&w, "needDrain", context)?,
            None => true,
        };
        if needs {
            crate::call(context, &ondrain, &JsValue::undefined(), &[])?;
        }
    }
    Ok(())
}

pub(super) fn readable_unpipe(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(state) = rstate(this, context)? else {
        return Ok(this.clone());
    };
    let dest = arg(args, 0);
    let pipes = sget(&state, "pipes", context)?;
    let list = list_of(&pipes, context)?;
    if list.is_empty() {
        return Ok(this.clone());
    }
    if dest.is_null_or_undefined() {
        invoke(&pipes, "splice", &[0.into()], context)?;
        invoke(this, "pause", &[], context)?;
        for dest in list {
            let info = object(context);
            put(&info, "hasUnpiped", false, context)?;
            emit(
                &dest,
                &[js_text("unpipe"), this.clone(), info.into()],
                context,
            )?;
        }
        return Ok(this.clone());
    }
    let Some(at) = list.iter().position(|d| *d == dest) else {
        return Ok(this.clone());
    };
    invoke(&pipes, "splice", &[(at as f64).into(), 1.into()], context)?;
    if list.len() == 1 {
        invoke(this, "pause", &[], context)?;
    }
    let info = object(context);
    put(&info, "hasUnpiped", false, context)?;
    emit(
        &dest,
        &[js_text("unpipe"), this.clone(), info.into()],
        context,
    )?;
    Ok(this.clone())
}

/// `wrap(oldStream)`: an old-style stream — one that only emits `data` and `end` — read as
/// this one.
pub(super) fn readable_wrap(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let old = arg(args, 0);
    let pair = (HeapVal::from(this.clone()), HeapVal::from(old.clone()));
    let on_data = closure(
        context,
        "ondata",
        1,
        |_, args, (stream, old): &(HeapVal, HeapVal), cx| {
            let pushed = invoke(&stream.to_js_value(), "push", &[arg(args, 0)], cx)?;
            let old = old.to_js_value();
            if !pushed.to_boolean() && get(&old, "pause", cx)?.is_callable() {
                invoke(&old, "pause", &[], cx)?;
            }
            Ok(JsValue::undefined())
        },
        pair.clone(),
    );
    let on_end = closure(
        context,
        "onend",
        0,
        |_, _, stream: &HeapVal, cx| invoke(&stream.to_js_value(), "push", &[JsValue::null()], cx),
        pair.0.clone(),
    );
    let on_error = closure(
        context,
        "onerror",
        1,
        |_, args, stream: &HeapVal, cx| {
            error_or_destroy(&stream.to_js_value(), arg(args, 0), false, cx)?;
            Ok(JsValue::undefined())
        },
        pair.0.clone(),
    );
    let on_close = closure(
        context,
        "onclose",
        0,
        |_, _, stream: &HeapVal, cx| invoke(&stream.to_js_value(), "destroy", &[], cx),
        pair.0,
    );
    invoke(&old, "on", &[js_text("data"), on_data.into()], context)?;
    invoke(&old, "on", &[js_text("end"), on_end.into()], context)?;
    invoke(&old, "on", &[js_text("error"), on_error.into()], context)?;
    invoke(&old, "on", &[js_text("close"), on_close.into()], context)?;
    let read = closure(
        context,
        "_read",
        0,
        |_, _, old: &HeapVal, cx| {
            let old = old.to_js_value();
            if get(&old, "resume", cx)?.is_callable() {
                invoke(&old, "resume", &[], cx)?;
            }
            Ok(JsValue::undefined())
        },
        pair.1,
    );
    if let Some(target) = this.as_object() {
        target.set(js_string!("_read"), read, false, context)?;
    }
    Ok(this.clone())
}

// ─── Reading as an async iterator ────────────────────────────────────────────────────────────

/// `readable[Symbol.asyncIterator]()`: chunks as they can be read; done at `end`; rejected by
/// an error. Leaving the loop early destroys the stream, as Node's does.
pub(super) fn async_iterator(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let options = arg(args, 0);
    let state = object(context);
    put(&state, "stream", this.clone(), context)?;
    put(&state, "pending", JsValue::null(), context)?;
    put(&state, "error", JsValue::null(), context)?;
    put(&state, "done", false, context)?;
    put(
        &state,
        "destroyOnReturn",
        !get(&options, "destroyOnReturn", context)?.strict_equals(&false.into()),
        context,
    )?;
    let wake = state_closure(
        context,
        "next",
        0,
        |_, _, state, cx| {
            iterator_fulfil(state, cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let on_end = state_closure(
        context,
        "onend",
        0,
        |_, _, state, cx| {
            put(state, "done", true, cx)?;
            iterator_fulfil(state, cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let on_error = state_closure(
        context,
        "onerror",
        1,
        |_, args, state, cx| {
            put(state, "error", arg(args, 0), cx)?;
            iterator_fulfil(state, cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    let on_close = state_closure(
        context,
        "onclose",
        0,
        |_, _, state, cx| {
            let stream = sget(state, "stream", cx)?;
            // Closed before its end: premature, unless it ended or failed already.
            if let Some(r) = rstate(&stream, cx)?
                && !flag(&r, "endEmitted", cx)?
                && sget(state, "error", cx)?.is_null()
                && !flag(state, "done", cx)?
            {
                let errored = sget(&r, "errored", cx)?;
                let error = if errored.is_null_or_undefined() {
                    error_value(cx, "Premature close", "ERR_STREAM_PREMATURE_CLOSE")
                } else {
                    errored
                };
                put(state, "error", error, cx)?;
            }
            put(state, "done", true, cx)?;
            iterator_fulfil(state, cx)?;
            Ok(JsValue::undefined())
        },
        &state,
    );
    put(
        &state,
        "listeners",
        array(
            context,
            vec![
                wake.clone().into(),
                on_end.clone().into(),
                on_error.clone().into(),
                on_close.clone().into(),
            ],
        ),
        context,
    )?;
    invoke(this, "on", &[js_text("readable"), wake.into()], context)?;
    invoke(this, "on", &[js_text("end"), on_end.into()], context)?;
    invoke(this, "on", &[js_text("error"), on_error.into()], context)?;
    invoke(this, "on", &[js_text("close"), on_close.into()], context)?;

    let iterator = object(context);
    let next = state_closure(
        context,
        "next",
        0,
        |_, _, state, cx| {
            let (promise, resolvers) = JsPromise::new_pending(cx);
            let pending = array(cx, vec![resolvers.resolve.into(), resolvers.reject.into()]);
            put(state, "pending", pending, cx)?;
            iterator_fulfil(state, cx)?;
            Ok(promise.into())
        },
        &state,
    );
    let finish = state_closure(
        context,
        "return",
        0,
        |_, _, state, cx| {
            let stream = sget(state, "stream", cx)?;
            iterator_detach(state, cx)?;
            put(state, "done", true, cx)?;
            let ended = match rstate(&stream, cx)? {
                Some(r) => flag(&r, "endEmitted", cx)?,
                None => true,
            };
            if flag(state, "destroyOnReturn", cx)? && !ended {
                invoke(&stream, "destroy", &[], cx)?;
            }
            let result = object(cx);
            put(&result, "value", JsValue::undefined(), cx)?;
            put(&result, "done", true, cx)?;
            Ok(JsPromise::resolve(result, cx)?.into())
        },
        &state,
    );
    let itself = function(context, "[Symbol.asyncIterator]", 0, |this, _, _| {
        Ok(this.clone())
    });
    hidden(&iterator, js_string!("next"), next, context)?;
    hidden(&iterator, js_string!("return"), finish, context)?;
    hidden(&iterator, JsSymbol::async_iterator(), itself, context)?;
    Ok(iterator.into())
}

fn iterator_detach(state: &JsObject, context: &mut Context) -> JsResult<()> {
    let stream = sget(state, "stream", context)?;
    let listeners = list_of(&sget(state, "listeners", context)?, context)?;
    for (event, listener) in ["readable", "end", "error", "close"].iter().zip(listeners) {
        invoke(
            &stream,
            "removeListener",
            &[js_text(event), listener],
            context,
        )?;
    }
    Ok(())
}

/// Answers a waiting `next()` if it can be: a chunk read now, the error, or done.
fn iterator_fulfil(state: &JsObject, context: &mut Context) -> JsResult<()> {
    let pending = sget(state, "pending", context)?;
    if pending.is_null() {
        return Ok(());
    }
    let stream = sget(state, "stream", context)?;
    let destroyed = rstate(&stream, context)?
        .map(|r| flag(&r, "destroyed", context))
        .transpose()?
        .unwrap_or(true);
    let chunk = if destroyed {
        JsValue::null()
    } else {
        invoke(&stream, "read", &[], context)?
    };
    let pair = list_of(&pending, context)?;
    if !chunk.is_null() {
        put(state, "pending", JsValue::null(), context)?;
        let result = object(context);
        put(&result, "value", chunk, context)?;
        put(&result, "done", false, context)?;
        crate::call(context, &pair[0], &JsValue::undefined(), &[result.into()])?;
        return Ok(());
    }
    let error = sget(state, "error", context)?;
    if !error.is_null() {
        put(state, "pending", JsValue::null(), context)?;
        put(state, "error", JsValue::null(), context)?;
        put(state, "done", true, context)?;
        iterator_detach(state, context)?;
        crate::call(context, &pair[1], &JsValue::undefined(), &[error])?;
        return Ok(());
    }
    if flag(state, "done", context)? || destroyed {
        put(state, "pending", JsValue::null(), context)?;
        iterator_detach(state, context)?;
        let result = object(context);
        put(&result, "value", JsValue::undefined(), context)?;
        put(&result, "done", true, context)?;
        crate::call(context, &pair[0], &JsValue::undefined(), &[result.into()])?;
    }
    Ok(())
}

/// `readable.toArray()`: a promise of every chunk.
pub(super) fn to_array(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    collect(this, JsValue::undefined(), context)
}

/// `readable.forEach(fn)`: `fn` for every chunk; a promise of the end.
pub(super) fn for_each(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let f = arg(args, 0);
    if !f.is_callable() {
        return Err(coded_type_error(
            context,
            "The \"fn\" argument must be of type function.",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    collect(this, f, context)
}

fn collect(this: &JsValue, each: JsValue, context: &mut Context) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let state = object(context);
    put(&state, "chunks", JsArray::new(context)?, context)?;
    put(&state, "each", each, context)?;
    put(&state, "resolve", resolvers.resolve.clone(), context)?;
    put(&state, "reject", resolvers.reject.clone(), context)?;
    put(&state, "stream", this.clone(), context)?;
    let on_data = state_closure(
        context,
        "ondata",
        1,
        |_, args, state, cx| {
            let each = sget(state, "each", cx)?;
            if each.is_callable() {
                crate::call(cx, &each, &JsValue::undefined(), &[arg(args, 0)])?;
            } else {
                invoke(&sget(state, "chunks", cx)?, "push", &[arg(args, 0)], cx)?;
            }
            Ok(JsValue::undefined())
        },
        &state,
    );
    let done = state_closure(
        context,
        "done",
        1,
        |_, args, state, cx| {
            let error = arg(args, 0);
            if error.is_null_or_undefined() {
                let resolve = sget(state, "resolve", cx)?;
                let value = if sget(state, "each", cx)?.is_callable() {
                    JsValue::undefined()
                } else {
                    sget(state, "chunks", cx)?
                };
                crate::call(cx, &resolve, &JsValue::undefined(), &[value])
            } else {
                let reject = sget(state, "reject", cx)?;
                crate::call(cx, &reject, &JsValue::undefined(), &[error])
            }
        },
        &state,
    );
    eos(this, &JsValue::undefined(), done.into(), context)?;
    invoke(this, "on", &[js_text("data"), on_data.into()], context)?;
    Ok(promise.into())
}

// ─── Readable.from ───────────────────────────────────────────────────────────────────────────

/// `Readable.from(iterable, options)`: a stream of an iterable's or an async iterable's items
/// (objects, by default), read one `next()` at a time as the stream asks; a string or a buffer
/// is one chunk.
pub(super) fn readable_from(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (iterable, options) = (arg(args, 0), arg(args, 1));
    let readable_class = module_class(context, "Readable")?;
    let settings = object(context);
    put(&settings, "objectMode", true, context)?;
    put(&settings, "highWaterMark", 1, context)?;
    if let Some(given) = options.as_object() {
        for key in given.own_property_keys(context)? {
            let value = given.get(key.clone(), context)?;
            settings.set(key, value, false, context)?;
        }
    }
    if iterable.is_string() || is_bytes(&iterable) {
        let stream = readable_class.construct(&[settings.into()], None, context)?;
        let read = closure(
            context,
            "read",
            0,
            |this, _, chunk: &HeapVal, cx| {
                invoke(this, "push", &[chunk.to_js_value()], cx)?;
                invoke(this, "push", &[JsValue::null()], cx)
            },
            HeapVal::from(iterable),
        );
        stream.set(js_string!("_read"), read, false, context)?;
        return Ok(stream.into());
    }
    let async_method = iterable
        .to_object(context)
        .and_then(|o| o.get(JsSymbol::async_iterator(), context))
        .unwrap_or_default();
    let iterator = if async_method.is_callable() {
        crate::call(context, &async_method, &iterable, &[])?
    } else {
        let method = iterable
            .to_object(context)
            .and_then(|o| o.get(JsSymbol::iterator(), context))
            .unwrap_or_default();
        if !method.is_callable() {
            return Err(coded_type_error(
                context,
                "The \"iterable\" argument must be an instance of Iterable.",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        crate::call(context, &method, &iterable, &[])?
    };
    let stream = readable_class.construct(&[settings.into()], None, context)?;
    let state = object(context);
    put(&state, "iterator", iterator, context)?;
    put(&state, "reading", false, context)?;
    put(&state, "stream", stream.clone(), context)?;
    let read = state_closure(
        context,
        "read",
        0,
        |_, _, state, cx| {
            if !flag(state, "reading", cx)? {
                put(state, "reading", true, cx)?;
                from_next(state, cx)?;
            }
            Ok(JsValue::undefined())
        },
        &state,
    );
    let destroy = state_closure(
        context,
        "destroy",
        2,
        |_, args, state, cx| {
            let iterator = sget(state, "iterator", cx)?;
            if get(&iterator, "return", cx)?.is_callable() {
                let _ = invoke(&iterator, "return", &[], cx);
            }
            crate::call(cx, &arg(args, 1), &JsValue::undefined(), &[arg(args, 0)])
        },
        &state,
    );
    stream.set(js_string!("_read"), read, false, context)?;
    stream.set(js_string!("_destroy"), destroy, false, context)?;
    Ok(stream.into())
}

/// The iterator's next item, pushed when it comes; the next asked for while the stream wants
/// more.
fn from_next(state: &JsObject, context: &mut Context) -> JsResult<()> {
    let iterator = sget(state, "iterator", context)?;
    let stream = sget(state, "stream", context)?;
    let result = match invoke(&iterator, "next", &[], context) {
        Ok(result) => result,
        Err(error) => {
            let error = error.into_opaque(context)?;
            invoke(&stream, "destroy", &[error], context)?;
            return Ok(());
        }
    };
    let on_result = state_closure(
        context,
        "onResult",
        1,
        |_, args, state, cx| {
            let result = arg(args, 0);
            let stream = sget(state, "stream", cx)?;
            if get(&result, "done", cx)?.to_boolean() {
                invoke(&stream, "push", &[JsValue::null()], cx)?;
                return Ok(JsValue::undefined());
            }
            let value = get(&result, "value", cx)?;
            // A sync iterator's promise is waited for, as Node waits for it.
            let on_value = state_closure(
                cx,
                "onValue",
                1,
                |_, args, state, cx| {
                    let stream = sget(state, "stream", cx)?;
                    let value = arg(args, 0);
                    if value.is_null() {
                        let error = type_error_value(
                            cx,
                            "May not write null values to stream",
                            "ERR_STREAM_NULL_VALUES",
                        );
                        invoke(&stream, "destroy", &[error], cx)?;
                        return Ok(JsValue::undefined());
                    }
                    if invoke(&stream, "push", &[value], cx)?.to_boolean() {
                        from_next(state, cx)?;
                    } else {
                        put(state, "reading", false, cx)?;
                    }
                    Ok(JsValue::undefined())
                },
                state,
            );
            then(&value, on_value.into(), on_failure(state, cx), cx)?;
            Ok(JsValue::undefined())
        },
        state,
    );
    let on_error = on_failure(state, context);
    then(&result, on_result.into(), on_error, context)
}

fn on_failure(state: &JsObject, context: &mut Context) -> JsValue {
    state_closure(
        context,
        "onError",
        1,
        |_, args, state, cx| {
            let stream = sget(state, "stream", cx)?;
            invoke(&stream, "destroy", &[arg(args, 0)], cx)
        },
        state,
    )
    .into()
}

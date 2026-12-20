//! `Writable` termination lifecycle: `end`, `_final`, `prefinish`/`finish`, buffered error
//! flushing, and `writable_destroy`.

use boa_engine::{Context, JsObject, JsResult, JsValue};

use crate::native::{arg, get, invoke, js_text, list_of, object};

use super::common::{
    chunk_length, destroy, emit, error_or_destroy, error_value, flag, next_tick, num, put, rstate,
    sget, state_closure, wstate,
};
use super::writable::{uncork, write};

/// The writes still buffered when the stream failed or was destroyed: each told so.
pub(super) fn error_buffer(state: &JsObject, context: &mut Context) -> JsResult<()> {
    if flag(state, "writing", context)? {
        return Ok(());
    }
    let buffered = sget(state, "buffered", context)?;
    let index = num(state, "bufferedIndex", context)? as usize;
    let object_mode = flag(state, "objectMode", context)?;
    let entries = list_of(&buffered, context)?;
    for entry in entries.iter().skip(index) {
        let chunk = get(entry, "chunk", context)?;
        let len = chunk_length(&chunk, object_mode, context)?;
        let length = num(state, "length", context)? - len;
        put(state, "length", length, context)?;
        let errored = sget(state, "errored", context)?;
        let error = if errored.is_null_or_undefined() {
            error_value(
                context,
                "Cannot call write after a stream was destroyed",
                "ERR_STREAM_DESTROYED",
            )
        } else {
            errored
        };
        let callback = get(entry, "callback", context)?;
        crate::call(context, &callback, &JsValue::undefined(), &[error])?;
    }
    let on_finished = sget(state, "__onFinished", context)?;
    let callbacks = list_of(&on_finished, context)?;
    invoke(&on_finished, "splice", &[0.into()], context)?;
    for callback in callbacks {
        let errored = sget(state, "errored", context)?;
        let error = if errored.is_null_or_undefined() {
            error_value(
                context,
                "Cannot call end after a stream was destroyed",
                "ERR_STREAM_DESTROYED",
            )
        } else {
            errored
        };
        crate::call(context, &callback, &JsValue::undefined(), &[error])?;
    }
    invoke(&buffered, "splice", &[0.into()], context)?;
    put(state, "bufferedIndex", 0, context)?;
    put(state, "allBuffers", true, context)?;
    put(state, "allNoop", true, context)?;
    Ok(())
}

/// `end(chunk, encoding, callback)`: the last chunk written, then `finish` once everything
/// is.
pub(super) fn end(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let state =
        wstate(this, context)?.ok_or_else(|| crate::native::type_error("not a writable stream"))?;
    let (mut chunk, mut encoding, mut callback) = (arg(args, 0), arg(args, 1), arg(args, 2));
    if chunk.is_callable() {
        callback = chunk;
        chunk = JsValue::null();
        encoding = JsValue::null();
    } else if encoding.is_callable() {
        callback = encoding;
        encoding = JsValue::null();
    }
    let mut error = JsValue::undefined();
    if !chunk.is_null_or_undefined() {
        let written = write(this, &[chunk, encoding], context)?;
        if written
            .as_object()
            .is_some_and(|o| o.is::<boa_engine::builtins::error::Error>())
        {
            error = written;
        }
    }
    if num(&state, "corked", context)? > 0. {
        put(&state, "corked", 1, context)?;
        uncork(this, &[], context)?;
    }
    if !error.is_undefined() {
        // The write failed; that is the error.
    } else if sget(&state, "errored", context)?.is_null_or_undefined()
        && !flag(&state, "ending", context)?
    {
        put(&state, "ending", true, context)?;
        finish_maybe(this, &state, true, context)?;
        put(&state, "ended", true, context)?;
    } else if flag(&state, "finished", context)? {
        error = error_value(
            context,
            "Cannot call end after a stream was finished",
            "ERR_STREAM_ALREADY_FINISHED",
        );
    } else if flag(&state, "destroyed", context)? {
        error = error_value(
            context,
            "Cannot call end after a stream was destroyed",
            "ERR_STREAM_DESTROYED",
        );
    }
    if callback.is_callable() {
        if !error.is_undefined() {
            crate::next_tick(context, callback, vec![error]);
        } else if flag(&state, "finished", context)? {
            crate::next_tick(context, callback, vec![JsValue::null()]);
        } else {
            invoke(
                &sget(&state, "__onFinished", context)?,
                "push",
                &[callback],
                context,
            )?;
        }
    }
    Ok(this.clone())
}

pub(super) fn need_finish(state: &JsObject, context: &mut Context) -> JsResult<bool> {
    Ok(flag(state, "ending", context)?
        && !flag(state, "destroyed", context)?
        && flag(state, "constructed", context)?
        && num(state, "length", context)? == 0.
        && sget(state, "errored", context)?.is_null_or_undefined()
        && get(&sget(state, "buffered", context)?, "length", context)?.to_number(context)? == 0.
        && !flag(state, "finished", context)?
        && !flag(state, "writing", context)?
        && !flag(state, "errorEmitted", context)?
        && !flag(state, "closeEmitted", context)?)
}

fn call_final(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    let captured = object(context);
    put(&captured, "stream", stream.clone(), context)?;
    put(&captured, "called", false, context)?;
    let on_finish = state_closure(
        context,
        "onFinish",
        1,
        |_, args, captured, cx| {
            let stream = sget(captured, "stream", cx)?;
            let Some(state) = wstate(&stream, cx)? else {
                return Ok(JsValue::undefined());
            };
            if flag(captured, "called", cx)? {
                let error = error_value(
                    cx,
                    "Callback called multiple times",
                    "ERR_MULTIPLE_CALLBACK",
                );
                error_or_destroy(&stream, error, false, cx)?;
                return Ok(JsValue::undefined());
            }
            put(captured, "called", true, cx)?;
            let pending = num(&state, "pendingcb", cx)? - 1.;
            put(&state, "pendingcb", pending, cx)?;
            let error = arg(args, 0);
            if !error.is_null_or_undefined() {
                let on_finished = sget(&state, "__onFinished", cx)?;
                let callbacks = list_of(&on_finished, cx)?;
                invoke(&on_finished, "splice", &[0.into()], cx)?;
                for callback in callbacks {
                    crate::call(
                        cx,
                        &callback,
                        &JsValue::undefined(),
                        std::slice::from_ref(&error),
                    )?;
                }
                let sync = flag(&state, "sync", cx)?;
                error_or_destroy(&stream, error, sync, cx)?;
            } else if need_finish(&state, cx)? {
                put(&state, "prefinished", true, cx)?;
                emit(&stream, &[js_text("prefinish")], cx)?;
                let pending = num(&state, "pendingcb", cx)? + 1.;
                put(&state, "pendingcb", pending, cx)?;
                next_tick(
                    cx,
                    |_, args, cx| {
                        let stream = arg(args, 0);
                        if let Some(state) = wstate(&stream, cx)? {
                            finish(&stream, &state, cx)?;
                        }
                        Ok(JsValue::undefined())
                    },
                    vec![stream],
                );
            }
            Ok(JsValue::undefined())
        },
        &captured,
    );
    put(state, "sync", true, context)?;
    let pending = num(state, "pendingcb", context)? + 1.;
    put(state, "pendingcb", pending, context)?;
    if let Err(error) = invoke(stream, "_final", &[on_finish.clone().into()], context) {
        let error = error.into_opaque(context)?;
        crate::call(context, &on_finish.into(), &JsValue::undefined(), &[error])?;
    }
    put(state, "sync", false, context)?;
    Ok(())
}

fn prefinish(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    if !flag(state, "prefinished", context)? && !flag(state, "finalCalled", context)? {
        if get(stream, "_final", context)?.is_callable() && !flag(state, "destroyed", context)? {
            put(state, "finalCalled", true, context)?;
            call_final(stream, state, context)?;
        } else {
            put(state, "prefinished", true, context)?;
            emit(stream, &[js_text("prefinish")], context)?;
        }
    }
    Ok(())
}

pub(super) fn finish_maybe(
    stream: &JsValue,
    state: &JsObject,
    sync: bool,
    context: &mut Context,
) -> JsResult<()> {
    if !need_finish(state, context)? {
        return Ok(());
    }
    prefinish(stream, state, context)?;
    if num(state, "pendingcb", context)? == 0. {
        if sync {
            let pending = num(state, "pendingcb", context)? + 1.;
            put(state, "pendingcb", pending, context)?;
            next_tick(
                context,
                |_, args, cx| {
                    let stream = arg(args, 0);
                    if let Some(state) = wstate(&stream, cx)? {
                        if need_finish(&state, cx)? {
                            finish(&stream, &state, cx)?;
                        } else {
                            let pending = num(&state, "pendingcb", cx)? - 1.;
                            put(&state, "pendingcb", pending, cx)?;
                        }
                    }
                    Ok(JsValue::undefined())
                },
                vec![stream.clone()],
            );
        } else if need_finish(state, context)? {
            let pending = num(state, "pendingcb", context)? + 1.;
            put(state, "pendingcb", pending, context)?;
            finish(stream, state, context)?;
        }
    }
    Ok(())
}

fn finish(stream: &JsValue, state: &JsObject, context: &mut Context) -> JsResult<()> {
    let pending = num(state, "pendingcb", context)? - 1.;
    put(state, "pendingcb", pending, context)?;
    put(state, "finished", true, context)?;
    let on_finished = sget(state, "__onFinished", context)?;
    let callbacks = list_of(&on_finished, context)?;
    invoke(&on_finished, "splice", &[0.into()], context)?;
    for callback in callbacks {
        crate::call(
            context,
            &callback,
            &JsValue::undefined(),
            &[JsValue::null()],
        )?;
    }
    emit(stream, &[js_text("finish")], context)?;
    if flag(state, "autoDestroy", context)? {
        let auto = match rstate(stream, context)? {
            None => true,
            Some(r) => {
                flag(&r, "autoDestroy", context)?
                    && (flag(&r, "endEmitted", context)?
                        || sget(&r, "readable", context)?.strict_equals(&false.into()))
            }
        };
        if auto {
            invoke(stream, "destroy", &[], context)?;
        }
    }
    Ok(())
}

/// A writable side's `destroy`: what is still buffered, and every `end` callback, told of it a
/// tick later, then the stream destroyed.
pub(super) fn writable_destroy(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    if let Some(state) = wstate(this, context)?
        && !flag(&state, "destroyed", context)?
    {
        let buffered =
            get(&sget(&state, "buffered", context)?, "length", context)?.to_number(context)?;
        let waiting =
            get(&sget(&state, "__onFinished", context)?, "length", context)?.to_number(context)?;
        if num(&state, "bufferedIndex", context)? < buffered || waiting > 0. {
            next_tick(
                context,
                |_, args, cx| {
                    if let Some(state) = wstate(&arg(args, 0), cx)? {
                        error_buffer(&state, cx)?;
                    }
                    Ok(JsValue::undefined())
                },
                vec![this.clone()],
            );
        }
    }
    destroy(this, args, context)
}

//! Stream class method/accessor tables, legacy `Stream.prototype.pipe`, and `Duplex` /
//! `Transform` / `PassThrough` implementations.

use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, heap::HeapVal, js_string,
    native_function::NativeFunctionPointer,
};

use crate::native::{
    arg, arg_text, array, closure, coded_type_error, function, get, hidden, invoke, js_text, object,
};

use super::common::{
    Handler, construct_later, destroy, emit, error_value, flag, listener_count, next_tick, num,
    put, rstate, sget, state_closure, undestroy, wstate,
};
use super::readable::{
    pause, read, readable_add_chunk, readable_on, readable_remove_listener, readable_setup, resume,
    set_encoding, update_readable_listening,
};
use super::readable_ext::{
    async_iterator, for_each, readable_pipe, readable_unpipe, readable_wrap, to_array,
};
use super::writable::{cork, uncork, writable_setup, write};
use super::writable_finish::{end, writable_destroy};

// ─── The classes' methods and accessors ──────────────────────────────────────────────────────

fn not_implemented(context: &mut Context, method: &str) -> JsError {
    let error = coded_error_value_js(
        context,
        &format!("The {method} method is not implemented"),
        "ERR_METHOD_NOT_IMPLEMENTED",
    );
    JsError::from_opaque(error)
}

fn coded_error_value_js(context: &mut Context, message: &str, code: &str) -> JsValue {
    error_value(context, message, code)
}

pub(super) const STREAM_METHODS: &[(&str, usize, NativeFunctionPointer)] =
    &[("pipe", 2, legacy_pipe)];

pub(super) const READABLE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("push", 2, |this, args, cx| {
        Ok(readable_add_chunk(this, arg(args, 0), arg(args, 1), false, cx)?.into())
    }),
    ("unshift", 2, |this, args, cx| {
        Ok(readable_add_chunk(this, arg(args, 0), arg(args, 1), true, cx)?.into())
    }),
    ("read", 1, read),
    ("_read", 1, |_, _, cx| Err(not_implemented(cx, "_read()"))),
    ("pipe", 2, readable_pipe),
    ("unpipe", 1, readable_unpipe),
    ("on", 2, readable_on),
    ("addListener", 2, readable_on),
    ("removeListener", 2, readable_remove_listener),
    ("off", 2, readable_remove_listener),
    ("removeAllListeners", 1, |this, args, cx| {
        let emitter = crate::events::emitter_class(cx)?;
        let prototype = emitter.get(js_string!("prototype"), cx)?;
        let method = get(&prototype, "removeAllListeners", cx)?;
        let out = crate::call(cx, &method, this, args)?;
        let name = arg(args, 0);
        if name.is_undefined()
            || name
                .as_string()
                .is_some_and(|n| n.to_std_string_escaped() == "readable")
        {
            next_tick(cx, update_readable_listening, vec![this.clone()]);
        }
        Ok(out)
    }),
    ("resume", 0, resume),
    ("pause", 0, pause),
    ("isPaused", 0, |this, _, cx| {
        let Some(state) = rstate(this, cx)? else {
            return Ok(false.into());
        };
        Ok((sget(&state, "paused", cx)?.strict_equals(&true.into())
            || sget(&state, "flowing", cx)?.strict_equals(&false.into()))
        .into())
    }),
    ("setEncoding", 1, set_encoding),
    ("wrap", 1, readable_wrap),
    ("destroy", 2, destroy),
    ("_destroy", 2, |_, args, cx| {
        crate::call(cx, &arg(args, 1), &JsValue::undefined(), &[arg(args, 0)])
    }),
    ("_undestroy", 0, undestroy),
    ("iterator", 1, async_iterator),
    ("toArray", 1, to_array),
    ("forEach", 2, for_each),
];

pub(super) const WRITABLE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("write", 3, write),
    ("end", 3, end),
    ("cork", 0, cork),
    ("uncork", 0, uncork),
    ("setDefaultEncoding", 1, |this, args, cx| {
        let encoding = arg_text(args, 0, cx)?.to_ascii_lowercase();
        if crate::string_decoder::normalize_encoding(&encoding).is_none() && encoding != "buffer" {
            return Err(coded_type_error(
                cx,
                &format!("Unknown encoding: {encoding}"),
                "ERR_UNKNOWN_ENCODING",
            ));
        }
        if let Some(state) = wstate(this, cx)? {
            put(&state, "defaultEncoding", js_text(&encoding), cx)?;
        }
        Ok(this.clone())
    }),
    ("_write", 3, |this, args, cx| {
        if get(this, "_writev", cx)?.is_callable() {
            let entry = object(cx);
            put(&entry, "chunk", arg(args, 0), cx)?;
            put(&entry, "encoding", arg(args, 1), cx)?;
            let list = array(cx, vec![entry.into()]);
            return invoke(this, "_writev", &[list, arg(args, 2)], cx);
        }
        Err(not_implemented(cx, "_write()"))
    }),
    ("destroy", 2, writable_destroy),
    ("_destroy", 2, |_, args, cx| {
        crate::call(cx, &arg(args, 1), &JsValue::undefined(), &[arg(args, 0)])
    }),
    ("_undestroy", 0, undestroy),
];

type Accessor = (
    &'static str,
    NativeFunctionPointer,
    Option<NativeFunctionPointer>,
);

/// A getter reading one field of the readable state (`false` without one).
macro_rules! rfield {
    ($name:literal, $field:literal) => {
        (
            $name,
            |this, _, cx| match rstate(this, cx)? {
                Some(state) => sget(&state, $field, cx),
                None => Ok(JsValue::undefined()),
            },
            None,
        )
    };
}

macro_rules! wfield {
    ($name:literal, $field:literal) => {
        (
            $name,
            |this, _, cx| match wstate(this, cx)? {
                Some(state) => sget(&state, $field, cx),
                None => Ok(JsValue::undefined()),
            },
            None,
        )
    };
}

fn either_state(this: &JsValue, context: &mut Context) -> JsResult<Option<JsObject>> {
    Ok(match wstate(this, context)? {
        Some(w) => Some(w),
        None => rstate(this, context)?,
    })
}

pub(super) const COMMON_ACCESSORS: &[Accessor] = &[
    (
        "destroyed",
        |this, _, cx| {
            let mut destroyed = false;
            let mut any = false;
            for state in [rstate(this, cx)?, wstate(this, cx)?].into_iter().flatten() {
                any = true;
                destroyed |= flag(&state, "destroyed", cx)?;
            }
            Ok(if any { destroyed.into() } else { false.into() })
        },
        Some(|this, args, cx| {
            for state in [rstate(this, cx)?, wstate(this, cx)?].into_iter().flatten() {
                put(&state, "destroyed", arg(args, 0).to_boolean(), cx)?;
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "closed",
        |this, _, cx| match either_state(this, cx)? {
            Some(state) => sget(&state, "closed", cx),
            None => Ok(false.into()),
        },
        None,
    ),
    (
        "errored",
        |this, _, cx| match either_state(this, cx)? {
            Some(state) => sget(&state, "errored", cx),
            None => Ok(JsValue::null()),
        },
        None,
    ),
];

pub(super) const READABLE_ACCESSORS: &[Accessor] = &[
    (
        "readable",
        |this, _, cx| {
            let Some(r) = rstate(this, cx)? else {
                return Ok(false.into());
            };
            Ok((!sget(&r, "readable", cx)?.strict_equals(&false.into())
                && !flag(&r, "destroyed", cx)?
                && !flag(&r, "errorEmitted", cx)?
                && !flag(&r, "endEmitted", cx)?)
            .into())
        },
        Some(|this, args, cx| {
            if let Some(r) = rstate(this, cx)? {
                put(&r, "readable", arg(args, 0).to_boolean(), cx)?;
            }
            Ok(JsValue::undefined())
        }),
    ),
    rfield!("readableHighWaterMark", "highWaterMark"),
    rfield!("readableBuffer", "buffer"),
    rfield!("readableLength", "length"),
    rfield!("readableObjectMode", "objectMode"),
    rfield!("readableEncoding", "encoding"),
    rfield!("readableEnded", "endEmitted"),
    rfield!("readableDidRead", "dataEmitted"),
    (
        "readableFlowing",
        |this, _, cx| match rstate(this, cx)? {
            Some(state) => sget(&state, "flowing", cx),
            None => Ok(JsValue::null()),
        },
        Some(|this, args, cx| {
            if let Some(r) = rstate(this, cx)? {
                put(&r, "flowing", arg(args, 0), cx)?;
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "readableAborted",
        |this, _, cx| {
            let Some(r) = rstate(this, cx)? else {
                return Ok(false.into());
            };
            Ok(
                ((flag(&r, "destroyed", cx)? || !sget(&r, "errored", cx)?.is_null_or_undefined())
                    && !flag(&r, "endEmitted", cx)?)
                .into(),
            )
        },
        None,
    ),
];

pub(super) const WRITABLE_ACCESSORS: &[Accessor] = &[
    (
        "writable",
        |this, _, cx| {
            let Some(w) = wstate(this, cx)? else {
                return Ok(false.into());
            };
            Ok((!sget(&w, "writable", cx)?.strict_equals(&false.into())
                && !flag(&w, "destroyed", cx)?
                && sget(&w, "errored", cx)?.is_null_or_undefined()
                && !flag(&w, "ending", cx)?
                && !flag(&w, "ended", cx)?)
            .into())
        },
        Some(|this, args, cx| {
            if let Some(w) = wstate(this, cx)? {
                put(&w, "writable", arg(args, 0).to_boolean(), cx)?;
            }
            Ok(JsValue::undefined())
        }),
    ),
    wfield!("writableFinished", "finished"),
    wfield!("writableObjectMode", "objectMode"),
    wfield!("writableBuffer", "buffered"),
    wfield!("writableEnded", "ending"),
    wfield!("writableHighWaterMark", "highWaterMark"),
    wfield!("writableCorked", "corked"),
    wfield!("writableLength", "length"),
    (
        "writableNeedDrain",
        |this, _, cx| {
            let Some(w) = wstate(this, cx)? else {
                return Ok(false.into());
            };
            Ok((!flag(&w, "destroyed", cx)?
                && !flag(&w, "ending", cx)?
                && flag(&w, "needDrain", cx)?)
            .into())
        },
        None,
    ),
    (
        "writableAborted",
        |this, _, cx| {
            let Some(w) = wstate(this, cx)? else {
                return Ok(false.into());
            };
            Ok(
                ((flag(&w, "destroyed", cx)? || !sget(&w, "errored", cx)?.is_null_or_undefined())
                    && !flag(&w, "finished", cx)?)
                .into(),
            )
        },
        None,
    ),
];

/// The legacy `Stream.prototype.pipe`, for an old-style stream that only emits `data` and
/// `end`.
fn legacy_pipe(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (dest, options) = (arg(args, 0), arg(args, 1));
    let ps = object(context);
    put(&ps, "source", this.clone(), context)?;
    put(&ps, "dest", dest.clone(), context)?;
    put(&ps, "didOnEnd", false, context)?;
    let handlers: [(&str, usize, Handler); 6] = [
        ("ondata", 1, |_, args, ps, cx| {
            let (source, dest) = (sget(ps, "source", cx)?, sget(ps, "dest", cx)?);
            if get(&dest, "writable", cx)?.to_boolean()
                && invoke(&dest, "write", &[arg(args, 0)], cx)?.strict_equals(&false.into())
                && get(&source, "pause", cx)?.is_callable()
            {
                invoke(&source, "pause", &[], cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("ondrain", 0, |_, _, ps, cx| {
            let source = sget(ps, "source", cx)?;
            if get(&source, "readable", cx)?.to_boolean()
                && get(&source, "resume", cx)?.is_callable()
            {
                invoke(&source, "resume", &[], cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("onend", 0, |_, _, ps, cx| {
            if flag(ps, "didOnEnd", cx)? {
                return Ok(JsValue::undefined());
            }
            put(ps, "didOnEnd", true, cx)?;
            invoke(&sget(ps, "dest", cx)?, "end", &[], cx)
        }),
        ("onclose", 0, |_, _, ps, cx| {
            if flag(ps, "didOnEnd", cx)? {
                return Ok(JsValue::undefined());
            }
            put(ps, "didOnEnd", true, cx)?;
            let dest = sget(ps, "dest", cx)?;
            if get(&dest, "destroy", cx)?.is_callable() {
                invoke(&dest, "destroy", &[], cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("onerror", 1, |this, args, ps, cx| {
            legacy_cleanup(ps, cx)?;
            if listener_count(this, "error", cx)? == 0. {
                emit(this, &[js_text("error"), arg(args, 0)], cx)?;
            }
            Ok(JsValue::undefined())
        }),
        ("cleanup", 0, |_, _, ps, cx| {
            legacy_cleanup(ps, cx)?;
            Ok(JsValue::undefined())
        }),
    ];
    for (name, length, f) in handlers {
        let handler = state_closure(context, name, length, f, &ps);
        put(&ps, name, handler, context)?;
    }
    invoke(
        this,
        "on",
        &[js_text("data"), sget(&ps, "ondata", context)?],
        context,
    )?;
    invoke(
        &dest,
        "on",
        &[js_text("drain"), sget(&ps, "ondrain", context)?],
        context,
    )?;
    let is_stdio = get(&dest, "_isStdio", context)?.to_boolean();
    if !is_stdio && !get(&options, "end", context)?.strict_equals(&false.into()) {
        invoke(
            this,
            "on",
            &[js_text("end"), sget(&ps, "onend", context)?],
            context,
        )?;
        invoke(
            this,
            "on",
            &[js_text("close"), sget(&ps, "onclose", context)?],
            context,
        )?;
    }
    let onerror = sget(&ps, "onerror", context)?;
    for target in [this, &dest] {
        if get(target, "prependListener", context)?.is_callable() {
            invoke(
                target,
                "prependListener",
                &[js_text("error"), onerror.clone()],
                context,
            )?;
        } else {
            invoke(target, "on", &[js_text("error"), onerror.clone()], context)?;
        }
    }
    let cleanup = sget(&ps, "cleanup", context)?;
    invoke(this, "on", &[js_text("end"), cleanup.clone()], context)?;
    invoke(this, "on", &[js_text("close"), cleanup.clone()], context)?;
    invoke(&dest, "on", &[js_text("close"), cleanup], context)?;
    emit(&dest, &[js_text("pipe"), this.clone()], context)?;
    Ok(dest)
}

fn legacy_cleanup(ps: &JsObject, context: &mut Context) -> JsResult<()> {
    let (source, dest) = (sget(ps, "source", context)?, sget(ps, "dest", context)?);
    for (target, event, handler) in [
        (&source, "data", "ondata"),
        (&dest, "drain", "ondrain"),
        (&source, "end", "onend"),
        (&source, "close", "onclose"),
        (&source, "error", "onerror"),
        (&dest, "error", "onerror"),
        (&source, "end", "cleanup"),
        (&source, "close", "cleanup"),
        (&dest, "close", "cleanup"),
    ] {
        let handler = sget(ps, handler, context)?;
        invoke(
            target,
            "removeListener",
            &[js_text(event), handler],
            context,
        )?;
    }
    Ok(())
}

// ─── Duplex, Transform, PassThrough ──────────────────────────────────────────────────────────

fn duplex_setup(target: &JsObject, options: &JsValue, context: &mut Context) -> JsResult<()> {
    readable_setup(target, options, true, context)?;
    writable_setup(target, options, true, context)?;
    if options.is_object() {
        let allow = get(options, "allowHalfOpen", context)?;
        let allow_half_open = !allow.strict_equals(&false.into());
        target.set(js_string!("allowHalfOpen"), allow_half_open, false, context)?;
        if !allow_half_open {
            let end_writable = function(context, "onReadableEnd", 0, |this, _, cx| {
                // The writable side ends with the readable one, a tick later.
                next_tick(
                    cx,
                    |_, args, cx| invoke(&arg(args, 0), "end", &[], cx),
                    vec![this.clone()],
                );
                Ok(JsValue::undefined())
            });
            invoke(
                &target.clone().into(),
                "once",
                &[js_text("end"), end_writable.into()],
                context,
            )?;
        }
        if get(options, "readable", context)?.strict_equals(&false.into())
            && let Some(r) = rstate(&target.clone().into(), context)?
        {
            put(&r, "readable", false, context)?;
            put(&r, "ended", true, context)?;
            put(&r, "endEmitted", true, context)?;
        }
        if get(options, "writable", context)?.strict_equals(&false.into())
            && let Some(w) = wstate(&target.clone().into(), context)?
        {
            put(&w, "writable", false, context)?;
            put(&w, "ending", true, context)?;
            put(&w, "ended", true, context)?;
            put(&w, "finished", true, context)?;
        }
    } else {
        target.set(js_string!("allowHalfOpen"), true, false, context)?;
    }
    Ok(())
}

pub(super) fn duplex_init(
    target: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<()> {
    duplex_setup(target, &arg(args, 0), context)?;
    construct_later(&target.clone().into(), context)
}

pub(super) fn transform_init(
    target: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<()> {
    let options = arg(args, 0);
    duplex_setup(target, &options, context)?;
    if let Some(r) = rstate(&target.clone().into(), context)? {
        // The readable side is written to from `_write`, never at once: as Node's.
        put(&r, "sync", false, context)?;
    }
    hidden(
        target,
        js_string!("__transformCallback"),
        JsValue::null(),
        context,
    )?;
    if options.is_object() {
        for (option, method) in [("transform", "_transform"), ("flush", "_flush")] {
            let f = get(&options, option, context)?;
            if f.is_callable() {
                target.set(JsString::from(method), f, false, context)?;
            }
        }
    }
    let prefinish = function(context, "prefinish", 0, |this, _, cx| {
        // A subclass's own `_final` takes the place of the flush; run it unless that happened.
        if !get(&get(this, "_final", cx)?, "__isTransformFinal", cx)?.to_boolean() {
            transform_final(this, &[], cx)?;
        }
        Ok(JsValue::undefined())
    });
    invoke(
        &target.clone().into(),
        "on",
        &[js_text("prefinish"), prefinish.into()],
        context,
    )?;
    construct_later(&target.clone().into(), context)
}

/// `_final` of a transform: `_flush` asked for what is left, then the readable side ended.
pub(super) fn transform_final(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let callback = arg(args, 0);
    let flush = get(this, "_flush", context)?;
    let destroyed = get(this, "destroyed", context)?.to_boolean();
    if flush.is_callable() && !destroyed {
        let done = closure(
            context,
            "flushed",
            2,
            |_, args, (stream, callback): &(HeapVal, HeapVal), cx| {
                let (stream, callback) = (stream.to_js_value(), callback.to_js_value());
                let (error, data) = (arg(args, 0), arg(args, 1));
                if !error.is_null_or_undefined() {
                    if callback.is_callable() {
                        crate::call(cx, &callback, &JsValue::undefined(), &[error])?;
                    } else {
                        invoke(&stream, "destroy", &[error], cx)?;
                    }
                    return Ok(JsValue::undefined());
                }
                if !data.is_null_or_undefined() {
                    invoke(&stream, "push", &[data], cx)?;
                }
                invoke(&stream, "push", &[JsValue::null()], cx)?;
                if callback.is_callable() {
                    crate::call(cx, &callback, &JsValue::undefined(), &[])?;
                }
                Ok(JsValue::undefined())
            },
            (HeapVal::from(this.clone()), HeapVal::from(callback)),
        );
        crate::call(context, &flush, this, &[done.into()])?;
    } else {
        invoke(this, "push", &[JsValue::null()], context)?;
        if callback.is_callable() {
            crate::call(context, &callback, &JsValue::undefined(), &[])?;
        }
    }
    Ok(JsValue::undefined())
}

/// `_write` of a transform: the chunk through `_transform`, its output pushed; the next write
/// waits while the readable side is full.
fn transform_write(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (chunk, encoding, callback) = (arg(args, 0), arg(args, 1), arg(args, 2));
    let r = rstate(this, context)?
        .ok_or_else(|| crate::native::type_error("not a transform stream"))?;
    let length = num(&r, "length", context)?;
    let transform_fn = get(this, "_transform", context)?;
    let is_pass_through = transform_fn.as_object().is_some_and(|obj| {
        crate::shared(context)
            .stream_pass_through_transform
            .borrow()
            .as_ref()
            .is_some_and(|pt| JsObject::equals(&obj, pt))
    });
    if is_pass_through {
        if !chunk.is_null_or_undefined() {
            let push_fn = get(this, "push", context)?;
            let is_default_push = push_fn.as_object().is_some_and(|obj| {
                crate::shared(context)
                    .stream_readable_push
                    .borrow()
                    .as_ref()
                    .is_some_and(|rp| JsObject::equals(&obj, rp))
            });
            if is_default_push {
                readable_add_chunk(this, chunk, JsValue::undefined(), false, context)?;
            } else {
                crate::call(context, &push_fn, this, &[chunk])?;
            }
        }
        let Some(r) = rstate(this, context)? else {
            return Ok(JsValue::undefined());
        };
        let w = wstate(this, context)?;
        let w_ended = match &w {
            Some(w) => flag(w, "ended", context)?,
            None => false,
        };
        let r_len = num(&r, "length", context)?;
        if w_ended || length == r_len || r_len < num(&r, "highWaterMark", context)? {
            crate::call(context, &callback, &JsValue::undefined(), &[])?;
        } else if let Some(target) = this.as_object() {
            target.set(js_string!("__transformCallback"), callback, false, context)?;
        }
        return Ok(JsValue::undefined());
    }
    let done = closure(
        context,
        "afterTransform",
        2,
        |_, args, (stream, callback, length): &(HeapVal, HeapVal, f64), cx| {
            let (stream, callback) = (stream.to_js_value(), callback.to_js_value());
            let (error, value) = (arg(args, 0), arg(args, 1));
            if !error.is_null_or_undefined() {
                crate::call(cx, &callback, &JsValue::undefined(), &[error])?;
                return Ok(JsValue::undefined());
            }
            if !value.is_null_or_undefined() {
                invoke(&stream, "push", &[value], cx)?;
            }
            let Some(r) = rstate(&stream, cx)? else {
                return Ok(JsValue::undefined());
            };
            let w = wstate(&stream, cx)?;
            let w_ended = match &w {
                Some(w) => flag(w, "ended", cx)?,
                None => false,
            };
            if w_ended
                || *length == num(&r, "length", cx)?
                || num(&r, "length", cx)? < num(&r, "highWaterMark", cx)?
            {
                crate::call(cx, &callback, &JsValue::undefined(), &[])?;
            } else if let Some(target) = stream.as_object() {
                target.set(js_string!("__transformCallback"), callback, false, cx)?;
            }
            Ok(JsValue::undefined())
        },
        (HeapVal::from(this.clone()), HeapVal::from(callback), length),
    );
    crate::call(
        context,
        &transform_fn,
        this,
        &[chunk, encoding, done.into()],
    )?;
    Ok(JsValue::undefined())
}

/// `_read` of a transform: the write that waited for room goes on.
fn transform_read(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let callback = get(this, "__transformCallback", context)?;
    if callback.is_callable() {
        if let Some(target) = this.as_object() {
            target.set(
                js_string!("__transformCallback"),
                JsValue::null(),
                false,
                context,
            )?;
        }
        crate::call(context, &callback, &JsValue::undefined(), &[])?;
    }
    Ok(JsValue::undefined())
}

pub(super) const TRANSFORM_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("_transform", 3, |_, _, cx| {
        Err(not_implemented(cx, "_transform()"))
    }),
    ("_write", 3, transform_write),
    ("_read", 1, transform_read),
];

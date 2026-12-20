//! `ReadableStreamDefaultReader`, `ReadableStreamBYOBReader`, async iteration
//! (`values()` / `[Symbol.asyncIterator]`), `ReadableStream.from`, and `tee`.

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsSymbol, JsValue,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, arg, array, get, invoke, settled, type_error};

use super::infra::{
    classes, error_value, ignore, is_view, mark_handled, native, obj, pending, pending_heap,
    promise_call, prototype_for, reject, reject_type, rethrow, settle_heap, step_result,
    type_error_value, u8array, when,
};
use super::readable::{
    Phase, ReadRequest, can_close_or_enqueue, cancel_stream, controller_close, enqueue,
    new_readable, readable_error, readable_of, stream_read, with_readable,
};

// ─── Readers ────────────────────────────────────────────────────────────────────────────────

/// A reader: the stream it is locked to, and its `closed` promise.
#[derive(Trace, JsData)]
pub(super) struct Reader {
    stream: Option<HeapObj>,
    pub(super) closed: HeapObj,
    closed_resolvers: Option<HeapResolvers>,
}

fn reader_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Reader>())
        .ok_or_else(|| type_error("not a ReadableStream reader"))
}

pub(super) fn construct_reader(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
    byob: bool,
) -> JsResult<JsValue> {
    let c = classes(cx)?;
    let (name, proto) = if byob {
        (
            "ReadableStreamBYOBReader",
            c.byob_reader_proto.to_js_object(),
        )
    } else {
        ("ReadableStreamDefaultReader", c.reader_proto.to_js_object())
    };
    let proto = prototype_for(this, name, proto, cx)?;
    let stream = readable_of(&arg(args, 0))?;
    Ok(acquire_reader_on(cx, &stream, byob, proto)?.into())
}

/// Locks `stream` to a new reader (a BYOB one when `byob`).
pub(crate) fn acquire_reader(
    context: &mut Context,
    stream: &JsObject,
    byob: bool,
) -> JsResult<JsObject> {
    let classes = classes(context)?;
    let proto = if byob {
        classes.byob_reader_proto.to_js_object()
    } else {
        classes.reader_proto.to_js_object()
    };
    acquire_reader_on(context, stream, byob, proto)
}

fn acquire_reader_on(
    context: &mut Context,
    stream: &JsObject,
    byob: bool,
    proto: JsObject,
) -> JsResult<JsObject> {
    let (locked, bytes, phase, error) = with_readable(stream, |r| {
        (r.reader.is_some(), r.bytes, r.phase, r.error.to_js_value())
    });
    if locked {
        return Err(type_error("ReadableStream is locked"));
    }
    if byob && !bytes {
        return Err(type_error(
            "A BYOB reader needs a byte stream (type: 'bytes')",
        ));
    }
    let (closed, resolvers) = pending_heap(context);
    let resolvers = match phase {
        Phase::Open => Some(resolvers),
        Phase::Closed => {
            let _ = resolvers.resolve(JsValue::undefined(), context);
            None
        }
        Phase::Errored => {
            let _ = resolvers.reject(error, context);
            mark_handled(context, &closed);
            None
        }
    };
    let data = Reader {
        stream: Some(HeapObj::from(stream.clone())),
        closed: HeapObj::from(closed),
        closed_resolvers: resolvers,
    };
    let reader = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    with_readable(stream, |r| r.reader = Some(HeapObj::from(reader.clone())));
    Ok(reader)
}

fn reader_stream(reader: &JsObject) -> Option<JsObject> {
    reader.downcast_ref::<Reader>().and_then(|r| obj(&r.stream))
}

/// Settles a reader's `closed`; once settled, it is replaced by a promise already settled
/// (what `releaseLock` does). A rejection is marked handled, as the standard has it.
pub(super) fn settle_closed(
    context: &mut Context,
    reader: &JsObject,
    outcome: Result<(), JsValue>,
) {
    let resolvers = reader
        .downcast_mut::<Reader>()
        .and_then(|mut r| r.closed_resolvers.take());
    let rejected = outcome.is_err();
    match (resolvers, outcome) {
        (Some(resolvers), outcome) => settle_heap(&resolvers, outcome, context),
        (None, Ok(())) => {}
        (None, Err(reason)) => {
            let (closed, resolvers) = pending(context);
            reject(&resolvers, reason, context);
            if let Some(mut r) = reader.downcast_mut::<Reader>() {
                r.closed = HeapObj::from(closed);
            }
        }
    }
    if rejected {
        let closed = reader
            .downcast_ref::<Reader>()
            .map(|r| r.closed.to_js_object());
        if let Some(closed) = closed {
            mark_handled(context, &closed);
        }
    }
}

/// A reader's `read()` as a promise, from Rust.
pub(crate) fn read(context: &mut Context, reader: &JsObject) -> JsResult<JsObject> {
    let (promise, resolvers) = pending_heap(context);
    match reader_stream(reader) {
        None => {
            let reason = type_error_value("This reader has been released", context);
            let _ = resolvers.reject(reason, context);
        }
        Some(stream) => stream_read(context, &stream, ReadRequest::Chunk(resolvers))?,
    }
    Ok(promise)
}

/// Lets go of the stream: `read()`s still waiting reject, and `closed` rejects.
pub(crate) fn release_reader(context: &mut Context, reader: &JsObject) {
    let Some(stream) = reader_stream(reader) else {
        return;
    };
    let requests = with_readable(&stream, |r| {
        r.reader = None;
        std::mem::take(&mut r.requests)
    });
    for request in requests {
        let reason = type_error_value("The reader was released", context);
        let _ = request.resolvers().reject(reason, context);
    }
    let reason = type_error_value("The reader was released", context);
    settle_closed(context, reader, Err(reason));
    if let Some(mut r) = reader.downcast_mut::<Reader>() {
        r.stream = None;
    }
}

pub(super) fn reader_closed(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let reader = reader_of(this)?;
    Ok(reader
        .downcast_ref::<Reader>()
        .map(|r| JsValue::from(r.closed.to_js_object()))
        .unwrap_or_default())
}

fn reader_cancel(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let reader = reader_of(this)?;
    match reader_stream(&reader) {
        Some(stream) => cancel_stream(context, &stream, arg(args, 0)),
        None => reject_type("This reader has been released", context),
    }
}

fn reader_release(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let reader = reader_of(this)?;
    release_reader(context, &reader);
    Ok(JsValue::undefined())
}

pub(super) const READER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("read", 0, |this, _, cx| {
        let reader = reader_of(this)?;
        Ok(read(cx, &reader)?.into())
    }),
    ("cancel", 1, reader_cancel),
    ("releaseLock", 0, reader_release),
];

pub(super) const BYOB_READER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("read", 1, |this, args, cx| {
        let reader = reader_of(this)?;
        let view = arg(args, 0);
        if !is_view(&view, cx)? || get(&view, "byteLength", cx)?.to_number(cx)? == 0. {
            return reject_type("read(view) needs a non-empty ArrayBuffer view", cx);
        }
        let view = view.as_object().expect("a view");
        let (promise, resolvers) = pending_heap(cx);
        match reader_stream(&reader) {
            None => {
                let reason = type_error_value("This reader has been released", cx);
                let _ = resolvers.reject(reason, cx);
            }
            Some(stream) => {
                stream_read(
                    cx,
                    &stream,
                    ReadRequest::Into(resolvers, HeapObj::from(view)),
                )?;
            }
        }
        Ok(promise.into())
    }),
    ("cancel", 1, reader_cancel),
    ("releaseLock", 0, reader_release),
];

// ─── Async iteration ────────────────────────────────────────────────────────────────────────

/// `for await (const chunk of stream)`: a reader read until done, released then.
#[derive(Trace, JsData)]
struct Iteration {
    reader: HeapObj,
    #[boa_heap(ignore)]
    prevent_cancel: bool,
    #[boa_heap(ignore)]
    done: bool,
}

pub(super) fn readable_values(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let stream = readable_of(this)?;
    let prevent_cancel = get(&arg(args, 0), "preventCancel", context)?.to_boolean();
    let reader = acquire_reader(context, &stream, false)?;
    let proto = classes(context)?.iterator_proto.to_js_object();
    let data = Iteration {
        reader: HeapObj::from(reader),
        prevent_cancel,
        done: false,
    };
    Ok(JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut()).into())
}

fn iteration_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Iteration>())
        .ok_or_else(|| type_error("not a ReadableStream async iterator"))
}

fn finish_iter(cx: &mut Context, iteration: &HeapObj) {
    let reader = {
        let mut i = iteration.downcast_mut::<Iteration>().expect("an iteration");
        i.done = true;
        i.reader.to_js_object()
    };
    release_reader(cx, &reader);
}

pub(super) const ITERATOR_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("next", 0, |this, _, cx| {
        let iteration = iteration_of(this)?;
        let (reader, done) = {
            let i = iteration.downcast_ref::<Iteration>().expect("an iteration");
            (i.reader.to_js_object(), i.done)
        };
        if done {
            let result = step_result(JsValue::undefined(), true, cx);
            return settled(Ok(result), cx);
        }
        let promise = read(cx, &reader)?;
        Ok(when(
            cx,
            promise.into(),
            HeapObj::from(iteration),
            |iteration, result, cx| {
                if get(&result, "done", cx)?.to_boolean() {
                    finish_iter(cx, iteration);
                }
                Ok(result)
            },
            |iteration, reason, cx| {
                finish_iter(cx, iteration);
                Err(JsError::from_opaque(reason))
            },
        )?
        .into())
    }),
    ("return", 1, |this, args, cx| {
        let iteration = iteration_of(this)?;
        let value = arg(args, 0);
        let (reader, prevent_cancel, done) = {
            let mut i = iteration.downcast_mut::<Iteration>().expect("an iteration");
            let was = i.done;
            i.done = true;
            (i.reader.to_js_object(), i.prevent_cancel, was)
        };
        let result = step_result(value, true, cx);
        if done {
            return settled(Ok(result), cx);
        }
        let cancelled = match reader_stream(&reader) {
            Some(stream) if !prevent_cancel => cancel_stream(cx, &stream, arg(args, 0))?,
            _ => settled(Ok(JsValue::undefined()), cx)?,
        };
        release_reader(cx, &reader);
        Ok(when(
            cx,
            cancelled,
            HeapVal::from(result),
            |result, _, _| Ok(result.to_js_value()),
            rethrow,
        )?
        .into())
    }),
];

// ─── ReadableStream.from ────────────────────────────────────────────────────────────────────

/// `ReadableStream.from(iterable)`: a stream pulling from an async iterator — or a sync one,
/// whose values are awaited.
pub(super) fn readable_from(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let iterable = arg(args, 0);
    if iterable.is_null_or_undefined() {
        return Err(type_error(
            "ReadableStream.from: the argument is not iterable",
        ));
    }
    let holder = iterable.to_object(context)?;
    let async_method = holder.get(JsSymbol::async_iterator(), context)?;
    let (method, is_async) = if !async_method.is_null_or_undefined() {
        (async_method, true)
    } else {
        let method = holder.get(JsSymbol::iterator(), context)?;
        if method.is_null_or_undefined() {
            return Err(type_error(
                "ReadableStream.from: the argument is not iterable",
            ));
        }
        (method, false)
    };
    let iterator = crate::call(context, &method, &iterable, &[])?;
    if !iterator.is_object() {
        return Err(type_error("The iterator method did not answer an object"));
    }
    let next = get(&iterator, "next", context)?;
    let state = (HeapVal::from(iterator), HeapVal::from(next), is_async);
    let source = JsObject::with_null_proto_in(context.heap_mut());
    let pull = native(
        context,
        "pull",
        1,
        state.clone(),
        |_, args, (iterator, next, is_async), cx| {
            let controller = HeapVal::from(arg(args, 0));
            let result = match crate::call(cx, &next.to_js_value(), &iterator.to_js_value(), &[]) {
                Ok(result) => result,
                Err(error) => {
                    let reason = error_value(error, cx);
                    return settled(Err(JsError::from_opaque(reason)), cx);
                }
            };
            let _ = is_async;
            Ok(when(
                cx,
                result,
                controller,
                |controller, result, cx| {
                    if !result.is_object() {
                        return Err(type_error("The iterator's result is not an object"));
                    }
                    if get(&result, "done", cx)?.to_boolean() {
                        invoke(&controller.to_js_value(), "close", &[], cx)?;
                        return Ok(JsValue::undefined());
                    }
                    let value = get(&result, "value", cx)?;
                    // A sync iterator's value may be a promise, awaited as `for await` would.
                    Ok(when(
                        cx,
                        value,
                        controller.clone(),
                        |controller, value, cx| {
                            invoke(&controller.to_js_value(), "enqueue", &[value], cx)
                        },
                        rethrow,
                    )?
                    .into())
                },
                rethrow,
            )?
            .into())
        },
    );
    let cancel = native(
        context,
        "cancel",
        1,
        state,
        |_, args, (iterator, _, _), cx| {
            let iterator = &iterator.to_js_value();
            let ret = match get(iterator, "return", cx) {
                Ok(ret) => ret,
                Err(error) => {
                    let reason = error_value(error, cx);
                    return settled(Err(JsError::from_opaque(reason)), cx);
                }
            };
            if ret.is_null_or_undefined() {
                return settled(Ok(JsValue::undefined()), cx);
            }
            let result = promise_call(iterator, &ret, &[arg(args, 0)], cx)?;
            Ok(when(
                cx,
                result,
                (),
                |_, result, _| {
                    if !result.is_object() {
                        return Err(type_error(
                            "The iterator's return() did not answer an object",
                        ));
                    }
                    Ok(JsValue::undefined())
                },
                rethrow,
            )?
            .into())
        },
    );
    source.set(js_string!("pull"), pull, false, context)?;
    source.set(js_string!("cancel"), cancel, false, context)?;
    let strategy = JsObject::with_null_proto_in(context.heap_mut());
    strategy.set(js_string!("highWaterMark"), 0, false, context)?;
    Ok(new_readable(context, &source.into(), &strategy.into())?.into())
}

// ─── tee ────────────────────────────────────────────────────────────────────────────────────

/// What two branches of a `tee` share: the reader of the stream they split, and whether each
/// was cancelled, and why.
#[derive(Trace, JsData)]
struct Tee {
    stream: HeapObj,
    reader: HeapObj,
    branches: Vec<HeapObj>,
    #[boa_heap(ignore)]
    reading: bool,
    #[boa_heap(ignore)]
    read_again: bool,
    #[boa_heap(ignore)]
    cancelled: [bool; 2],
    reasons: Vec<HeapVal>,
    #[boa_heap(ignore)]
    bytes: bool,
    #[boa_heap(ignore)]
    clone_for_branch2: bool,
    cancel_promise: HeapObj,
    cancel_resolvers: Option<HeapResolvers>,
}

/// Splits `stream` into two that each see every chunk.
pub(super) fn tee(context: &mut Context, stream: &JsObject) -> JsResult<(JsObject, JsObject)> {
    tee_with_clone(context, stream, false)
}

/// Like [`tee`], cloning each chunk with `structuredClone` for the second branch when
/// `clone_for_branch2` is true (as Fetch's `Request`/`Response` `clone()` requires).
pub(crate) fn tee_with_clone(
    context: &mut Context,
    stream: &JsObject,
    clone_for_branch2: bool,
) -> JsResult<(JsObject, JsObject)> {
    let reader = acquire_reader(context, stream, false)?;
    let (cancel_promise, cancel_resolvers) = pending_heap(context);
    let bytes = with_readable(stream, |r| r.bytes);
    let data = Tee {
        stream: HeapObj::from(stream.clone()),
        reader: HeapObj::from(reader.clone()),
        branches: Vec::new(),
        reading: false,
        read_again: false,
        cancelled: [false, false],
        reasons: vec![HeapVal::undefined(), HeapVal::undefined()],
        bytes,
        clone_for_branch2,
        cancel_promise: HeapObj::from(cancel_promise),
        cancel_resolvers: Some(cancel_resolvers),
    };
    let tee = JsObject::from_proto_and_data_in(None, data, context.heap_mut());
    let tee_slot = HeapObj::from(tee.clone());
    let mut branches = Vec::new();
    for which in 0..2usize {
        let source = JsObject::with_null_proto_in(context.heap_mut());
        let pull = native(context, "pull", 1, tee_slot.clone(), |_, _, tee, cx| {
            tee_pull(cx, &tee.to_js_object())?;
            settled(Ok(JsValue::undefined()), cx)
        });
        let cancel = native(
            context,
            "cancel",
            1,
            (tee_slot.clone(), which),
            |_, args, (tee, which), cx| tee_cancel(cx, &tee.to_js_object(), *which, arg(args, 0)),
        );
        source.set(js_string!("pull"), pull, false, context)?;
        source.set(js_string!("cancel"), cancel, false, context)?;
        branches.push(new_readable(
            context,
            &source.into(),
            &JsValue::undefined(),
        )?);
    }
    tee.downcast_mut::<Tee>().expect("a tee").branches =
        branches.iter().cloned().map(HeapObj::from).collect();
    // The stream failing fails both branches.
    let closed = reader
        .downcast_ref::<Reader>()
        .map(|r| r.closed.to_js_object())
        .expect("a reader");
    when(
        context,
        closed.into(),
        tee_slot,
        ignore,
        |tee, reason, cx| {
            let tee = &tee.to_js_object();
            let branches: Vec<JsObject> = tee
                .downcast_ref::<Tee>()
                .map(|t| t.branches.iter().map(HeapObj::to_js_object).collect())
                .unwrap_or_default();
            for branch in branches {
                readable_error(cx, &branch, reason.clone());
            }
            let resolvers = tee
                .downcast_mut::<Tee>()
                .and_then(|mut t| t.cancel_resolvers.take());
            if let Some(resolvers) = resolvers {
                let _ = resolvers.resolve(JsValue::undefined(), cx);
            }
            Ok(JsValue::undefined())
        },
    )?;
    Ok((branches[0].clone(), branches[1].clone()))
}

fn tee_pull(context: &mut Context, tee: &JsObject) -> JsResult<()> {
    let reader = {
        let mut t = tee.downcast_mut::<Tee>().expect("a tee");
        if t.reading {
            t.read_again = true;
            return Ok(());
        }
        t.reading = true;
        t.reader.to_js_object()
    };
    let promise = read(context, &reader)?;
    when(
        context,
        promise.into(),
        HeapObj::from(tee.clone()),
        |tee, result, cx| {
            let tee = &tee.to_js_object();
            let (branches, cancelled, bytes, clone_for_branch2, stream) = {
                let t = tee.downcast_ref::<Tee>().expect("a tee");
                let bs: Vec<_> = t.branches.iter().map(HeapObj::to_js_object).collect();
                (
                    bs,
                    t.cancelled,
                    t.bytes,
                    t.clone_for_branch2,
                    t.stream.to_js_object(),
                )
            };
            if get(&result, "done", cx)?.to_boolean() {
                tee.downcast_mut::<Tee>().expect("a tee").reading = false;
                for (at, branch) in branches.iter().enumerate() {
                    if !cancelled[at] && can_close_or_enqueue(branch) {
                        controller_close(cx, branch)?;
                    }
                }
                if !(cancelled[0] && cancelled[1]) {
                    let resolvers = tee
                        .downcast_mut::<Tee>()
                        .and_then(|mut t| t.cancel_resolvers.take());
                    if let Some(resolvers) = resolvers {
                        let _ = resolvers.resolve(JsValue::undefined(), cx);
                    }
                }
                return Ok(JsValue::undefined());
            }
            let chunk = get(&result, "value", cx)?;
            tee.downcast_mut::<Tee>().expect("a tee").read_again = false;
            let mut chunk2 = chunk.clone();
            if !cancelled[1] && clone_for_branch2 {
                match crate::web::structured_clone(&chunk, &JsValue::undefined(), cx) {
                    Ok(cloned) => chunk2 = cloned,
                    Err(error) => {
                        let reason = error_value(error, cx);
                        for branch in &branches {
                            readable_error(cx, branch, reason.clone());
                        }
                        let _ = cancel_stream(cx, &stream, reason);
                        let resolvers = tee
                            .downcast_mut::<Tee>()
                            .and_then(|mut t| t.cancel_resolvers.take());
                        if let Some(resolvers) = resolvers {
                            let _ = resolvers.resolve(JsValue::undefined(), cx);
                        }
                        tee.downcast_mut::<Tee>().expect("a tee").reading = false;
                        return Ok(JsValue::undefined());
                    }
                }
            }
            for (at, branch) in branches.iter().enumerate() {
                if cancelled[at] || !can_close_or_enqueue(branch) {
                    continue;
                }
                // A byte stream's second branch gets its own copy, as the standard has it.
                let chunk = if at == 1 && clone_for_branch2 {
                    chunk2.clone()
                } else if bytes && at == 1 {
                    let data = crate::encoding::bytes_of(&chunk, cx)?.unwrap_or_default();
                    u8array(data, cx)?
                } else {
                    chunk.clone()
                };
                enqueue(cx, branch, chunk)?;
            }
            let again = {
                let mut t = tee.downcast_mut::<Tee>().expect("a tee");
                t.reading = false;
                std::mem::take(&mut t.read_again)
            };
            if again {
                tee_pull(cx, tee)?;
            }
            Ok(JsValue::undefined())
        },
        |tee, _, _| {
            tee.downcast_mut::<Tee>().expect("a tee").reading = false;
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

/// A branch cancelled: once both are, the stream is, with both reasons.
fn tee_cancel(
    context: &mut Context,
    tee: &JsObject,
    which: usize,
    reason: JsValue,
) -> JsResult<JsValue> {
    let (both, stream, reasons, promise) = {
        let mut t = tee.downcast_mut::<Tee>().expect("a tee");
        t.cancelled[which] = true;
        t.reasons[which] = HeapVal::from(reason);
        (
            t.cancelled[0] && t.cancelled[1],
            t.stream.to_js_object(),
            t.reasons.iter().map(HeapVal::to_js_value).collect(),
            t.cancel_promise.to_js_object(),
        )
    };
    if both {
        let composite = array(context, reasons);
        let result = cancel_stream(context, &stream, composite)?;
        let resolvers = tee
            .downcast_mut::<Tee>()
            .and_then(|mut t| t.cancel_resolvers.take());
        if let Some(resolvers) = resolvers {
            let _ = resolvers.resolve(result, context);
        }
    }
    Ok(promise.into())
}

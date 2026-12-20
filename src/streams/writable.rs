//! `WritableStream`, `WritableStreamDefaultWriter`, and `WritableStreamDefaultController`:
//! write queueing, backpressure, erroring/abort state machine, and closing.

use std::collections::VecDeque;

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsValue,
    heap::{HeapObj, HeapVal},
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, arg, get, invoke, settled, type_error};

use super::infra::{
    Controlled, classes, controlled, error_value, mark_handled, method_of, obj, pending,
    pending_heap, promise_call, prototype_for, reject, reject_type, resolve, settle_heap,
    strategy_of, type_error_value, when,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum WPhase {
    Writable,
    Erroring,
    Errored,
    Closed,
}

#[derive(Trace)]
struct Write {
    chunk: HeapVal,
    #[boa_heap(ignore)]
    size: f64,
    resolvers: HeapResolvers,
}

#[derive(Trace)]
struct PendingAbort {
    promise: HeapObj,
    resolvers: HeapResolvers,
    reason: HeapVal,
    #[boa_heap(ignore)]
    was_erroring: bool,
}

/// A `WritableStream`, and its controller's state: the queue of writes, the sink, the strategy.
#[derive(Trace, JsData)]
pub(super) struct Writable {
    #[boa_heap(ignore)]
    pub(super) phase: WPhase,
    pub(super) error: HeapVal,
    pub(super) writer: Option<HeapObj>,
    controller: Option<HeapObj>,
    queue: VecDeque<Write>,
    #[boa_heap(ignore)]
    queue_size: f64,
    #[boa_heap(ignore)]
    in_flight_write: bool,
    #[boa_heap(ignore)]
    in_flight_close: bool,
    pub(super) close_resolvers: Option<HeapResolvers>,
    abort: Option<PendingAbort>,
    #[boa_heap(ignore)]
    backpressure: bool,
    #[boa_heap(ignore)]
    started: bool,
    #[boa_heap(ignore)]
    high_water_mark: f64,
    size: HeapVal,
    sink: HeapVal,
    write: HeapVal,
    close: HeapVal,
    abort_fn: HeapVal,
    abort_controller: HeapVal,
}

pub(super) fn with_writable<R>(stream: &JsObject, f: impl FnOnce(&mut Writable) -> R) -> R {
    f(&mut stream.downcast_mut::<Writable>().expect("a WritableStream"))
}

/// Whether `value` is a `WritableStream` made here.
pub(crate) fn is_writable(value: &JsValue) -> bool {
    value.as_object().is_some_and(|o| o.is::<Writable>())
}

pub(super) fn writable_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Writable>())
        .ok_or_else(|| type_error("not a WritableStream"))
}

fn controlled_writable(this: &JsValue) -> JsResult<JsObject> {
    controlled::<Writable>(this, "not a WritableStream controller")
}

pub(super) fn writable_locked(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(writable_of(this)?
        .downcast_ref::<Writable>()
        .is_some_and(|w| w.writer.is_some())
        .into())
}

pub(super) fn construct_writable(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(context)?.writable_proto.to_js_object();
    let proto = prototype_for(this, "WritableStream", proto, context)?;
    let data = new_writable_state();
    let stream = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    setup_writable(context, &stream, &arg(args, 0), &arg(args, 1))?;
    Ok(stream.into())
}

fn new_writable_state() -> Writable {
    Writable {
        phase: WPhase::Writable,
        error: HeapVal::undefined(),
        writer: None,
        controller: None,
        queue: VecDeque::new(),
        queue_size: 0.,
        in_flight_write: false,
        in_flight_close: false,
        close_resolvers: None,
        abort: None,
        backpressure: false,
        started: false,
        high_water_mark: 1.,
        size: HeapVal::undefined(),
        sink: HeapVal::undefined(),
        write: HeapVal::undefined(),
        close: HeapVal::undefined(),
        abort_fn: HeapVal::undefined(),
        abort_controller: HeapVal::undefined(),
    }
}

/// A `WritableStream` of `sink` and `strategy`, as `new WritableStream(sink, strategy)`.
pub(crate) fn new_writable(
    context: &mut Context,
    sink: &JsValue,
    strategy: &JsValue,
) -> JsResult<JsObject> {
    let proto = classes(context)?.writable_proto.to_js_object();
    let data = new_writable_state();
    let stream = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    setup_writable(context, &stream, sink, strategy)?;
    Ok(stream)
}

fn setup_writable(
    context: &mut Context,
    stream: &JsObject,
    sink: &JsValue,
    strategy: &JsValue,
) -> JsResult<()> {
    let sink = if sink.is_null() {
        JsValue::undefined()
    } else {
        sink.clone()
    };
    if !get(&sink, "type", context)?.is_undefined() {
        return Err(crate::native::range_error(
            "Invalid type for a WritableStream sink",
        ));
    }
    let (mark, size) = strategy_of(strategy, 1., context)?;
    let start = method_of(&sink, "start", context)?;
    let write = method_of(&sink, "write", context)?;
    let close = method_of(&sink, "close", context)?;
    let abort = method_of(&sink, "abort", context)?;
    let proto = classes(context)?.writable_controller_proto.to_js_object();
    let data = Controlled {
        stream: HeapObj::from(stream.clone()),
    };
    let controller = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    // The controller's `signal`, aborted when the stream is.
    let abort_controller = crate::native::construct_global(context, "AbortController", &[])
        .map(JsValue::from)
        .unwrap_or_default();
    with_writable(stream, |w| {
        w.high_water_mark = mark;
        w.size = HeapVal::from(size);
        w.sink = HeapVal::from(sink.clone());
        w.write = HeapVal::from(write);
        w.close = HeapVal::from(close);
        w.abort_fn = HeapVal::from(abort);
        w.controller = Some(HeapObj::from(controller.clone()));
        w.abort_controller = HeapVal::from(abort_controller);
        w.backpressure = mark <= 0.;
    });
    let started = if start.is_undefined() {
        JsValue::undefined()
    } else {
        crate::call(context, &start, &sink, &[controller.into()])?
    };
    when(
        context,
        started,
        HeapObj::from(stream.clone()),
        |stream, _, cx| {
            let stream = &stream.to_js_object();
            with_writable(stream, |w| w.started = true);
            advance(cx, stream)?;
            Ok(JsValue::undefined())
        },
        |stream, reason, cx| {
            let stream = &stream.to_js_object();
            with_writable(stream, |w| w.started = true);
            deal_with_rejection(cx, stream, reason)?;
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

/// A writer: the stream it is locked to, and its `ready` and `closed` promises.
#[derive(Trace, JsData)]
pub(super) struct Writer {
    stream: Option<HeapObj>,
    pub(super) ready: HeapObj,
    ready_resolvers: Option<HeapResolvers>,
    pub(super) closed: HeapObj,
    closed_resolvers: Option<HeapResolvers>,
}

fn writer_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Writer>())
        .ok_or_else(|| type_error("not a WritableStream writer"))
}

fn writer_prop(this: &JsValue, pick: fn(&Writer) -> &HeapObj) -> JsResult<JsValue> {
    Ok(writer_of(this)?
        .downcast_ref::<Writer>()
        .map(|w| JsValue::from(pick(&w).to_js_object()))
        .unwrap_or_default())
}

pub(super) fn writer_ready(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    writer_prop(this, |w| &w.ready)
}

pub(super) fn writer_closed(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    writer_prop(this, |w| &w.closed)
}

pub(super) fn construct_writer(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(cx)?.writer_proto.to_js_object();
    let proto = prototype_for(this, "WritableStreamDefaultWriter", proto, cx)?;
    let stream = writable_of(&arg(args, 0))?;
    Ok(acquire_writer_on(cx, &stream, proto)?.into())
}

/// Locks `stream` to a new writer.
pub(super) fn acquire_writer(context: &mut Context, stream: &JsObject) -> JsResult<JsObject> {
    let proto = classes(context)?.writer_proto.to_js_object();
    acquire_writer_on(context, stream, proto)
}

fn acquire_writer_on(
    context: &mut Context,
    stream: &JsObject,
    proto: JsObject,
) -> JsResult<JsObject> {
    let (locked, phase, error, backpressure, closing) = with_writable(stream, |w| {
        (
            w.writer.is_some(),
            w.phase,
            w.error.to_js_value(),
            w.backpressure,
            w.close_resolvers.is_some(),
        )
    });
    if locked {
        return Err(type_error("WritableStream is locked"));
    }
    let (ready, ready_resolvers) = pending_heap(context);
    let (closed, closed_resolvers) = pending_heap(context);
    let ready_resolvers = match phase {
        WPhase::Writable if backpressure && !closing => Some(ready_resolvers),
        WPhase::Erroring | WPhase::Errored => {
            let _ = ready_resolvers.reject(error.clone(), context);
            mark_handled(context, &ready);
            None
        }
        _ => {
            let _ = ready_resolvers.resolve(JsValue::undefined(), context);
            None
        }
    };
    let closed_resolvers = match phase {
        WPhase::Writable | WPhase::Erroring => Some(closed_resolvers),
        WPhase::Closed => {
            let _ = closed_resolvers.resolve(JsValue::undefined(), context);
            None
        }
        WPhase::Errored => {
            let _ = closed_resolvers.reject(error, context);
            mark_handled(context, &closed);
            None
        }
    };
    let data = Writer {
        stream: Some(HeapObj::from(stream.clone())),
        ready: HeapObj::from(ready),
        ready_resolvers,
        closed: HeapObj::from(closed),
        closed_resolvers,
    };
    let writer = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    with_writable(stream, |w| w.writer = Some(HeapObj::from(writer.clone())));
    Ok(writer)
}

/// Settles a writer's `ready` (or `closed`), replacing it with a settled promise if it was
/// settled already. A rejection is marked handled, as the standard has it.
fn settle_writer(
    context: &mut Context,
    writer: &JsObject,
    ready: bool,
    outcome: Result<(), JsValue>,
) {
    let resolvers = writer.downcast_mut::<Writer>().and_then(|mut w| {
        if ready {
            w.ready_resolvers.take()
        } else {
            w.closed_resolvers.take()
        }
    });
    let rejected = outcome.is_err();
    match (resolvers, outcome) {
        (Some(resolvers), outcome) => settle_heap(&resolvers, outcome, context),
        (None, outcome) => {
            let (promise, resolvers) = pending(context);
            match outcome {
                Ok(()) => resolve(&resolvers, JsValue::undefined(), context),
                Err(reason) => reject(&resolvers, reason, context),
            }
            if let Some(mut w) = writer.downcast_mut::<Writer>() {
                let promise = HeapObj::from(promise);
                if ready {
                    w.ready = promise;
                } else {
                    w.closed = promise;
                }
            }
        }
    }
    if rejected {
        let promise = writer.downcast_ref::<Writer>().map(|w| {
            if ready {
                w.ready.to_js_object()
            } else {
                w.closed.to_js_object()
            }
        });
        if let Some(promise) = promise {
            mark_handled(context, &promise);
        }
    }
}

/// The writer's `ready` made a wait again: backpressure began.
fn reset_ready(context: &mut Context, writer: &JsObject) {
    let (promise, resolvers) = pending_heap(context);
    if let Some(mut w) = writer.downcast_mut::<Writer>()
        && w.ready_resolvers.is_none()
    {
        w.ready = HeapObj::from(promise);
        w.ready_resolvers = Some(resolvers);
    }
}

fn update_backpressure(context: &mut Context, stream: &JsObject) {
    let change = with_writable(stream, |w| {
        if w.phase != WPhase::Writable || w.close_resolvers.is_some() {
            return None;
        }
        let now = w.high_water_mark - w.queue_size <= 0.;
        if now == w.backpressure {
            return None;
        }
        w.backpressure = now;
        Some((now, obj(&w.writer)))
    });
    if let Some((now, Some(writer))) = change {
        if now {
            reset_ready(context, &writer);
        } else {
            settle_writer(context, &writer, true, Ok(()));
        }
    }
}

enum Next {
    Nothing,
    FinishErroring,
    Close(JsValue, JsValue),
    Write(JsValue, JsValue, JsValue, JsValue),
}

/// Hands the sink the next write, or the close, once it is ready for it.
fn advance(context: &mut Context, stream: &JsObject) -> JsResult<()> {
    let next = with_writable(stream, |w| {
        if !w.started || w.in_flight_write || w.in_flight_close {
            return Next::Nothing;
        }
        if w.phase == WPhase::Erroring {
            return Next::FinishErroring;
        }
        if w.phase != WPhase::Writable {
            return Next::Nothing;
        }
        let controller: JsValue = obj(&w.controller).map(JsValue::from).unwrap_or_default();
        match w.queue.front() {
            None if w.close_resolvers.is_some() => {
                w.in_flight_close = true;
                Next::Close(w.sink.to_js_value(), w.close.to_js_value())
            }
            None => Next::Nothing,
            Some(write) => {
                w.in_flight_write = true;
                Next::Write(
                    w.sink.to_js_value(),
                    w.write.to_js_value(),
                    write.chunk.to_js_value(),
                    controller,
                )
            }
        }
    });
    match next {
        Next::Nothing => {}
        Next::FinishErroring => finish_erroring(context, stream)?,
        Next::Close(sink, close) => {
            let promise = promise_call(&sink, &close, &[], context)?;
            when(
                context,
                promise,
                HeapObj::from(stream.clone()),
                |stream, _, cx| {
                    let (resolvers, abort, writer) = with_writable(&stream.to_js_object(), |w| {
                        w.in_flight_close = false;
                        if w.phase == WPhase::Erroring {
                            w.error = HeapVal::undefined();
                        }
                        w.phase = WPhase::Closed;
                        (w.close_resolvers.take(), w.abort.take(), obj(&w.writer))
                    });
                    if let Some(resolvers) = resolvers {
                        let _ = resolvers.resolve(JsValue::undefined(), cx);
                    }
                    if let Some(abort) = abort {
                        let _ = abort.resolvers.resolve(JsValue::undefined(), cx);
                    }
                    if let Some(writer) = writer {
                        settle_writer(cx, &writer, false, Ok(()));
                    }
                    Ok(JsValue::undefined())
                },
                |stream, reason, cx| {
                    let stream = &stream.to_js_object();
                    let (resolvers, abort) = with_writable(stream, |w| {
                        w.in_flight_close = false;
                        (w.close_resolvers.take(), w.abort.take())
                    });
                    if let Some(resolvers) = resolvers {
                        let _ = resolvers.reject(reason.clone(), cx);
                    }
                    if let Some(abort) = abort {
                        let _ = abort.resolvers.reject(reason.clone(), cx);
                    }
                    deal_with_rejection(cx, stream, reason)?;
                    Ok(JsValue::undefined())
                },
            )?;
        }
        Next::Write(sink, write, chunk, controller) => {
            let promise = promise_call(&sink, &write, &[chunk, controller], context)?;
            when(
                context,
                promise,
                HeapObj::from(stream.clone()),
                |stream, _, cx| {
                    let stream = &stream.to_js_object();
                    let done = with_writable(stream, |w| {
                        w.in_flight_write = false;
                        let done = w.queue.pop_front();
                        if let Some(done) = &done {
                            w.queue_size = (w.queue_size - done.size).max(0.);
                        }
                        done
                    });
                    if let Some(done) = done {
                        let _ = done.resolvers.resolve(JsValue::undefined(), cx);
                    }
                    update_backpressure(cx, stream);
                    advance(cx, stream)?;
                    Ok(JsValue::undefined())
                },
                |stream, reason, cx| {
                    let stream = &stream.to_js_object();
                    let done = with_writable(stream, |w| {
                        w.in_flight_write = false;
                        let done = w.queue.pop_front();
                        if let Some(done) = &done {
                            w.queue_size = (w.queue_size - done.size).max(0.);
                        }
                        done
                    });
                    if let Some(done) = done {
                        let _ = done.resolvers.reject(reason.clone(), cx);
                    }
                    deal_with_rejection(cx, stream, reason)?;
                    Ok(JsValue::undefined())
                },
            )?;
        }
    }
    Ok(())
}

/// The sink failed: the stream errors (or, already erroring, finishes doing so).
fn deal_with_rejection(context: &mut Context, stream: &JsObject, reason: JsValue) -> JsResult<()> {
    match with_writable(stream, |w| w.phase) {
        WPhase::Writable => start_erroring(context, stream, reason),
        WPhase::Erroring => finish_erroring(context, stream)?,
        _ => {}
    }
    Ok(())
}

/// The stream starts failing with `reason`: writes still queued will reject once the one under
/// way, if any, is over.
pub(super) fn start_erroring(context: &mut Context, stream: &JsObject, reason: JsValue) {
    let (writer, idle) = with_writable(stream, |w| {
        w.phase = WPhase::Erroring;
        w.error = HeapVal::from(reason.clone());
        (
            w.writer.as_ref().map(HeapObj::to_js_object),
            !w.in_flight_write && !w.in_flight_close && w.started,
        )
    });
    if let Some(writer) = writer {
        settle_writer(context, &writer, true, Err(reason));
    }
    if idle {
        let _ = finish_erroring(context, stream);
    }
}

fn finish_erroring(context: &mut Context, stream: &JsObject) -> JsResult<()> {
    let (writes, abort, error, sink, abort_fn) = with_writable(stream, |w| {
        w.phase = WPhase::Errored;
        w.queue_size = 0.;
        (
            std::mem::take(&mut w.queue),
            w.abort.take(),
            w.error.to_js_value(),
            w.sink.to_js_value(),
            w.abort_fn.to_js_value(),
        )
    });
    for write in writes {
        let _ = write.resolvers.reject(error.clone(), context);
    }
    let Some(abort) = abort else {
        reject_close_and_closed(context, stream);
        return Ok(());
    };
    if abort.was_erroring {
        let _ = abort.resolvers.reject(error, context);
        reject_close_and_closed(context, stream);
        return Ok(());
    }
    let promise = promise_call(&sink, &abort_fn, &[abort.reason.to_js_value()], context)?;
    when(
        context,
        promise,
        (HeapObj::from(stream.clone()), abort.resolvers.clone()),
        |(stream, resolvers), _, cx| {
            let _ = resolvers.resolve(JsValue::undefined(), cx);
            reject_close_and_closed(cx, &stream.to_js_object());
            Ok(JsValue::undefined())
        },
        |(stream, resolvers), reason, cx| {
            let _ = resolvers.reject(reason, cx);
            reject_close_and_closed(cx, &stream.to_js_object());
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

fn reject_close_and_closed(context: &mut Context, stream: &JsObject) {
    let (resolvers, writer, error) = with_writable(stream, |w| {
        (
            w.close_resolvers.take(),
            obj(&w.writer),
            w.error.to_js_value(),
        )
    });
    if let Some(resolvers) = resolvers {
        let _ = resolvers.reject(error.clone(), context);
    }
    if let Some(writer) = writer {
        settle_writer(context, &writer, false, Err(error));
    }
}

/// Aborts the stream with `reason`: its signal aborts, queued writes reject, and the sink's
/// `abort` is told. Answers a promise of nothing.
pub(super) fn writable_abort(
    context: &mut Context,
    stream: &JsObject,
    reason: JsValue,
) -> JsResult<JsValue> {
    let (phase, controller) =
        with_writable(stream, |w| (w.phase, w.abort_controller.to_js_value()));
    if matches!(phase, WPhase::Closed | WPhase::Errored) {
        return settled(Ok(JsValue::undefined()), context);
    }
    if controller.is_object() {
        let _ = invoke(&controller, "abort", std::slice::from_ref(&reason), context);
    }
    let (phase, existing) = with_writable(stream, |w| {
        (w.phase, w.abort.as_ref().map(|a| a.promise.to_js_object()))
    });
    if matches!(phase, WPhase::Closed | WPhase::Errored) {
        return settled(Ok(JsValue::undefined()), context);
    }
    if let Some(existing) = existing {
        return Ok(existing.into());
    }
    let was_erroring = phase == WPhase::Erroring;
    let reason = if was_erroring {
        JsValue::undefined()
    } else {
        reason
    };
    let (promise, resolvers) = pending_heap(context);
    with_writable(stream, |w| {
        w.abort = Some(PendingAbort {
            promise: HeapObj::from(promise.clone()),
            resolvers,
            reason: HeapVal::from(reason.clone()),
            was_erroring,
        });
    });
    if !was_erroring {
        start_erroring(context, stream, reason);
    }
    Ok(promise.into())
}

fn writable_close(context: &mut Context, stream: &JsObject) -> JsResult<JsValue> {
    let (phase, closing, writer, backpressure) = with_writable(stream, |w| {
        (
            w.phase,
            w.close_resolvers.is_some(),
            w.writer.as_ref().map(HeapObj::to_js_object),
            w.backpressure,
        )
    });
    if matches!(phase, WPhase::Closed | WPhase::Errored) || closing {
        return reject_type("The stream is closed or closing", context);
    }
    let (promise, resolvers) = pending_heap(context);
    with_writable(stream, |w| w.close_resolvers = Some(resolvers));
    if let Some(writer) = writer
        && backpressure
        && phase == WPhase::Writable
    {
        settle_writer(context, &writer, true, Ok(()));
    }
    advance(context, stream)?;
    Ok(promise.into())
}

fn writer_stream(writer: &JsObject) -> Option<JsObject> {
    writer.downcast_ref::<Writer>().and_then(|w| obj(&w.stream))
}

/// A writer's `write(chunk)`, from Rust.
pub(super) fn writer_write(
    context: &mut Context,
    writer: &JsObject,
    chunk: JsValue,
) -> JsResult<JsValue> {
    let Some(stream) = writer_stream(writer) else {
        return reject_type("This writer has been released", context);
    };
    let size_fn = with_writable(&stream, |w| w.size.to_js_value());
    let size = if size_fn.is_undefined() {
        Ok(1.)
    } else {
        crate::call(
            context,
            &size_fn,
            &JsValue::undefined(),
            std::slice::from_ref(&chunk),
        )
        .and_then(|s| s.to_number(context))
    };
    let size = match size {
        Ok(size) => size,
        Err(error) => {
            let reason = error_value(error, context);
            if with_writable(&stream, |w| w.phase) == WPhase::Writable {
                start_erroring(context, &stream, reason.clone());
            }
            return settled(Err(JsError::from_opaque(reason)), context);
        }
    };
    let (phase, error, closing) = with_writable(&stream, |w| {
        (w.phase, w.error.to_js_value(), w.close_resolvers.is_some())
    });
    match phase {
        WPhase::Errored | WPhase::Erroring => {
            return settled(Err(JsError::from_opaque(error)), context);
        }
        WPhase::Closed => return reject_type("The stream is closed", context),
        WPhase::Writable if closing => return reject_type("The stream is closing", context),
        WPhase::Writable => {}
    }
    let (promise, resolvers) = pending_heap(context);
    with_writable(&stream, |w| {
        w.queue.push_back(Write {
            chunk: HeapVal::from(chunk),
            size,
            resolvers,
        });
        w.queue_size += size;
    });
    update_backpressure(context, &stream);
    advance(context, &stream)?;
    Ok(promise.into())
}

/// A writer's `close()`, from Rust.
pub(super) fn writer_close(context: &mut Context, writer: &JsObject) -> JsResult<JsValue> {
    match writer_stream(writer) {
        Some(stream) => writable_close(context, &stream),
        None => reject_type("This writer has been released", context),
    }
}

/// Lets go of the stream: `ready` and `closed` reject.
pub(super) fn release_writer(context: &mut Context, writer: &JsObject) {
    let Some(stream) = writer_stream(writer) else {
        return;
    };
    with_writable(&stream, |w| w.writer = None);
    let reason = type_error_value("The writer was released", context);
    settle_writer(context, writer, true, Err(reason.clone()));
    settle_writer(context, writer, false, Err(reason));
    if let Some(mut w) = writer.downcast_mut::<Writer>() {
        w.stream = None;
    }
}

pub(super) fn writer_desired_size(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    let writer = writer_of(this)?;
    let stream =
        writer_stream(&writer).ok_or_else(|| type_error("This writer has been released"))?;
    Ok(with_writable(&stream, |w| match w.phase {
        WPhase::Errored | WPhase::Erroring => JsValue::null(),
        WPhase::Closed => 0.into(),
        WPhase::Writable => (w.high_water_mark - w.queue_size).into(),
    }))
}

pub(super) const WRITABLE_CONTROLLER_METHODS: &[(&str, usize, NativeFunctionPointer)] =
    &[("error", 1, |this, args, cx| {
        let stream = controlled_writable(this)?;
        if with_writable(&stream, |w| w.phase) == WPhase::Writable {
            start_erroring(cx, &stream, arg(args, 0));
        }
        Ok(JsValue::undefined())
    })];

pub(super) fn writable_controller_signal(
    this: &JsValue,
    _: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let stream = controlled_writable(this)?;
    let controller = with_writable(&stream, |w| w.abort_controller.to_js_value());
    get(&controller, "signal", cx)
}

pub(super) const WRITER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("write", 1, |this, args, cx| match writer_of(this) {
        Ok(writer) => writer_write(cx, &writer, arg(args, 0)),
        Err(error) => settled(Err(error), cx),
    }),
    ("close", 0, |this, _, cx| match writer_of(this) {
        Ok(writer) => writer_close(cx, &writer),
        Err(error) => settled(Err(error), cx),
    }),
    ("abort", 1, |this, args, cx| {
        let writer = writer_of(this)?;
        match writer_stream(&writer) {
            Some(stream) => writable_abort(cx, &stream, arg(args, 0)),
            None => reject_type("This writer has been released", cx),
        }
    }),
    ("releaseLock", 0, |this, _, cx| {
        let writer = writer_of(this)?;
        release_writer(cx, &writer);
        Ok(JsValue::undefined())
    }),
];

pub(super) const WRITABLE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("abort", 1, |this, args, cx| {
        let stream = writable_of(this)?;
        if with_writable(&stream, |w| w.writer.is_some()) {
            return reject_type("Cannot abort a locked WritableStream", cx);
        }
        writable_abort(cx, &stream, arg(args, 0))
    }),
    ("close", 0, |this, _, cx| {
        let stream = writable_of(this)?;
        if with_writable(&stream, |w| w.writer.is_some()) {
            return reject_type("Cannot close a locked WritableStream", cx);
        }
        writable_close(cx, &stream)
    }),
    ("getWriter", 0, |this, _, cx| {
        let stream = writable_of(this)?;
        Ok(acquire_writer(cx, &stream)?.into())
    }),
];

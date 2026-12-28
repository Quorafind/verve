//! `ReadableStream.prototype.pipeTo`: piping chunks from a `ReadableStream` to a
//! `WritableStream` with backpressure, abort-signal handling, and shutdown coordination.

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsValue,
    heap::{HeapObj, HeapVal},
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, get, invoke, js_text, settled};

use super::infra::{
    ignore, native, pending_heap, reject_type, settle_heap, type_error_value, when,
};
use super::readable::{Phase, cancel_stream, is_locked, with_readable};
use super::readers::{Reader, acquire_reader, read, release_reader};
use super::writable::{
    WPhase, Writer, acquire_writer, release_writer, with_writable, writable_abort, writable_of,
    writer_close, writer_write,
};

/// A pipe under way: the reader and writer it holds, and what it was told not to do.
#[derive(Trace, JsData)]
struct Pipe {
    source: HeapObj,
    dest: HeapObj,
    reader: HeapObj,
    writer: HeapObj,
    #[boa_heap(ignore)]
    prevent_close: bool,
    #[boa_heap(ignore)]
    prevent_abort: bool,
    #[boa_heap(ignore)]
    prevent_cancel: bool,
    #[boa_heap(ignore)]
    shutting_down: bool,
    #[boa_heap(ignore)]
    finished: bool,
    signal: HeapVal,
    listener: HeapVal,
    resolvers: HeapResolvers,
}

/// `source.pipeTo(dest, options)`: answers a promise settled when the pipe is over.
pub(super) fn pipe_to(
    context: &mut Context,
    source: &JsObject,
    dest: &JsValue,
    options: &JsValue,
) -> JsResult<JsValue> {
    let Ok(dest) = writable_of(dest) else {
        return reject_type("pipeTo: the destination is not a WritableStream", context);
    };
    let flag = |name: &str, cx: &mut Context| -> JsResult<bool> {
        Ok(get(options, name, cx)?.to_boolean())
    };
    let prevent_close = flag("preventClose", context)?;
    let prevent_abort = flag("preventAbort", context)?;
    let prevent_cancel = flag("preventCancel", context)?;
    let signal = get(options, "signal", context)?;
    if is_locked(source) {
        return reject_type("pipeTo: the ReadableStream is locked", context);
    }
    if with_writable(&dest, |w| w.writer.is_some()) {
        return reject_type("pipeTo: the WritableStream is locked", context);
    }
    let reader = acquire_reader(context, source, false)?;
    let writer = acquire_writer(context, &dest)?;
    let (promise, resolvers) = pending_heap(context);
    let data = Pipe {
        source: HeapObj::from(source.clone()),
        dest: HeapObj::from(dest.clone()),
        reader: HeapObj::from(reader.clone()),
        writer: HeapObj::from(writer.clone()),
        prevent_close,
        prevent_abort,
        prevent_cancel,
        shutting_down: false,
        finished: false,
        signal: HeapVal::from(signal.clone()),
        listener: HeapVal::undefined(),
        resolvers,
    };
    let pipe = JsObject::from_proto_and_data_in(None, data, context.heap_mut());
    let pipe_slot = HeapObj::from(pipe.clone());
    if signal.is_object() {
        if get(&signal, "aborted", context)?.to_boolean() {
            pipe_abort(context, &pipe)?;
            return Ok(promise.into());
        }
        let listener = native(context, "abort", 1, pipe_slot.clone(), |_, _, pipe, cx| {
            pipe_abort(cx, &pipe.to_js_object())?;
            Ok(JsValue::undefined())
        });
        pipe.downcast_mut::<Pipe>().expect("a pipe").listener = HeapVal::from(listener.clone());
        invoke(
            &signal,
            "addEventListener",
            &[js_text("abort"), listener],
            context,
        )?;
    }
    // The source failing, and the destination failing, each end the pipe.
    let closed = reader
        .downcast_ref::<Reader>()
        .expect("a reader")
        .closed
        .to_js_object();
    when(
        context,
        closed.into(),
        pipe_slot.clone(),
        ignore,
        |pipe, reason, cx| {
            pipe_source_errored(cx, &pipe.to_js_object(), reason)?;
            Ok(JsValue::undefined())
        },
    )?;
    let closed = writer
        .downcast_ref::<Writer>()
        .expect("a writer")
        .closed
        .to_js_object();
    when(
        context,
        closed.into(),
        pipe_slot,
        ignore,
        |pipe, reason, cx| {
            pipe_dest_errored(cx, &pipe.to_js_object(), reason)?;
            Ok(JsValue::undefined())
        },
    )?;
    // A source already closed, or failed; a destination already closing.
    match with_readable(source, |r| (r.phase, r.error.to_js_value())) {
        (Phase::Errored, error) => {
            pipe_source_errored(context, &pipe, error)?;
            return Ok(promise.into());
        }
        (Phase::Closed, _) => {
            pipe_source_closed(context, &pipe)?;
            return Ok(promise.into());
        }
        _ => {}
    }
    let closing = with_writable(&dest, |w| {
        w.close_resolvers.is_some() || w.phase == WPhase::Closed
    });
    if closing {
        let reason = type_error_value("pipeTo: the destination is closed", context);
        pipe_dest_errored(context, &pipe, reason)?;
        return Ok(promise.into());
    }
    pipe_step(context, &pipe)?;
    Ok(promise.into())
}

fn pipe_flags(pipe: &JsObject) -> (bool, bool, bool, bool) {
    let p = pipe.downcast_ref::<Pipe>().expect("a pipe");
    (
        p.shutting_down,
        p.prevent_close,
        p.prevent_abort,
        p.prevent_cancel,
    )
}

/// Starts the pipe's shutting down: answers whether it had already started.
fn begin_shutdown(pipe: &JsObject) -> bool {
    let mut p = pipe.downcast_mut::<Pipe>().expect("a pipe");
    std::mem::replace(&mut p.shutting_down, true)
}

/// Waits for the writer to be ready, reads a chunk, writes it, and goes round again.
fn pipe_step(context: &mut Context, pipe: &JsObject) -> JsResult<()> {
    if pipe_flags(pipe).0 {
        return Ok(());
    }
    let ready = pipe
        .downcast_ref::<Pipe>()
        .and_then(|p| {
            p.writer
                .downcast_ref::<Writer>()
                .map(|w| w.ready.to_js_object())
        })
        .expect("a writer");
    when(
        context,
        ready.into(),
        HeapObj::from(pipe.clone()),
        |pipe, _, cx| {
            let pipe_obj = &pipe.to_js_object();
            if pipe_flags(pipe_obj).0 {
                return Ok(JsValue::undefined());
            }
            let reader = pipe_obj
                .downcast_ref::<Pipe>()
                .map(|p| p.reader.to_js_object())
                .expect("a pipe");
            let promise = read(cx, &reader)?;
            when(
                cx,
                promise.into(),
                pipe.clone(),
                |pipe, result, cx| {
                    let pipe = &pipe.to_js_object();
                    if pipe_flags(pipe).0 {
                        return Ok(JsValue::undefined());
                    }
                    if get(&result, "done", cx)?.to_boolean() {
                        pipe_source_closed(cx, pipe)?;
                        return Ok(JsValue::undefined());
                    }
                    let chunk = get(&result, "value", cx)?;
                    let writer = pipe
                        .downcast_ref::<Pipe>()
                        .map(|p| p.writer.to_js_object())
                        .expect("a pipe");
                    let written = writer_write(cx, &writer, chunk)?;
                    when(cx, written, (), ignore, ignore)?;
                    pipe_step(cx, pipe)?;
                    Ok(JsValue::undefined())
                },
                ignore,
            )?;
            Ok(JsValue::undefined())
        },
        ignore,
    )?;
    Ok(())
}

fn pipe_source_closed(context: &mut Context, pipe: &JsObject) -> JsResult<()> {
    if begin_shutdown(pipe) {
        return Ok(());
    }
    let (_, prevent_close, _, _) = pipe_flags(pipe);
    if prevent_close {
        return pipe_finish(context, pipe, Ok(()));
    }
    let writer = pipe
        .downcast_ref::<Pipe>()
        .map(|p| p.writer.to_js_object())
        .expect("a pipe");
    let closed = writer_close(context, &writer)?;
    when(
        context,
        closed,
        HeapObj::from(pipe.clone()),
        |pipe, _, cx| {
            pipe_finish(cx, &pipe.to_js_object(), Ok(()))?;
            Ok(JsValue::undefined())
        },
        |pipe, reason, cx| {
            pipe_finish(cx, &pipe.to_js_object(), Err(reason))?;
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

fn pipe_finish_err(
    (pipe, reason): &(HeapObj, HeapVal),
    _: JsValue,
    cx: &mut Context,
) -> JsResult<JsValue> {
    pipe_finish(cx, &pipe.to_js_object(), Err(reason.to_js_value()))?;
    Ok(JsValue::undefined())
}

fn pipe_error_after(
    cx: &mut Context,
    promise: JsValue,
    pipe: &JsObject,
    reason: JsValue,
) -> JsResult<()> {
    when(
        cx,
        promise,
        (HeapObj::from(pipe.clone()), HeapVal::from(reason)),
        pipe_finish_err,
        |(pipe, _), error, cx| {
            pipe_finish(cx, &pipe.to_js_object(), Err(error))?;
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

fn pipe_source_errored(context: &mut Context, pipe: &JsObject, reason: JsValue) -> JsResult<()> {
    if begin_shutdown(pipe) {
        return Ok(());
    }
    if pipe_flags(pipe).2 {
        return pipe_finish(context, pipe, Err(reason));
    }
    let dest = pipe
        .downcast_ref::<Pipe>()
        .expect("a pipe")
        .dest
        .to_js_object();
    let aborted = writable_abort(context, &dest, reason.clone())?;
    pipe_error_after(context, aborted, pipe, reason)
}

fn pipe_dest_errored(context: &mut Context, pipe: &JsObject, reason: JsValue) -> JsResult<()> {
    if begin_shutdown(pipe) {
        return Ok(());
    }
    if pipe_flags(pipe).3 {
        return pipe_finish(context, pipe, Err(reason));
    }
    let source = pipe
        .downcast_ref::<Pipe>()
        .expect("a pipe")
        .source
        .to_js_object();
    let cancelled = cancel_stream(context, &source, reason.clone())?;
    pipe_error_after(context, cancelled, pipe, reason)
}

/// The signal aborted: the destination aborted and the source cancelled (unless told not to),
/// and the pipe rejects with the signal's reason.
fn pipe_abort(context: &mut Context, pipe: &JsObject) -> JsResult<()> {
    if begin_shutdown(pipe) {
        return Ok(());
    }
    let (_, _, prevent_abort, prevent_cancel) = pipe_flags(pipe);
    let (source, dest, signal) = {
        let p = pipe.downcast_ref::<Pipe>().expect("a pipe");
        (
            p.source.to_js_object(),
            p.dest.to_js_object(),
            p.signal.to_js_value(),
        )
    };
    let reason = get(&signal, "reason", context)?;
    let aborted = if prevent_abort || with_writable(&dest, |w| w.phase) != WPhase::Writable {
        settled(Ok(JsValue::undefined()), context)?
    } else {
        writable_abort(context, &dest, reason.clone())?
    };
    let cancelled = if prevent_cancel || with_readable(&source, |r| r.phase) != Phase::Open {
        settled(Ok(JsValue::undefined()), context)?
    } else {
        cancel_stream(context, &source, reason.clone())?
    };
    let both = (
        HeapObj::from(pipe.clone()),
        HeapVal::from(reason),
        HeapVal::from(cancelled),
    );
    when(
        context,
        aborted,
        both,
        |(pipe, reason, cancelled), _, cx| {
            let cap = (pipe.clone(), reason.clone());
            when(
                cx,
                cancelled.to_js_value(),
                cap,
                pipe_finish_err,
                pipe_finish_err,
            )?;
            Ok(JsValue::undefined())
        },
        |(pipe, reason, _), _, cx| {
            pipe_finish(cx, &pipe.to_js_object(), Err(reason.to_js_value()))?;
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

/// The pipe over: both locks released, the signal no longer listened to, its promise settled.
fn pipe_finish(
    context: &mut Context,
    pipe: &JsObject,
    outcome: Result<(), JsValue>,
) -> JsResult<()> {
    let (reader, writer, signal, listener, resolvers) = {
        let mut p = pipe.downcast_mut::<Pipe>().expect("a pipe");
        if p.finished {
            return Ok(());
        }
        p.finished = true;
        (
            p.reader.to_js_object(),
            p.writer.to_js_object(),
            p.signal.to_js_value(),
            p.listener.to_js_value(),
            p.resolvers.clone(),
        )
    };
    release_writer(context, &writer);
    release_reader(context, &reader);
    if !listener.is_undefined() {
        let _ = invoke(
            &signal,
            "removeEventListener",
            &[js_text("abort"), listener],
            context,
        );
    }
    settle_heap(&resolvers, outcome, context);
    Ok(())
}

//! `ReadableStream`, its controllers (`ReadableStreamDefaultController` and
//! `ReadableByteStreamController`), queueing, pulling, cancellation, and Rust-side source helpers.

use std::collections::VecDeque;

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsValue,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;

use crate::native::{HeapResolvers, arg, array, get, settled, text_of, type_error};

use super::infra::{
    Controlled, classes, controlled, error_value, ignore, is_view, method_of, obj, promise_call,
    prototype_for, reject_type, rethrow, step_result, strategy_of, u8array, view_of_first, when,
    write_into,
};
use super::pipe::pipe_to;
use super::readers::{acquire_reader, readable_values, settle_closed, tee};
use super::writable::{with_writable, writable_of};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Phase {
    Open,
    Closed,
    Errored,
}

#[derive(Trace)]
struct Chunk {
    value: HeapVal,
    #[boa_heap(ignore)]
    size: f64,
}

/// A `read()` waiting for a chunk: a default reader's, or a BYOB reader's with the view to fill.
#[derive(Trace)]
pub(super) enum ReadRequest {
    Chunk(HeapResolvers),
    Into(HeapResolvers, HeapObj),
}

impl ReadRequest {
    pub(super) fn resolvers(&self) -> &HeapResolvers {
        match self {
            ReadRequest::Chunk(r) | ReadRequest::Into(r, _) => r,
        }
    }
}

/// A `ReadableStream`, and its controller's state: the queue, the strategy, the source.
#[derive(Trace, JsData)]
pub(super) struct Readable {
    #[boa_heap(ignore)]
    pub(super) phase: Phase,
    pub(super) error: HeapVal,
    pub(super) reader: Option<HeapObj>,
    #[boa_heap(ignore)]
    disturbed: bool,
    controller: Option<HeapObj>,
    #[boa_heap(ignore)]
    pub(super) bytes: bool,
    queue: VecDeque<Chunk>,
    #[boa_heap(ignore)]
    queue_size: f64,
    #[boa_heap(ignore)]
    started: bool,
    #[boa_heap(ignore)]
    close_requested: bool,
    #[boa_heap(ignore)]
    pulling: bool,
    #[boa_heap(ignore)]
    pull_again: bool,
    #[boa_heap(ignore)]
    high_water_mark: f64,
    size: HeapVal,
    source: HeapVal,
    pull: HeapVal,
    cancel: HeapVal,
    pub(super) requests: VecDeque<ReadRequest>,
}

impl Readable {
    fn new() -> Self {
        Readable {
            phase: Phase::Open,
            error: HeapVal::undefined(),
            reader: None,
            disturbed: false,
            controller: None,
            bytes: false,
            queue: VecDeque::new(),
            queue_size: 0.,
            started: false,
            close_requested: false,
            pulling: false,
            pull_again: false,
            high_water_mark: 1.,
            size: HeapVal::undefined(),
            source: HeapVal::undefined(),
            pull: HeapVal::undefined(),
            cancel: HeapVal::undefined(),
            requests: VecDeque::new(),
        }
    }
}

/// The stream's state, changed by `f` — never across a call into JavaScript.
pub(super) fn with_readable<R>(stream: &JsObject, f: impl FnOnce(&mut Readable) -> R) -> R {
    f(&mut stream.downcast_mut::<Readable>().expect("a ReadableStream"))
}

/// `value` as a `ReadableStream`, or the TypeError a method called on something else throws.
pub(super) fn readable_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<Readable>())
        .ok_or_else(|| type_error("not a ReadableStream"))
}

/// Whether `value` is a `ReadableStream` made here.
pub(crate) fn is_readable(value: &JsValue) -> bool {
    value.as_object().is_some_and(|o| o.is::<Readable>())
}

/// Whether the stream has a reader.
pub(crate) fn is_locked(stream: &JsObject) -> bool {
    with_readable(stream, |r| r.reader.is_some())
}

/// Whether the stream has been read from or cancelled.
pub(crate) fn is_disturbed(stream: &JsObject) -> bool {
    with_readable(stream, |r| r.disturbed)
}

/// If `stream` is in the errored state, returns its stored error value.
pub(crate) fn errored_reason(stream: &JsObject) -> Option<JsValue> {
    with_readable(stream, |r| {
        (r.phase == Phase::Errored).then(|| r.error.to_js_value())
    })
}

pub(super) fn readable_locked(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(readable_of(this)?
        .downcast_ref::<Readable>()
        .is_some_and(|r| r.reader.is_some())
        .into())
}

pub(super) fn construct_readable(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let proto = classes(context)?.readable_proto.to_js_object();
    let proto = prototype_for(this, "ReadableStream", proto, context)?;
    let stream = JsObject::from_proto_and_data_in(Some(proto), Readable::new(), context.heap_mut());
    setup_readable(context, &stream, &arg(args, 0), &arg(args, 1))?;
    Ok(stream.into())
}

/// A `ReadableStream` of `source` and `strategy`, as `new ReadableStream(source, strategy)`.
pub(crate) fn new_readable(
    context: &mut Context,
    source: &JsValue,
    strategy: &JsValue,
) -> JsResult<JsObject> {
    let proto = classes(context)?.readable_proto.to_js_object();
    let stream = JsObject::from_proto_and_data_in(Some(proto), Readable::new(), context.heap_mut());
    setup_readable(context, &stream, source, strategy)?;
    Ok(stream)
}

/// A `ReadableStream` of these chunks of bytes, closed after them: a blob's, a response's.
pub(crate) fn readable_of_chunks(
    context: &mut Context,
    chunks: Vec<Vec<u8>>,
) -> JsResult<JsObject> {
    let stream = new_readable(context, &JsValue::undefined(), &JsValue::undefined())?;
    for chunk in chunks {
        let chunk = u8array(chunk, context)?;
        enqueue(context, &stream, chunk)?;
    }
    controller_close(context, &stream)?;
    Ok(stream)
}

fn setup_readable(
    context: &mut Context,
    stream: &JsObject,
    source: &JsValue,
    strategy: &JsValue,
) -> JsResult<()> {
    let source = if source.is_null() {
        JsValue::undefined()
    } else {
        source.clone()
    };
    let kind = get(&source, "type", context)?;
    let bytes = match kind {
        k if k.is_undefined() => false,
        k => match text_of(&k, context)?.as_str() {
            "bytes" => true,
            other => {
                return Err(crate::native::range_error(format!(
                    "Invalid type '{other}' for a ReadableStream source"
                )));
            }
        },
    };
    let (mark, size) = strategy_of(strategy, if bytes { 0. } else { 1. }, context)?;
    if bytes && !size.is_undefined() {
        return Err(crate::native::range_error(
            "A byte stream's strategy cannot have a size",
        ));
    }
    let start = method_of(&source, "start", context)?;
    let pull = method_of(&source, "pull", context)?;
    let cancel = method_of(&source, "cancel", context)?;
    let classes = classes(context)?;
    let proto = if bytes {
        classes.byte_controller_proto.to_js_object()
    } else {
        classes.controller_proto.to_js_object()
    };
    let data = Controlled {
        stream: HeapObj::from(stream.clone()),
    };
    let controller = JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut());
    with_readable(stream, |r| {
        r.bytes = bytes;
        r.high_water_mark = mark;
        r.size = HeapVal::from(size);
        r.source = HeapVal::from(source.clone());
        r.pull = HeapVal::from(pull);
        r.cancel = HeapVal::from(cancel);
        r.controller = Some(HeapObj::from(controller.clone()));
    });
    let started = if start.is_undefined() {
        JsValue::undefined()
    } else {
        crate::call(context, &start, &source, &[controller.into()])?
    };
    when(
        context,
        started,
        HeapObj::from(stream.clone()),
        |stream, _, cx| {
            let stream = &stream.to_js_object();
            with_readable(stream, |r| r.started = true);
            pull_if_needed(cx, stream);
            Ok(JsValue::undefined())
        },
        |stream, reason, cx| {
            readable_error(cx, &stream.to_js_object(), reason);
            Ok(JsValue::undefined())
        },
    )?;
    Ok(())
}

fn controlled_readable(this: &JsValue) -> JsResult<JsObject> {
    controlled::<Readable>(this, "not a ReadableStream controller")
}

pub(super) fn desired_size(stream: &JsObject) -> Option<f64> {
    with_readable(stream, |r| match r.phase {
        Phase::Errored => None,
        Phase::Closed => Some(0.),
        Phase::Open => Some(r.high_water_mark - r.queue_size),
    })
}

pub(super) fn can_close_or_enqueue(stream: &JsObject) -> bool {
    with_readable(stream, |r| r.phase == Phase::Open && !r.close_requested)
}

/// Calls the source's `pull` if the stream wants more and is not already waiting for it.
fn pull_if_needed(context: &mut Context, stream: &JsObject) {
    let call = with_readable(stream, |r| {
        if !r.started || r.close_requested || r.phase != Phase::Open {
            return None;
        }
        let wants =
            (r.reader.is_some() && !r.requests.is_empty()) || r.high_water_mark - r.queue_size > 0.;
        if !wants {
            return None;
        }
        if r.pulling {
            r.pull_again = true;
            return None;
        }
        r.pulling = true;
        Some((
            r.source.to_js_value(),
            r.pull.to_js_value(),
            obj(&r.controller),
        ))
    });
    let Some((source, pull, controller)) = call else {
        return;
    };
    let controller: JsValue = controller.map(JsValue::from).unwrap_or_default();
    let Ok(promise) = promise_call(&source, &pull, &[controller], context) else {
        return;
    };
    let _ = when(
        context,
        promise,
        HeapObj::from(stream.clone()),
        |stream, _, cx| {
            let stream = &stream.to_js_object();
            let again = with_readable(stream, |r| {
                r.pulling = false;
                std::mem::take(&mut r.pull_again)
            });
            if again {
                pull_if_needed(cx, stream);
            }
            Ok(JsValue::undefined())
        },
        |stream, reason, cx| {
            readable_error(cx, &stream.to_js_object(), reason);
            Ok(JsValue::undefined())
        },
    );
}

/// The stream closed: every waiting `read()` answers `done`, and its reader's `closed` resolves.
fn readable_close(context: &mut Context, stream: &JsObject) {
    let taken = with_readable(stream, |r| {
        if r.phase != Phase::Open {
            return None;
        }
        r.phase = Phase::Closed;
        Some((std::mem::take(&mut r.requests), obj(&r.reader)))
    });
    let Some((requests, reader)) = taken else {
        return;
    };
    if let Some(reader) = reader {
        settle_closed(context, &reader, Ok(()));
    }
    for request in requests {
        let done = step_result(JsValue::undefined(), true, context);
        let _ = request.resolvers().resolve(done, context);
    }
}

/// The stream failed with `reason`: its queue is dropped, every waiting `read()` and its
/// reader's `closed` reject.
pub(super) fn readable_error(context: &mut Context, stream: &JsObject, reason: JsValue) {
    let taken = with_readable(stream, |r| {
        if r.phase != Phase::Open {
            return None;
        }
        r.phase = Phase::Errored;
        r.error = HeapVal::from(reason.clone());
        r.queue.clear();
        r.queue_size = 0.;
        Some((std::mem::take(&mut r.requests), obj(&r.reader)))
    });
    let Some((requests, reader)) = taken else {
        return;
    };
    // The reader's `closed` settles before the waiting reads do, as the standard has it.
    if let Some(reader) = reader {
        settle_closed(context, &reader, Err(reason.clone()));
    }
    for request in requests {
        let _ = request.resolvers().reject(reason.clone(), context);
    }
}

/// The controller's `close()`: closes once the queue is read.
pub(super) fn controller_close(context: &mut Context, stream: &JsObject) -> JsResult<()> {
    if !can_close_or_enqueue(stream) {
        return Err(type_error(
            "The stream is not in a state that permits close",
        ));
    }
    let empty = with_readable(stream, |r| {
        r.close_requested = true;
        r.queue.is_empty()
    });
    if empty {
        readable_close(context, stream);
    }
    Ok(())
}

/// Fills a BYOB reader's `view` from `bytes`: answers the filled part of the view, and what
/// did not fit.
fn fill(view: &JsObject, bytes: &[u8], context: &mut Context) -> JsResult<(JsValue, Vec<u8>)> {
    let room = view
        .get(js_string!("byteLength"), context)?
        .to_length(context)? as usize;
    let count = room.min(bytes.len());
    write_into(view, &bytes[..count], context)?;
    let filled = view_of_first(view, count, context)?;
    Ok((filled, bytes[count..].to_vec()))
}

/// The controller's `enqueue(chunk)`: to a waiting `read()` if there is one, otherwise onto the
/// queue.
pub(super) fn enqueue(context: &mut Context, stream: &JsObject, chunk: JsValue) -> JsResult<()> {
    if !can_close_or_enqueue(stream) {
        return Err(type_error(
            "The stream is not in a state that permits enqueue",
        ));
    }
    let bytes = with_readable(stream, |r| r.bytes);
    let chunk = if bytes {
        if !is_view(&chunk, context)? {
            return Err(type_error(
                "A byte stream's chunk must be an ArrayBuffer view",
            ));
        }
        let data = crate::encoding::bytes_of(&chunk, context)?.unwrap_or_default();
        u8array(data, context)?
    } else {
        chunk
    };
    let request = with_readable(stream, |r| {
        if r.queue.is_empty() && r.reader.is_some() {
            r.requests.pop_front()
        } else {
            None
        }
    });
    match &request {
        Some(ReadRequest::Chunk(resolvers)) => {
            let result = step_result(chunk, false, context);
            let _ = resolvers.resolve(result, context);
        }
        Some(ReadRequest::Into(resolvers, view)) => {
            let data = crate::encoding::bytes_of(&chunk, context)?.unwrap_or_default();
            let (filled, rest) = fill(&view.to_js_object(), &data, context)?;
            if !rest.is_empty() {
                let size = rest.len() as f64;
                let rest = HeapVal::from(u8array(rest, context)?);
                with_readable(stream, |r| {
                    r.queue.push_back(Chunk { value: rest, size });
                    r.queue_size += size;
                });
            }
            let result = step_result(filled, false, context);
            let _ = resolvers.resolve(result, context);
        }
        None => {
            let size = if bytes {
                get(&chunk, "byteLength", context)?.to_number(context)?
            } else {
                let size_fn = with_readable(stream, |r| r.size.to_js_value());
                if size_fn.is_undefined() {
                    1.
                } else {
                    match crate::call(
                        context,
                        &size_fn,
                        &JsValue::undefined(),
                        std::slice::from_ref(&chunk),
                    )
                    .and_then(|s| s.to_number(context))
                    {
                        Ok(size) => size,
                        Err(error) => {
                            let reason = error_value(error, context);
                            readable_error(context, stream, reason.clone());
                            return Err(JsError::from_opaque(reason));
                        }
                    }
                }
            };
            if !size.is_finite() || size < 0. {
                let error = crate::native::range_error(
                    "The chunk's size is not a finite, non-negative number",
                );
                let reason = error_value(error, context);
                readable_error(context, stream, reason.clone());
                return Err(JsError::from_opaque(reason));
            }
            with_readable(stream, |r| {
                r.queue.push_back(Chunk {
                    value: HeapVal::from(chunk),
                    size,
                });
                r.queue_size += size;
            });
        }
    }
    pull_if_needed(context, stream);
    Ok(())
}

/// A reader's `read()`: a queued chunk at once, `done` if closed, the error if failed, otherwise
/// a wait for the next `enqueue`.
pub(super) fn stream_read(
    context: &mut Context,
    stream: &JsObject,
    request: ReadRequest,
) -> JsResult<()> {
    let phase = with_readable(stream, |r| {
        r.disturbed = true;
        (r.phase, r.error.to_js_value())
    });
    match phase {
        (Phase::Closed, _) => {
            let done = step_result(JsValue::undefined(), true, context);
            let _ = request.resolvers().resolve(done, context);
        }
        (Phase::Errored, error) => {
            let _ = request.resolvers().reject(error, context);
        }
        (Phase::Open, _) => {
            let front = with_readable(stream, |r| r.queue.pop_front());
            match front {
                None => {
                    with_readable(stream, |r| r.requests.push_back(request));
                    pull_if_needed(context, stream);
                }
                Some(chunk) => {
                    let value = match &request {
                        ReadRequest::Chunk(_) => {
                            with_readable(stream, |r| {
                                r.queue_size = (r.queue_size - chunk.size).max(0.)
                            });
                            chunk.value.to_js_value()
                        }
                        ReadRequest::Into(_, view) => {
                            let data =
                                crate::encoding::bytes_of(&chunk.value.to_js_value(), context)?
                                    .unwrap_or_default();
                            let (filled, rest) = fill(&view.to_js_object(), &data, context)?;
                            let used = (data.len() - rest.len()) as f64;
                            if !rest.is_empty() {
                                let size = rest.len() as f64;
                                let rest = HeapVal::from(u8array(rest, context)?);
                                with_readable(stream, |r| {
                                    r.queue.push_front(Chunk { value: rest, size })
                                });
                            }
                            with_readable(stream, |r| r.queue_size = (r.queue_size - used).max(0.));
                            filled
                        }
                    };
                    let close = with_readable(stream, |r| r.close_requested && r.queue.is_empty());
                    if close {
                        readable_close(context, stream);
                    } else {
                        pull_if_needed(context, stream);
                    }
                    let result = step_result(value, false, context);
                    let _ = request.resolvers().resolve(result, context);
                }
            }
        }
    }
    Ok(())
}

/// Cancels the stream with `reason`: it closes, its queue is dropped, and the source's `cancel`
/// is told. Answers a promise of nothing.
pub(crate) fn cancel_stream(
    context: &mut Context,
    stream: &JsObject,
    reason: JsValue,
) -> JsResult<JsValue> {
    let (phase, error) = with_readable(stream, |r| {
        r.disturbed = true;
        (r.phase, r.error.to_js_value())
    });
    match phase {
        Phase::Closed => return settled(Ok(JsValue::undefined()), context),
        Phase::Errored => {
            return settled(Err(JsError::from_opaque(error)), context);
        }
        Phase::Open => {}
    }
    readable_close(context, stream);
    let (source, cancel) = with_readable(stream, |r| {
        r.queue.clear();
        r.queue_size = 0.;
        (r.source.to_js_value(), r.cancel.to_js_value())
    });
    let promise = promise_call(&source, &cancel, &[reason], context)?;
    Ok(when(context, promise, (), ignore, rethrow)?.into())
}

/// A source in Rust feeding `stream`, as its controller's `enqueue(chunk)` would: false when the
/// stream no longer takes chunks (it was cancelled, or errored).
pub(crate) fn source_enqueue(
    context: &mut Context,
    stream: &JsObject,
    chunk: JsValue,
) -> JsResult<bool> {
    if !can_close_or_enqueue(stream) {
        return Ok(false);
    }
    enqueue(context, stream, chunk)?;
    Ok(true)
}

/// The controller's `close()`, from Rust: nothing if the stream is already done with.
pub(crate) fn source_close(context: &mut Context, stream: &JsObject) -> JsResult<()> {
    if can_close_or_enqueue(stream) {
        controller_close(context, stream)?;
    }
    Ok(())
}

/// The controller's `error(reason)`, from Rust.
pub(crate) fn source_error(context: &mut Context, stream: &JsObject, reason: JsValue) {
    readable_error(context, stream, reason);
}

/// The controller's `desiredSize`: how much more the stream's queue wants; `None` once errored.
pub(crate) fn source_desired_size(stream: &JsObject) -> Option<f64> {
    desired_size(stream)
}

pub(super) const CONTROLLER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("enqueue", 1, |this, args, cx| {
        let stream = controlled_readable(this)?;
        enqueue(cx, &stream, arg(args, 0))?;
        Ok(JsValue::undefined())
    }),
    ("close", 0, |this, _, cx| {
        let stream = controlled_readable(this)?;
        controller_close(cx, &stream)?;
        Ok(JsValue::undefined())
    }),
    ("error", 1, |this, args, cx| {
        let stream = controlled_readable(this)?;
        readable_error(cx, &stream, arg(args, 0));
        Ok(JsValue::undefined())
    }),
];

pub(super) fn controller_desired_size(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    let stream = controlled_readable(this)?;
    Ok(desired_size(&stream).map_or(JsValue::null(), JsValue::from))
}

pub(super) const READABLE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("cancel", 1, |this, args, cx| {
        let stream = match readable_of(this) {
            Ok(stream) => stream,
            Err(error) => return settled(Err(error), cx),
        };
        if is_locked(&stream) {
            return reject_type("Cannot cancel a locked ReadableStream", cx);
        }
        cancel_stream(cx, &stream, arg(args, 0))
    }),
    ("getReader", 1, |this, args, cx| {
        let stream = readable_of(this)?;
        let mode = get(&arg(args, 0), "mode", cx)?;
        let byob = match mode {
            m if m.is_undefined() => false,
            m => match text_of(&m, cx)?.as_str() {
                "byob" => true,
                other => return Err(type_error(format!("'{other}' is not a valid reader mode"))),
            },
        };
        Ok(acquire_reader(cx, &stream, byob)?.into())
    }),
    ("pipeTo", 2, |this, args, cx| match readable_of(this) {
        Ok(stream) => pipe_to(cx, &stream, &arg(args, 0), &arg(args, 1)),
        Err(error) => settled(Err(error), cx),
    }),
    ("pipeThrough", 2, |this, args, cx| {
        let stream = readable_of(this)?;
        let pair = arg(args, 0);
        let writable = get(&pair, "writable", cx)?;
        let readable = get(&pair, "readable", cx)?;
        let writable_stream = writable_of(&writable)?;
        readable_of(&readable)?;
        if is_locked(&stream) {
            return Err(type_error("Cannot pipe a locked ReadableStream"));
        }
        if with_writable(&writable_stream, |w| w.writer.is_some()) {
            return Err(type_error("Cannot pipe to a locked WritableStream"));
        }
        let promise = pipe_to(cx, &stream, &writable, &arg(args, 1))?;
        when(cx, promise, (), ignore, ignore)?;
        Ok(readable)
    }),
    ("tee", 0, |this, _, cx| {
        let stream = readable_of(this)?;
        let (a, b) = tee(cx, &stream)?;
        Ok(array(cx, vec![a.into(), b.into()]))
    }),
    ("values", 1, readable_values),
];

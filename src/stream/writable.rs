//! `Writable` core: `WritableState`, `write`, write buffering, `_write`/`_writev`,
//! `drain`, and `cork`/`uncork`.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, heap::HeapVal, js_string,
    object::builtins::JsArray, property::PropertyKey,
};

use crate::native::{
    arg, array, closure, coded_type_error, get, hidden, intern_key, invoke, js_text, list_of,
    object,
};

use super::common::{
    chunk_length, construct_later, emit, error_or_destroy, error_value, flag, high_water_mark,
    is_buffer, is_bytes, is_empty_text, is_shared_nop, next_tick, num, put, rstate, sget,
    shared_nop, state_closure, state_prototype, stream_setup, to_buffer, wstate,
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
    let proto = state_prototype(context, "WritableState")
        .unwrap_or_else(|_| context.intrinsics().constructors().object().prototype());
    let state = crate::native::object_with_proto(context, proto);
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

/// Per-realm shape-slot inline cache for `PassThrough` fast-path state validation, guarded by
/// `context.heap.stats().collections` so moving GC automatically invalidates cached shape pointers.
#[derive(Default)]
pub(crate) struct PassThroughFastIc {
    gc_epoch: u64,
    pt_proto_shape: usize,
    pt_transform_slot: u32,
    pt_shape: usize,
    pt_slots: [u32; 3], // [wstate, rstate, _events]
    w_shape: usize,
    w_slots: [u32; 13],
    r_shape: usize,
    r_slots: [u32; 13],
    data_events_addr: usize,
    data_dict_addr: usize,
    data_dict_version: u32,
    data_dict_entry: u32,
}

const W_OBJECT_MODE: usize = 0;
const W_ENDING: usize = 1;
const W_ENDED: usize = 2;
const W_DESTROYED: usize = 3;
const W_WRITING: usize = 4;
const W_CONSTRUCTED: usize = 5;
const W_LENGTH: usize = 6;
const W_CORKED: usize = 7;
const W_PENDINGCB: usize = 8;
const W_ERRORED: usize = 9;
const W_AFTER_WRITE_TICK: usize = 10;
const W_HWM: usize = 11;
const W_BUFFERED: usize = 12;

const W_KEYS: [&str; 13] = [
    "objectMode",
    "ending",
    "ended",
    "destroyed",
    "writing",
    "constructed",
    "length",
    "corked",
    "pendingcb",
    "errored",
    "afterWriteTickInfo",
    "highWaterMark",
    "buffered",
];

const R_OBJECT_MODE: usize = 0;
const R_FLOWING: usize = 1;
const R_LENGTH: usize = 2;
const R_SYNC: usize = 3;
const R_ENDED: usize = 4;
const R_DESTROYED: usize = 5;
const R_ERRORED: usize = 6;
const R_DECODER: usize = 7;
const R_MULTI_AWAIT: usize = 8;
const R_READING_MORE: usize = 9;
const R_READING: usize = 10;
const R_AWAIT_DRAIN: usize = 11;
const R_DATA_EMITTED: usize = 12;

const R_KEYS: [&str; 13] = [
    "objectMode",
    "flowing",
    "length",
    "sync",
    "ended",
    "destroyed",
    "errored",
    "decoder",
    "multiAwaitDrain",
    "readingMore",
    "reading",
    "awaitDrainWriters",
    "dataEmitted",
];

#[inline]
fn raw_is_zero(raw: boa_heap::RawValue) -> bool {
    raw == boa_heap::RawValue::from_i32(0) || raw.as_f64() == Some(0.0)
}

#[inline]
fn raw_is_nullish(raw: boa_heap::RawValue) -> bool {
    raw == boa_heap::RawValue::NULL || raw == boa_heap::RawValue::UNDEFINED
}

#[inline]
fn raw_as_f64(raw: boa_heap::RawValue) -> Option<f64> {
    if let Some(i) = raw.as_i32() {
        Some(f64::from(i))
    } else {
        raw.as_f64()
    }
}

/// Fast path for uncustomized `PassThrough.prototype.write(buffer)` in flowing mode: validates
/// all writable/readable invariants via shape-cached direct slot reads (zero `intern_key` /
/// `Shape::lookup` / `JsObject::set`) and dispatches `'data'` directly.
fn try_pass_through_fast_write(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    if args.len() != 1 {
        return Ok(None);
    }
    let chunk = &args[0];
    let Some(chunk_obj) = chunk.as_object() else {
        return Ok(None);
    };
    let Some(this_obj) = this.as_object() else {
        return Ok(None);
    };
    if !this_obj.is_ordinary() {
        return Ok(None);
    }

    // Verify `chunk` is a non-empty `Buffer` and `this` is a direct `PassThrough` instance
    // without allocating `GlobalSlot` handles for prototype reads or cached references.
    let shared = crate::shared(context);
    let (pt_proto_addr, pt_transform_addr, buf_proto_addr) = {
        let pt_p = shared.stream_pass_through_proto.borrow();
        let pt_t = shared.stream_pass_through_transform.borrow();
        let bp = shared.buffer_proto.borrow();
        match (pt_p.as_ref(), pt_t.as_ref(), bp.as_ref()) {
            (Some(a), Some(b), Some(c)) => (
                a.cell_ptr().addr(),
                b.cell_ptr().addr(),
                c.cell_ptr().addr(),
            ),
            _ => return Ok(None),
        }
    };
    if this_obj.borrow().properties().prototype_cell_addr() != pt_proto_addr {
        return Ok(None);
    }
    if !boa_engine::object::cell::cell_is_typed_array(chunk_obj.cell_ptr())
        || chunk_obj.borrow().properties().prototype_cell_addr() != buf_proto_addr
    {
        return Ok(None);
    }
    let Some(chunk_len) =
        boa_engine::object::cell::cell_view_byte_slice_with(chunk_obj.cell_ptr(), <[u8]>::len)
    else {
        return Ok(None);
    };
    if chunk_len == 0 {
        return Ok(None);
    }

    let gc_epoch = context.heap.stats().collections;

    // 1. Validate `PassThrough.prototype._transform` and resolve `(w, r, _events)` + state slot ICs.
    let (w, r, events_obj, w_slots, r_slots) = {
        let mut ic = shared.stream_pass_through_ic.borrow_mut();
        if ic.gc_epoch != gc_epoch {
            *ic = PassThroughFastIc {
                gc_epoch,
                ..PassThroughFastIc::default()
            };
        }

        thread_local! {
            static TRANSFORM_KEY: PropertyKey =
                const { PropertyKey::String(js_string!("_transform")) };
            static FORBIDDEN_METHODS: [PropertyKey; 5] = const {
                [
                    PropertyKey::String(js_string!("_write")),
                    PropertyKey::String(js_string!("_transform")),
                    PropertyKey::String(js_string!("push")),
                    PropertyKey::String(js_string!("emit")),
                    PropertyKey::String(js_string!("listenerCount")),
                ]
            };
            static PT_STATE_KEYS: [PropertyKey; 3] = const {
                [
                    PropertyKey::String(js_string!("_writableState")),
                    PropertyKey::String(js_string!("_readableState")),
                    PropertyKey::String(js_string!("_events")),
                ]
            };
        }
        {
            let pt_p_ref = shared.stream_pass_through_proto.borrow();
            let Some(pt_proto) = pt_p_ref.as_ref() else {
                return Ok(None);
            };
            let pguard = pt_proto.borrow();
            let pprops = pguard.properties();
            let pshape = pprops.shape_addr();
            let tf_ok = if pshape != 0 {
                if ic.pt_proto_shape != pshape {
                    let Some(slot) = TRANSFORM_KEY.with(|k| pprops.lookup_data_slot(k)) else {
                        return Ok(None);
                    };
                    ic.pt_proto_shape = pshape;
                    ic.pt_transform_slot = slot;
                }
                pprops
                    .read_slot_bits(ic.pt_transform_slot)
                    .as_pointer_addr()
                    == Some(pt_transform_addr)
            } else {
                TRANSFORM_KEY.with(|k| {
                    pprops.get(k).is_some_and(|d| {
                        d.is_data_descriptor()
                            && d.value()
                                .and_then(JsValue::as_object)
                                .is_some_and(|f| f.cell_ptr().addr() == pt_transform_addr)
                    })
                })
            };
            if !tf_ok {
                return Ok(None);
            }
        }

        // Resolve `this_obj` slots (`_writableState`, `_readableState`, `_events`), supporting
        // both shared shapes (via `ic.pt_shape`) and dictionary shapes (via static keys).
        let (w, r, events_obj) = {
            let guard = this_obj.borrow();
            let props = guard.properties();
            let shape = props.shape_addr();
            if shape != 0 {
                if ic.pt_shape != shape {
                    let has_override =
                        FORBIDDEN_METHODS.with(|keys| keys.iter().any(|k| props.get(k).is_some()));
                    if has_override {
                        return Ok(None);
                    }
                    let Some(slots) = PT_STATE_KEYS.with(|keys| {
                        Some([
                            props.lookup_data_slot(&keys[0])?,
                            props.lookup_data_slot(&keys[1])?,
                            props.lookup_data_slot(&keys[2])?,
                        ])
                    }) else {
                        return Ok(None);
                    };
                    ic.pt_shape = shape;
                    ic.pt_slots = slots;
                }
                let Some(w) = props.get_slot_value_fast(ic.pt_slots[0]).as_object() else {
                    return Ok(None);
                };
                let Some(r) = props.get_slot_value_fast(ic.pt_slots[1]).as_object() else {
                    return Ok(None);
                };
                let Some(ev) = props.get_slot_value_fast(ic.pt_slots[2]).as_object() else {
                    return Ok(None);
                };
                if !w.is_ordinary() || !r.is_ordinary() {
                    return Ok(None);
                }
                (w, r, ev)
            } else {
                let has_override =
                    FORBIDDEN_METHODS.with(|keys| keys.iter().any(|k| props.get(k).is_some()));
                if has_override {
                    return Ok(None);
                }
                let Some((w, r, ev)) = PT_STATE_KEYS.with(|keys| {
                    let get_obj = |k: &PropertyKey| {
                        let d = props.get(k)?;
                        if d.is_data_descriptor() {
                            d.value()?.as_object()
                        } else {
                            None
                        }
                    };
                    Some((get_obj(&keys[0])?, get_obj(&keys[1])?, get_obj(&keys[2])?))
                }) else {
                    return Ok(None);
                };
                if !w.is_ordinary() || !r.is_ordinary() {
                    return Ok(None);
                }
                (w, r, ev)
            }
        };

        // Resolve `w` shape slots once per shape.
        {
            let wguard = w.borrow();
            let wprops = wguard.properties();
            let wshape = wprops.shape_addr();
            if wshape == 0 {
                return Ok(None);
            }
            if ic.w_shape != wshape {
                let mut slots = [0u32; 13];
                for (i, &k) in W_KEYS.iter().enumerate() {
                    let Some(s) = wprops.lookup_data_slot(&PropertyKey::String(intern_key(k)))
                    else {
                        return Ok(None);
                    };
                    slots[i] = s;
                }
                ic.w_shape = wshape;
                ic.w_slots = slots;
            }
        }

        // Resolve `r` shape slots once per shape.
        {
            let rguard = r.borrow();
            let rprops = rguard.properties();
            let rshape = rprops.shape_addr();
            if rshape == 0 {
                return Ok(None);
            }
            if ic.r_shape != rshape {
                let mut slots = [0u32; 13];
                for (i, &k) in R_KEYS.iter().enumerate() {
                    let Some(s) = rprops.lookup_data_slot(&PropertyKey::String(intern_key(k)))
                    else {
                        return Ok(None);
                    };
                    slots[i] = s;
                }
                ic.r_shape = rshape;
                ic.r_slots = slots;
            }
        }

        (w, r, events_obj, ic.w_slots, ic.r_slots)
    };

    // 2. Direct O(1) slot validation of all writable-side invariants (zero `Shape::lookup`).
    let w_ok = {
        let guard = w.borrow();
        let props = guard.properties();
        let raw = |i: usize| props.read_slot_bits(w_slots[i]);
        raw(W_OBJECT_MODE) == boa_heap::RawValue::FALSE
            && raw(W_ENDING) == boa_heap::RawValue::FALSE
            && raw(W_ENDED) == boa_heap::RawValue::FALSE
            && raw(W_DESTROYED) == boa_heap::RawValue::FALSE
            && raw(W_WRITING) == boa_heap::RawValue::FALSE
            && raw(W_CONSTRUCTED) == boa_heap::RawValue::TRUE
            && raw_is_zero(raw(W_LENGTH))
            && raw_is_zero(raw(W_CORKED))
            && raw_is_zero(raw(W_PENDINGCB))
            && raw_is_nullish(raw(W_ERRORED))
            && raw_is_nullish(raw(W_AFTER_WRITE_TICK))
            && raw_as_f64(raw(W_HWM)).is_some_and(|h| (chunk_len as f64) < h)
    };
    if !w_ok {
        return Ok(None);
    }

    // 3. Direct O(1) slot validation of all readable-side invariants.
    let (r_ok, need_clear_reading, need_clear_await, need_set_emitted) = {
        let guard = r.borrow();
        let props = guard.properties();
        let raw = |i: usize| props.read_slot_bits(r_slots[i]);
        let ok = raw(R_OBJECT_MODE) == boa_heap::RawValue::FALSE
            && raw(R_FLOWING) == boa_heap::RawValue::TRUE
            && raw_is_zero(raw(R_LENGTH))
            && raw(R_SYNC) == boa_heap::RawValue::FALSE
            && raw(R_ENDED) == boa_heap::RawValue::FALSE
            && raw(R_DESTROYED) == boa_heap::RawValue::FALSE
            && raw_is_nullish(raw(R_ERRORED))
            && raw_is_nullish(raw(R_DECODER))
            && raw(R_MULTI_AWAIT) == boa_heap::RawValue::FALSE
            && raw(R_READING_MORE) == boa_heap::RawValue::FALSE;
        let clear_reading = raw(R_READING) != boa_heap::RawValue::FALSE;
        let clear_await = raw(R_AWAIT_DRAIN) != boa_heap::RawValue::NULL;
        let set_emitted = raw(R_DATA_EMITTED) != boa_heap::RawValue::TRUE;
        (ok, clear_reading, clear_await, set_emitted)
    };
    if !r_ok {
        return Ok(None);
    }

    // 4. Must have at least one `'data'` listener; otherwise slow path buffers into `rstate.buffer`.
    // Use version-guarded O(1) dictionary entry read cached in `PassThroughFastIc`.
    thread_local! {
        static DATA_KEY: PropertyKey = const { PropertyKey::String(js_string!("data")) };
    }
    let data_handler = if events_obj.is_ordinary() {
        let ev_addr = events_obj.cell_ptr().addr();
        let guard = events_obj.borrow();
        let props = guard.properties();
        if props.prototype_cell_addr() != 0 {
            return Ok(None);
        }
        let cached = {
            let ic = shared.stream_pass_through_ic.borrow();
            (ic.gc_epoch == gc_epoch && ic.data_events_addr == ev_addr).then_some((
                ic.data_dict_addr,
                ic.data_dict_version,
                ic.data_dict_entry,
            ))
        };
        if let Some((daddr, dver, dentry)) = cached
            && let Some(v) = props.get_dict_entry_fast(daddr, dver, dentry)
        {
            v
        } else if let Some((daddr, dver, dentry, v)) =
            DATA_KEY.with(|k| props.lookup_dict_data_entry(k))
        {
            let mut ic = shared.stream_pass_through_ic.borrow_mut();
            ic.data_events_addr = ev_addr;
            ic.data_dict_addr = daddr;
            ic.data_dict_version = dver;
            ic.data_dict_entry = dentry;
            v
        } else {
            drop(guard);
            let Some(v) =
                DATA_KEY.with(|k| crate::events::kept_event_from_events_obj(&events_obj, k))
            else {
                return Ok(None);
            };
            v
        }
    } else {
        return Ok(None);
    };
    if data_handler.is_undefined() {
        return Ok(None);
    }

    if need_clear_reading || need_clear_await || need_set_emitted {
        let mut rguard = r.borrow_mut();
        let mut rprops = rguard.properties_mut();
        if need_clear_reading {
            rprops.set_slot_value_fast(r_slots[R_READING], false.into());
        }
        if need_clear_await {
            rprops.set_slot_value_fast(r_slots[R_AWAIT_DRAIN], JsValue::null());
        }
        if need_set_emitted {
            rprops.set_slot_value_fast(r_slots[R_DATA_EMITTED], true.into());
        }
    }

    // Mark `writing = true` via direct slot write so re-entrant `write()` queues cleanly.
    w.borrow_mut()
        .properties_mut()
        .set_slot_value_fast(w_slots[W_WRITING], true.into());
    let emit_res = if let Some(handler) = data_handler.as_object().filter(JsObject::is_callable) {
        handler
            .call(this, std::slice::from_ref(chunk), context)
            .map(|_| ())
    } else {
        crate::events::invoke_listeners(this, &data_handler, std::slice::from_ref(chunk), context)
    };
    // Re-check shape before direct write in case the user listener mutated `w`'s shape.
    let w_same_shape = w.borrow().properties().shape_addr()
        == crate::shared(context)
            .stream_pass_through_ic
            .borrow()
            .w_shape
        && context.heap.stats().collections == gc_epoch;
    if w_same_shape {
        w.borrow_mut()
            .properties_mut()
            .set_slot_value_fast(w_slots[W_WRITING], false.into());
    } else {
        put(&w, "writing", false, context)?;
    }
    emit_res?;

    // Drain any writes queued re-entrantly by the `'data'` listener.
    if w_same_shape {
        let (has_buffered, still_ok) = {
            let guard = w.borrow();
            let props = guard.properties();
            let has_buf = props
                .get_slot_value_fast(w_slots[W_BUFFERED])
                .as_object()
                .is_some_and(|arr| arr.is_array() && arr.array_length() > 0);
            let ok = props.read_slot_bits(w_slots[W_DESTROYED]) == boa_heap::RawValue::FALSE
                && raw_is_nullish(props.read_slot_bits(w_slots[W_ERRORED]));
            (has_buf, ok)
        };
        if !has_buffered {
            return Ok(Some(still_ok.into()));
        }
    }
    let buffered = sget(&w, "buffered", context)?;
    if get(&buffered, "length", context)?.to_number(context)? > num(&w, "bufferedIndex", context)? {
        clear_buffer(this, &w, context)?;
    }
    let still_ok =
        !flag(&w, "destroyed", context)? && sget(&w, "errored", context)?.is_null_or_undefined();
    Ok(Some(still_ok.into()))
}

/// `write(chunk, encoding, callback)`: written at once when nothing is being written, kept in
/// order otherwise; answers whether the buffer is still under the high-water mark.
pub(super) fn write(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(fast) = try_pass_through_fast_write(this, args, context)? {
        return Ok(fast);
    }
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
        callback = shared_nop(context).into();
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
            && encoding.as_string().is_none_or(|e| {
                !matches!(
                    e.as_str().variant(),
                    boa_engine::string::JsStrVariant::Latin1(b"buffer")
                )
            })
        {
            put(state, "allBuffers", false, context)?;
        }
        if flag(state, "allNoop", context)?
            && !is_shared_nop(&callback, context)
            && get(&callback, "name", context)?
                .as_string()
                .is_none_or(|n| {
                    !matches!(
                        n.as_str().variant(),
                        boa_engine::string::JsStrVariant::Latin1(b"nop")
                    )
                })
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
    if is_shared_nop(&callback, context) {
        let pending = num(state, "pendingcb", context)? - count;
        put(state, "pendingcb", pending, context)?;
    } else {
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

#[cfg(all(test, feature = "node"))]
mod tests {
    use super::*;
    use crate::Runtime;

    #[test]
    fn pass_through_fast_write_hits_shape_ic() {
        let mut rt = Runtime::new();
        let req = rt.global_require();
        let _ = crate::native::define_global(rt.context(), "require", req);
        let pt_val = rt
            .eval(
                r#"
                const { PassThrough } = require('node:stream');
                const pt = new PassThrough();
                globalThis.__bytes = 0;
                pt.on('data', (c) => { globalThis.__bytes += c.length; });
                const chunk1 = Buffer.alloc(1024, 97);
                const chunk2 = Buffer.alloc(4096, 98).subarray(0, 1024);
                for (let i = 0; i < 5; i++) {
                    pt.write(chunk1);
                    pt.write(chunk2);
                }
                globalThis.__pendingSync = pt._writableState.pendingcb;
                pt;
                "#,
            )
            .expect("eval");
        let pt = pt_val.as_object().expect("pt");
        let w = wstate(&pt_val, rt.context()).expect("w").expect("w");
        let r = rstate(&pt_val, rt.context()).expect("r").expect("r");
        let pt_shape = pt.borrow().properties().shape_addr();
        let w_shape = w.borrow().properties().shape_addr();
        let r_shape = r.borrow().properties().shape_addr();
        let pending_sync = rt.eval("globalThis.__pendingSync").expect("pending");
        let bytes = rt.eval("globalThis.__bytes").expect("bytes");
        assert_eq!(crate::print(&bytes), "10240");
        assert_ne!(pt_shape, 0, "PassThrough instance should use shared shape");
        assert_ne!(w_shape, 0, "WritableState should use shared shape");
        assert_ne!(r_shape, 0, "ReadableState should use shared shape");
        assert_eq!(
            crate::print(&pending_sync),
            "0",
            "fast path missed: pt_shape={pt_shape:#x} w_shape={w_shape:#x} r_shape={r_shape:#x}"
        );
    }
}

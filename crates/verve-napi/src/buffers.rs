//! Node-API arrays, `ArrayBuffer`, `TypedArray`, `DataView`, and Node `Buffer` APIs (Stage B).

use std::ffi::c_void;
use std::ptr::null_mut;

use boa_engine::builtins::typed_array::TypedArrayKind;
use boa_engine::object::builtins::{JsArray, JsArrayBuffer, JsDataView, JsTypedArray};
use boa_engine::{Context, JsObject, JsValue};

use crate::env::{NapiEnv, napi_entry, write_out};
use crate::sys::{
    napi_array_expected, napi_arraybuffer_expected, napi_bigint64_array, napi_biguint64_array,
    napi_env, napi_finalize, napi_float32_array, napi_float64_array, napi_int8_array,
    napi_int16_array, napi_int32_array, napi_invalid_arg, napi_ok, napi_status,
    napi_typedarray_type, napi_uint8_array, napi_uint8_clamped_array, napi_uint16_array,
    napi_uint32_array, napi_value,
};

// ─── Arrays ─────────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array(env: napi_env, result: *mut napi_value) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(arr) = JsArray::new(cx) else {
            return napi_invalid_arg;
        };
        let handle = e.alloc_value(arr.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array_with_length(
    env: napi_env,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        // Node hands the length to `v8::Array::New(isolate, int)`: it is cut to an `int`, and a
        // negative one (`SIZE_MAX` among them) makes an empty array.
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let length = (length as i32).max(0);
        let ctor = cx.intrinsics().constructors().array().constructor();
        let arr = match ctor.construct(&[JsValue::from(length)], None, cx) {
            Ok(obj) => obj,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let handle = e.alloc_value(arr.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_array(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_arr = val.as_object().is_some_and(|o| o.is_array());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, is_arr) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_array_length(
    env: napi_env,
    value: napi_value,
    result: *mut u32,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return e.set_last_error(napi_array_expected);
        };
        let Ok(arr) = JsArray::from_object(obj) else {
            return e.set_last_error(napi_array_expected);
        };
        match arr.length(cx) {
            Ok(len) => {
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, len as u32) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

// ─── ArrayBuffer ────────────────────────────────────────────────────────────────────────────

fn ab_raw_ptr_len(ab: &JsArrayBuffer) -> (*mut c_void, usize) {
    match ab.data_mut() {
        Some(mut bytes) => {
            let len = bytes.len();
            let ptr = if len == 0 {
                null_mut()
            } else {
                bytes.as_mut_ptr().cast::<c_void>()
            };
            (ptr, len)
        }
        None => (null_mut(), 0),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_arraybuffer(
    env: napi_env,
    byte_length: usize,
    data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let ab = match JsArrayBuffer::new(byte_length, cx) {
            Ok(ab) => ab,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let (ptr, _) = ab_raw_ptr_len(&ab);
        if !data.is_null() {
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        let handle = e.alloc_value(ab.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

/// An external buffer made over no memory, as Node's `CallbackInfo::CreateTrackedArrayBuffer`
/// makes it: detached at once, and its finalizer called on a later turn all the same.
fn no_memory(e: &NapiEnv, ab: &JsArrayBuffer, finalize_cb: napi_finalize, hint: *mut c_void) {
    let _ = ab.detach(&JsValue::undefined());
    if finalize_cb.is_some() {
        e.posted_finalizers
            .borrow_mut()
            .push((null_mut(), hint, finalize_cb));
        e.async_bridge.wake();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_arraybuffer(
    env: napi_env,
    external_data: *mut c_void,
    byte_length: usize,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if byte_length > 0 && external_data.is_null() {
            return napi_invalid_arg;
        }
        if external_data.is_null() {
            let ab = match JsArrayBuffer::new(0, cx) {
                Ok(ab) => ab,
                Err(err) => return e.catch_js_error(err, cx),
            };
            no_memory(e, &ab, finalize_cb, finalize_hint);
            let handle = e.alloc_value(ab.into());
            // SAFETY: `write_out` checks null before writing.
            return unsafe { write_out(result, handle) };
        }
        // SAFETY: caller guarantees `external_data` remains valid for `byte_length` bytes until
        // `finalize_cb` runs (or env shutdown).
        let ab = match unsafe {
            JsArrayBuffer::from_external(external_data.cast::<u8>(), byte_length, cx)
        } {
            Ok(ab) => ab,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let ab_obj: JsObject = ab.into();
        if finalize_cb.is_some() {
            e.register_finalizer(&ab_obj, external_data, finalize_hint, finalize_cb, false);
        }
        let handle = e.alloc_value(ab_obj.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_arraybuffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_ab = val
            .as_object()
            .is_some_and(|o| JsArrayBuffer::from_object(o).is_ok());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, is_ab) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_arraybuffer_info(
    env: napi_env,
    arraybuffer: napi_value,
    data: *mut *mut c_void,
    byte_length: *mut usize,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(arraybuffer) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        let Ok(ab) = JsArrayBuffer::from_object(obj) else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        let (ptr, len) = ab_raw_ptr_len(&ab);
        if !data.is_null() {
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        if !byte_length.is_null() {
            // SAFETY: checked non-null.
            unsafe { *byte_length = len };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_detach_arraybuffer(
    env: napi_env,
    arraybuffer: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(arraybuffer) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        let Ok(ab) = JsArrayBuffer::from_object(obj) else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        if ab.data().is_none() {
            return napi_ok;
        }
        match ab.detach(&JsValue::undefined()) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_detached_arraybuffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let detached = val
            .as_object()
            .and_then(|o| JsArrayBuffer::from_object(o).ok())
            .is_some_and(|ab| ab.data().is_none());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, detached) }
    })
}

// ─── TypedArray ─────────────────────────────────────────────────────────────────────────────

fn typed_array_ctor(kind: napi_typedarray_type, cx: &Context) -> Option<JsObject> {
    use crate::sys;
    let ctors = cx.intrinsics().constructors();
    let ctor = match kind {
        sys::napi_int8_array => ctors.typed_int8_array().constructor(),
        sys::napi_uint8_array => ctors.typed_uint8_array().constructor(),
        sys::napi_uint8_clamped_array => ctors.typed_uint8clamped_array().constructor(),
        sys::napi_int16_array => ctors.typed_int16_array().constructor(),
        sys::napi_uint16_array => ctors.typed_uint16_array().constructor(),
        sys::napi_int32_array => ctors.typed_int32_array().constructor(),
        sys::napi_uint32_array => ctors.typed_uint32_array().constructor(),
        sys::napi_float32_array => ctors.typed_float32_array().constructor(),
        sys::napi_float64_array => ctors.typed_float64_array().constructor(),
        sys::napi_bigint64_array => ctors.typed_bigint64_array().constructor(),
        sys::napi_biguint64_array => ctors.typed_biguint64_array().constructor(),
        _ => return None,
    };
    Some(ctor)
}

fn kind_to_napi(kind: TypedArrayKind) -> napi_typedarray_type {
    match kind {
        TypedArrayKind::Int8 => napi_int8_array,
        TypedArrayKind::Uint8 => napi_uint8_array,
        TypedArrayKind::Uint8Clamped => napi_uint8_clamped_array,
        TypedArrayKind::Int16 => napi_int16_array,
        TypedArrayKind::Uint16 => napi_uint16_array,
        TypedArrayKind::Int32 => napi_int32_array,
        TypedArrayKind::Uint32 => napi_uint32_array,
        TypedArrayKind::Float32 => napi_float32_array,
        TypedArrayKind::Float64 => napi_float64_array,
        TypedArrayKind::BigInt64 => napi_bigint64_array,
        TypedArrayKind::BigUint64 => napi_biguint64_array,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_typedarray(
    env: napi_env,
    r#type: napi_typedarray_type,
    length: usize,
    arraybuffer: napi_value,
    byte_offset: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(ab_val) = e.read_value(arraybuffer) else {
            return napi_invalid_arg;
        };
        let Some(ab_obj) = ab_val.as_object() else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        if JsArrayBuffer::from_object(ab_obj.clone()).is_err() {
            return e.set_last_error(napi_arraybuffer_expected);
        }
        let Some(ctor) = typed_array_ctor(r#type, cx) else {
            return napi_invalid_arg;
        };
        let args = [
            JsValue::from(ab_obj),
            JsValue::from(byte_offset as f64),
            JsValue::from(length as f64),
        ];
        match ctor.construct(&args, None, cx) {
            Ok(ta) => {
                let handle = e.alloc_value(ta.into());
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_typedarray(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_ta = val
            .as_object()
            .is_some_and(|o| JsTypedArray::from_object(o).is_ok());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, is_ta) }
    })
}

fn buffer_ptr_at_offset(buf_val: &JsValue, offset: usize) -> *mut c_void {
    let Some(obj) = buf_val.as_object() else {
        return null_mut();
    };
    let Ok(ab) = JsArrayBuffer::from_object(obj) else {
        return null_mut();
    };
    let (base, len) = ab_raw_ptr_len(&ab);
    if base.is_null() || offset > len {
        return null_mut();
    }
    // SAFETY: `offset <= len` within the live ArrayBuffer allocation.
    unsafe { base.cast::<u8>().add(offset).cast::<c_void>() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_typedarray_info(
    env: napi_env,
    typedarray: napi_value,
    r#type: *mut napi_typedarray_type,
    length: *mut usize,
    data: *mut *mut c_void,
    arraybuffer: *mut napi_value,
    byte_offset: *mut usize,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(typedarray) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return napi_invalid_arg;
        };
        let Ok(ta) = JsTypedArray::from_object(obj) else {
            return napi_invalid_arg;
        };
        let Some(kind) = ta.kind() else {
            return napi_invalid_arg;
        };
        let elem_len = match ta.length(cx) {
            Ok(n) => n,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let offset = match ta.byte_offset(cx) {
            Ok(n) => n,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let buf_val = match ta.buffer(cx) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        if !r#type.is_null() {
            // SAFETY: checked non-null.
            unsafe { *r#type = kind_to_napi(kind) };
        }
        if !length.is_null() {
            // SAFETY: checked non-null.
            unsafe { *length = elem_len };
        }
        if !data.is_null() {
            let ptr = buffer_ptr_at_offset(&buf_val, offset);
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        if !arraybuffer.is_null() {
            let handle = e.alloc_value(buf_val);
            // SAFETY: checked non-null.
            unsafe { *arraybuffer = handle };
        }
        if !byte_offset.is_null() {
            // SAFETY: checked non-null.
            unsafe { *byte_offset = offset };
        }
        napi_ok
    })
}

// ─── DataView ───────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_dataview(
    env: napi_env,
    length: usize,
    arraybuffer: napi_value,
    byte_offset: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(ab_val) = e.read_value(arraybuffer) else {
            return napi_invalid_arg;
        };
        let Some(ab_obj) = ab_val.as_object() else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        let Ok(ab) = JsArrayBuffer::from_object(ab_obj) else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        match JsDataView::from_js_array_buffer(
            ab,
            Some(byte_offset as u64),
            Some(length as u64),
            cx,
        ) {
            Ok(dv) => {
                let handle = e.alloc_value(dv.into());
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_dataview(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_dv = val
            .as_object()
            .is_some_and(|o| JsDataView::from_object(o).is_ok());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, is_dv) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_dataview_info(
    env: napi_env,
    dataview: napi_value,
    bytelength: *mut usize,
    data: *mut *mut c_void,
    arraybuffer: *mut napi_value,
    byte_offset: *mut usize,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(dataview) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return napi_invalid_arg;
        };
        let Ok(dv) = JsDataView::from_object(obj) else {
            return napi_invalid_arg;
        };
        let len = match dv.byte_length(cx) {
            Ok(n) => n as usize,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let offset = match dv.byte_offset(cx) {
            Ok(n) => n as usize,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let buf_val = match dv.buffer(cx) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        if !bytelength.is_null() {
            // SAFETY: checked non-null.
            unsafe { *bytelength = len };
        }
        if !data.is_null() {
            let ptr = buffer_ptr_at_offset(&buf_val, offset);
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        if !arraybuffer.is_null() {
            let handle = e.alloc_value(buf_val);
            // SAFETY: checked non-null.
            unsafe { *arraybuffer = handle };
        }
        if !byte_offset.is_null() {
            // SAFETY: checked non-null.
            unsafe { *byte_offset = offset };
        }
        napi_ok
    })
}

// ─── Node Buffer ────────────────────────────────────────────────────────────────────────────

fn extract_buffer_ptr_len(val: &JsValue, cx: &mut Context) -> Option<(*mut c_void, usize)> {
    let obj = val.as_object()?;
    let ta = JsTypedArray::from_object(obj).ok()?;
    let len = ta.byte_length(cx).ok()?;
    let offset = ta.byte_offset(cx).ok()?;
    let ab_val = ta.buffer(cx).ok()?;
    let ptr = if len == 0 {
        null_mut()
    } else {
        buffer_ptr_at_offset(&ab_val, offset)
    };
    Some((ptr, len))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer(
    env: napi_env,
    length: usize,
    data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let buf = match (e.host.make_buffer)(cx, vec![0u8; length]) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        if !data.is_null() {
            let ptr = extract_buffer_ptr_len(&buf, cx).map_or(null_mut(), |(p, _)| p);
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        let handle = e.alloc_value(buf);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer_copy(
    env: napi_env,
    length: usize,
    data: *const c_void,
    result_data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if length > 0 && data.is_null() {
            return napi_invalid_arg;
        }
        let bytes = if length == 0 {
            Vec::new()
        } else {
            // SAFETY: caller guarantees `data` points to `length` readable bytes.
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length).to_vec() }
        };
        let buf = match (e.host.make_buffer)(cx, bytes) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        if !result_data.is_null() {
            let ptr = extract_buffer_ptr_len(&buf, cx).map_or(null_mut(), |(p, _)| p);
            // SAFETY: checked non-null.
            unsafe { *result_data = ptr };
        }
        let handle = e.alloc_value(buf);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_buffer(
    env: napi_env,
    length: usize,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if length > 0 && data.is_null() {
            return napi_invalid_arg;
        }
        let ab = if data.is_null() {
            JsArrayBuffer::new(0, cx)
        } else {
            // SAFETY: caller guarantees `data` remains valid for `length` bytes until
            // `finalize_cb` runs (or env shutdown).
            unsafe { JsArrayBuffer::from_external(data.cast::<u8>(), length, cx) }
        };
        let ab = match ab {
            Ok(ab) => ab,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let ab_obj: JsObject = ab.clone().into();
        let buf = match (e.host.make_buffer_from_ab)(cx, ab.clone()) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        if data.is_null() {
            no_memory(e, &ab, finalize_cb, finalize_hint);
        } else if finalize_cb.is_some() {
            // Attach the finalizer to the backing `ArrayBuffer` so `buf.subarray(...)` views keep
            // the external memory alive even after the original `Buffer` wrapper is collected.
            e.register_finalizer(&ab_obj, data, finalize_hint, finalize_cb, false);
        }
        let handle = e.alloc_value(buf);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

/// `node_api_create_buffer_from_arraybuffer` (Node 22.12): a `Buffer` over `byte_length` bytes of
/// `arraybuffer` from `byte_offset`, sharing its memory. Past the end is a pending `RangeError`
/// (`ERR_OUT_OF_RANGE`), as Node throws.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_buffer_from_arraybuffer(
    env: napi_env,
    arraybuffer: napi_value,
    byte_offset: usize,
    byte_length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(ab_val) = e.read_value(arraybuffer) else {
            return napi_invalid_arg;
        };
        let Some(ab) = ab_val
            .as_object()
            .and_then(|o| JsArrayBuffer::from_object(o.clone()).ok())
        else {
            return e.set_last_error(napi_arraybuffer_expected);
        };
        if byte_offset
            .checked_add(byte_length)
            .is_none_or(|end| end > ab.byte_length())
        {
            let error = boa_engine::JsNativeError::range()
                .with_message("The byte offset + length is out of range")
                .into_opaque(cx);
            let _ = error.set(
                boa_engine::js_string!("code"),
                boa_engine::js_string!("ERR_OUT_OF_RANGE"),
                false,
                cx,
            );
            e.set_pending_exception(error.into());
            return e.set_last_error(crate::sys::napi_pending_exception);
        }
        // A `Buffer` over the whole buffer gives the prototype a `Buffer` view has.
        let whole = match (e.host.make_buffer_from_ab)(cx, ab.clone()) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let Some(ctor) = typed_array_ctor(napi_uint8_array, cx) else {
            return napi_invalid_arg;
        };
        let args = [
            ab_val.clone(),
            JsValue::from(byte_offset as f64),
            JsValue::from(byte_length as f64),
        ];
        let view = match ctor.construct(&args, None, cx) {
            Ok(view) => view,
            Err(err) => return e.catch_js_error(err, cx),
        };
        view.set_prototype_in(whole.as_object().and_then(|w| w.prototype()), cx.heap_mut());
        let handle = e.alloc_value(view.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_buffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_buf = (e.host.is_buffer)(&val, cx);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, is_buf) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_buffer_info(
    env: napi_env,
    value: napi_value,
    data: *mut *mut c_void,
    length: *mut usize,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some((ptr, len)) = extract_buffer_ptr_len(&val, cx) else {
            return napi_invalid_arg;
        };
        if !data.is_null() {
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        if !length.is_null() {
            // SAFETY: checked non-null.
            unsafe { *length = len };
        }
        napi_ok
    })
}

//! Node-API arrays, `ArrayBuffer`, `TypedArray`, `DataView`, and Node `Buffer` APIs (Stage B).

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::Ordering;

use boa_engine::builtins::typed_array::TypedArrayKind;
use boa_engine::object::builtins::{
    JsArray, JsArrayBuffer, JsDataView, JsSharedArrayBuffer, JsTypedArray,
};
use boa_engine::{Context, JsObject, JsValue};

use crate::env::{
    NapiEnv, NapiResult, OutPtr, napi_entry_out, napi_entry_res, require_non_null, write_opt,
};
use crate::sys::{
    napi_array_expected, napi_arraybuffer_expected, napi_bigint64_array, napi_biguint64_array,
    napi_env, napi_finalize, napi_float32_array, napi_float64_array, napi_int8_array,
    napi_int16_array, napi_int32_array, napi_invalid_arg, napi_status, napi_typedarray_type,
    napi_uint8_array, napi_uint8_clamped_array, napi_uint16_array, napi_uint32_array, napi_value,
};

// ─── Arrays ─────────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array(env: napi_env, result: *mut napi_value) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let arr = JsArray::new(cx).map_err(|_| napi_invalid_arg)?;
        Ok(e.alloc_value(arr.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_array_with_length(
    env: napi_env,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        // Node hands the length to `v8::Array::New(isolate, int)`: it is cut to an `int`, and a
        // negative one (`SIZE_MAX` among them) makes an empty array.
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let length = (length as i32).max(0);
        let ctor = cx.intrinsics().constructors().array().constructor();
        let arr = e.check_js(ctor.construct(&[JsValue::from(length)], None, cx), cx)?;
        Ok(e.alloc_value(arr.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_array(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, _cx| {
        let val = e.require_value(value)?;
        Ok(val.as_object().is_some_and(|o| o.is_array()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_array_length(
    env: napi_env,
    value: napi_value,
    result: *mut u32,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let val = e.require_value(value)?;
        let obj = val.as_object().ok_or(napi_array_expected)?;
        let arr = JsArray::from_object(obj).map_err(|_| napi_array_expected)?;
        Ok(e.check_js(arr.length(cx), cx)? as u32)
    })
}

// ─── ArrayBuffer ────────────────────────────────────────────────────────────────────────────

fn require_arraybuffer(e: &NapiEnv, value: napi_value) -> NapiResult<JsArrayBuffer> {
    let val = e.require_value(value)?;
    let obj = val.as_object().ok_or(napi_arraybuffer_expected)?;
    JsArrayBuffer::from_object(obj).map_err(|_| napi_arraybuffer_expected)
}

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

fn sab_raw_ptr_len(sab: &JsSharedArrayBuffer) -> (*mut c_void, usize) {
    let borrowed = sab.borrow();
    let data = borrowed.data();
    let len = data.len(Ordering::SeqCst);
    let ptr = if len == 0 {
        null_mut()
    } else {
        // `SharedArrayBuffer` stores `AlignedBox<[AtomicU8]>` which is layout-identical to `[u8]`
        // and never detaches or reallocates even when growable.
        data.as_ptr().cast_mut().cast::<c_void>()
    };
    (ptr, len)
}

fn backing_raw_ptr_len(obj: JsObject) -> Option<(*mut c_void, usize)> {
    if let Ok(ab) = JsArrayBuffer::from_object(obj.clone()) {
        return Some(ab_raw_ptr_len(&ab));
    }
    JsSharedArrayBuffer::from_object(obj)
        .ok()
        .map(|sab| sab_raw_ptr_len(&sab))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_arraybuffer(
    env: napi_env,
    byte_length: usize,
    data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let ab = e.check_js(JsArrayBuffer::new(byte_length, cx), cx)?;
        let (ptr, _) = ab_raw_ptr_len(&ab);
        // SAFETY: `data` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(data, ptr) };
        Ok(e.alloc_value(ab.into()))
    })
}

/// An external buffer made over no memory, as Node's `CallbackInfo::CreateTrackedArrayBuffer`
/// makes it: detached at once, and its finalizer called on a later turn all the same.
fn no_memory(e: &NapiEnv, ab: &JsArrayBuffer, finalize_cb: napi_finalize, hint: *mut c_void) {
    let _ = ab.detach_discard(&JsValue::undefined());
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        if byte_length > 0 && external_data.is_null() {
            return Err(napi_invalid_arg);
        }
        if external_data.is_null() {
            let ab = e.check_js(JsArrayBuffer::new(0, cx), cx)?;
            no_memory(e, &ab, finalize_cb, finalize_hint);
            return Ok(e.alloc_value(ab.into()));
        }
        // SAFETY: caller guarantees `external_data` remains valid for `byte_length` bytes until
        // `finalize_cb` runs (or env shutdown).
        let ab = e.check_js(
            unsafe { JsArrayBuffer::from_external(external_data.cast::<u8>(), byte_length, cx) },
            cx,
        )?;
        let ab_obj: JsObject = ab.into();
        if finalize_cb.is_some() {
            e.register_finalizer(&ab_obj, external_data, finalize_hint, finalize_cb, false);
        }
        Ok(e.alloc_value(ab_obj.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_arraybuffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, _cx| {
        let val = e.require_value(value)?;
        Ok(val
            .as_object()
            .is_some_and(|o| JsArrayBuffer::from_object(o).is_ok()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_arraybuffer_info(
    env: napi_env,
    arraybuffer: napi_value,
    data: *mut *mut c_void,
    byte_length: *mut usize,
) -> napi_status {
    napi_entry_res(env, false, |e, _cx| {
        let ab = require_arraybuffer(e, arraybuffer)?;
        let (ptr, len) = ab_raw_ptr_len(&ab);
        // SAFETY: `data` and `byte_length` are null or valid out-pointers per N-API contract.
        unsafe {
            write_opt(data, ptr);
            write_opt(byte_length, len);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_detach_arraybuffer(
    env: napi_env,
    arraybuffer: napi_value,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let ab = require_arraybuffer(e, arraybuffer)?;
        if ab.data().is_none() {
            return Ok(());
        }
        e.check_js(ab.detach_discard(&JsValue::undefined()), cx)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_detached_arraybuffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, _cx| {
        let val = e.require_value(value)?;
        Ok(val
            .as_object()
            .and_then(|o| JsArrayBuffer::from_object(o).ok())
            .is_some_and(|ab| ab.data().is_none()))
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
        // `boa_engine` gates `Float16Array` behind its optional `float16` feature, which Verve's
        // workspace dependency disables. Return `None` so `napi_create_typedarray` cleanly yields
        // `napi_invalid_arg` without panicking.
        sys::napi_float16_array => return None,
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let ab = require_arraybuffer(e, arraybuffer)?;
        let ctor = typed_array_ctor(r#type, cx).ok_or(napi_invalid_arg)?;
        let args = [
            JsValue::from(ab),
            JsValue::from(byte_offset as f64),
            JsValue::from(length as f64),
        ];
        let ta = e.check_js(ctor.construct(&args, None, cx), cx)?;
        Ok(e.alloc_value(ta.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_typedarray(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, _cx| {
        let val = e.require_value(value)?;
        Ok(val
            .as_object()
            .is_some_and(|o| JsTypedArray::from_object(o).is_ok()))
    })
}

fn buffer_ptr_at_offset(buf_val: &JsValue, offset: usize) -> *mut c_void {
    let Some(obj) = buf_val.as_object() else {
        return null_mut();
    };
    let Some((base, len)) = backing_raw_ptr_len(obj) else {
        return null_mut();
    };
    if base.is_null() || offset > len {
        return null_mut();
    }
    // SAFETY: `offset <= len` within the live ArrayBuffer or SharedArrayBuffer allocation.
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
    napi_entry_res(env, false, |e, cx| {
        let val = e.require_value(typedarray)?;
        let obj = val.as_object().ok_or(napi_invalid_arg)?;
        let ta = JsTypedArray::from_object(obj).map_err(|_| napi_invalid_arg)?;
        let kind = ta.kind().ok_or(napi_invalid_arg)?;
        let elem_len = e.check_js(ta.length(cx), cx)?;
        let offset = e.check_js(ta.byte_offset(cx), cx)?;
        let buf_val = e.check_js(ta.buffer(cx), cx)?;
        // SAFETY: all out-pointers are null or valid for writes per N-API contract.
        unsafe {
            write_opt(r#type, kind_to_napi(kind));
            write_opt(length, elem_len);
            if !data.is_null() {
                *data = buffer_ptr_at_offset(&buf_val, offset);
            }
            if !arraybuffer.is_null() {
                *arraybuffer = e.alloc_value(buf_val);
            }
            write_opt(byte_offset, offset);
        }
        Ok(())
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let ab = require_arraybuffer(e, arraybuffer)?;
        let dv = e.check_js(
            JsDataView::from_js_array_buffer(ab, Some(byte_offset as u64), Some(length as u64), cx),
            cx,
        )?;
        Ok(e.alloc_value(dv.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_dataview(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, _cx| {
        let val = e.require_value(value)?;
        Ok(val
            .as_object()
            .is_some_and(|o| JsDataView::from_object(o).is_ok()))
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
    napi_entry_res(env, false, |e, cx| {
        let val = e.require_value(dataview)?;
        let obj = val.as_object().ok_or(napi_invalid_arg)?;
        let dv = JsDataView::from_object(obj).map_err(|_| napi_invalid_arg)?;
        let len = e.check_js(dv.byte_length(cx), cx)? as usize;
        let offset = e.check_js(dv.byte_offset(cx), cx)? as usize;
        let buf_val = e.check_js(dv.buffer(cx), cx)?;
        // SAFETY: all out-pointers are null or valid for writes per N-API contract.
        unsafe {
            write_opt(bytelength, len);
            if !data.is_null() {
                *data = buffer_ptr_at_offset(&buf_val, offset);
            }
            if !arraybuffer.is_null() {
                *arraybuffer = e.alloc_value(buf_val);
            }
            write_opt(byte_offset, offset);
        }
        Ok(())
    })
}

// ─── Node Buffer ────────────────────────────────────────────────────────────────────────────

fn extract_buffer_ptr_len(val: &JsValue, cx: &mut Context) -> Option<(*mut c_void, usize)> {
    let obj = val.as_object()?;
    let (len, offset, buf_val) = if let Ok(ta) = JsTypedArray::from_object(obj.clone()) {
        (
            ta.byte_length(cx).ok()?,
            ta.byte_offset(cx).ok()?,
            ta.buffer(cx).ok()?,
        )
    } else if let Ok(dv) = JsDataView::from_object(obj) {
        (
            dv.byte_length(cx).ok()? as usize,
            dv.byte_offset(cx).ok()? as usize,
            dv.buffer(cx).ok()?,
        )
    } else {
        return None;
    };
    let ptr = if len == 0 {
        null_mut()
    } else {
        buffer_ptr_at_offset(&buf_val, offset)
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let buf = e.check_js((e.host.make_buffer)(cx, vec![0u8; length]), cx)?;
        if !data.is_null() {
            let ptr = extract_buffer_ptr_len(&buf, cx).map_or(null_mut(), |(p, _)| p);
            // SAFETY: checked non-null.
            unsafe { *data = ptr };
        }
        Ok(e.alloc_value(buf))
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        if length > 0 && data.is_null() {
            return Err(napi_invalid_arg);
        }
        let bytes = if length == 0 {
            Vec::new()
        } else {
            // SAFETY: caller guarantees `data` points to `length` readable bytes.
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length).to_vec() }
        };
        let buf = e.check_js((e.host.make_buffer)(cx, bytes), cx)?;
        if !result_data.is_null() {
            let ptr = extract_buffer_ptr_len(&buf, cx).map_or(null_mut(), |(p, _)| p);
            // SAFETY: checked non-null.
            unsafe { *result_data = ptr };
        }
        Ok(e.alloc_value(buf))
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        if length > 0 && data.is_null() {
            return Err(napi_invalid_arg);
        }
        let ab = e.check_js(
            if data.is_null() {
                JsArrayBuffer::new(0, cx)
            } else {
                // SAFETY: caller guarantees `data` remains valid for `length` bytes until
                // `finalize_cb` runs (or env shutdown).
                unsafe { JsArrayBuffer::from_external(data.cast::<u8>(), length, cx) }
            },
            cx,
        )?;
        let ab_obj: JsObject = ab.clone().into();
        let buf = e.check_js((e.host.make_buffer_from_ab)(cx, ab.clone()), cx)?;
        if data.is_null() {
            no_memory(e, &ab, finalize_cb, finalize_hint);
        } else if finalize_cb.is_some() {
            // Attach the finalizer to the backing `ArrayBuffer` so `buf.subarray(...)` views keep
            // the external memory alive even after the original `Buffer` wrapper is collected.
            e.register_finalizer(&ab_obj, data, finalize_hint, finalize_cb, false);
        }
        Ok(e.alloc_value(buf))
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        require_non_null(result)?;
        let ab = require_arraybuffer(e, arraybuffer)?;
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
            return Err(crate::sys::napi_pending_exception);
        }
        // A `Buffer` over the whole buffer gives the prototype a `Buffer` view has.
        let whole = e.check_js((e.host.make_buffer_from_ab)(cx, ab.clone()), cx)?;
        let ctor = typed_array_ctor(napi_uint8_array, cx).ok_or(napi_invalid_arg)?;
        let args = [
            JsValue::from(ab),
            JsValue::from(byte_offset as f64),
            JsValue::from(byte_length as f64),
        ];
        let view = e.check_js(ctor.construct(&args, None, cx), cx)?;
        view.set_prototype_in(whole.as_object().and_then(|w| w.prototype()), cx.heap_mut());
        Ok(e.alloc_value(view.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_buffer(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let val = e.require_value(value)?;
        Ok((e.host.is_buffer)(&val, cx))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_buffer_info(
    env: napi_env,
    value: napi_value,
    data: *mut *mut c_void,
    length: *mut usize,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let val = e.require_value(value)?;
        let (ptr, len) = extract_buffer_ptr_len(&val, cx).ok_or(napi_invalid_arg)?;
        // SAFETY: `data` and `length` are null or valid out-pointers per N-API contract.
        unsafe {
            write_opt(data, ptr);
            write_opt(length, len);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use boa_engine::Source;

    use crate::HostCallbacks;
    use crate::sys::{napi_float16_array, napi_ok};

    fn make_env() -> (Box<NapiEnv>, Context) {
        let host = Arc::new(HostCallbacks {
            wake: Arc::new(|| {}),
            report_exception: |_cx, _val| {},
            make_buffer: |cx, bytes| {
                let arr = boa_engine::object::builtins::JsUint8Array::from_iter(bytes, cx)?;
                Ok(arr.into())
            },
            make_buffer_from_ab: |cx, ab| {
                let arr = boa_engine::object::builtins::JsUint8Array::from_array_buffer(ab, cx)?;
                Ok(arr.into())
            },
            is_buffer: |val, _cx| {
                val.as_object()
                    .and_then(|o| JsTypedArray::from_object(o).ok())
                    .is_some_and(|ta| ta.kind() == Some(TypedArrayKind::Uint8))
            },
        });
        let env = Box::new(NapiEnv::new(
            "buffers-test".to_owned(),
            crate::sys::NAPI_VERSION as i32,
            host,
            None,
            Arc::new(AtomicUsize::new(0)),
        ));
        (env, Context::default())
    }

    #[test]
    fn shared_arraybuffer_typedarray_and_dataview_expose_backing_store() {
        let (env, mut cx) = make_env();
        let ta_val = cx
            .eval(Source::from_bytes(
                "globalThis.__sab = new SharedArrayBuffer(16); \
                 const u8 = new Uint8Array(globalThis.__sab); \
                 for (let i = 0; i < 16; i++) u8[i] = i + 1; \
                 new Uint8Array(globalThis.__sab, 4, 8)",
            ))
            .expect("eval sab typedarray");
        let dv_val = cx
            .eval(Source::from_bytes("new DataView(globalThis.__sab, 6, 6)"))
            .expect("eval sab dataview");
        let sab_val = cx
            .eval(Source::from_bytes("globalThis.__sab"))
            .expect("eval sab");

        let env_ptr = std::ptr::from_ref(&*env).cast_mut();
        env.enter_context(&mut cx, |e| {
            let (ta_h, dv_h, sab_h) = (
                e.alloc_value(ta_val),
                e.alloc_value(dv_val),
                e.alloc_value(sab_val),
            );
            let mut is_ab = true;
            // SAFETY: valid env and stack out-pointer.
            let st_ab = unsafe { napi_is_arraybuffer(env_ptr, sab_h, &mut is_ab) };
            assert_eq!(st_ab, napi_ok);
            assert!(!is_ab);

            let (mut kind, mut len, mut offset) = (-1, 0usize, 0usize);
            let (mut data, mut backing) = (null_mut(), null_mut());
            // SAFETY: valid env and stack out-pointers.
            let st_ta = unsafe {
                napi_get_typedarray_info(
                    env_ptr,
                    ta_h,
                    &mut kind,
                    &mut len,
                    &mut data,
                    &mut backing,
                    &mut offset,
                )
            };
            assert_eq!(
                (st_ta, kind, len, offset),
                (napi_ok, napi_uint8_array, 8, 4)
            );
            assert!(!data.is_null() && !backing.is_null());
            // SAFETY: `data` points to bytes [4..12] of the live 16-byte SharedArrayBuffer.
            let slice = unsafe { std::slice::from_raw_parts_mut(data.cast::<u8>(), len) };
            assert_eq!(slice, &[5, 6, 7, 8, 9, 10, 11, 12]);
            slice[0] = 0xAA;

            let (mut dv_len, mut dv_off, mut dv_data) = (0usize, 0usize, null_mut());
            // SAFETY: valid env and stack out-pointers.
            let st_dv = unsafe {
                napi_get_dataview_info(
                    env_ptr,
                    dv_h,
                    &mut dv_len,
                    &mut dv_data,
                    null_mut(),
                    &mut dv_off,
                )
            };
            assert_eq!((st_dv, dv_len, dv_off), (napi_ok, 6, 6));
            assert!(!dv_data.is_null());
            // SAFETY: `dv_data` points to bytes [6..12] of the live 16-byte SharedArrayBuffer.
            let dv_slice = unsafe { std::slice::from_raw_parts_mut(dv_data.cast::<u8>(), dv_len) };
            assert_eq!(dv_slice, &[7, 8, 9, 10, 11, 12]);
            dv_slice[1] = 0xBB;
        });

        let observed = cx
            .eval(Source::from_bytes(
                "const v = new Uint8Array(globalThis.__sab); `${v[4].toString(16)}|${v[7].toString(16)}`",
            ))
            .expect("read back sab")
            .to_string(&mut cx)
            .expect("to_string")
            .to_std_string_escaped();
        assert_eq!(observed, "aa|bb");
    }

    #[test]
    fn shared_arraybuffer_buffer_info_handles_views_and_zero_length() {
        let (env, mut cx) = make_env();
        let ta_val = cx
            .eval(Source::from_bytes(
                "globalThis.__sab2 = new SharedArrayBuffer(16); \
                 new Uint8Array(globalThis.__sab2, 4, 8)",
            ))
            .expect("eval sab ta");
        let dv_val = cx
            .eval(Source::from_bytes("new DataView(globalThis.__sab2, 6, 6)"))
            .expect("eval sab dv");
        let empty_ta = cx
            .eval(Source::from_bytes(
                "new Uint8Array(new SharedArrayBuffer(0))",
            ))
            .expect("eval empty sab view");

        let env_ptr = std::ptr::from_ref(&*env).cast_mut();
        env.enter_context(&mut cx, |e| {
            let (ta_h, dv_h, empty_h) = (
                e.alloc_value(ta_val),
                e.alloc_value(dv_val),
                e.alloc_value(empty_ta),
            );
            let (mut ta_ptr, mut ta_len) = (null_mut(), 0usize);
            // SAFETY: valid env and stack out-pointers.
            let st1 = unsafe { napi_get_buffer_info(env_ptr, ta_h, &mut ta_ptr, &mut ta_len) };
            assert_eq!((st1, ta_len), (napi_ok, 8));
            assert!(!ta_ptr.is_null());

            let (mut dv_ptr, mut dv_len) = (null_mut(), 0usize);
            // SAFETY: valid env and stack out-pointers.
            let st2 = unsafe { napi_get_buffer_info(env_ptr, dv_h, &mut dv_ptr, &mut dv_len) };
            assert_eq!((st2, dv_len), (napi_ok, 6));
            // SAFETY: both views share the same 16-byte SAB at offsets 4 and 6.
            assert_eq!(dv_ptr, unsafe { ta_ptr.cast::<u8>().add(2).cast() });

            let (mut empty_ptr, mut empty_len) = (std::ptr::dangling_mut(), 99usize);
            // SAFETY: valid env and stack out-pointers.
            let st3 =
                unsafe { napi_get_buffer_info(env_ptr, empty_h, &mut empty_ptr, &mut empty_len) };
            assert_eq!((st3, empty_len), (napi_ok, 0));
            assert!(empty_ptr.is_null());
        });
    }

    #[test]
    fn float16_typedarray_returns_invalid_arg_cleanly_when_engine_feature_disabled() {
        let (env, mut cx) = make_env();
        let env_ptr = std::ptr::from_ref(&*env).cast_mut();
        env.enter_context(&mut cx, |_e| {
            let mut ab: napi_value = null_mut();
            // SAFETY: valid env and stack out-pointer.
            let st_ab = unsafe { napi_create_arraybuffer(env_ptr, 8, null_mut(), &mut ab) };
            assert_eq!(st_ab, napi_ok);
            let mut ta: napi_value = null_mut();
            // SAFETY: valid env and stack out-pointer.
            let status =
                unsafe { napi_create_typedarray(env_ptr, napi_float16_array, 4, ab, 0, &mut ta) };
            assert_eq!(status, napi_invalid_arg);
            assert!(ta.is_null());
            assert!(!env.has_pending_exception());
        });
    }
}

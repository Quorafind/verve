//! Node-API v9/v10 extensions (Stage D): `node_api_symbol_for`, property-key string creators,
//! `node_api_post_finalizer`, external string creators, and `node_api_get_module_file_name`.

use std::ffi::{c_char, c_void};

use boa_engine::{JsString, JsValue, js_string};

use crate::env::{
    NapiResult, OutPtr, napi_entry_basic_out, napi_entry_basic_res, napi_entry_no_cx_out,
    napi_entry_out, read_c_bytes, require_non_null, write_opt,
};
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_env, napi_finalize, napi_invalid_arg, napi_status, napi_value,
};
use crate::values::c_utf8_to_js_string;

/// Resolves a UTF-16 string length given an explicit length or `NAPI_AUTO_LENGTH`.
///
/// # Safety
/// `str_ptr` must be non-null and NUL-terminated when `length == NAPI_AUTO_LENGTH`.
unsafe fn utf16_len(str_ptr: *const u16, length: usize) -> NapiResult<usize> {
    if length == NAPI_AUTO_LENGTH {
        let mut n = 0usize;
        // SAFETY: NUL-terminated UTF-16 string per Node-API spec.
        while unsafe { *str_ptr.add(n) } != 0 {
            n += 1;
        }
        Ok(n)
    } else if length > i32::MAX as usize {
        Err(napi_invalid_arg)
    } else {
        Ok(length)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_symbol_for(
    env: napi_env,
    utf8description: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        // SAFETY: `utf8description` points to `length` bytes (or NUL-terminated for `NAPI_AUTO_LENGTH`).
        let desc =
            unsafe { c_utf8_to_js_string(utf8description, length) }.ok_or(napi_invalid_arg)?;
        let sym_ctor = cx.intrinsics().constructors().symbol().constructor();
        let for_fn = e.check_js(sym_ctor.get(js_string!("for"), cx), cx)?;
        let callable = for_fn.as_callable().ok_or(napi_invalid_arg)?;
        let sym = e.check_js(
            callable.call(&sym_ctor.into(), &[JsValue::from(desc)], cx),
            cx,
        )?;
        Ok(e.alloc_value(sym))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf8(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_no_cx_out(env, out, |e| {
        // SAFETY: `str_ptr` points to `length` bytes or NUL-terminated C string.
        let s = unsafe { c_utf8_to_js_string(str_ptr, length) }.ok_or(napi_invalid_arg)?;
        Ok(e.alloc_value(JsValue::from(s)))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_latin1(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_no_cx_out(env, out, |e| {
        // SAFETY: caller guarantees `str_ptr` has `length` bytes or NUL termination.
        let bytes = unsafe { read_c_bytes(str_ptr, length) }.ok_or(napi_invalid_arg)?;
        let s: String = bytes.iter().map(|&b| char::from(b)).collect();
        Ok(e.alloc_value(JsValue::from(JsString::from(s))))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf16(
    env: napi_env,
    str_ptr: *const u16,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_no_cx_out(env, out, |e| {
        require_non_null(str_ptr)?;
        // SAFETY: `str_ptr` checked non-null; caller guarantees NUL termination or `length` units.
        let len = unsafe { utf16_len(str_ptr, length) }?;
        // SAFETY: caller guarantees `str_ptr` points to `len` readable `u16` code units.
        let units = unsafe { std::slice::from_raw_parts(str_ptr, len) };
        Ok(e.alloc_value(JsValue::from(JsString::from(units))))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_post_finalizer(
    env: napi_env,
    finalize_cb: napi_finalize,
    finalize_data: *mut c_void,
    finalize_hint: *mut c_void,
) -> napi_status {
    napi_entry_basic_res(env, |e| {
        finalize_cb.ok_or(napi_invalid_arg)?;
        e.posted_finalizers
            .borrow_mut()
            .push((finalize_data, finalize_hint, finalize_cb));
        e.async_bridge.wake();
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_latin1(
    env: napi_env,
    str_ptr: *mut c_char,
    length: usize,
    finalize_callback: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
    copied: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, true, out, |e, _cx| {
        require_non_null(str_ptr)?;
        require_non_null(result)?;
        let len = if length == NAPI_AUTO_LENGTH {
            // SAFETY: NUL-terminated Latin-1 string per Node-API spec.
            unsafe {
                std::ffi::CStr::from_ptr(str_ptr.cast_const())
                    .to_bytes()
                    .len()
            }
        } else if length > i32::MAX as usize {
            return Err(napi_invalid_arg);
        } else {
            length
        };
        let on_drop =
            e.register_external_string_finalizer(str_ptr.cast(), finalize_hint, finalize_callback);
        // SAFETY: caller guarantees `str_ptr` remains valid and immutable for `len` bytes until
        // `finalize_callback` runs.
        let value = JsValue::from(unsafe {
            JsString::from_external_latin1(str_ptr.cast::<u8>(), len, on_drop)
        });
        // SAFETY: `copied` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(copied, false) };
        Ok(e.alloc_value(value))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_string_utf16(
    env: napi_env,
    str_ptr: *mut u16,
    length: usize,
    finalize_callback: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
    copied: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, true, out, |e, _cx| {
        require_non_null(str_ptr)?;
        require_non_null(result)?;
        // SAFETY: `str_ptr` checked non-null; caller guarantees NUL termination or `length` units.
        let len = unsafe { utf16_len(str_ptr.cast_const(), length) }?;
        let on_drop =
            e.register_external_string_finalizer(str_ptr.cast(), finalize_hint, finalize_callback);
        // SAFETY: caller guarantees `str_ptr` remains valid and immutable for `len` UTF-16 units
        // until `finalize_callback` runs.
        let value = JsValue::from(unsafe {
            JsString::from_external_utf16(str_ptr.cast_const(), len, on_drop)
        });
        // SAFETY: `copied` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(copied, false) };
        Ok(e.alloc_value(value))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_get_module_file_name(
    env: napi_env,
    result: *mut *const c_char,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract; `e.module_filename` is
    // owned by the pinned `NapiEnv` for the isolate's lifetime.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_basic_out(env, out, |e| Ok(e.module_filename.as_ptr()))
}

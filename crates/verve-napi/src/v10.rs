//! Node-API v9/v10 extensions (Stage D): `node_api_symbol_for`, property-key string creators,
//! `node_api_post_finalizer`, external string creators, and `node_api_get_module_file_name`.

use std::ffi::{c_char, c_void};

use boa_engine::{JsString, JsValue, js_string};

use crate::env::{
    NapiEnv, napi_entry, napi_entry_basic, napi_entry_no_cx, read_c_bytes, write_out,
};
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_env, napi_finalize, napi_invalid_arg, napi_ok, napi_status, napi_value,
};
use crate::values::c_utf8_to_js_string;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_symbol_for(
    env: napi_env,
    utf8description: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        // SAFETY: `utf8description` points to `length` bytes (or NUL-terminated for `NAPI_AUTO_LENGTH`).
        let Some(desc) = (unsafe { c_utf8_to_js_string(utf8description, length) }) else {
            return napi_invalid_arg;
        };
        let sym_ctor = cx.intrinsics().constructors().symbol().constructor();
        let for_fn = match sym_ctor.get(js_string!("for"), cx) {
            Ok(v) => v,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let Some(callable) = for_fn.as_callable() else {
            return napi_invalid_arg;
        };
        match callable.call(&sym_ctor.into(), &[JsValue::from(desc)], cx) {
            Ok(sym) => {
                let handle = e.alloc_value(sym);
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf8(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        // SAFETY: `str_ptr` points to `length` bytes or NUL-terminated C string.
        let Some(s) = (unsafe { c_utf8_to_js_string(str_ptr, length) }) else {
            return napi_invalid_arg;
        };
        let handle = e.alloc_value(JsValue::from(s));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_latin1(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        // SAFETY: caller guarantees `str_ptr` has `length` bytes or NUL termination.
        let Some(bytes) = (unsafe { read_c_bytes(str_ptr, length) }) else {
            return napi_invalid_arg;
        };
        let s: String = bytes.iter().map(|&b| char::from(b)).collect();
        let handle = e.alloc_value(JsValue::from(JsString::from(s)));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_property_key_utf16(
    env: napi_env,
    str_ptr: *const u16,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if str_ptr.is_null() {
            return napi_invalid_arg;
        }
        let len = if length == NAPI_AUTO_LENGTH {
            let mut n = 0usize;
            // SAFETY: NUL-terminated UTF-16 string per Node-API spec.
            while unsafe { *str_ptr.add(n) } != 0 {
                n += 1;
            }
            n
        } else {
            length
        };
        // SAFETY: caller guarantees `str_ptr` points to `len` readable `u16` code units.
        let units = unsafe { std::slice::from_raw_parts(str_ptr, len) };
        let handle = e.alloc_value(JsValue::from(JsString::from(units)));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_post_finalizer(
    env: napi_env,
    finalize_cb: napi_finalize,
    finalize_data: *mut c_void,
    finalize_hint: *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        if finalize_cb.is_none() {
            return napi_invalid_arg;
        }
        e.posted_finalizers
            .borrow_mut()
            .push((finalize_data, finalize_hint, finalize_cb));
        e.async_bridge.wake();
        napi_ok
    })
}

/// Hands back an external string the way Node does when it copies one: `copied` is set, and the
/// finalizer has been called, inside this call, by the time it returns, since the string no
/// longer needs `str`. Official Node 22 makes a real external string instead (`copied` false,
/// the finalizer at collection); Boa has none, so Verve always takes Node's copying path (the
/// one its V8-sandbox build takes), and Node's `test_string` check that wants `copied` false
/// cannot pass.
fn copied_external_string(
    e: &NapiEnv,
    value: JsValue,
    str_ptr: *mut c_void,
    finalize_callback: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
    copied: *mut bool,
) -> napi_status {
    if result.is_null() {
        return napi_invalid_arg;
    }
    let handle = e.alloc_value(value);
    // SAFETY: checked non-null.
    unsafe { *result = handle };
    if !copied.is_null() {
        // SAFETY: checked non-null.
        unsafe { *copied = true };
    }
    e.call_finalizer(finalize_callback, str_ptr, finalize_hint, true);
    napi_ok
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
    napi_entry(env, true, |e, _cx| {
        // SAFETY: caller guarantees `str_ptr` has `length` bytes or NUL termination.
        let Some(bytes) = (unsafe { read_c_bytes(str_ptr.cast_const(), length) }) else {
            return napi_invalid_arg;
        };
        let s: String = bytes.iter().map(|&b| char::from(b)).collect();
        let value = JsValue::from(JsString::from(s));
        let raw = str_ptr.cast::<c_void>();
        copied_external_string(
            e,
            value,
            raw,
            finalize_callback,
            finalize_hint,
            result,
            copied,
        )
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
    napi_entry(env, true, |e, _cx| {
        if str_ptr.is_null() {
            return napi_invalid_arg;
        }
        let len = if length == NAPI_AUTO_LENGTH {
            let mut n = 0usize;
            // SAFETY: NUL-terminated UTF-16 string per Node-API spec.
            while unsafe { *str_ptr.add(n) } != 0 {
                n += 1;
            }
            n
        } else {
            length
        };
        // SAFETY: caller guarantees `str_ptr` has `len` readable `u16` code units.
        let units = unsafe { std::slice::from_raw_parts(str_ptr, len) };
        let value = JsValue::from(JsString::from(units));
        let raw = str_ptr.cast::<c_void>();
        copied_external_string(
            e,
            value,
            raw,
            finalize_callback,
            finalize_hint,
            result,
            copied,
        )
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_get_module_file_name(
    env: napi_env,
    result: *mut *const c_char,
) -> napi_status {
    napi_entry_basic(env, |e| {
        // SAFETY: `e.module_filename` is owned by the pinned `NapiEnv` for the isolate's lifetime.
        unsafe { write_out(result, e.module_filename.as_ptr()) }
    })
}

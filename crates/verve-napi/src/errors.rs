//! Node-API error creation, throwing, exception queries, `napi_get_last_error_info`, and fatal
//! error handling.

use std::ffi::c_char;

use boa_engine::builtins::error::ErrorKind;
use boa_engine::{Context, JsNativeError, JsValue, js_string};

use crate::env::{NapiEnv, napi_entry, napi_entry_no_cx, read_c_bytes, write_out};
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_env, napi_extended_error_info, napi_invalid_arg, napi_ok, napi_status,
    napi_string_expected, napi_value,
};

fn build_error(
    kind: ErrorKind,
    code_val: Option<JsValue>,
    msg_val: JsValue,
    cx: &mut Context,
) -> Result<JsValue, boa_engine::JsError> {
    let msg = msg_val
        .as_string()
        .map_or_else(String::new, |s| s.to_std_string_lossy());
    let err = match kind {
        ErrorKind::Type => JsNativeError::typ().with_message(msg),
        ErrorKind::Range => JsNativeError::range().with_message(msg),
        ErrorKind::Syntax => JsNativeError::syntax().with_message(msg),
        _ => JsNativeError::error().with_message(msg),
    };
    let obj = err.into_opaque(cx);
    if let Some(code) = code_val
        && !code.is_undefined()
        && !code.is_null()
    {
        let _ = obj.set(js_string!("code"), code, false, cx);
    }
    Ok(obj.into())
}

fn create_error_impl(
    env: napi_env,
    kind: ErrorKind,
    code: napi_value,
    msg: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(msg_val) = e.read_value(msg) else {
            return napi_invalid_arg;
        };
        if !msg_val.is_string() {
            return e.set_last_error(napi_string_expected, c"Error message must be a string");
        }
        let code_val = if code.is_null() {
            None
        } else {
            let Some(v) = e.read_value(code) else {
                return napi_invalid_arg;
            };
            if !v.is_undefined() && !v.is_string() {
                return e.set_last_error(napi_string_expected, c"Error code must be a string");
            }
            Some(v)
        };
        match build_error(kind, code_val, msg_val, cx) {
            Ok(obj) => {
                let handle = e.alloc_value(obj);
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

fn throw_c_error(
    env: napi_env,
    kind: ErrorKind,
    code: *const c_char,
    msg: *const c_char,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if msg.is_null() {
            return napi_invalid_arg;
        }
        // SAFETY: `msg` is a NUL-terminated UTF-8 string per N-API contract.
        let Some(msg_bytes) = (unsafe { read_c_bytes(msg, NAPI_AUTO_LENGTH) }) else {
            return napi_invalid_arg;
        };
        let msg_str = String::from_utf8_lossy(msg_bytes);
        let code_val = if code.is_null() {
            None
        } else {
            // SAFETY: `code` is a NUL-terminated UTF-8 string per N-API contract.
            let bytes = unsafe { read_c_bytes(code, NAPI_AUTO_LENGTH) }.unwrap_or(&[]);
            Some(JsValue::from(boa_engine::JsString::from(
                String::from_utf8_lossy(bytes).as_ref(),
            )))
        };
        match build_error(
            kind,
            code_val,
            JsValue::from(boa_engine::JsString::from(msg_str.as_ref())),
            cx,
        ) {
            Ok(err_val) => {
                e.set_pending_exception(err_val);
                napi_ok
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_error(
    env: napi_env,
    code: napi_value,
    msg: napi_value,
    result: *mut napi_value,
) -> napi_status {
    create_error_impl(env, ErrorKind::Error, code, msg, result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_type_error(
    env: napi_env,
    code: napi_value,
    msg: napi_value,
    result: *mut napi_value,
) -> napi_status {
    create_error_impl(env, ErrorKind::Type, code, msg, result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_range_error(
    env: napi_env,
    code: napi_value,
    msg: napi_value,
    result: *mut napi_value,
) -> napi_status {
    create_error_impl(env, ErrorKind::Range, code, msg, result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_syntax_error(
    env: napi_env,
    code: napi_value,
    msg: napi_value,
    result: *mut napi_value,
) -> napi_status {
    create_error_impl(env, ErrorKind::Syntax, code, msg, result)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw(env: napi_env, error: napi_value) -> napi_status {
    napi_entry(env, false, |e, _| {
        let Some(val) = e.read_value(error) else {
            return napi_invalid_arg;
        };
        e.set_pending_exception(val);
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_error(
    env: napi_env,
    code: *const c_char,
    msg: *const c_char,
) -> napi_status {
    throw_c_error(env, ErrorKind::Error, code, msg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_type_error(
    env: napi_env,
    code: *const c_char,
    msg: *const c_char,
) -> napi_status {
    throw_c_error(env, ErrorKind::Type, code, msg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_throw_range_error(
    env: napi_env,
    code: *const c_char,
    msg: *const c_char,
) -> napi_status {
    throw_c_error(env, ErrorKind::Range, code, msg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_throw_syntax_error(
    env: napi_env,
    code: *const c_char,
    msg: *const c_char,
) -> napi_status {
    throw_c_error(env, ErrorKind::Syntax, code, msg)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_error(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, true, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let is_err = val.as_object().is_some_and(|o| {
            o.is::<boa_engine::builtins::error::Error>()
                || val
                    .instance_of(
                        &cx.intrinsics().constructors().error().constructor().into(),
                        cx,
                    )
                    .unwrap_or(false)
        });
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, is_err) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_exception_pending(
    env: napi_env,
    result: *mut bool,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, e.has_pending_exception()) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_and_clear_last_exception(
    env: napi_env,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let exc = e
            .take_pending_exception()
            .unwrap_or_else(JsValue::undefined);
        let handle = e.alloc_value(exc);
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_last_error_info(
    env: napi_env,
    result: *mut *const napi_extended_error_info,
) -> napi_status {
    napi_entry_no_cx(env, |e: &NapiEnv| {
        let ptr = e.last_error.as_ptr().cast_const();
        // SAFETY: `last_error` lives inside `NapiEnv` for the env's lifetime; `write_out` checks null.
        unsafe { write_out(result, ptr) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_exception(env: napi_env, err: napi_value) -> napi_status {
    napi_entry(env, true, |e, cx| {
        let Some(val) = e.read_value(err) else {
            return napi_invalid_arg;
        };
        (e.host.report_exception)(cx, val);
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_fatal_error(
    location: *const c_char,
    location_len: usize,
    message: *const c_char,
    message_len: usize,
) -> ! {
    // SAFETY: per N-API spec, `location` and `message` are UTF-8 strings or null.
    let loc = unsafe { read_c_bytes(location, location_len) }
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    // SAFETY: same as above.
    let msg = unsafe { read_c_bytes(message, message_len) }
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    eprintln!("FATAL ERROR: {loc}: {msg}");
    std::process::abort();
}

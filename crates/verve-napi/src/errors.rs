//! Node-API error creation, throwing, exception queries, `napi_get_last_error_info`, and fatal
//! error handling.

use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicPtr, Ordering};

use boa_engine::builtins::error::ErrorKind;
use boa_engine::{Context, JsNativeError, JsValue, js_string};

use crate::env::{
    NapiEnv, napi_entry, napi_entry_keep_error, napi_entry_no_cx, read_c_bytes, write_out,
};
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
            return e.set_last_error(napi_string_expected);
        }
        let code_val = if code.is_null() {
            None
        } else {
            let Some(v) = e.read_value(code) else {
                return napi_invalid_arg;
            };
            if !v.is_undefined() && !v.is_string() {
                return e.set_last_error(napi_string_expected);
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

/// Node's message for each `napi_status`, indexed by the status: what
/// `napi_get_last_error_info` reports, whatever call recorded the status.
const ERROR_MESSAGES: [Option<&CStr>; 24] = [
    None,
    Some(c"Invalid argument"),
    Some(c"An object was expected"),
    Some(c"A string was expected"),
    Some(c"A string or symbol was expected"),
    Some(c"A function was expected"),
    Some(c"A number was expected"),
    Some(c"A boolean was expected"),
    Some(c"An array was expected"),
    Some(c"Unknown failure"),
    Some(c"An exception is pending"),
    Some(c"The async work item was cancelled"),
    Some(c"napi_escape_handle already called on scope"),
    Some(c"Invalid handle scope usage"),
    Some(c"Invalid callback scope usage"),
    Some(c"Thread-safe function queue is full"),
    Some(c"Thread-safe function handle is closing"),
    Some(c"A bigint was expected"),
    Some(c"A date was expected"),
    Some(c"An arraybuffer was expected"),
    Some(c"A detachable arraybuffer was expected"),
    Some(c"Main thread would deadlock"),
    Some(c"External buffers are not allowed"),
    Some(c"Cannot run JavaScript"),
];

/// `napi_get_last_error_info`: the env's last error, its message filled in from the status as
/// Node does when asked. The call itself leaves the last error as it was.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_last_error_info(
    env: napi_env,
    result: *mut *const napi_extended_error_info,
) -> napi_status {
    napi_entry_keep_error(env, |e: &NapiEnv| {
        if result.is_null() {
            return e.set_last_error(napi_invalid_arg);
        }
        let code = e.last_error.borrow().error_code;
        if code == napi_ok {
            e.clear_last_error();
        } else {
            let message = usize::try_from(code)
                .ok()
                .and_then(|i| ERROR_MESSAGES.get(i).copied().flatten())
                .map_or(std::ptr::null(), CStr::as_ptr);
            e.last_error.borrow_mut().error_message = message;
        }
        // SAFETY: checked non-null; `last_error` lives inside `NapiEnv` for the env's lifetime.
        unsafe { *result = e.last_error.as_ptr().cast_const() };
        napi_ok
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

/// Optional host callback invoked right before terminating on `napi_fatal_error` (used to emit
/// diagnostic reports for `--report-on-fatalerror`). Stored lock-free so fatal aborts from worker
/// threads can never deadlock.
static FATAL_REPORT_HOOK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Installs or clears the process-wide fatal-error hook called before process termination.
pub fn set_fatal_report_hook(hook: Option<fn(Option<&str>, &str)>) {
    let ptr = hook.map_or(std::ptr::null_mut(), |f| f as *mut ());
    FATAL_REPORT_HOOK.store(ptr, Ordering::Release);
}

/// Node's `OnFatalError`: prints `FATAL ERROR: <location> <message>` (`FATAL ERROR: <message>`
/// without a location) to stderr and ends the process as Node's `ABORT()` does.
pub(crate) fn fatal(location: Option<&str>, message: &str) -> ! {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = match location {
        Some(location) => writeln!(err, "FATAL ERROR: {location} {message}"),
        None => writeln!(err, "FATAL ERROR: {message}"),
    };
    let _ = err.flush();
    drop(err);
    let hook_ptr = FATAL_REPORT_HOOK.load(Ordering::Acquire);
    if !hook_ptr.is_null() {
        // SAFETY: `FATAL_REPORT_HOOK` only ever stores null or a `fn(Option<&str>, &str)` cast
        // in `set_fatal_report_hook`.
        let hook: fn(Option<&str>, &str) = unsafe { std::mem::transmute(hook_ptr) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hook(location, message);
        }));
    }
    abort_process()
}

/// Ends the process at once, as Node's `ABORT_NO_BACKTRACE` on Windows: `_exit(134)`, the code
/// Node's tests take for an abort there (`ExitCode::kAbort`).
#[cfg(windows)]
fn abort_process() -> ! {
    unsafe extern "C" {
        fn _exit(code: std::ffi::c_int) -> !;
    }
    // SAFETY: the C runtime's `_exit` takes any code and does not return.
    unsafe { _exit(134) }
}

/// Ends the process at once, as Node's `ABORT_NO_BACKTRACE` elsewhere: `abort()`.
#[cfg(not(windows))]
fn abort_process() -> ! {
    std::process::abort()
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
    // Node always passes the location on, so an empty one still leaves its space.
    fatal(Some(&loc), &msg)
}

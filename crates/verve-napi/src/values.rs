//! Node-API P0 value primitives, handle scopes, numbers, strings (UTF-8 / Latin-1 / UTF-16),
//! type checks, coercions, equality, `instanceof`, and runtime version queries.

use std::ffi::{c_char, c_void};

use boa_engine::string::JsStrVariant;
use boa_engine::{Context, JsString, JsValue, JsVariant};

use crate::env::{napi_entry, napi_entry_basic, napi_entry_no_cx, read_c_bytes, write_out};
use crate::sys::{
    NAPI_AUTO_LENGTH, NAPI_VERSION, napi_bigint, napi_boolean, napi_boolean_expected, napi_env,
    napi_escapable_handle_scope, napi_external, napi_function, napi_handle_scope, napi_invalid_arg,
    napi_node_version, napi_null, napi_number, napi_number_expected, napi_object, napi_ok,
    napi_status, napi_string, napi_string_expected, napi_symbol, napi_undefined, napi_value,
    napi_valuetype,
};

struct SyncNodeVersion(napi_node_version);

// SAFETY: `napi_node_version::release` points to a `'static` NUL-terminated string literal.
unsafe impl Sync for SyncNodeVersion {}

static NODE_VERSION: SyncNodeVersion = SyncNodeVersion(napi_node_version {
    major: 22,
    minor: 20,
    patch: 0,
    release: c"node".as_ptr(),
});

// ─── Version & Handle Scopes ────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_version(env: napi_env, result: *mut u32) -> napi_status {
    napi_entry_basic(env, |_| {
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, NAPI_VERSION) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_node_version(
    env: napi_env,
    version: *mut *const napi_node_version,
) -> napi_status {
    napi_entry_basic(env, |_| {
        // SAFETY: `NODE_VERSION` has `'static` lifetime; `write_out` checks null.
        unsafe { write_out(version, &raw const NODE_VERSION.0) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_handle_scope(
    env: napi_env,
    result: *mut napi_handle_scope,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let token = e.open_scope(false);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, token as napi_handle_scope) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_handle_scope(
    env: napi_env,
    scope: napi_handle_scope,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if scope.is_null() {
            return napi_invalid_arg;
        }
        e.close_scope(scope as usize)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_open_escapable_handle_scope(
    env: napi_env,
    result: *mut napi_escapable_handle_scope,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let token = e.open_scope(true);
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, token as napi_escapable_handle_scope) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_close_escapable_handle_scope(
    env: napi_env,
    scope: napi_escapable_handle_scope,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if scope.is_null() {
            return napi_invalid_arg;
        }
        e.close_scope(scope as usize)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_escape_handle(
    env: napi_env,
    scope: napi_escapable_handle_scope,
    escapee: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if scope.is_null() || result.is_null() {
            return napi_invalid_arg;
        }
        let Some(val) = e.read_value(escapee) else {
            return napi_invalid_arg;
        };
        match e.escape_handle(scope as usize, val) {
            Ok(escaped) => {
                // SAFETY: checked non-null above.
                unsafe { *result = escaped };
                napi_ok
            }
            Err(status) => status,
        }
    })
}

// ─── Singletons & Booleans ──────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_undefined(env: napi_env, result: *mut napi_value) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::undefined());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_null(env: napi_env, result: *mut napi_value) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::null());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_global(env: napi_env, result: *mut napi_value) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let v = e.alloc_value(cx.global_object().into());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_boolean(
    env: napi_env,
    value: bool,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::from(value));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bool(
    env: napi_env,
    value: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // Node checks `result` (`CHECK_ARG`) before the value's type.
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(b) = val.as_boolean() else {
            return e.set_last_error(napi_boolean_expected);
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, b) }
    })
}

// ─── Numbers ────────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int32(
    env: napi_env,
    value: i32,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::from(value));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_uint32(
    env: napi_env,
    value: u32,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::from(value));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_int64(
    env: napi_env,
    value: i64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::from(value as f64));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_double(
    env: napi_env,
    value: f64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let v = e.alloc_value(JsValue::from(value));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, v) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_double(
    env: napi_env,
    value: napi_value,
    result: *mut f64,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // Node checks `result` (`CHECK_ARG`) before the value's type.
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(n) = val.as_number() else {
            return e.set_last_error(napi_number_expected);
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, n) }
    })
}

fn to_int32_trunc(n: f64) -> i32 {
    if !n.is_finite() || n == 0.0 {
        return 0;
    }
    let int = n.trunc().rem_euclid(4_294_967_296.0);
    (int as u32) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int32(
    env: napi_env,
    value: napi_value,
    result: *mut i32,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // Node checks `result` (`CHECK_ARG`) before the value's type.
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(n) = val.as_number() else {
            return e.set_last_error(napi_number_expected);
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, to_int32_trunc(n)) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_uint32(
    env: napi_env,
    value: napi_value,
    result: *mut u32,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // Node checks `result` (`CHECK_ARG`) before the value's type.
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(n) = val.as_number() else {
            return e.set_last_error(napi_number_expected);
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, to_int32_trunc(n) as u32) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_int64(
    env: napi_env,
    value: napi_value,
    result: *mut i64,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // Node checks `result` (`CHECK_ARG`) before the value's type.
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(n) = val.as_number() else {
            return e.set_last_error(napi_number_expected);
        };
        // V8's `IntegerValue` saturates; Node answers 0 for every non-finite value, as
        // `napi_get_value_int32` does.
        let out = if !n.is_finite() {
            0
        } else if n >= i64::MAX as f64 {
            i64::MAX
        } else if n <= i64::MIN as f64 {
            i64::MIN
        } else {
            n.trunc() as i64
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, out) }
    })
}

// ─── Strings (UTF-8, Latin-1, UTF-16) ───────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf8(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        // SAFETY: `read_c_bytes` enforces length / NUL termination contract.
        let Some(bytes) = (unsafe { read_c_bytes(str_ptr, length) }) else {
            return napi_invalid_arg;
        };
        let s = String::from_utf8_lossy(bytes);
        let handle = e.alloc_value(JsValue::from(JsString::from(s.as_ref())));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_latin1(
    env: napi_env,
    str_ptr: *const c_char,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        // SAFETY: `read_c_bytes` enforces length / NUL termination contract.
        let Some(bytes) = (unsafe { read_c_bytes(str_ptr, length) }) else {
            return napi_invalid_arg;
        };
        let s: String = bytes.iter().map(|&b| char::from(b)).collect();
        let handle = e.alloc_value(JsValue::from(JsString::from(s.as_str())));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_string_utf16(
    env: napi_env,
    str_ptr: *const u16,
    length: usize,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let slice: &[u16] = if str_ptr.is_null() {
            if length == 0 {
                &[]
            } else {
                return napi_invalid_arg;
            }
        } else if length == NAPI_AUTO_LENGTH {
            let mut n = 0usize;
            // SAFETY: NUL-terminated UTF-16 string per N-API contract.
            while unsafe { *str_ptr.add(n) } != 0 {
                n += 1;
            }
            // SAFETY: `n` code units were validated readable above.
            unsafe { std::slice::from_raw_parts(str_ptr, n) }
        } else if length > i32::MAX as usize {
            return napi_invalid_arg;
        } else {
            // SAFETY: caller guaranteed `length` UTF-16 code units.
            unsafe { std::slice::from_raw_parts(str_ptr, length) }
        };
        let handle = e.alloc_value(JsValue::from(JsString::from(slice)));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf8(
    env: napi_env,
    value: napi_value,
    buf: *mut c_char,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(js_str) = val.as_string() else {
            return e.set_last_error(napi_string_expected);
        };
        let utf8 = js_str.to_std_string_lossy();
        let bytes = utf8.as_bytes();
        if buf.is_null() {
            // SAFETY: `write_out` checks null before writing.
            return unsafe { write_out(result, bytes.len()) };
        }
        let mut copy_len = if bufsize == 0 {
            0
        } else {
            bytes.len().min(bufsize - 1)
        };
        // Never split a multi-byte UTF-8 sequence when truncating to `bufsize - 1`.
        while copy_len > 0 && !utf8.is_char_boundary(copy_len) {
            copy_len -= 1;
        }
        if bufsize > 0 {
            // SAFETY: caller guaranteed `buf` has capacity `bufsize`.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), copy_len);
                *buf.add(copy_len) = 0;
            }
        }
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = copy_len };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_latin1(
    env: napi_env,
    value: napi_value,
    buf: *mut c_char,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(js_str) = val.as_string() else {
            return e.set_last_error(napi_string_expected);
        };
        let latin1: Vec<u8> = match js_str.as_str().variant() {
            JsStrVariant::Latin1(s) => s.to_vec(),
            JsStrVariant::Utf16(u) => u.iter().map(|&c| (c & 0xff) as u8).collect(),
        };
        if buf.is_null() {
            // SAFETY: `write_out` checks null before writing.
            return unsafe { write_out(result, latin1.len()) };
        }
        let copy_len = if bufsize == 0 {
            0
        } else {
            latin1.len().min(bufsize - 1)
        };
        if bufsize > 0 {
            // SAFETY: caller guaranteed `buf` has capacity `bufsize`.
            unsafe {
                std::ptr::copy_nonoverlapping(latin1.as_ptr(), buf.cast::<u8>(), copy_len);
                *buf.add(copy_len) = 0;
            }
        }
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = copy_len };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_string_utf16(
    env: napi_env,
    value: napi_value,
    buf: *mut u16,
    bufsize: usize,
    result: *mut usize,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(js_str) = val.as_string() else {
            return e.set_last_error(napi_string_expected);
        };
        let units: Vec<u16> = js_str.iter().collect();
        if buf.is_null() {
            // SAFETY: `write_out` checks null before writing.
            return unsafe { write_out(result, units.len()) };
        }
        let copy_len = if bufsize == 0 {
            0
        } else {
            units.len().min(bufsize - 1)
        };
        if bufsize > 0 {
            // SAFETY: caller guaranteed `buf` has capacity `bufsize` u16 elements.
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), buf, copy_len);
                *buf.add(copy_len) = 0;
            }
        }
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = copy_len };
        }
        napi_ok
    })
}

// ─── Typeof, Coercions, Equality, instanceof ────────────────────────────────────────────────

pub(crate) fn value_typeof(val: &JsValue) -> napi_valuetype {
    match val.variant() {
        JsVariant::Undefined => napi_undefined,
        JsVariant::Null => napi_null,
        JsVariant::Boolean(_) => napi_boolean,
        JsVariant::Integer32(_) | JsVariant::Float64(_) => napi_number,
        JsVariant::String(_) => napi_string,
        JsVariant::Symbol(_) => napi_symbol,
        JsVariant::BigInt(_) => napi_bigint,
        JsVariant::Object(obj) => {
            if obj.is_callable() {
                napi_function
            } else if crate::objects_ext::is_external_object(&obj) {
                napi_external
            } else {
                napi_object
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_typeof(
    env: napi_env,
    value: napi_value,
    result: *mut napi_valuetype,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, value_typeof(&val)) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_bool(
    env: napi_env,
    value: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, _| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let handle = e.alloc_value(JsValue::from(val.to_boolean()));
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_number(
    env: napi_env,
    value: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        match val.to_number(cx) {
            Ok(n) => {
                let handle = e.alloc_value(JsValue::from(n));
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_object(
    env: napi_env,
    value: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        match val.to_object(cx) {
            Ok(obj) => {
                let handle = e.alloc_value(obj.into());
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_coerce_to_string(
    env: napi_env,
    value: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        match val.to_string(cx) {
            Ok(s) => {
                let handle = e.alloc_value(s.into());
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_strict_equals(
    env: napi_env,
    lhs: napi_value,
    rhs: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let (Some(a), Some(b)) = (e.read_value(lhs), e.read_value(rhs)) else {
            return napi_invalid_arg;
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, a.strict_equals(&b)) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_instanceof(
    env: napi_env,
    object: napi_value,
    constructor: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let (Some(obj), Some(ctor)) = (e.read_value(object), e.read_value(constructor)) else {
            return napi_invalid_arg;
        };
        match obj.instance_of(&ctor, cx) {
            Ok(is_inst) => {
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, is_inst) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

/// Converts a C string pointer (nullable) into a `JsString` for internal use.
pub(crate) unsafe fn c_utf8_to_js_string(ptr: *const c_char, len: usize) -> Option<JsString> {
    // SAFETY: forwarded to `read_c_bytes`.
    let bytes = unsafe { read_c_bytes(ptr, len) }?;
    Some(JsString::from(String::from_utf8_lossy(bytes).as_ref()))
}

#[allow(dead_code)]
fn _unused(_: &mut Context, _: *mut c_void) {}

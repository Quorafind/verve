//! Node-API Stage B object model extensions: `napi_wrap`/`unwrap`/`remove_wrap`, strong/weak
//! references, external values, finalizers, instance data, 128-bit type tags, Promises/Deferreds,
//! Dates, Symbols, and arbitrary-precision BigInts.

use std::ffi::{c_int, c_void};
use std::ptr::null_mut;

use boa_engine::object::builtins::{JsDate, JsPromise};
use boa_engine::{JsBigInt, JsData, JsNativeError, JsObject, JsSymbol, JsValue};
use boa_gc::{Finalize, Trace};

use crate::env::{
    NapiEnv, RefSlot, TypeTagEntry, WrapEntry, napi_entry, napi_entry_basic, napi_entry_no_cx,
    write_out,
};
use crate::objects::expect_object;
use crate::sys::{
    napi_bigint_expected, napi_date_expected, napi_deferred, napi_env, napi_finalize,
    napi_generic_failure, napi_invalid_arg, napi_ok, napi_ref, napi_status, napi_string_expected,
    napi_type_tag, napi_value,
};

// ─── External Values ────────────────────────────────────────────────────────────────────────

/// Native storage backing a `napi_external` JS object.
#[derive(Trace, Finalize, JsData)]
pub(crate) struct ExternalData {
    #[unsafe_ignore_trace]
    pub(crate) data: *mut c_void,
}

/// Returns `true` when `obj` was created by `napi_create_external`.
pub(crate) fn is_external_object(obj: &JsObject) -> bool {
    obj.downcast_ref::<ExternalData>().is_some()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external(
    env: napi_env,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let obj = JsObject::from_proto_and_data_in(None, ExternalData { data }, cx.heap_mut());
        if finalize_cb.is_some() {
            e.register_finalizer(&obj, data, finalize_hint, finalize_cb, true);
        }
        let handle = e.alloc_value(obj.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_external(
    env: napi_env,
    value: napi_value,
    result: *mut *mut c_void,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return napi_invalid_arg;
        };
        let Some(ext) = obj.downcast_ref::<ExternalData>() else {
            return napi_invalid_arg;
        };
        let ptr = ext.data;
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, ptr) }
    })
}

// ─── Wrap / Unwrap / Remove Wrap & Finalizers ───────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_wrap(
    env: napi_env,
    js_object: napi_value,
    native_object: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_ref,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let id = NapiEnv::object_id(&obj);
        {
            let wraps = e.wraps.borrow();
            if let Some(bucket) = wraps.get(&id)
                && bucket.iter().any(|existing| {
                    existing
                        .weak
                        .upgrade()
                        .is_some_and(|w| JsObject::equals(&w, &obj))
                })
            {
                return napi_invalid_arg;
            }
        }
        let finalizer_id = finalize_cb
            .is_some()
            .then(|| e.register_finalizer(&obj, native_object, finalize_hint, finalize_cb, true));
        let mut wraps = e.wraps.borrow_mut();
        let bucket = wraps.entry(id).or_default();
        bucket.retain(|entry| entry.weak.upgrade().is_some());
        bucket.push(WrapEntry {
            weak: obj.downgrade(),
            data: native_object,
            finalizer_id,
        });
        if !result.is_null() {
            let r = e.create_ref(obj.into(), 0);
            // SAFETY: checked non-null.
            unsafe { *result = r };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_unwrap(
    env: napi_env,
    js_object: napi_value,
    result: *mut *mut c_void,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let id = NapiEnv::object_id(&obj);
        let found = e.wraps.borrow().get(&id).and_then(|bucket| {
            bucket.iter().find_map(|entry| {
                entry
                    .weak
                    .upgrade()
                    .filter(|w| JsObject::equals(w, &obj))
                    .map(|_| entry.data)
            })
        });
        let Some(ptr) = found else {
            return napi_invalid_arg;
        };
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, ptr) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_remove_wrap(
    env: napi_env,
    js_object: napi_value,
    result: *mut *mut c_void,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let id = NapiEnv::object_id(&obj);
        let removed = {
            let mut wraps = e.wraps.borrow_mut();
            let mut removed = None;
            let mut empty = false;
            if let Some(bucket) = wraps.get_mut(&id) {
                if let Some(pos) = bucket.iter().position(|entry| {
                    entry
                        .weak
                        .upgrade()
                        .is_some_and(|w| JsObject::equals(&w, &obj))
                }) {
                    removed = Some(bucket.swap_remove(pos));
                }
                empty = bucket.is_empty();
            }
            if empty {
                wraps.remove(&id);
            }
            removed
        };
        let Some(entry) = removed else {
            return napi_invalid_arg;
        };
        if let Some(fin_id) = entry.finalizer_id {
            e.cancel_finalizer(fin_id);
        }
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = entry.data };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_add_finalizer(
    env: napi_env,
    js_object: napi_value,
    finalize_data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_ref,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if finalize_cb.is_none() {
            return napi_invalid_arg;
        }
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        e.register_finalizer(&obj, finalize_data, finalize_hint, finalize_cb, true);
        if !result.is_null() {
            let r = e.create_ref(obj.into(), 0);
            // SAFETY: checked non-null.
            unsafe { *result = r };
        }
        napi_ok
    })
}

// ─── References ─────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_reference(
    env: napi_env,
    value: napi_value,
    initial_refcount: u32,
    result: *mut napi_ref,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        if result.is_null() {
            return napi_invalid_arg;
        }
        // A module built for an API version below 10 may only refer to objects, functions and
        // symbols, as in Node.
        if e.api_version < 10 && !val.is_object() && !val.is_symbol() {
            return napi_invalid_arg;
        }
        let r = e.create_ref(val, initial_refcount);
        // SAFETY: checked non-null.
        unsafe { *result = r };
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_reference(env: napi_env, r#ref: napi_ref) -> napi_status {
    napi_entry_basic(env, |e| {
        let id = r#ref as usize;
        if id == 0 {
            return napi_invalid_arg;
        }
        e.refs.borrow_mut().remove(&id);
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_ref(
    env: napi_env,
    r#ref: napi_ref,
    result: *mut u32,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let id = r#ref as usize;
        let mut refs = e.refs.borrow_mut();
        let Some(slot) = refs.get_mut(&id) else {
            return napi_invalid_arg;
        };
        let new_count = match slot {
            RefSlot::Strong { count, .. } => {
                *count = count.saturating_add(1);
                *count
            }
            RefSlot::Weak(weak) => {
                if let Some(value) = weak.upgrade() {
                    *slot = RefSlot::Strong { value, count: 1 };
                    1
                } else {
                    *slot = RefSlot::Dead;
                    0
                }
            }
            RefSlot::Dead => 0,
        };
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = new_count };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reference_unref(
    env: napi_env,
    r#ref: napi_ref,
    result: *mut u32,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let id = r#ref as usize;
        let mut refs = e.refs.borrow_mut();
        let Some(slot) = refs.get_mut(&id) else {
            return napi_invalid_arg;
        };
        let new_count = match slot {
            RefSlot::Strong { value, count } => {
                if *count == 0 {
                    return napi_generic_failure;
                }
                *count -= 1;
                let next = *count;
                if next == 0 {
                    *slot = RefSlot::weak(value);
                }
                next
            }
            RefSlot::Weak(_) | RefSlot::Dead => return napi_generic_failure,
        };
        if !result.is_null() {
            // SAFETY: checked non-null.
            unsafe { *result = new_count };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_reference_value(
    env: napi_env,
    r#ref: napi_ref,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let id = r#ref as usize;
        let val = {
            let mut refs = e.refs.borrow_mut();
            let Some(slot) = refs.get_mut(&id) else {
                return napi_invalid_arg;
            };
            match slot {
                RefSlot::Strong { value, .. } => Some(value.clone()),
                RefSlot::Weak(weak) => {
                    let value = weak.upgrade();
                    if value.is_none() {
                        *slot = RefSlot::Dead;
                    }
                    value
                }
                RefSlot::Dead => None,
            }
        };
        let handle = match val {
            Some(v) => e.alloc_value(v),
            None => null_mut(),
        };
        // SAFETY: checked non-null.
        unsafe { *result = handle };
        napi_ok
    })
}

// ─── Instance Data & Type Tags ──────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_instance_data(
    env: napi_env,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        // The old data's finalizer is dropped, never called: Node's contract ("not finalize any
        // old data there may be"), and an addon that replaces its data frees the old block itself.
        e.instance_data.set((data, finalize_hint, finalize_cb));
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_instance_data(
    env: napi_env,
    data: *mut *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let (ptr, _, _) = e.instance_data.get();
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(data, ptr) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_type_tag_object(
    env: napi_env,
    js_object: napi_value,
    type_tag: *const napi_type_tag,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if type_tag.is_null() {
            return napi_invalid_arg;
        }
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let id = NapiEnv::object_id(&obj);
        let mut tags = e.type_tags.borrow_mut();
        let bucket = tags.entry(id).or_default();
        bucket.retain(|entry| entry.weak.upgrade().is_some());
        if bucket.iter().any(|existing| {
            existing
                .weak
                .upgrade()
                .is_some_and(|w| JsObject::equals(&w, &obj))
        }) {
            return napi_invalid_arg;
        }
        // SAFETY: checked non-null; `napi_type_tag` is `Copy`.
        let tag = unsafe { *type_tag };
        bucket.push(TypeTagEntry {
            weak: obj.downgrade(),
            tag,
        });
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_check_object_type_tag(
    env: napi_env,
    js_object: napi_value,
    type_tag: *const napi_type_tag,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if type_tag.is_null() {
            return napi_invalid_arg;
        }
        let Ok(obj) = expect_object(e, js_object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        // SAFETY: checked non-null.
        let want = unsafe { *type_tag };
        let id = NapiEnv::object_id(&obj);
        let matched = e.type_tags.borrow().get(&id).is_some_and(|bucket| {
            bucket.iter().any(|entry| {
                entry
                    .weak
                    .upgrade()
                    .is_some_and(|w| JsObject::equals(&w, &obj))
                    && entry.tag == want
            })
        });
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, matched) }
    })
}

// ─── Promises ───────────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_promise(
    env: napi_env,
    deferred: *mut napi_deferred,
    promise: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if deferred.is_null() || promise.is_null() {
            return napi_invalid_arg;
        }
        let (js_promise, resolvers) = JsPromise::new_pending(cx);
        let id = e.next_deferred_id.get();
        e.next_deferred_id.set(id.wrapping_add(1).max(1));
        e.deferreds.borrow_mut().insert(id, resolvers);
        let handle = e.alloc_value(js_promise.into());
        // SAFETY: both pointers checked non-null.
        unsafe {
            *deferred = id as napi_deferred;
            *promise = handle;
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_resolve_deferred(
    env: napi_env,
    deferred: napi_deferred,
    resolution: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(resolution) else {
            return napi_invalid_arg;
        };
        let id = deferred as usize;
        let Some(resolvers) = e.deferreds.borrow_mut().remove(&id) else {
            return napi_invalid_arg;
        };
        match resolvers.resolve.call(&JsValue::undefined(), &[val], cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_reject_deferred(
    env: napi_env,
    deferred: napi_deferred,
    rejection: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(rejection) else {
            return napi_invalid_arg;
        };
        let id = deferred as usize;
        let Some(resolvers) = e.deferreds.borrow_mut().remove(&id) else {
            return napi_invalid_arg;
        };
        match resolvers.reject.call(&JsValue::undefined(), &[val], cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_promise(
    env: napi_env,
    value: napi_value,
    is_promise: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let ok = val
            .as_object()
            .is_some_and(|o| JsPromise::from_object(o).is_ok());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(is_promise, ok) }
    })
}

// ─── Date & Symbol ──────────────────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_date(
    env: napi_env,
    time: f64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let date = JsDate::new(cx);
        if let Err(err) = date.set_time(time, cx) {
            return e.catch_js_error(err, cx);
        }
        let handle = e.alloc_value(date.into());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_date(
    env: napi_env,
    value: napi_value,
    is_date: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let ok = val
            .as_object()
            .is_some_and(|o| JsDate::from_object(o).is_ok());
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(is_date, ok) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_date_value(
    env: napi_env,
    value: napi_value,
    result: *mut f64,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(obj) = val.as_object() else {
            return e.set_last_error(napi_date_expected);
        };
        let Ok(date) = JsDate::from_object(obj) else {
            return e.set_last_error(napi_date_expected);
        };
        match date.get_time(cx) {
            Ok(v) => {
                let n = v.as_number().unwrap_or(f64::NAN);
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, n) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_symbol(
    env: napi_env,
    description: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, _cx| {
        let desc = if description.is_null() {
            None
        } else {
            let Some(v) = e.read_value(description) else {
                return napi_invalid_arg;
            };
            if v.is_undefined() {
                None
            } else if let Some(s) = v.as_string() {
                Some(s)
            } else {
                return e.set_last_error(napi_string_expected);
            }
        };
        let Some(sym) = JsSymbol::new(desc) else {
            return napi_generic_failure;
        };
        let handle = e.alloc_value(JsValue::from(sym));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

// ─── BigInt ─────────────────────────────────────────────────────────────────────────────────

fn bigint_to_sign_and_words(bi: &JsBigInt) -> (c_int, Vec<u64>) {
    let hex = bi.to_string_radix(16);
    let (sign, mag) = match hex.strip_prefix('-') {
        Some(rest) => (1, rest),
        None => (0, hex.as_str()),
    };
    if mag == "0" {
        return (0, Vec::new());
    }
    let mut words = Vec::with_capacity(mag.len().div_ceil(16));
    let mut end = mag.len();
    while end > 0 {
        let start = end.saturating_sub(16);
        let word = u64::from_str_radix(&mag[start..end], 16).unwrap_or(0);
        words.push(word);
        end = start;
    }
    (sign, words)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_int64(
    env: napi_env,
    value: i64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let handle = e.alloc_value(JsValue::from(JsBigInt::from(value)));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_uint64(
    env: napi_env,
    value: u64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let handle = e.alloc_value(JsValue::from(JsBigInt::from(value)));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

/// The most 64-bit words a BigInt may have: V8's `BigInt::kMaxLength` on a 64-bit target
/// (`kMaxLengthBits`, 2^30 bits).
const BIGINT_MAX_WORDS: usize = (1 << 30) / 64;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_bigint_words(
    env: napi_env,
    sign_bit: c_int,
    word_count: usize,
    words: *const u64,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if words.is_null() || result.is_null() || word_count > i32::MAX as usize {
            return napi_invalid_arg;
        }
        // V8 refuses a BigInt over `BigInt::kMaxLength` words before reading any of them.
        if word_count > BIGINT_MAX_WORDS {
            let err = JsNativeError::range().with_message("Maximum BigInt size exceeded");
            return e.catch_js_error(err.into(), cx);
        }
        let slice = if word_count == 0 {
            &[]
        } else {
            // SAFETY: caller guarantees `words` has `word_count` readable `u64` entries.
            unsafe { std::slice::from_raw_parts(words, word_count) }
        };
        let mut high = slice.len();
        while high > 0 && slice[high - 1] == 0 {
            high -= 1;
        }
        let bi = if high == 0 {
            JsBigInt::zero()
        } else {
            use std::fmt::Write;
            let mut hex = String::with_capacity(high * 16 + 1);
            if sign_bit != 0 {
                hex.push('-');
            }
            for (idx, &w) in slice[..high].iter().rev().enumerate() {
                if idx == 0 {
                    let _ = write!(&mut hex, "{w:x}");
                } else {
                    let _ = write!(&mut hex, "{w:016x}");
                }
            }
            match JsBigInt::from_string_radix(&hex, 16) {
                Some(b) => b,
                None => return napi_generic_failure,
            }
        };
        let handle = e.alloc_value(JsValue::from(bi));
        // SAFETY: `write_out` checks null before writing.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_int64(
    env: napi_env,
    value: napi_value,
    result: *mut i64,
    lossless: *mut bool,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if result.is_null() || lossless.is_null() {
            return napi_invalid_arg;
        }
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(bi) = val.as_bigint() else {
            return e.set_last_error(napi_bigint_expected);
        };
        let (sign, words) = bigint_to_sign_and_words(&bi);
        let low = words.first().copied().unwrap_or(0);
        let (out, is_lossless) = if sign == 0 {
            (low as i64, words.len() <= 1 && low <= i64::MAX as u64)
        } else {
            let neg = (0u64.wrapping_sub(low)) as i64;
            let fits = words.len() <= 1 && low <= (i64::MAX as u64) + 1;
            (neg, fits)
        };
        // SAFETY: both pointers checked non-null.
        unsafe {
            *result = out;
            *lossless = is_lossless;
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_uint64(
    env: napi_env,
    value: napi_value,
    result: *mut u64,
    lossless: *mut bool,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if result.is_null() || lossless.is_null() {
            return napi_invalid_arg;
        }
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(bi) = val.as_bigint() else {
            return e.set_last_error(napi_bigint_expected);
        };
        let (sign, words) = bigint_to_sign_and_words(&bi);
        let low = words.first().copied().unwrap_or(0);
        let out = if sign == 0 {
            low
        } else {
            0u64.wrapping_sub(low)
        };
        let is_lossless = sign == 0 && words.len() <= 1;
        // SAFETY: both pointers checked non-null.
        unsafe {
            *result = out;
            *lossless = is_lossless;
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_value_bigint_words(
    env: napi_env,
    value: napi_value,
    sign_bit: *mut c_int,
    word_count: *mut usize,
    words: *mut u64,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        if word_count.is_null() {
            return napi_invalid_arg;
        }
        let Some(val) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        let Some(bi) = val.as_bigint() else {
            return e.set_last_error(napi_bigint_expected);
        };
        let (sign, mag_words) = bigint_to_sign_and_words(&bi);
        if !sign_bit.is_null() {
            // SAFETY: checked non-null.
            unsafe { *sign_bit = sign };
        }
        // SAFETY: `word_count` checked non-null.
        let cap = unsafe { *word_count };
        if !words.is_null() {
            let copy_n = cap.min(mag_words.len());
            // SAFETY: caller guarantees `words` can hold `cap` u64 words.
            unsafe {
                std::ptr::copy_nonoverlapping(mag_words.as_ptr(), words, copy_n);
            }
        }
        // SAFETY: checked non-null.
        unsafe { *word_count = mag_words.len() };
        napi_ok
    })
}

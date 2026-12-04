//! Node-API functions, callback invocation, `napi_get_cb_info`, `napi_get_new_target`,
//! `napi_new_instance`, `napi_define_class`, and `napi_run_script`.

use std::ffi::{c_char, c_void};

use boa_engine::heap::HeapObj;
use boa_engine::object::builtins::JsProxy;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::PropertyDescriptor;
use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string,
};
use boa_gc::{Finalize, Trace};

use crate::env::{
    CallbackFrame, NapiEnv, napi_entry, napi_entry_basic, napi_entry_no_cx, write_out,
};
use crate::objects::apply_descriptor;
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_callback, napi_callback_info, napi_env, napi_function_expected,
    napi_invalid_arg, napi_ok, napi_property_descriptor, napi_static, napi_status, napi_value,
};
use crate::values::c_utf8_to_js_string;

/// GC-traced capture holding raw N-API callback pointers (no GC references inside).
#[derive(Clone, Copy)]
struct CallbackCapture {
    env: *mut NapiEnv,
    cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
    data: *mut c_void,
}

impl Finalize for CallbackCapture {}
// SAFETY: `CallbackCapture` holds only raw non-GC pointers to `NapiEnv`, C code, and user data.
unsafe impl Trace for CallbackCapture {
    boa_gc::empty_trace!();
}

fn invoke_napi_callback(
    cap: CallbackCapture,
    this: JsValue,
    args: Vec<JsValue>,
    new_target: JsValue,
    cx: &mut Context,
) -> JsResult<JsValue> {
    // SAFETY: `cap.env` is owned by the live `NapiState` for the duration of this `Context`.
    let env_ref = unsafe { &*cap.env };
    env_ref.enter_context(cx, |e| {
        let frame_idx = {
            let mut stack = e.callbacks.borrow_mut();
            stack.push(CallbackFrame {
                this,
                args,
                new_target,
                data: cap.data,
            });
            stack.len()
        };
        let info = frame_idx as napi_callback_info;
        // SAFETY: invoking addon callback with live `env` and active `info` frame.
        let (ret, exc) = e.call_into_module(|| unsafe { (cap.cb)(cap.env, info) });
        let _ = e.callbacks.borrow_mut().pop();
        if let Some(exc) = exc {
            return Err(JsError::from_opaque(exc));
        }
        match ret {
            Some(handle) => Ok(e.read_value(handle).unwrap_or_else(JsValue::undefined)),
            None => Err(boa_engine::JsNativeError::error()
                .with_message("Native addon callback panicked")
                .into()),
        }
    })
}

/// Creates a JS function backed by a N-API callback, wrapped in a `JsProxy` so `apply` vs
/// `construct` accurately populates `new.target` and allocates fresh instances on `new`.
fn build_proxy_handler(
    cap: CallbackCapture,
    default_proto: JsObject,
    cx: &mut Context,
) -> JsResult<JsObject> {
    let apply_trap = NativeFunction::from_copy_closure_with_captures(
        |_handler, trap_args, cap: &CallbackCapture, cx| {
            let receiver = trap_args.get(1).cloned().unwrap_or_else(JsValue::undefined);
            let call_args = extract_arg_array(trap_args.get(2), cx)?;
            invoke_napi_callback(*cap, receiver, call_args, JsValue::undefined(), cx)
        },
        cap,
    );
    let construct_trap = NativeFunction::from_copy_closure_with_captures(
        |_handler, trap_args, (cap, default_proto): &(CallbackCapture, HeapObj), cx| {
            let call_args = extract_arg_array(trap_args.get(1), cx)?;
            let new_target = trap_args.get(2).cloned().unwrap_or_else(JsValue::undefined);
            let inst_proto = new_target
                .as_object()
                .and_then(|nt| nt.get(js_string!("prototype"), cx).ok())
                .and_then(|v| v.as_object())
                .unwrap_or_else(|| default_proto.to_js_object());
            let instance = JsObject::from_proto_and_data_in(Some(inst_proto), (), cx.heap_mut());
            let res =
                invoke_napi_callback(*cap, instance.clone().into(), call_args, new_target, cx)?;
            if res.is_object() {
                Ok(res)
            } else {
                Ok(instance.into())
            }
        },
        (cap, HeapObj::from_js_object(default_proto)),
    );
    let realm = cx.realm().clone();
    let apply_fn: JsObject = FunctionObjectBuilder::new(&realm, apply_trap)
        .name(js_string!("apply"))
        .length(3)
        .build_in(cx.heap_mut())
        .into();
    let construct_fn: JsObject = FunctionObjectBuilder::new(&realm, construct_trap)
        .name(js_string!("construct"))
        .length(3)
        .build_in(cx.heap_mut())
        .into();
    let handler = JsObject::with_null_proto_in(cx.heap_mut());
    handler.set(js_string!("apply"), apply_fn, false, cx)?;
    handler.set(js_string!("construct"), construct_fn, false, cx)?;
    Ok(handler)
}

pub(crate) fn make_callback_function(
    e: &NapiEnv,
    name: &str,
    cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
    data: *mut c_void,
    cx: &mut Context,
) -> JsResult<JsObject> {
    let cap = CallbackCapture {
        env: std::ptr::from_ref(e).cast_mut(),
        cb,
        data,
    };
    let obj_proto = cx.intrinsics().constructors().object().prototype();
    let proto = JsObject::with_object_proto_in(obj_proto, cx.heap_mut());
    let realm = cx.realm().clone();
    let target: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |this, args, cap: &CallbackCapture, cx| {
                invoke_napi_callback(*cap, this.clone(), args.to_vec(), JsValue::undefined(), cx)
            },
            cap,
        ),
    )
    .name(JsString::from(name))
    .constructor(true)
    .build_in(cx.heap_mut())
    .into();
    target.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(proto.clone())
            .writable(true)
            .enumerable(false)
            .configurable(false),
        cx,
    )?;

    let handler = build_proxy_handler(cap, proto.clone(), cx)?;
    let proxy: JsObject =
        JsProxy::from_target_and_handler_in(target, handler, cx.heap_mut()).into();
    proto.define_property_or_throw(
        js_string!("constructor"),
        PropertyDescriptor::builder()
            .value(proxy.clone())
            .writable(true)
            .enumerable(false)
            .configurable(true),
        cx,
    )?;
    Ok(proxy)
}

fn extract_arg_array(val: Option<&JsValue>, cx: &mut Context) -> JsResult<Vec<JsValue>> {
    let Some(obj) = val.and_then(JsValue::as_object) else {
        return Ok(Vec::new());
    };
    let len = obj.get(js_string!("length"), cx)?.to_length(cx)? as usize;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(obj.get(i, cx)?);
    }
    Ok(out)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_function(
    env: napi_env,
    utf8name: *const c_char,
    length: usize,
    cb: napi_callback,
    data: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(callback) = cb else {
            return napi_invalid_arg;
        };
        let name = if utf8name.is_null() {
            String::new()
        } else {
            // SAFETY: caller provided a valid UTF-8 string or NAPI_AUTO_LENGTH C string.
            unsafe { c_utf8_to_js_string(utf8name, length) }
                .map(|s| s.to_std_string_lossy())
                .unwrap_or_default()
        };
        match make_callback_function(e, &name, callback, data, cx) {
            Ok(fun) => {
                let handle = e.alloc_value(fun.into());
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_call_function(
    env: napi_env,
    recv: napi_value,
    func: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if argc > 0 && argv.is_null() {
            return napi_invalid_arg;
        }
        let Some(receiver) = e.read_value(recv) else {
            return napi_invalid_arg;
        };
        let Some(func_val) = e.read_value(func) else {
            return napi_invalid_arg;
        };
        let Some(callable) = func_val.as_object().filter(JsObject::is_callable) else {
            return e.set_last_error(napi_function_expected);
        };
        let mut js_args = Vec::with_capacity(argc);
        if argc > 0 {
            // SAFETY: caller guaranteed `argc` handles in `argv`.
            let slice = unsafe { std::slice::from_raw_parts(argv, argc) };
            for &h in slice {
                js_args.push(e.read_value(h).unwrap_or_else(JsValue::undefined));
            }
        }
        match callable.call(&receiver, &js_args, cx) {
            Ok(val) => {
                if !result.is_null() {
                    let handle = e.alloc_value(val);
                    // SAFETY: checked non-null.
                    unsafe { *result = handle };
                }
                napi_ok
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_cb_info(
    env: napi_env,
    cbinfo: napi_callback_info,
    argc: *mut usize,
    argv: *mut napi_value,
    this_arg: *mut napi_value,
    data: *mut *mut c_void,
) -> napi_status {
    napi_entry_basic(env, |e| {
        let idx = cbinfo as usize;
        if idx == 0 {
            return napi_invalid_arg;
        }
        let (this_val, args_vec, user_data) = {
            let stack = e.callbacks.borrow();
            let Some(frame) = stack.get(idx - 1) else {
                return napi_invalid_arg;
            };
            (frame.this.clone(), frame.args.clone(), frame.data)
        };
        if !argc.is_null() {
            // SAFETY: `argc` is a valid in/out pointer per N-API spec.
            let requested = unsafe { *argc };
            if !argv.is_null() {
                for i in 0..requested {
                    let v = args_vec.get(i).cloned().unwrap_or_else(JsValue::undefined);
                    let handle = e.alloc_value(v);
                    // SAFETY: caller allocated `requested` slots in `argv`.
                    unsafe { *argv.add(i) = handle };
                }
            }
            // SAFETY: `argc` is non-null.
            unsafe { *argc = args_vec.len() };
        }
        if !this_arg.is_null() {
            let handle = e.alloc_value(this_val);
            // SAFETY: checked non-null.
            unsafe { *this_arg = handle };
        }
        if !data.is_null() {
            // SAFETY: checked non-null.
            unsafe { *data = user_data };
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_new_target(
    env: napi_env,
    cbinfo: napi_callback_info,
    result: *mut napi_value,
) -> napi_status {
    napi_entry_no_cx(env, |e| {
        let idx = cbinfo as usize;
        if idx == 0 {
            return napi_invalid_arg;
        }
        let nt = {
            let stack = e.callbacks.borrow();
            let Some(frame) = stack.get(idx - 1) else {
                return napi_invalid_arg;
            };
            frame.new_target.clone()
        };
        let handle = if nt.is_undefined() {
            std::ptr::null_mut()
        } else {
            e.alloc_value(nt)
        };
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_new_instance(
    env: napi_env,
    constructor: napi_value,
    argc: usize,
    argv: *const napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if argc > 0 && argv.is_null() {
            return napi_invalid_arg;
        }
        let Some(ctor_val) = e.read_value(constructor) else {
            return napi_invalid_arg;
        };
        let Some(ctor) = ctor_val.as_object().filter(JsObject::is_constructor) else {
            return e.set_last_error(napi_function_expected);
        };
        let mut js_args = Vec::with_capacity(argc);
        if argc > 0 {
            // SAFETY: caller guaranteed `argc` handles in `argv`.
            let slice = unsafe { std::slice::from_raw_parts(argv, argc) };
            for &h in slice {
                js_args.push(e.read_value(h).unwrap_or_else(JsValue::undefined));
            }
        }
        match ctor.construct(&js_args, None, cx) {
            Ok(inst) => {
                let handle = e.alloc_value(inst.into());
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_class(
    env: napi_env,
    utf8name: *const c_char,
    length: usize,
    constructor: napi_callback,
    data: *mut c_void,
    property_count: usize,
    properties: *const napi_property_descriptor,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Some(ctor_cb) = constructor else {
            return napi_invalid_arg;
        };
        if property_count > 0 && properties.is_null() {
            return napi_invalid_arg;
        }
        // A class needs a name, as in Node (`CHECK_NEW_FROM_UTF8_LEN`): no NULL, and no
        // explicit length past `INT_MAX`.
        if utf8name.is_null() || (length != NAPI_AUTO_LENGTH && length > i32::MAX as usize) {
            return napi_invalid_arg;
        }
        // SAFETY: caller passed valid UTF-8 name per N-API spec.
        let name = unsafe { c_utf8_to_js_string(utf8name, length) }
            .map(|s| s.to_std_string_lossy())
            .unwrap_or_default();
        let ctor = match make_callback_function(e, &name, ctor_cb, data, cx) {
            Ok(c) => c,
            Err(err) => return e.catch_js_error(err, cx),
        };
        let proto = match ctor.get(js_string!("prototype"), cx) {
            Ok(v) => v
                .as_object()
                .unwrap_or_else(|| ObjectInitializer::new(cx).build()),
            Err(err) => return e.catch_js_error(err, cx),
        };
        if property_count > 0 {
            // SAFETY: caller guaranteed `property_count` descriptors.
            let slice = unsafe { std::slice::from_raw_parts(properties, property_count) };
            for desc in slice {
                let target = if (desc.attributes & napi_static) != 0 {
                    &ctor
                } else {
                    &proto
                };
                if let Err(st) = apply_descriptor(e, target, desc, cx) {
                    return st;
                }
            }
        }
        let handle = e.alloc_value(ctor.into());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_run_script(
    env: napi_env,
    script: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Some(val) = e.read_value(script) else {
            return napi_invalid_arg;
        };
        let Some(js_str) = val.as_string() else {
            return e.set_last_error(crate::sys::napi_string_expected);
        };
        let text = js_str.to_std_string_lossy();
        match cx.eval(Source::from_bytes(text.as_bytes())) {
            Ok(out) => {
                let handle = e.alloc_value(out);
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

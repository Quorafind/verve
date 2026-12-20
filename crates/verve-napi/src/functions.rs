//! Node-API functions, callback invocation, `napi_get_cb_info`, `napi_get_new_target`,
//! `napi_new_instance`, `napi_define_class`, and `napi_run_script`.

use std::ffi::{c_char, c_void};

use boa_engine::heap::HeapObj;
use boa_engine::object::{FunctionObjectBuilder, ObjectInitializer};
use boa_engine::property::PropertyDescriptor;
use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, NativeFunction, Source, js_string,
};
use boa_heap::Trace;

use crate::env::{
    CallbackFrame, NapiEnv, OutPtr, napi_entry_basic_res, napi_entry_no_cx_out, napi_entry_out,
    napi_entry_res, require_non_null, write_opt,
};
use crate::objects::apply_descriptor;
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_callback, napi_callback_info, napi_env, napi_function_expected,
    napi_invalid_arg, napi_property_descriptor, napi_static, napi_status, napi_value,
};
use crate::values::c_utf8_to_js_string;

/// GC-traced capture holding raw N-API callback pointers (no GC references inside).
#[derive(Clone, Copy)]
struct CallbackCapture {
    env: *mut NapiEnv,
    cb: unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value,
    data: *mut c_void,
}

// SAFETY: `CallbackCapture` holds only raw non-GC pointers to `NapiEnv`, C code, and user data.
impl Trace for CallbackCapture {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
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

/// Creates a native JS function backed by a N-API callback without `JsProxy` indirection:
/// ordinary calls forward `this` directly while `new` invocations receive `new.target` and
/// construct a fresh instance using `new.target.prototype` (falling back to `proto`).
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
    let fun: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |this, args, (cap, default_proto): &(CallbackCapture, HeapObj), cx| {
                if cx.is_native_construct() {
                    let new_target = this.clone();
                    let inst_proto = new_target
                        .as_object()
                        .and_then(|nt| nt.get(js_string!("prototype"), cx).ok())
                        .and_then(|v| v.as_object())
                        .unwrap_or_else(|| default_proto.to_js_object());
                    let instance =
                        JsObject::from_proto_and_data_in(Some(inst_proto), (), cx.heap_mut());
                    let res = invoke_napi_callback(
                        *cap,
                        instance.clone().into(),
                        args.to_vec(),
                        new_target,
                        cx,
                    )?;
                    if res.is_object() {
                        Ok(res)
                    } else {
                        Ok(instance.into())
                    }
                } else {
                    invoke_napi_callback(
                        *cap,
                        this.clone(),
                        args.to_vec(),
                        JsValue::undefined(),
                        cx,
                    )
                }
            },
            (cap, HeapObj::from_js_object(proto.clone())),
        ),
    )
    .name(JsString::from(name))
    .constructor(true)
    .call_behavior(boa_engine::native_function::NativeCallBehavior::ForwardThis)
    .build_in(cx.heap_mut())
    .into();
    fun.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(proto.clone())
            .writable(true)
            .enumerable(false)
            .configurable(false),
        cx,
    )?;
    proto.define_property_or_throw(
        js_string!("constructor"),
        PropertyDescriptor::builder()
            .value(fun.clone())
            .writable(true)
            .enumerable(false)
            .configurable(true),
        cx,
    )?;
    Ok(fun)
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let callback = cb.ok_or(napi_invalid_arg)?;
        let name = if utf8name.is_null() {
            String::new()
        } else {
            // SAFETY: caller provided a valid UTF-8 string or NAPI_AUTO_LENGTH C string.
            unsafe { c_utf8_to_js_string(utf8name, length) }
                .map(|s| s.to_std_string_lossy())
                .unwrap_or_default()
        };
        let fun = e.check_js(make_callback_function(e, &name, callback, data, cx), cx)?;
        Ok(e.alloc_value(fun.into()))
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
    napi_entry_res(env, false, |e, cx| {
        if argc > 0 && argv.is_null() {
            return Err(napi_invalid_arg);
        }
        let receiver = e.require_value(recv)?;
        let func_val = e.require_value(func)?;
        let callable = func_val
            .as_object()
            .filter(JsObject::is_callable)
            .ok_or(napi_function_expected)?;
        let mut js_args = Vec::with_capacity(argc);
        if argc > 0 {
            // SAFETY: caller guaranteed `argc` handles in `argv`.
            let slice = unsafe { std::slice::from_raw_parts(argv, argc) };
            for &h in slice {
                js_args.push(e.read_value(h).unwrap_or_else(JsValue::undefined));
            }
        }
        let val = e.check_js(callable.call(&receiver, &js_args, cx), cx)?;
        if !result.is_null() {
            let handle = e.alloc_value(val);
            // SAFETY: checked non-null.
            unsafe { *result = handle };
        }
        Ok(())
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
    napi_entry_basic_res(env, |e| {
        let idx = cbinfo as usize;
        if idx == 0 {
            return Err(napi_invalid_arg);
        }
        let (this_val, args_vec, user_data) = {
            let stack = e.callbacks.borrow();
            let frame = stack.get(idx - 1).ok_or(napi_invalid_arg)?;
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
        // SAFETY: `data` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(data, user_data) };
        Ok(())
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_new_target(
    env: napi_env,
    cbinfo: napi_callback_info,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_no_cx_out(env, out, |e| {
        let idx = cbinfo as usize;
        if idx == 0 {
            return Err(napi_invalid_arg);
        }
        let nt = {
            let stack = e.callbacks.borrow();
            stack
                .get(idx - 1)
                .ok_or(napi_invalid_arg)?
                .new_target
                .clone()
        };
        Ok(if nt.is_undefined() {
            std::ptr::null_mut()
        } else {
            e.alloc_value(nt)
        })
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        if argc > 0 && argv.is_null() {
            return Err(napi_invalid_arg);
        }
        let ctor_val = e.require_value(constructor)?;
        let ctor = ctor_val
            .as_object()
            .filter(JsObject::is_constructor)
            .ok_or(napi_function_expected)?;
        let mut js_args = Vec::with_capacity(argc);
        if argc > 0 {
            // SAFETY: caller guaranteed `argc` handles in `argv`.
            let slice = unsafe { std::slice::from_raw_parts(argv, argc) };
            for &h in slice {
                js_args.push(e.read_value(h).unwrap_or_else(JsValue::undefined));
            }
        }
        let inst = e.check_js(ctor.construct(&js_args, None, cx), cx)?;
        Ok(e.alloc_value(inst.into()))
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
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        require_non_null(result)?;
        let ctor_cb = constructor.ok_or(napi_invalid_arg)?;
        if property_count > 0 && properties.is_null() {
            return Err(napi_invalid_arg);
        }
        // A class needs a name, as in Node (`CHECK_NEW_FROM_UTF8_LEN`): no NULL, and no
        // explicit length past `INT_MAX`.
        if utf8name.is_null() || (length != NAPI_AUTO_LENGTH && length > i32::MAX as usize) {
            return Err(napi_invalid_arg);
        }
        // SAFETY: caller passed valid UTF-8 name per N-API spec.
        let name = unsafe { c_utf8_to_js_string(utf8name, length) }
            .map(|s| s.to_std_string_lossy())
            .unwrap_or_default();
        let ctor = e.check_js(make_callback_function(e, &name, ctor_cb, data, cx), cx)?;
        let proto = e
            .check_js(ctor.get(js_string!("prototype"), cx), cx)?
            .as_object()
            .unwrap_or_else(|| ObjectInitializer::new(cx).build());
        if property_count > 0 {
            // SAFETY: caller guaranteed `property_count` descriptors.
            let slice = unsafe { std::slice::from_raw_parts(properties, property_count) };
            for desc in slice {
                let target = if (desc.attributes & napi_static) != 0 {
                    &ctor
                } else {
                    &proto
                };
                apply_descriptor(e, target, desc, cx)?;
            }
        }
        Ok(e.alloc_value(ctor.into()))
    })
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_run_script(
    env: napi_env,
    script: napi_value,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let val = e.require_value(script)?;
        let js_str = val.as_string().ok_or(crate::sys::napi_string_expected)?;
        let text = js_str.to_std_string_lossy();
        let out = e.check_js(cx.eval(Source::from_bytes(text.as_bytes())), cx)?;
        Ok(e.alloc_value(out))
    })
}

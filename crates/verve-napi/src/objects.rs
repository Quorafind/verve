//! Node-API object creation, property/element manipulation, property descriptor definition,
//! property enumeration, prototype queries, freeze, and seal.

use std::ffi::c_char;

use boa_engine::object::builtins::JsArray;
use boa_engine::property::{PropertyDescriptor, PropertyKey};
use boa_engine::{Context, JsObject, JsString, JsValue, JsVariant, js_string};

use crate::env::{
    NapiEnv, NapiResult, OutPtr, napi_entry_out, napi_entry_res, require_non_null, write_opt,
};
use crate::functions::make_callback_function;
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_configurable, napi_enumerable, napi_env, napi_invalid_arg,
    napi_key_collection_mode, napi_key_configurable, napi_key_conversion, napi_key_enumerable,
    napi_key_filter, napi_key_include_prototypes, napi_key_numbers_to_strings,
    napi_key_skip_strings, napi_key_skip_symbols, napi_key_writable, napi_name_expected,
    napi_object_expected, napi_property_attributes, napi_property_descriptor, napi_status,
    napi_value, napi_writable,
};
use crate::values::c_utf8_to_js_string;

pub(crate) fn expect_object(
    e: &NapiEnv,
    val: napi_value,
    cx: &mut Context,
) -> NapiResult<JsObject> {
    let v = e.require_value(val)?;
    v.to_object(cx).map_err(|_| napi_object_expected)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_object(env: napi_env, result: *mut napi_value) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let proto = cx.intrinsics().constructors().object().prototype();
        let obj = JsObject::with_object_proto_in(proto, cx.heap_mut());
        Ok(e.alloc_value(obj.into()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    value: napi_value,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let k = e.require_value(key)?;
        let v = e.require_value(value)?;
        let pk = e.check_js(k.to_property_key(cx), cx)?;
        e.check_js(obj.set(pk, v, true, cx), cx)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let k = e.require_value(key)?;
        let pk = e.check_js(k.to_property_key(cx), cx)?;
        let val = e.check_js(obj.get(pk, cx), cx)?;
        Ok(e.alloc_value(val))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let k = e.require_value(key)?;
        let pk = e.check_js(k.to_property_key(cx), cx)?;
        e.check_js(obj.has_property(pk, cx), cx)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let k = e.require_value(key)?;
        let pk = e.check_js(k.to_property_key(cx), cx)?;
        // `[[Delete]]` itself, as V8's `Object::Delete`: a property that cannot be deleted
        // answers `false` rather than throwing.
        let deleted = e.check_js(obj.delete_property(pk, cx), cx)?;
        // SAFETY: `result` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(result, deleted) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_own_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        // Node's order: the key and the result are there, then the object, then the key's type.
        let k = e.require_value(key)?;
        require_non_null(result)?;
        let obj = expect_object(e, object, cx)?;
        // Node takes only a name here: a string or a symbol, never coerced.
        let pk = match k.variant() {
            JsVariant::String(s) => PropertyKey::from(s),
            JsVariant::Symbol(s) => PropertyKey::from(s),
            _ => return Err(napi_name_expected),
        };
        e.check_js(obj.has_own_property(pk, cx), cx)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    value: napi_value,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let name =
            unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }.ok_or(napi_invalid_arg)?;
        let v = e.require_value(value)?;
        e.check_js(obj.set(name, v, true, cx), cx)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let name =
            unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }.ok_or(napi_invalid_arg)?;
        let val = e.check_js(obj.get(name, cx), cx)?;
        Ok(e.alloc_value(val))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let name =
            unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }.ok_or(napi_invalid_arg)?;
        e.check_js(obj.has_property(name, cx), cx)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    value: napi_value,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let v = e.require_value(value)?;
        e.check_js(obj.set(index, v, true, cx), cx)?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let val = e.check_js(obj.get(index, cx), cx)?;
        Ok(e.alloc_value(val))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut bool,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        e.check_js(obj.has_property(index, cx), cx)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut bool,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let deleted = e.check_js(obj.delete_property(index, cx), cx)?;
        // SAFETY: `result` is null or a valid out-pointer per N-API contract.
        unsafe { write_opt(result, deleted) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property_names(
    env: napi_env,
    object: napi_value,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: forwards to `napi_get_all_property_names` with Node's default filters.
    unsafe {
        napi_get_all_property_names(
            env,
            object,
            napi_key_include_prototypes,
            napi_key_enumerable | napi_key_skip_symbols,
            napi_key_numbers_to_strings,
            result,
        )
    }
}

fn passes_descriptor_filter(
    e: &NapiEnv,
    cur: &JsObject,
    key: &PropertyKey,
    key_filter: napi_key_filter,
    cx: &mut Context,
) -> NapiResult<bool> {
    if (key_filter & (napi_key_writable | napi_key_enumerable | napi_key_configurable)) == 0 {
        return Ok(true);
    }
    let obj_ctor = cx.intrinsics().constructors().object().constructor();
    let get_desc = e.check_js(obj_ctor.get(js_string!("getOwnPropertyDescriptor"), cx), cx)?;
    let key_js: JsValue = match key {
        PropertyKey::Index(i) => JsValue::from(i.get()),
        PropertyKey::String(s) => JsValue::from(s.clone()),
        PropertyKey::Symbol(s) => JsValue::from(s.clone()),
    };
    let Some(callable) = get_desc.as_callable() else {
        return Ok(false);
    };
    let desc_val = e.check_js(
        callable.call(&obj_ctor.into(), &[cur.clone().into(), key_js], cx),
        cx,
    )?;
    let Some(desc_obj) = desc_val.as_object() else {
        return Ok(false);
    };
    let check = |mask: napi_key_filter, field: boa_engine::JsString, cx: &mut Context| {
        (key_filter & mask) == 0 || desc_obj.get(field, cx).is_ok_and(|v| v.to_boolean())
    };
    Ok(check(napi_key_writable, js_string!("writable"), cx)
        && check(napi_key_enumerable, js_string!("enumerable"), cx)
        && check(napi_key_configurable, js_string!("configurable"), cx))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_all_property_names(
    env: napi_env,
    object: napi_value,
    key_mode: napi_key_collection_mode,
    key_filter: napi_key_filter,
    key_conversion: napi_key_conversion,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let mut keys_out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut current = Some(obj);
        while let Some(cur) = current {
            let own = e.check_js(cur.own_property_keys(cx), cx)?;
            for key in own {
                let is_symbol = matches!(key, PropertyKey::Symbol(_));
                if (is_symbol && (key_filter & napi_key_skip_symbols) != 0)
                    || (!is_symbol && (key_filter & napi_key_skip_strings) != 0)
                {
                    continue;
                }
                if !passes_descriptor_filter(e, &cur, &key, key_filter, cx)? {
                    continue;
                }
                if !seen.insert(format!("{key:?}")) {
                    continue;
                }
                let val: JsValue = match key {
                    PropertyKey::Index(i) if key_conversion != napi_key_numbers_to_strings => {
                        JsValue::from(i.get())
                    }
                    PropertyKey::Index(i) => JsValue::from(JsString::from(i.get().to_string())),
                    PropertyKey::String(s) => JsValue::from(s),
                    PropertyKey::Symbol(s) => JsValue::from(s),
                };
                keys_out.push(val);
            }
            current = if key_mode == napi_key_include_prototypes {
                cur.prototype()
            } else {
                None
            };
        }
        let arr = JsArray::from_iter(keys_out, cx);
        Ok(e.alloc_value(arr.into()))
    })
}

pub(crate) fn apply_descriptor(
    e: &NapiEnv,
    target: &JsObject,
    desc: &napi_property_descriptor,
    cx: &mut Context,
) -> NapiResult {
    let key = if !desc.utf8name.is_null() {
        // SAFETY: `utf8name` is a NUL-terminated UTF-8 string.
        let s = unsafe { c_utf8_to_js_string(desc.utf8name, NAPI_AUTO_LENGTH) }
            .ok_or(napi_invalid_arg)?;
        PropertyKey::String(s)
    } else if !desc.name.is_null() {
        let v = e.require_value(desc.name)?;
        e.check_js(v.to_property_key(cx), cx)?
    } else {
        return Err(napi_invalid_arg);
    };

    let attrs: napi_property_attributes = desc.attributes;
    let enumerable = (attrs & napi_enumerable) != 0;
    let configurable = (attrs & napi_configurable) != 0;
    let writable = (attrs & napi_writable) != 0;

    let pd = if desc.getter.is_some() || desc.setter.is_some() {
        let mut b = PropertyDescriptor::builder()
            .enumerable(enumerable)
            .configurable(configurable);
        if let Some(g) = desc.getter {
            let f = e.check_js(make_callback_function(e, "", g, desc.data, cx), cx)?;
            b = b.get(f);
        }
        if let Some(s) = desc.setter {
            let f = e.check_js(make_callback_function(e, "", s, desc.data, cx), cx)?;
            b = b.set(f);
        }
        b.build()
    } else if let Some(m) = desc.method {
        let name_str = match &key {
            PropertyKey::String(s) => s.to_std_string_lossy(),
            _ => String::new(),
        };
        let f = e.check_js(make_callback_function(e, &name_str, m, desc.data, cx), cx)?;
        PropertyDescriptor::builder()
            .value(f)
            .writable(writable)
            .enumerable(enumerable)
            .configurable(configurable)
            .build()
    } else {
        let val = if desc.value.is_null() {
            JsValue::undefined()
        } else {
            e.require_value(desc.value)?
        };
        PropertyDescriptor::builder()
            .value(val)
            .writable(writable)
            .enumerable(enumerable)
            .configurable(configurable)
            .build()
    };

    e.check_js(target.define_property_or_throw(key, pd, cx), cx)?;
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_properties(
    env: napi_env,
    object: napi_value,
    property_count: usize,
    properties: *const napi_property_descriptor,
) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        if property_count > 0 && properties.is_null() {
            return Err(napi_invalid_arg);
        }
        let obj = expect_object(e, object, cx)?;
        if property_count == 0 {
            return Ok(());
        }
        // SAFETY: caller guaranteed `property_count` valid descriptors.
        let slice = unsafe { std::slice::from_raw_parts(properties, property_count) };
        for desc in slice {
            apply_descriptor(e, &obj, desc, cx)?;
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_prototype(
    env: napi_env,
    object: napi_value,
    result: *mut napi_value,
) -> napi_status {
    // SAFETY: `result` is null or a valid out-pointer per N-API contract.
    let out = unsafe { OutPtr::new(result) };
    napi_entry_out(env, false, out, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        let proto = obj.prototype().map_or_else(JsValue::null, JsValue::from);
        Ok(e.alloc_value(proto))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_freeze(env: napi_env, object: napi_value) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        e.check_js(
            obj.set_integrity_level(boa_engine::object::IntegrityLevel::Frozen, cx),
            cx,
        )?;
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_seal(env: napi_env, object: napi_value) -> napi_status {
    napi_entry_res(env, false, |e, cx| {
        let obj = expect_object(e, object, cx)?;
        e.check_js(
            obj.set_integrity_level(boa_engine::object::IntegrityLevel::Sealed, cx),
            cx,
        )?;
        Ok(())
    })
}

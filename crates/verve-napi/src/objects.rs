//! Node-API object creation, property/element manipulation, property descriptor definition,
//! property enumeration, prototype queries, freeze, and seal.

use std::ffi::c_char;

use boa_engine::object::builtins::JsArray;
use boa_engine::property::{PropertyDescriptor, PropertyKey};
use boa_engine::{Context, JsObject, JsString, JsValue, JsVariant, js_string};

use crate::env::{NapiEnv, napi_entry, write_out};
use crate::functions::make_callback_function;
use crate::sys::{
    NAPI_AUTO_LENGTH, napi_configurable, napi_enumerable, napi_env, napi_invalid_arg,
    napi_key_collection_mode, napi_key_configurable, napi_key_conversion, napi_key_enumerable,
    napi_key_filter, napi_key_include_prototypes, napi_key_numbers_to_strings,
    napi_key_skip_strings, napi_key_skip_symbols, napi_key_writable, napi_name_expected,
    napi_object_expected, napi_ok, napi_property_attributes, napi_property_descriptor, napi_status,
    napi_value, napi_writable,
};
use crate::values::c_utf8_to_js_string;

pub(crate) fn expect_object(
    e: &NapiEnv,
    val: napi_value,
    cx: &mut Context,
) -> Result<JsObject, napi_status> {
    let Some(v) = e.read_value(val) else {
        return Err(napi_invalid_arg);
    };
    v.to_object(cx)
        .map_err(|_| e.set_last_error(napi_object_expected))
}

fn to_property_key(val: JsValue, cx: &mut Context) -> Result<PropertyKey, boa_engine::JsError> {
    val.to_property_key(cx)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_object(env: napi_env, result: *mut napi_value) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let proto = cx.intrinsics().constructors().object().prototype();
        let obj = JsObject::with_object_proto_in(proto, cx.heap_mut());
        let handle = e.alloc_value(obj.into());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    value: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let (Some(k), Some(v)) = (e.read_value(key), e.read_value(value)) else {
            return napi_invalid_arg;
        };
        let pk = match to_property_key(k, cx) {
            Ok(pk) => pk,
            Err(err) => return e.catch_js_error(err, cx),
        };
        match obj.set(pk, v, true, cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let Some(k) = e.read_value(key) else {
            return napi_invalid_arg;
        };
        let pk = match to_property_key(k, cx) {
            Ok(pk) => pk,
            Err(err) => return e.catch_js_error(err, cx),
        };
        match obj.get(pk, cx) {
            Ok(val) => {
                let handle = e.alloc_value(val);
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let Some(k) = e.read_value(key) else {
            return napi_invalid_arg;
        };
        let pk = match to_property_key(k, cx) {
            Ok(pk) => pk,
            Err(err) => return e.catch_js_error(err, cx),
        };
        match obj.has_property(pk, cx) {
            Ok(has) => {
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, has) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let Some(k) = e.read_value(key) else {
            return napi_invalid_arg;
        };
        let pk = match to_property_key(k, cx) {
            Ok(pk) => pk,
            Err(err) => return e.catch_js_error(err, cx),
        };
        // `[[Delete]]` itself, as V8's `Object::Delete`: a property that cannot be deleted
        // answers `false` rather than throwing.
        match obj.delete_property(pk, cx) {
            Ok(deleted) => {
                if !result.is_null() {
                    // SAFETY: checked non-null.
                    unsafe { *result = deleted };
                }
                napi_ok
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_own_property(
    env: napi_env,
    object: napi_value,
    key: napi_value,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        // Node's order: the key and the result are there, then the object, then the key's type.
        let Some(k) = e.read_value(key) else {
            return napi_invalid_arg;
        };
        if result.is_null() {
            return napi_invalid_arg;
        }
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        // Node takes only a name here: a string or a symbol, never coerced.
        let pk = match k.variant() {
            JsVariant::String(s) => PropertyKey::from(s),
            JsVariant::Symbol(s) => PropertyKey::from(s),
            _ => return napi_name_expected,
        };
        match obj.has_own_property(pk, cx) {
            Ok(has) => {
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, has) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    value: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let Some(name) = (unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }) else {
            return napi_invalid_arg;
        };
        let Some(v) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        match obj.set(name, v, true, cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let Some(name) = (unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }) else {
            return napi_invalid_arg;
        };
        match obj.get(name, cx) {
            Ok(val) => {
                let handle = e.alloc_value(val);
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_named_property(
    env: napi_env,
    object: napi_value,
    utf8name: *const c_char,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        // SAFETY: `utf8name` is a NUL-terminated C string per N-API spec.
        let Some(name) = (unsafe { c_utf8_to_js_string(utf8name, NAPI_AUTO_LENGTH) }) else {
            return napi_invalid_arg;
        };
        match obj.has_property(name, cx) {
            Ok(has) => {
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, has) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_set_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    value: napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let Some(v) = e.read_value(value) else {
            return napi_invalid_arg;
        };
        match obj.set(index, v, true, cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        match obj.get(index, cx) {
            Ok(val) => {
                let handle = e.alloc_value(val);
                // SAFETY: `write_out` checks null.
                unsafe { write_out(result, handle) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_has_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        match obj.has_property(index, cx) {
            Ok(has) => {
                // SAFETY: `write_out` checks null before writing.
                unsafe { write_out(result, has) }
            }
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_delete_element(
    env: napi_env,
    object: napi_value,
    index: u32,
    result: *mut bool,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        match obj.delete_property(index, cx) {
            Ok(deleted) => {
                if !result.is_null() {
                    // SAFETY: checked non-null.
                    unsafe { *result = deleted };
                }
                napi_ok
            }
            Err(err) => e.catch_js_error(err, cx),
        }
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
) -> Result<bool, napi_status> {
    if (key_filter & (napi_key_writable | napi_key_enumerable | napi_key_configurable)) == 0 {
        return Ok(true);
    }
    let obj_ctor = cx.intrinsics().constructors().object().constructor();
    let get_desc = obj_ctor
        .get(js_string!("getOwnPropertyDescriptor"), cx)
        .map_err(|err| e.catch_js_error(err, cx))?;
    let key_js: JsValue = match key {
        PropertyKey::Index(i) => JsValue::from(i.get()),
        PropertyKey::String(s) => JsValue::from(s.clone()),
        PropertyKey::Symbol(s) => JsValue::from(s.clone()),
    };
    let Some(callable) = get_desc.as_callable() else {
        return Ok(false);
    };
    let desc_val = callable
        .call(&obj_ctor.into(), &[cur.clone().into(), key_js], cx)
        .map_err(|err| e.catch_js_error(err, cx))?;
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
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let mut keys_out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut current = Some(obj);
        while let Some(cur) = current {
            let own = match cur.own_property_keys(cx) {
                Ok(k) => k,
                Err(err) => return e.catch_js_error(err, cx),
            };
            for key in own {
                let is_symbol = matches!(key, PropertyKey::Symbol(_));
                if (is_symbol && (key_filter & napi_key_skip_symbols) != 0)
                    || (!is_symbol && (key_filter & napi_key_skip_strings) != 0)
                {
                    continue;
                }
                match passes_descriptor_filter(e, &cur, &key, key_filter, cx) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(status) => return status,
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
        let handle = e.alloc_value(arr.into());
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

pub(crate) fn apply_descriptor(
    e: &NapiEnv,
    target: &JsObject,
    desc: &napi_property_descriptor,
    cx: &mut Context,
) -> Result<(), napi_status> {
    let key = if !desc.utf8name.is_null() {
        // SAFETY: `utf8name` is a NUL-terminated UTF-8 string.
        let Some(s) = (unsafe { c_utf8_to_js_string(desc.utf8name, NAPI_AUTO_LENGTH) }) else {
            return Err(napi_invalid_arg);
        };
        PropertyKey::String(s)
    } else if !desc.name.is_null() {
        let Some(v) = e.read_value(desc.name) else {
            return Err(napi_invalid_arg);
        };
        to_property_key(v, cx).map_err(|err| e.catch_js_error(err, cx))?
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
            let f = make_callback_function(e, "", g, desc.data, cx)
                .map_err(|err| e.catch_js_error(err, cx))?;
            b = b.get(f);
        }
        if let Some(s) = desc.setter {
            let f = make_callback_function(e, "", s, desc.data, cx)
                .map_err(|err| e.catch_js_error(err, cx))?;
            b = b.set(f);
        }
        b.build()
    } else if let Some(m) = desc.method {
        let name_str = match &key {
            PropertyKey::String(s) => s.to_std_string_lossy(),
            _ => String::new(),
        };
        let f = make_callback_function(e, &name_str, m, desc.data, cx)
            .map_err(|err| e.catch_js_error(err, cx))?;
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
            e.read_value(desc.value).ok_or(napi_invalid_arg)?
        };
        PropertyDescriptor::builder()
            .value(val)
            .writable(writable)
            .enumerable(enumerable)
            .configurable(configurable)
            .build()
    };

    target
        .define_property_or_throw(key, pd, cx)
        .map_err(|err| e.catch_js_error(err, cx))?;
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_define_properties(
    env: napi_env,
    object: napi_value,
    property_count: usize,
    properties: *const napi_property_descriptor,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        if property_count > 0 && properties.is_null() {
            return napi_invalid_arg;
        }
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        if property_count == 0 {
            return napi_ok;
        }
        // SAFETY: caller guaranteed `property_count` valid descriptors.
        let slice = unsafe { std::slice::from_raw_parts(properties, property_count) };
        for desc in slice {
            if let Err(st) = apply_descriptor(e, &obj, desc, cx) {
                return st;
            }
        }
        napi_ok
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_prototype(
    env: napi_env,
    object: napi_value,
    result: *mut napi_value,
) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        let proto = obj.prototype().map_or_else(JsValue::null, JsValue::from);
        let handle = e.alloc_value(proto);
        // SAFETY: `write_out` checks null.
        unsafe { write_out(result, handle) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_freeze(env: napi_env, object: napi_value) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        match obj.set_integrity_level(boa_engine::object::IntegrityLevel::Frozen, cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_object_seal(env: napi_env, object: napi_value) -> napi_status {
    napi_entry(env, false, |e, cx| {
        let Ok(obj) = expect_object(e, object, cx) else {
            return e.last_error.borrow().error_code.max(napi_invalid_arg);
        };
        match obj.set_integrity_level(boa_engine::object::IntegrityLevel::Sealed, cx) {
            Ok(_) => napi_ok,
            Err(err) => e.catch_js_error(err, cx),
        }
    })
}

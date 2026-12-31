//! Lazy `process.env` materialisation and Windows case-insensitive native `Proxy` traps.

use std::cell::RefCell;
use std::collections::HashMap;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsValue, NativeFunction,
    heap::HeapObj,
    js_string,
    object::{FunctionObjectBuilder, builtins::JsProxy},
    property::{PropertyDescriptor, PropertyKey},
    string::JsStrVariant,
};
use boa_heap::Trace;

use crate::native::{arg, js_text, object, text_of};

/// O(1) case-insensitive key index backing Windows `process.env` `Proxy` traps.
#[derive(Trace, JsData)]
struct EnvIndex {
    #[boa_heap(ignore)]
    upper_to_key: RefCell<HashMap<String, PropertyKey>>,
}

#[inline]
fn upper_env_key(key: &JsString) -> String {
    match key.as_str().variant() {
        JsStrVariant::Latin1(bytes) if bytes.is_ascii() => {
            let mut out = Vec::with_capacity(bytes.len());
            out.extend(bytes.iter().map(u8::to_ascii_uppercase));
            String::from_utf8(out).unwrap_or_default()
        }
        _ => key.to_std_string_lossy().to_uppercase(),
    }
}

#[inline]
fn upper_str_key(key: &str) -> String {
    if key.is_ascii() {
        key.to_ascii_uppercase()
    } else {
        key.to_uppercase()
    }
}

/// Defines `process.env` as an enumerable, configurable lazy accessor so realms that never touch
/// `process.env` skip copying the OS environment table at startup while preserving `Object.keys`
/// order. First read materialises the object and replaces the property with a plain data property.
pub(super) fn install_lazy_env(context: &mut Context, process: &JsObject) -> JsResult<()> {
    let realm = context.realm().clone();
    let getter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, _, proc_obj: &HeapObj, cx| {
                let vars: Vec<(String, String)> = std::env::vars_os()
                    .map(|(key, value)| {
                        (
                            key.to_string_lossy().into_owned(),
                            value.to_string_lossy().into_owned(),
                        )
                    })
                    .collect();
                let env = env_object(cx, &vars)?;
                let proc_obj = proc_obj.to_js_object();
                proc_obj.define_property_or_throw(
                    js_string!("env"),
                    PropertyDescriptor::builder()
                        .value(env.clone())
                        .writable(true)
                        .enumerable(true)
                        .configurable(true),
                    cx,
                )?;
                Ok(env.into())
            },
            HeapObj::from_js_object(process.clone()),
        ),
    )
    .name(js_string!("get env"))
    .build_in(context.heap_mut());
    let setter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, args, proc_obj: &HeapObj, cx| {
                let value = arg(args, 0);
                let proc_obj = proc_obj.to_js_object();
                proc_obj.define_property_or_throw(
                    js_string!("env"),
                    PropertyDescriptor::builder()
                        .value(value)
                        .writable(true)
                        .enumerable(true)
                        .configurable(true),
                    cx,
                )?;
                Ok(JsValue::undefined())
            },
            HeapObj::from_js_object(process.clone()),
        ),
    )
    .name(js_string!("set env"))
    .length(1)
    .build_in(context.heap_mut());
    process.define_property_or_throw(
        js_string!("env"),
        PropertyDescriptor::builder()
            .get(getter)
            .set(setter)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// `process.env` holding `vars`. On Windows a name is found whatever its case,
/// as Windows and Node's `process.env` find it — `Path` is `PATH`, and a proxy
/// variable set as `https_proxy` answers `HTTPS_PROXY` — while the names list
/// as they were given. A value set is kept as a string everywhere, as Node keeps it.
pub(crate) fn env_object(context: &mut Context, vars: &[(String, String)]) -> JsResult<JsObject> {
    if !cfg!(windows) {
        let target = object(context);
        for (key, value) in vars {
            target.set(JsString::from(key.as_str()), js_text(value), false, context)?;
        }
        // Names are found as they are spelled: only what is set needs a look, to keep it as text.
        let proxy = JsProxy::builder(target)
            .set(env_trap_set_text)
            .build(context)?;
        return Ok(proxy.into());
    }
    let proto = context.intrinsics().constructors().object().prototype();
    let mut index = HashMap::with_capacity(vars.len());
    let target = JsObject::from_proto_and_data_in(
        proto,
        EnvIndex {
            upper_to_key: RefCell::new(HashMap::new()),
        },
        context.heap_mut(),
    );
    for (key, value) in vars {
        let js_key = JsString::from(key.as_str());
        target.set(js_key.clone(), js_text(value), false, context)?;
        index.insert(upper_str_key(key), PropertyKey::String(js_key));
    }
    if let Some(data) = target.downcast_ref::<EnvIndex>() {
        *data.upper_to_key.borrow_mut() = index;
    }
    let proxy = JsProxy::builder(target)
        .get(env_trap_get)
        .set(env_trap_set)
        .has(env_trap_has)
        .delete_property(env_trap_delete)
        .get_own_property_descriptor(env_trap_get_own_descriptor)
        .define_property(env_trap_define_property)
        .build(context)?;
    Ok(proxy.into())
}

/// Resolves `key` on `target` case-insensitively (for string keys) on Windows in O(1).
fn find_env_string_key(
    target: &JsObject,
    key: &JsString,
    context: &mut Context,
) -> JsResult<Option<PropertyKey>> {
    let exact: PropertyKey = key.clone().into();
    if target.has_own_property(exact.clone(), context)? {
        return Ok(Some(exact));
    }
    let upper = upper_env_key(key);
    if let Some(index) = target.downcast_ref::<EnvIndex>() {
        return Ok(index.upper_to_key.borrow().get(&upper).cloned());
    }
    for own in target.own_property_keys(context)? {
        let candidate = match &own {
            PropertyKey::String(s) => upper_env_key(s),
            PropertyKey::Index(i) => i.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        if candidate == upper {
            return Ok(Some(own));
        }
    }
    Ok(None)
}

fn env_trap_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(JsValue::undefined());
    };
    let key = arg(args, 1);
    if let Some(s) = key.as_string() {
        let Some(real) = find_env_string_key(&target, &s, context)? else {
            return Ok(JsValue::undefined());
        };
        return target.get(real, context);
    }
    let prop_key = key.to_property_key(context)?;
    target.get(prop_key, context)
}

fn env_trap_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(false.into());
    };
    let key = arg(args, 1);
    let value = arg(args, 2);
    if let Some(s) = key.as_string() {
        let existing = find_env_string_key(&target, &s, context)?;
        let is_new = existing.is_none();
        let prop_key = existing.unwrap_or_else(|| s.clone().into());
        let text = text_of(&value, context)?;
        target.set(prop_key.clone(), js_text(&text), false, context)?;
        if is_new && let Some(index) = target.downcast_ref::<EnvIndex>() {
            index
                .upper_to_key
                .borrow_mut()
                .insert(upper_env_key(&s), prop_key);
        }
        return Ok(true.into());
    }
    let prop_key = key.to_property_key(context)?;
    Ok(target.set(prop_key, value, false, context)?.into())
}

/// The one trap of a system whose names are case-sensitive: a value becomes text.
fn env_trap_set_text(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(false.into());
    };
    let (key, value) = (arg(args, 1), arg(args, 2));
    let value = match key.is_symbol() {
        true => value,
        false => js_text(&text_of(&value, context)?),
    };
    let key = key.to_property_key(context)?;
    Ok(target.set(key, value, false, context)?.into())
}

fn env_trap_has(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(false.into());
    };
    let key = arg(args, 1);
    if let Some(s) = key.as_string() {
        return Ok(find_env_string_key(&target, &s, context)?.is_some().into());
    }
    let prop_key = key.to_property_key(context)?;
    Ok(target.has_property(prop_key, context)?.into())
}

fn env_trap_delete(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(false.into());
    };
    let key = arg(args, 1);
    if let Some(s) = key.as_string() {
        if let Some(real) = find_env_string_key(&target, &s, context)? {
            let deleted = target.delete_property(real, context)?;
            if deleted && let Some(index) = target.downcast_ref::<EnvIndex>() {
                index.upper_to_key.borrow_mut().remove(&upper_env_key(&s));
            }
        }
        return Ok(true.into());
    }
    let prop_key = key.to_property_key(context)?;
    Ok(target.delete_property(prop_key, context)?.into())
}

fn env_trap_get_own_descriptor(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(JsValue::undefined());
    };
    let key = arg(args, 1);
    let prop_key = if let Some(s) = key.as_string() {
        let Some(real) = find_env_string_key(&target, &s, context)? else {
            return Ok(JsValue::undefined());
        };
        real
    } else {
        key.to_property_key(context)?
    };
    let Some(desc) = target.get_own_property(prop_key, context)? else {
        return Ok(JsValue::undefined());
    };
    let out = object(context);
    if desc.is_data_descriptor() {
        if let Some(value) = desc.value() {
            out.set(js_string!("value"), value.clone(), false, context)?;
        }
        if let Some(writable) = desc.writable() {
            out.set(js_string!("writable"), writable, false, context)?;
        }
    } else {
        if let Some(get) = desc.get() {
            out.set(js_string!("get"), get.clone(), false, context)?;
        }
        if let Some(set) = desc.set() {
            out.set(js_string!("set"), set.clone(), false, context)?;
        }
    }
    if let Some(enumerable) = desc.enumerable() {
        out.set(js_string!("enumerable"), enumerable, false, context)?;
    }
    if let Some(configurable) = desc.configurable() {
        out.set(js_string!("configurable"), configurable, false, context)?;
    }
    Ok(out.into())
}

fn env_trap_define_property(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(target) = arg(args, 0).as_object() else {
        return Ok(false.into());
    };
    let key = arg(args, 1);
    let desc_val = arg(args, 2);
    let desc_obj = desc_val
        .as_object()
        .ok_or_else(|| crate::native::type_error("Property description must be an object"))?;
    let desc = desc_obj.to_property_descriptor(context)?;
    let prop_key = if let Some(s) = key.as_string() {
        let existing = find_env_string_key(&target, &s, context)?;
        let is_new = existing.is_none();
        let prop_key = existing.unwrap_or_else(|| s.clone().into());
        let ok = target
            .define_property_or_throw(prop_key.clone(), desc, context)
            .is_ok();
        if ok
            && is_new
            && let Some(index) = target.downcast_ref::<EnvIndex>()
        {
            index
                .upper_to_key
                .borrow_mut()
                .insert(upper_env_key(&s), prop_key);
        }
        return Ok(ok.into());
    } else {
        key.to_property_key(context)?
    };
    let ok = target
        .define_property_or_throw(prop_key, desc, context)
        .is_ok();
    Ok(ok.into())
}

#[cfg(test)]
mod tests {
    use crate::Runtime;

    #[test]
    fn lazy_env_preserves_key_order_and_case_insensitive_windows_traps() {
        let mut rt = Runtime::new();
        // `env` must remain enumerable in `Object.keys(process)` even before materialisation.
        let listed = rt
            .eval("Object.keys(process).includes('env') && typeof Object.getOwnPropertyDescriptor(process, 'env').get === 'function'")
            .expect("before read")
            .to_boolean();
        assert!(listed);

        // Materialise via first read and verify plain data property replacement.
        let after = rt
            .eval(
                "const e = process.env; \
                 typeof e === 'object' \
                 && typeof Object.getOwnPropertyDescriptor(process, 'env').value === 'object' \
                 && process.env === e",
            )
            .expect("after read")
            .to_boolean();
        assert!(after);

        // Set / get / has / descriptor / delete / defineProperty semantics.
        let ok = rt
            .eval(
                "(() => { \
                    process.env.VerveTestKey = 123; \
                    if (process.env.VerveTestKey !== '123') return 'set-str'; \
                    if (!('VerveTestKey' in process.env)) return 'has-exact'; \
                    if (Object.getOwnPropertyDescriptor(process.env, 'VerveTestKey')?.value !== '123') return 'desc-exact'; \
                    if (process.platform === 'win32') { \
                        if (process.env.vervetestkey !== '123') return 'win-get-ci'; \
                        if (!('VERVETESTKEY' in process.env)) return 'win-has-ci'; \
                        if (Object.getOwnPropertyDescriptor(process.env, 'VERVETESTKEY')?.value !== '123') return 'win-desc-ci'; \
                        process.env.VERVETESTKEY = '456'; \
                        if (process.env.VerveTestKey !== '456') return 'win-set-ci'; \
                        delete process.env.vervetestkey; \
                        if ('VerveTestKey' in process.env) return 'win-del-ci'; \
                    } else { \
                        delete process.env.VerveTestKey; \
                        if ('VerveTestKey' in process.env) return 'del-exact'; \
                    } \
                    const sym = Symbol('s'); \
                    process.env[sym] = 99; \
                    if (process.env[sym] !== 99) return 'sym'; \
                    return 'ok'; \
                })()",
            )
            .expect("env traps")
            .as_string()
            .expect("string")
            .to_std_string_escaped();
        assert_eq!(ok, "ok");
    }

    #[test]
    fn assigning_process_env_before_read_replaces_lazy_accessor() {
        let mut rt = Runtime::new();
        let ok = rt
            .eval(
                "process.env = { CUSTOM: 'yes' }; \
                 process.env.CUSTOM === 'yes' \
                 && typeof Object.getOwnPropertyDescriptor(process, 'env').value === 'object'",
            )
            .expect("direct set")
            .to_boolean();
        assert!(ok);
    }
}

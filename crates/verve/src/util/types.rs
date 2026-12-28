//! Engine primitives, value type checks, and Node's `util.types`.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsSymbol, JsValue, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{
        JsArrayBuffer, JsDataView, JsDate, JsGenerator, JsMap, JsMapIterator, JsPromise, JsProxy,
        JsRegExp, JsSet, JsSetIterator, JsSharedArrayBuffer, JsTypedArray, JsWeakMap, JsWeakSet,
    },
    property::PropertyKey,
};

use crate::native::{arg, exports, get, object};

// ─── Reaching the engine's own functions ─────────────────────────────────────────────────────

/// `Object[name]`: `keys`, `getOwnPropertyDescriptor`, `is`…
fn object_fn(context: &mut Context, name: &str) -> JsResult<JsValue> {
    context
        .intrinsics()
        .constructors()
        .object()
        .constructor()
        .get(JsString::from(name), context)
}

pub(super) fn call_object_fn(
    context: &mut Context,
    name: &str,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let f = object_fn(context, name)?;
    crate::call(context, &f, &JsValue::undefined(), args)
}

/// `Object.prototype.toString.call(value)`: `[object Map]`.
pub(super) fn object_tag(value: &JsValue, context: &mut Context) -> JsResult<String> {
    let prototype = context.intrinsics().constructors().object().prototype();
    let to_string = prototype.get(js_string!("toString"), context)?;
    Ok(crate::print(&crate::call(context, &to_string, value, &[])?))
}

/// `Object.is(a, b)`: SameValue.
pub(super) fn same_value(a: &JsValue, b: &JsValue) -> bool {
    JsValue::same_value(a, b)
}

/// The items `Array.from` makes of `value`: a map's entries, a set's values.
pub(super) fn items(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let from = context
        .intrinsics()
        .constructors()
        .array()
        .constructor()
        .get(js_string!("from"), context)?;
    let all = crate::call(
        context,
        &from,
        &JsValue::undefined(),
        std::slice::from_ref(value),
    )?;
    crate::native::list_of(&all, context)
}

/// A property as `Object.getOwnPropertyDescriptor` describes it.
pub(super) struct Descriptor {
    pub(super) value: Option<JsValue>,
    pub(super) get: Option<JsValue>,
    pub(super) set: Option<JsValue>,
    pub(super) enumerable: bool,
}

pub(super) fn descriptor(
    target: &JsObject,
    key: &PropertyKey,
    context: &mut Context,
) -> JsResult<Option<Descriptor>> {
    let described = call_object_fn(
        context,
        "getOwnPropertyDescriptor",
        &[target.clone().into(), key.into()],
    )?;
    let Some(described) = described.as_object() else {
        return Ok(None);
    };
    let field = |name: &str, context: &mut Context| -> JsResult<Option<JsValue>> {
        if described.has_own_property(JsString::from(name), context)? {
            Ok(Some(described.get(JsString::from(name), context)?))
        } else {
            Ok(None)
        }
    };
    let value = field("value", context)?;
    let get = field("get", context)?.filter(|g| !g.is_undefined());
    let set = field("set", context)?.filter(|s| !s.is_undefined());
    let enumerable = described
        .get(js_string!("enumerable"), context)?
        .to_boolean();
    Ok(Some(Descriptor {
        value,
        get,
        set,
        enumerable,
    }))
}

pub(super) fn has_own(
    target: &JsObject,
    key: impl Into<PropertyKey>,
    context: &mut Context,
) -> JsResult<bool> {
    target.has_own_property(key, context)
}

/// Whether `key` is an array index: `"0"`, `"12"`, not `"01"` or `"-1"`.
pub(super) fn is_index(key: &PropertyKey) -> bool {
    match key {
        PropertyKey::Index(_) => true,
        PropertyKey::String(text) => {
            let text = text.to_std_string_escaped();
            !text.is_empty()
                && (text == "0" || !text.starts_with('0'))
                && text.bytes().all(|b| b.is_ascii_digit())
                && text.parse::<u64>().is_ok_and(|n| n < u32::MAX as u64)
        }
        PropertyKey::Symbol(_) => false,
    }
}

/// An object's own keys, as `inspect` lists them: enumerable strings and symbols, or every one
/// with `showHidden`.
pub(super) fn own_keys(
    target: &JsObject,
    hidden: bool,
    context: &mut Context,
) -> JsResult<Vec<PropertyKey>> {
    let names = call_object_fn(
        context,
        if hidden {
            "getOwnPropertyNames"
        } else {
            "keys"
        },
        &[target.clone().into()],
    )?;
    let mut keys = Vec::new();
    for name in crate::native::list_of(&names, context)? {
        keys.push(name.to_property_key(context)?);
    }
    let symbols = call_object_fn(context, "getOwnPropertySymbols", &[target.clone().into()])?;
    for symbol in crate::native::list_of(&symbols, context)? {
        let key = symbol.to_property_key(context)?;
        if hidden || descriptor(target, &key, context)?.is_some_and(|d| d.enumerable) {
            keys.push(key);
        }
    }
    Ok(keys)
}

// ─── What a value is ─────────────────────────────────────────────────────────────────────────

pub(super) fn is_error(target: &JsObject, context: &mut Context) -> bool {
    if target.is::<boa_engine::builtins::error::Error>() {
        return true;
    }
    let prototype = context.intrinsics().constructors().error().prototype();
    target
        .prototype()
        .is_some_and(|p| crate::native::inherits(&p, &prototype))
}

/// A boxed primitive's kind and value: `new Number(3)` is `("Number", 3)`.
pub(super) fn boxed(target: &JsObject) -> Option<(&'static str, JsValue)> {
    if let Some(n) = target.downcast_ref::<f64>() {
        return Some(("Number", JsValue::from(*n)));
    }
    if let Some(b) = target.downcast_ref::<bool>() {
        return Some(("Boolean", JsValue::from(*b)));
    }
    if let Some(s) = target.downcast_ref::<JsString>() {
        return Some(("String", JsValue::from(s.clone())));
    }
    if let Some(s) = target.downcast_ref::<JsSymbol>() {
        return Some(("Symbol", JsValue::from(s.clone())));
    }
    if let Some(n) = target.downcast_ref::<boa_engine::JsBigInt>() {
        return Some(("BigInt", JsValue::from(n.clone())));
    }
    None
}

/// The kind of function: `"AsyncGeneratorFunction"`, `"AsyncFunction"`, `"GeneratorFunction"`
/// or `"Function"`, read from the `Symbol.toStringTag` of what it inherits.
pub(super) fn function_kind(target: &JsObject, context: &mut Context) -> JsResult<String> {
    let tag = match target.prototype() {
        Some(prototype) => prototype.get(JsSymbol::to_string_tag(), context)?,
        None => JsValue::undefined(),
    };
    Ok(
        match tag
            .as_string()
            .map(|t| t.to_std_string_escaped())
            .as_deref()
        {
            Some(kind @ ("AsyncFunction" | "GeneratorFunction" | "AsyncGeneratorFunction")) => {
                kind.to_owned()
            }
            _ => "Function".to_owned(),
        },
    )
}

/// Whether a function is a class: one written in JavaScript whose `prototype` cannot be
/// written, which only a `class` has.
pub(super) fn is_class(target: &JsObject, context: &mut Context) -> JsResult<bool> {
    if !target.is::<boa_engine::builtins::function::OrdinaryFunction>() {
        return Ok(false);
    }
    let key: PropertyKey = js_string!("prototype").into();
    Ok(descriptor(target, &key, context)?.is_some_and(|d| {
        d.value.is_some() && d.get.is_none() && !writable(target, &key, context).unwrap_or(true)
    }))
}

fn writable(target: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool> {
    let described = call_object_fn(
        context,
        "getOwnPropertyDescriptor",
        &[target.clone().into(), key.into()],
    )?;
    Ok(get(&described, "writable", context)?.to_boolean())
}

pub(super) fn function_name(target: &JsObject, context: &mut Context) -> JsResult<String> {
    let name = target.get(js_string!("name"), context)?;
    Ok(if name.is_string() {
        crate::print(&name)
    } else {
        String::new()
    })
}

/// The name of the class `target` is an instance of: the first `constructor` up its prototype
/// chain that is a named function it is an instance of. `None` for a null-prototype object.
pub(super) fn constructor_name(
    target: &JsObject,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let mut at = Some(target.clone());
    let mut first = true;
    let mut depth = 0;
    let key: PropertyKey = js_string!("constructor").into();
    while let Some(object) = at {
        depth += 1;
        if depth > 1000 {
            break;
        }
        if let Some(found) = descriptor(&object, &key, context)?
            && let Some(constructor) = found.value.and_then(|v| v.as_object())
            && constructor.is_callable()
        {
            let name = function_name(&constructor, context)?;
            if !name.is_empty()
                && JsValue::from(target.clone())
                    .instance_of(&constructor.into(), context)
                    .unwrap_or(false)
            {
                return Ok(Some(name));
            }
        }
        at = object.prototype();
        if first && at.is_none() {
            return Ok(None);
        }
        first = false;
    }
    Ok(Some("Object".to_owned()))
}

// ─── util.types ──────────────────────────────────────────────────────────────────────────────

fn typed_kind(value: &JsValue) -> Option<String> {
    let typed = JsTypedArray::from_object(value.as_object()?).ok()?;
    typed.kind().map(|k| format!("{k:?}Array"))
}

macro_rules! typed_check {
    ($name:literal, $kind:literal) => {
        ($name, 1, |_, args, _| {
            Ok(typed_kind(&arg(args, 0)).is_some_and(|k| k == $kind).into())
        })
    };
}

fn is_object_of<T>(value: &JsValue, check: fn(JsObject) -> Option<T>) -> bool {
    value.as_object().and_then(check).is_some()
}

const TYPES: &[(&str, usize, NativeFunctionPointer)] = &[
    ("isAnyArrayBuffer", 1, |_, args, _| {
        let v = arg(args, 0);
        Ok((is_object_of(&v, |o| JsArrayBuffer::from_object(o).ok())
            || is_object_of(&v, |o| JsSharedArrayBuffer::from_object(o).ok()))
        .into())
    }),
    ("isArrayBuffer", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsArrayBuffer::from_object(o).ok()).into())
    }),
    ("isSharedArrayBuffer", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsSharedArrayBuffer::from_object(o).ok()).into())
    }),
    ("isArrayBufferView", 1, |_, args, _| {
        let v = arg(args, 0);
        Ok((is_object_of(&v, |o| JsTypedArray::from_object(o).ok())
            || is_object_of(&v, |o| JsDataView::from_object(o).ok()))
        .into())
    }),
    ("isTypedArray", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsTypedArray::from_object(o).ok()).into())
    }),
    ("isDataView", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsDataView::from_object(o).ok()).into())
    }),
    typed_check!("isUint8Array", "Uint8Array"),
    typed_check!("isUint8ClampedArray", "Uint8ClampedArray"),
    typed_check!("isUint16Array", "Uint16Array"),
    typed_check!("isUint32Array", "Uint32Array"),
    typed_check!("isInt8Array", "Int8Array"),
    typed_check!("isInt16Array", "Int16Array"),
    typed_check!("isInt32Array", "Int32Array"),
    typed_check!("isFloat16Array", "Float16Array"),
    typed_check!("isFloat32Array", "Float32Array"),
    typed_check!("isFloat64Array", "Float64Array"),
    typed_check!("isBigInt64Array", "BigInt64Array"),
    typed_check!("isBigUint64Array", "BigUint64Array"),
    ("isAsyncFunction", 1, |_, args, cx| {
        let Some(f) = arg(args, 0).as_object().filter(|o| o.is_callable()) else {
            return Ok(false.into());
        };
        Ok(function_kind(&f, cx)?.starts_with("Async").into())
    }),
    ("isGeneratorFunction", 1, |_, args, cx| {
        let Some(f) = arg(args, 0).as_object().filter(|o| o.is_callable()) else {
            return Ok(false.into());
        };
        Ok(function_kind(&f, cx)?.ends_with("GeneratorFunction").into())
    }),
    ("isGeneratorObject", 1, |_, args, cx| {
        let v = arg(args, 0);
        if is_object_of(&v, |o| JsGenerator::from_object(o).ok()) {
            return Ok(true.into());
        }
        Ok((v.is_object() && object_tag(&v, cx)? == "[object AsyncGenerator]").into())
    }),
    ("isMap", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsMap::from_object(o).ok()).into())
    }),
    ("isSet", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsSet::from_object(o).ok()).into())
    }),
    ("isWeakMap", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsWeakMap::from_object(o).ok()).into())
    }),
    ("isWeakSet", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsWeakSet::from_object(o).ok()).into())
    }),
    ("isMapIterator", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsMapIterator::from_object(o).ok()).into())
    }),
    ("isSetIterator", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsSetIterator::from_object(o).ok()).into())
    }),
    ("isDate", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsDate::from_object(o).ok()).into())
    }),
    ("isRegExp", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsRegExp::from_object(o).ok()).into())
    }),
    ("isPromise", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsPromise::from_object(o).ok()).into())
    }),
    ("isProxy", 1, |_, args, _| {
        Ok(is_object_of(&arg(args, 0), |o| JsProxy::from_object(o).ok()).into())
    }),
    ("isNativeError", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.is::<boa_engine::builtins::error::Error>())
            .into())
    }),
    ("isBoxedPrimitive", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| boxed(&o).is_some())
            .into())
    }),
    ("isNumberObject", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.downcast_ref::<f64>().is_some())
            .into())
    }),
    ("isStringObject", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.downcast_ref::<JsString>().is_some())
            .into())
    }),
    ("isBooleanObject", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.downcast_ref::<bool>().is_some())
            .into())
    }),
    ("isSymbolObject", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.downcast_ref::<JsSymbol>().is_some())
            .into())
    }),
    ("isBigIntObject", 1, |_, args, _| {
        Ok(arg(args, 0)
            .as_object()
            .is_some_and(|o| o.downcast_ref::<boa_engine::JsBigInt>().is_some())
            .into())
    }),
    ("isArgumentsObject", 1, |_, args, cx| {
        let v = arg(args, 0);
        Ok((v.is_object() && object_tag(&v, cx)? == "[object Arguments]").into())
    }),
    ("isModuleNamespaceObject", 1, |_, args, cx| {
        let v = arg(args, 0);
        Ok((v.is_object() && object_tag(&v, cx)? == "[object Module]").into())
    }),
    ("isExternal", 1, |_, _, _| Ok(false.into())),
    ("isKeyObject", 1, |_, _, _| Ok(false.into())),
    ("isCryptoKey", 1, |_, args, cx| {
        let v = arg(args, 0);
        Ok((v.is_object() && object_tag(&v, cx)? == "[object CryptoKey]").into())
    }),
    ("isWeakRef", 1, |_, args, cx| {
        let v = arg(args, 0);
        Ok((v.is_object() && object_tag(&v, cx)? == "[object WeakRef]").into())
    }),
];

/// `require('util/types')`.
pub(crate) fn types_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let util = crate::modules::node_module(context, "util")?;
    get(&util, "types", context)
}

pub(super) fn make_types(context: &mut Context) -> JsResult<JsObject> {
    let types = object(context);
    exports(context, &types, TYPES)?;
    Ok(types)
}

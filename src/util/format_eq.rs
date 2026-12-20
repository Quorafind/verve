//! `util.format` / `console_text` and deep equality (`isDeepStrictEqual` / `assert`).

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::{
        JsArrayBuffer, JsDataView, JsDate, JsMap, JsProxy, JsRegExp, JsSet, JsTypedArray,
    },
    property::PropertyKey,
};

use crate::native::{js_text, text_of};

use super::Compact;
use super::inspect::{Options, default_options, inspect, number_text};
use super::types::{
    boxed, descriptor, function_name, has_own, is_error, is_index, items, object_tag, own_keys,
    same_value,
};

// ─── format ──────────────────────────────────────────────────────────────────────────────────

/// The names of the engine's own classes: an object whose `toString` is one of theirs is
/// written by `%s` as `inspect` would write it.
const BUILT_IN_OBJECTS: &[&str] = &[
    "Object",
    "Function",
    "Array",
    "Number",
    "Boolean",
    "String",
    "Symbol",
    "Date",
    "Promise",
    "RegExp",
    "Error",
    "AggregateError",
    "EvalError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "TypeError",
    "URIError",
    "ArrayBuffer",
    "Uint8Array",
    "Int8Array",
    "Uint16Array",
    "Int16Array",
    "Uint32Array",
    "Int32Array",
    "Float32Array",
    "Float64Array",
    "Uint8ClampedArray",
    "BigUint64Array",
    "BigInt64Array",
    "DataView",
    "Map",
    "BigInt",
    "Set",
    "WeakMap",
    "WeakSet",
    "Proxy",
    "Reflect",
    "SharedArrayBuffer",
    "WeakRef",
    "FinalizationRegistry",
];

fn has_built_in_to_string(target: &JsObject, context: &mut Context) -> JsResult<bool> {
    if JsProxy::from_object(target.clone()).is_ok() {
        return Ok(true);
    }
    if !target.get(js_string!("toString"), context)?.is_callable() {
        return Ok(true);
    }
    if has_own(target, js_string!("toString"), context)? {
        return Ok(false);
    }
    let mut pointer = target.clone();
    loop {
        match pointer.prototype() {
            None => return Ok(true),
            Some(next) => {
                pointer = next;
                if has_own(&pointer, js_string!("toString"), context)? {
                    break;
                }
            }
        }
    }
    let key: PropertyKey = js_string!("constructor").into();
    let Some(found) = descriptor(&pointer, &key, context)? else {
        return Ok(false);
    };
    let Some(constructor) = found.value.and_then(|v| v.as_object()) else {
        return Ok(false);
    };
    if !constructor.is_callable() {
        return Ok(false);
    }
    let name = function_name(&constructor, context)?;
    Ok(BUILT_IN_OBJECTS.contains(&name.as_str()))
}

/// `JSON.stringify`, with a cycle written `[Circular]` as `%j` writes it.
fn json_text(value: &JsValue, context: &mut Context) -> JsResult<String> {
    let json = context.intrinsics().objects().json();
    let stringify = json.get(js_string!("stringify"), context)?;
    match crate::call(
        context,
        &stringify,
        &json.into(),
        std::slice::from_ref(value),
    ) {
        Ok(out) => Ok(if out.is_undefined() {
            "undefined".into()
        } else {
            crate::print(&out)
        }),
        Err(error) => {
            let text = crate::describe(context, &error);
            if text.contains("ircular") || text.contains("cyclic") {
                Ok("[Circular]".into())
            } else {
                Err(error)
            }
        }
    }
}

/// `util.formatWithOptions(options, ...args)`: the first argument as a pattern when it is a
/// string, the rest after it — strings as they are, everything else inspected.
pub(crate) fn format(
    args: &[JsValue],
    options: &Options,
    context: &mut Context,
) -> JsResult<String> {
    let Some(first) = args.first() else {
        return Ok(String::new());
    };
    let mut out = String::new();
    let mut next = 0usize;
    if let Some(pattern) = first.as_string() {
        next = 1;
        let pattern = pattern.to_std_string_escaped();
        let mut chars = pattern.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let Some(&spec) = chars.peek() else {
                out.push('%');
                continue;
            };
            if spec == '%' {
                chars.next();
                out.push('%');
                continue;
            }
            if !matches!(spec, 's' | 'd' | 'i' | 'f' | 'j' | 'o' | 'O' | 'c') {
                out.push('%');
                continue;
            }
            if next >= args.len() {
                out.push('%');
                continue;
            }
            chars.next();
            let value = &args[next];
            next += 1;
            let piece = match spec {
                's' => {
                    if let Some(n) = value.as_number() {
                        number_text(n, false)
                    } else if let Some(n) = value.as_bigint() {
                        format!("{}n", n.to_string_radix(10))
                    } else if let Some(target) = value.as_object().filter(|o| !o.is_callable()) {
                        if has_built_in_to_string(&target, context)? {
                            let mut shallow = options.clone();
                            shallow.depth = 0.;
                            shallow.colors = false;
                            shallow.compact = Compact::Level(3);
                            inspect(value, &shallow, context)?
                        } else {
                            text_of(value, context)?
                        }
                    } else if value.is_symbol() {
                        crate::print(value)
                    } else {
                        text_of(value, context)?
                    }
                }
                'd' => {
                    if let Some(n) = value.as_bigint() {
                        format!("{}n", n.to_string_radix(10))
                    } else if value.is_symbol() {
                        "NaN".into()
                    } else {
                        number_text(value.to_number(context).unwrap_or(f64::NAN), false)
                    }
                }
                'i' => {
                    if let Some(n) = value.as_bigint() {
                        format!("{}n", n.to_string_radix(10))
                    } else if value.is_symbol() {
                        "NaN".into()
                    } else {
                        let parse = crate::native::global(context, "parseInt")?;
                        let text = text_of(value, context)?;
                        let n =
                            crate::call(context, &parse, &JsValue::undefined(), &[js_text(&text)])?;
                        number_text(n.to_number(context)?, false)
                    }
                }
                'f' => {
                    if value.is_symbol() {
                        "NaN".into()
                    } else {
                        let parse = crate::native::global(context, "parseFloat")?;
                        let text = text_of(value, context)?;
                        let n =
                            crate::call(context, &parse, &JsValue::undefined(), &[js_text(&text)])?;
                        number_text(n.to_number(context)?, false)
                    }
                }
                'j' => json_text(value, context)?,
                'o' => {
                    let mut all = options.clone();
                    all.show_hidden = true;
                    all.depth = 4.;
                    inspect(value, &all, context)?
                }
                'O' => inspect(value, options, context)?,
                _ => String::new(),
            };
            out.push_str(&piece);
        }
    }
    for (at, value) in args.iter().enumerate().skip(next) {
        if at > 0 {
            out.push(' ');
        }
        if value.is_string() {
            out.push_str(&crate::print(value));
        } else {
            out.push_str(&inspect(value, options, context)?);
        }
    }
    Ok(out)
}

/// What `console.log(...args)` writes: `util.format`'s line.
pub(crate) fn console_text(args: &[JsValue], context: &mut Context) -> JsResult<String> {
    let options = default_options(context)?;
    format(args, &options, context)
}

// ─── Deep equality ───────────────────────────────────────────────────────────────────────────

/// Whether `a` and `b` are deeply equal, as `assert.deepStrictEqual` (with `strict`) or
/// `assert.deepEqual` decides.
pub(crate) fn deep_equal(
    a: &JsValue,
    b: &JsValue,
    strict: bool,
    context: &mut Context,
) -> JsResult<bool> {
    let mut memo = Vec::new();
    inner_equal(a, b, strict, &mut memo, context)
}

fn loose_equals(a: &JsValue, b: &JsValue, context: &mut Context) -> JsResult<bool> {
    a.equals(b, context)
}

fn inner_equal(
    a: &JsValue,
    b: &JsValue,
    strict: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
) -> JsResult<bool> {
    if a.strict_equals(b) {
        return Ok(!strict || same_value(a, b) || !a.is_number());
    }
    let (Some(x), Some(y)) = (a.as_object(), b.as_object()) else {
        if strict {
            return Ok(
                a.as_number().is_some_and(f64::is_nan) && b.as_number().is_some_and(f64::is_nan)
            );
        }
        if a.is_object() || b.is_object() {
            return Ok(false);
        }
        let nan = a.as_number().is_some_and(f64::is_nan) && b.as_number().is_some_and(f64::is_nan);
        return Ok(nan || loose_equals(a, b, context)?);
    };
    if strict {
        let same = match (x.prototype(), y.prototype()) {
            (None, None) => true,
            (Some(p), Some(q)) => JsObject::equals(&p, &q),
            _ => false,
        };
        if !same {
            return Ok(false);
        }
    }
    if object_tag(a, context)? != object_tag(b, context)? {
        return Ok(false);
    }
    if memo
        .iter()
        .any(|(p, q)| JsObject::equals(p, &x) && JsObject::equals(q, &y))
    {
        return Ok(true);
    }
    memo.push((x.clone(), y.clone()));
    let outcome = compare_objects(&x, &y, strict, memo, context);
    memo.pop();
    outcome
}

fn compare_objects(
    x: &JsObject,
    y: &JsObject,
    strict: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
) -> JsResult<bool> {
    let (a, b): (JsValue, JsValue) = (x.clone().into(), y.clone().into());
    if x.is_array() {
        if !y.is_array() {
            return Ok(false);
        }
        let la = x.get(js_string!("length"), context)?.to_length(context)?;
        let lb = y.get(js_string!("length"), context)?.to_length(context)?;
        if la != lb {
            return Ok(false);
        }
        for at in 0..la as u32 {
            let (ha, hb) = (has_own(x, at, context)?, has_own(y, at, context)?);
            if strict && ha != hb {
                return Ok(false);
            }
            let (va, vb) = (x.get(at, context)?, y.get(at, context)?);
            if !inner_equal(&va, &vb, strict, memo, context)? {
                return Ok(false);
            }
        }
        return keys_equal(x, y, strict, true, memo, context);
    }
    if let Ok(date) = JsDate::from_object(x.clone()) {
        let Ok(other) = JsDate::from_object(y.clone()) else {
            return Ok(false);
        };
        let (ta, tb) = (
            date.get_time(context)?.to_number(context)?,
            other.get_time(context)?.to_number(context)?,
        );
        if !(ta == tb || (ta.is_nan() && tb.is_nan())) {
            return Ok(false);
        }
    } else if JsRegExp::from_object(x.clone()).is_ok() {
        if JsRegExp::from_object(y.clone()).is_err() {
            return Ok(false);
        }
        for key in ["source", "flags", "lastIndex"] {
            let (va, vb) = (
                x.get(JsString::from(key), context)?,
                y.get(JsString::from(key), context)?,
            );
            if !va.strict_equals(&vb) {
                return Ok(false);
            }
        }
    } else if is_error(x, context) {
        if !is_error(y, context) {
            return Ok(false);
        }
        for key in ["message", "name"] {
            let (va, vb) = (
                x.get(JsString::from(key), context)?,
                y.get(JsString::from(key), context)?,
            );
            if !va.strict_equals(&vb) {
                return Ok(false);
            }
        }
    } else if JsTypedArray::from_object(x.clone()).is_ok()
        || JsDataView::from_object(x.clone()).is_ok()
    {
        let (Some(ba), Some(bb)) = (
            crate::encoding::bytes_of(&a, context)?,
            crate::encoding::bytes_of(&b, context)?,
        ) else {
            return Ok(false);
        };
        if ba != bb {
            return Ok(false);
        }
        // A float array's `NaN`s and `-0`s compare as numbers would in loose mode — rare
        // enough that the bytes decide.
        return keys_equal_filtered(x, y, strict, memo, context, true);
    } else if let Ok(set) = JsSet::from_object(x.clone()) {
        let Ok(other) = JsSet::from_object(y.clone()) else {
            return Ok(false);
        };
        if set.size() != other.size() {
            return Ok(false);
        }
        if !set_equal(&a, &b, &other, strict, memo, context)? {
            return Ok(false);
        }
    } else if let Ok(map) = JsMap::from_object(x.clone()) {
        let Ok(other) = JsMap::from_object(y.clone()) else {
            return Ok(false);
        };
        if map.get_size(context)?.to_length(context)?
            != other.get_size(context)?.to_length(context)?
        {
            return Ok(false);
        }
        if !map_equal(&a, &b, &other, strict, memo, context)? {
            return Ok(false);
        }
    } else if JsArrayBuffer::from_object(x.clone()).is_ok() {
        let (Some(ba), Some(bb)) = (
            crate::encoding::bytes_of(&a, context)?,
            crate::encoding::bytes_of(&b, context)?,
        ) else {
            return Ok(false);
        };
        if ba != bb {
            return Ok(false);
        }
    } else if let Some((kind, va)) = boxed(x) {
        let Some((other_kind, vb)) = boxed(y) else {
            return Ok(false);
        };
        if kind != other_kind || !same_value(&va, &vb) {
            return Ok(false);
        }
    } else if y.is_array()
        || JsDate::from_object(y.clone()).is_ok()
        || JsRegExp::from_object(y.clone()).is_ok()
        || JsTypedArray::from_object(y.clone()).is_ok()
        || JsSet::from_object(y.clone()).is_ok()
        || JsMap::from_object(y.clone()).is_ok()
        || boxed(y).is_some()
        || is_error(y, context)
    {
        return Ok(false);
    }
    keys_equal(x, y, strict, false, memo, context)
}

fn keys_equal(
    x: &JsObject,
    y: &JsObject,
    strict: bool,
    array: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
) -> JsResult<bool> {
    keys_equal_filtered(x, y, strict, memo, context, array)
}

/// Both have the same own enumerable keys (and, strictly, symbols), each with equal values.
fn keys_equal_filtered(
    x: &JsObject,
    y: &JsObject,
    strict: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
    skip_indices: bool,
) -> JsResult<bool> {
    let mut ka = own_keys(x, false, context)?;
    let mut kb = own_keys(y, false, context)?;
    if skip_indices {
        ka.retain(|k| !is_index(k));
        kb.retain(|k| !is_index(k));
    }
    if !strict {
        ka.retain(|k| !matches!(k, PropertyKey::Symbol(_)));
        kb.retain(|k| !matches!(k, PropertyKey::Symbol(_)));
    }
    if ka.len() != kb.len() {
        return Ok(false);
    }
    for key in &ka {
        let listed = match descriptor(y, key, context)? {
            Some(d) => d.enumerable,
            None => false,
        };
        if !listed {
            return Ok(false);
        }
    }
    for key in ka {
        let (va, vb) = (x.get(key.clone(), context)?, y.get(key, context)?);
        if !inner_equal(&va, &vb, strict, memo, context)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn set_equal(
    a: &JsValue,
    b: &JsValue,
    other: &JsSet,
    strict: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
) -> JsResult<bool> {
    let mine = items(a, context)?;
    let theirs = items(b, context)?;
    let mut matched = vec![false; theirs.len()];
    for item in mine {
        if !item.is_object() && other.has(item.clone()) {
            if let Some(at) = theirs.iter().position(|t| same_value(t, &item)) {
                matched[at] = true;
            }
            continue;
        }
        let mut found = false;
        for (at, candidate) in theirs.iter().enumerate() {
            if matched[at] {
                continue;
            }
            if inner_equal(&item, candidate, strict, memo, context)? {
                matched[at] = true;
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

fn map_equal(
    a: &JsValue,
    b: &JsValue,
    other: &JsMap,
    strict: bool,
    memo: &mut Vec<(JsObject, JsObject)>,
    context: &mut Context,
) -> JsResult<bool> {
    let mine = items(a, context)?;
    let theirs = items(b, context)?;
    let mut matched = vec![false; theirs.len()];
    for pair in mine {
        let pair = crate::native::list_of(&pair, context)?;
        let (key, value) = (pair[0].clone(), pair[1].clone());
        if !key.is_object() {
            if other.has(key.clone(), context)?.to_boolean() {
                let theirs_value = other.get(key.clone(), context)?;
                if !inner_equal(&value, &theirs_value, strict, memo, context)? {
                    return Ok(false);
                }
                if let Some(at) = theirs.iter().position(|t| {
                    crate::native::list_of(t, context)
                        .ok()
                        .is_some_and(|p| same_value(&p[0], &key))
                }) {
                    matched[at] = true;
                }
                continue;
            }
            if strict {
                return Ok(false);
            }
        }
        let mut found = false;
        for (at, candidate) in theirs.iter().enumerate() {
            if matched[at] {
                continue;
            }
            let candidate = crate::native::list_of(candidate, context)?;
            if inner_equal(&key, &candidate[0], strict, memo, context)?
                && inner_equal(&value, &candidate[1], strict, memo, context)?
            {
                matched[at] = true;
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

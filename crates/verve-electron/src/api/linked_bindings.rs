//! `process._linkedBinding(name)`: the native bindings Electron links into its processes under
//! the names `electron_common_*`. Packages written against Electron's internals (`@electron/remote`
//! reads `electron_common_v8_util` and `electron_common_features`) call it in the main process and
//! in a renderer alike. Only the bindings below exist; Electron 39.8.10 throws an `Error` with
//! `code: 'ERR_INVALID_MODULE'` and `No such binding was linked: <name>` for any other name.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
};

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::JsWeakMap, property::PropertyDescriptor,
};
use verve::native::{self, arg};

/// What `electron_common_features` answers. Electron 39.8.10 builds (`isComponentBuild` and the
/// fake location provider are off there too) answer true for the spell checker, the PDF viewer,
/// printing and extensions; Verve has none of those four, so it says so.
const FEATURES: &[(&str, bool)] = &[
    ("isBuiltinSpellCheckerEnabled", false),
    ("isPDFViewerEnabled", false),
    ("isFakeLocationProviderEnabled", false),
    ("isPrintingEnabled", false),
    ("isComponentBuild", false),
    ("isExtensionsEnabled", false),
];

/// What the bindings keep for the whole isolate, as V8's private symbols and identity hashes are:
/// the bindings handed out, the hidden values by object, and the hashes by object. Both tables
/// are weak, so an object that nothing else holds takes its entries with it.
struct Linked {
    bindings: RefCell<HashMap<&'static str, JsObject>>,
    hidden: JsWeakMap,
    hashes: JsWeakMap,
    next_hash: Cell<u32>,
}

/// The isolate's state, made on first use.
fn linked(context: &mut Context) -> &Linked {
    if !context.has_data::<Linked>() {
        let state = Linked {
            bindings: RefCell::default(),
            hidden: JsWeakMap::new(context),
            hashes: JsWeakMap::new(context),
            next_hash: Cell::new(0x1_0000),
        };
        context.insert_data(state);
    }
    context
        .get_data::<Linked>()
        .expect("the state was just put in")
}

/// Gives the realm's `process` its `_linkedBinding`: an own, enumerable data property, as in Node.
pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    let process = native::global(context, "process")?;
    let Some(process) = process.as_object() else {
        return Ok(());
    };
    let function = native::function(context, "_linkedBinding", 1, linked_binding);
    process.define_property_or_throw(
        js_string!("_linkedBinding"),
        PropertyDescriptor::builder()
            .value(function)
            .writable(true)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

type Maker = fn(&mut Context) -> JsResult<JsObject>;

fn linked_binding(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let wanted = arg(args, 0).to_string(context)?.to_std_string_escaped();
    let (name, make): (&'static str, Maker) = match wanted.as_str() {
        "electron_common_v8_util" => ("electron_common_v8_util", v8_util),
        "electron_common_features" => ("electron_common_features", features),
        _ => {
            return Err(native::coded_error(
                context,
                &format!("No such binding was linked: {wanted}"),
                "ERR_INVALID_MODULE",
            ));
        }
    };
    // As in Node, one name is one object, however often it is asked for.
    let known = linked(context).bindings.borrow().get(name).cloned();
    if let Some(known) = known {
        return Ok(known.into());
    }
    let made = make(context)?;
    linked(context)
        .bindings
        .borrow_mut()
        .insert(name, made.clone());
    Ok(made.into())
}

fn features(context: &mut Context) -> JsResult<JsObject> {
    let binding = native::object(context);
    for (name, on) in FEATURES {
        let answer = native::closure(context, name, 0, |_, _, on: &bool, _| Ok((*on).into()), *on);
        binding.set(JsString::from(*name), answer, false, context)?;
    }
    Ok(binding)
}

type Binding = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

/// Electron 39.8.10's seven functions, in its order. Each is a plain data property of length 0
/// and no name, as gin makes them.
const V8_UTIL: [(&str, Binding); 7] = [
    ("getHiddenValue", get_hidden),
    ("setHiddenValue", set_hidden),
    ("getObjectHash", object_hash),
    // Electron answers undefined and writes no file (observed in 39.8.10), and so does this.
    ("takeHeapSnapshot", |_, _, _| Ok(JsValue::undefined())),
    ("requestGarbageCollectionForTesting", collect),
    ("triggerFatalErrorForTesting", fatal),
    ("runUntilIdle", run_until_idle),
];

fn v8_util(context: &mut Context) -> JsResult<JsObject> {
    let binding = native::object(context);
    for (name, f) in V8_UTIL {
        let function = native::function(context, "", 0, f);
        binding.set(JsString::from(name), function, false, context)?;
    }
    Ok(binding)
}

fn too_few() -> JsError {
    JsNativeError::typ()
        .with_message("Insufficient number of arguments.")
        .into()
}

/// What gin's argument conversion says when the argument at `index` is not what the function
/// takes. Electron 39.8.10 prints nothing for a number.
fn conversion_failure(index: usize, value: &JsValue, context: &mut Context) -> JsError {
    let shown = if value.is_number() {
        String::new()
    } else {
        value
            .to_string(context)
            .map(|text| text.to_std_string_escaped())
            .unwrap_or_default()
    };
    JsNativeError::typ()
        .with_message(format!(
            "Error processing argument at index {index}, conversion failure from {shown}"
        ))
        .into()
}

/// The object argument and the string key after it, checked the way gin does.
fn target_and_key(
    args: &[JsValue],
    wanted: usize,
    context: &mut Context,
) -> JsResult<(JsObject, JsString)> {
    if args.len() < wanted {
        return Err(too_few());
    }
    let Some(target) = args[0].as_object() else {
        return Err(conversion_failure(0, &args[0], context));
    };
    let Some(key) = args[1].as_string() else {
        return Err(conversion_failure(1, &args[1], context));
    };
    Ok((target, key))
}

/// The record of `target`'s hidden values, made when `create` is set. It has no prototype, so a
/// name such as `__proto__` is an ordinary key.
fn record_of(target: &JsObject, create: bool, context: &mut Context) -> JsResult<Option<JsObject>> {
    let table = linked(context).hidden.clone();
    if let Some(record) = table.get(target, context)?.as_object() {
        return Ok(Some(record));
    }
    if !create {
        return Ok(None);
    }
    let record = JsObject::with_null_proto_in(context.heap_mut());
    table.set(target, record.clone().into(), context)?;
    Ok(Some(record))
}

/// `getHiddenValue(object, name)`: what `setHiddenValue` put on that very object, or undefined.
/// The values are kept beside the object, in a weak table, so no script lists them, a frozen
/// object takes them, and a Proxy has its own, whatever its traps do.
fn get_hidden(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, key) = target_and_key(args, 2, context)?;
    match record_of(&target, false, context)? {
        Some(record) => record.get(key, context),
        None => Ok(JsValue::undefined()),
    }
}

fn set_hidden(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (target, key) = target_and_key(args, 3, context)?;
    if let Some(record) = record_of(&target, true, context)? {
        record.set(key, args[2].clone(), false, context)?;
    }
    Ok(JsValue::undefined())
}

/// `getObjectHash(object)`: a number that stays the same for the object as long as it lives.
fn object_hash(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(first) = args.first() else {
        return Err(too_few());
    };
    let Some(target) = first.as_object() else {
        return Err(conversion_failure(0, first, context));
    };
    let table = linked(context).hashes.clone();
    let known = table.get(&target, context)?;
    if !known.is_undefined() {
        return Ok(known);
    }
    let next = &linked(context).next_hash;
    let hash = next.get();
    next.set(hash.wrapping_add(1));
    table.set(&target, hash.into(), context)?;
    Ok(hash.into())
}

/// `requestGarbageCollectionForTesting()`: collects. Electron 39.8.10 without `--expose-gc` ends
/// the process with a fatal V8 error here; a collection is all a caller can have asked for.
fn collect(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    context.collect_gc();
    Ok(JsValue::undefined())
}

/// `runUntilIdle()`: the jobs queued so far run before it returns.
fn run_until_idle(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    context.run_jobs()?;
    Ok(JsValue::undefined())
}

/// `triggerFatalErrorForTesting()` crashes Electron on purpose; Verve does not end the process
/// for a test hook.
fn fatal(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Err(native::coded_error(
        context,
        "triggerFatalErrorForTesting is not supported: Verve does not crash on purpose",
        "ERR_NOT_SUPPORTED",
    ))
}

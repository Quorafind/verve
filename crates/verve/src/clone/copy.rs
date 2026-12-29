//! Copying a value out of a realm into a [`Tree`], and a [`Tree`] into a realm again: the
//! structured clone algorithm's two halves.

use std::collections::HashMap;

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::{
        AlignedVec, JsArray, JsArrayBuffer, JsAsyncGenerator, JsDataView, JsDate, JsGenerator,
        JsMap, JsPromise, JsProxy, JsRegExp, JsSet, JsSharedArrayBuffer, JsTypedArray, JsWeakMap,
        JsWeakSet, js_typed_array_from_kind,
    },
    property::PropertyKey,
};

use super::tree::{CloneText, Tree, ViewKind};
use crate::native::type_error;
use crate::web::clone_text;

/// What has been copied so far, numbered in the order it was met.
type Seen = HashMap<JsObject, usize>;

/// The error a value that cannot be cloned is refused with, in Node's words: a `DOMException`
/// named `DataCloneError`, without the page-API prefix `structuredClone` puts on its own.
fn clone_error(context: &mut Context, value: &JsValue) -> JsError {
    let message = clone_text(context, value);
    crate::dom_events::dom_exception_error(context, &message, "DataCloneError")
}

/// `value`, out of `context`'s realm, as `structuredClone` copies it.
pub(super) fn out(value: &JsValue, context: &mut Context) -> JsResult<Tree> {
    copy(value, context, &mut Seen::new(), false, &[])
}

/// Like [`out`], also sharing `SharedArrayBuffer`s and views over them across threads in the same
/// process (as `node:worker_threads` does).
pub(super) fn out_shared(value: &JsValue, context: &mut Context) -> JsResult<Tree> {
    copy(value, context, &mut Seen::new(), true, &[])
}

/// Like [`out`], replacing any `MessagePort` in `ports` with [`Tree::TransferredPort`].
pub(super) fn out_with_ports(
    value: &JsValue,
    ports: &[JsObject],
    context: &mut Context,
) -> JsResult<Tree> {
    copy(value, context, &mut Seen::new(), false, ports)
}

fn copy(
    value: &JsValue,
    from: &mut Context,
    seen: &mut Seen,
    allow_shared: bool,
    ports: &[JsObject],
) -> JsResult<Tree> {
    let Some(source) = value.as_object() else {
        return primitive(value, from);
    };
    if let Some(at) = seen.get(&source) {
        return Ok(Tree::Seen(*at));
    }
    if source.is_callable() || refused_with(&source, from, allow_shared) {
        return Err(clone_error(from, value));
    }
    // Numbered before what is inside it, so what refers back to it finds it.
    let number = seen.len();
    seen.insert(source.clone(), number);
    if crate::dom_events::is_port(&source) {
        let Some(index) = ports.iter().position(|p| JsObject::equals(p, &source)) else {
            return Err(clone_error(from, value));
        };
        return Ok(Tree::TransferredPort(index));
    }
    if let Some(leaf) = leaf(value, &source, from, allow_shared)? {
        return Ok(leaf);
    }
    if let Some(collection) = collection(&source, from, seen, allow_shared, ports)? {
        return Ok(collection);
    }
    fields(value, &source, from, seen, allow_shared, ports)
}

/// Whether `source` stands for something alive — a promise, a generator, a proxy, a weak
/// collection or reference, a finalization registry — which no structured clone can copy,
/// whichever way it is asked for (`structuredClone`, a message to a worker, a message to
/// another process).
pub(crate) fn refused(source: &JsObject, context: &mut Context) -> bool {
    refused_with(source, context, false)
}

fn refused_with(source: &JsObject, context: &mut Context, allow_shared: bool) -> bool {
    if source.is_ordinary() {
        let obj_proto = context.intrinsics().constructors().object().prototype();
        let proto = source.prototype();
        if proto.is_none()
            || proto
                .as_ref()
                .is_some_and(|p| JsObject::equals(p, &obj_proto))
        {
            return false;
        }
    }
    if JsProxy::from_object(source.clone()).is_ok() {
        return !is_env(source, context);
    }
    let constructors = context.intrinsics().constructors();
    let weak = [
        constructors.weak_ref().prototype(),
        constructors.finalization_registry().prototype(),
    ];
    JsPromise::from_object(source.clone()).is_ok()
        || JsWeakMap::from_object(source.clone()).is_ok()
        || JsWeakSet::from_object(source.clone()).is_ok()
        || JsGenerator::from_object(source.clone()).is_ok()
        || JsAsyncGenerator::from_object(source.clone()).is_ok()
        || (!allow_shared && JsSharedArrayBuffer::from_object(source.clone()).is_ok())
        || source.prototype().is_some_and(|proto| {
            weak.iter()
                .any(|class| crate::native::inherits(&proto, class))
        })
}

/// Whether `source` is `process.env`, which is a proxy on Windows (names found whatever their
/// case) and which Node clones as the plain object of strings it stands for.
fn is_env(source: &JsObject, context: &mut Context) -> bool {
    let env = crate::native::global(context, "process")
        .and_then(|process| crate::native::get(&process, "env", context));
    env.ok()
        .and_then(|env| env.as_object())
        .is_some_and(|env| JsObject::equals(&env, source))
}

fn primitive(value: &JsValue, from: &mut Context) -> JsResult<Tree> {
    if let Some(text) = value.as_string() {
        return Ok(Tree::String(CloneText::from_js(&text)));
    }
    if value.is_symbol() {
        return Err(clone_error(from, value));
    }
    if value.is_bigint() {
        return Ok(Tree::BigInt(value.to_string(from)?.to_std_string_escaped()));
    }
    if let Some(n) = value.as_number() {
        return Ok(Tree::Number(n));
    }
    if let Some(b) = value.as_boolean() {
        return Ok(Tree::Bool(b));
    }
    Ok(if value.is_null() {
        Tree::Null
    } else {
        Tree::Undefined
    })
}

/// An object with no other values inside it: a date, a pattern, bytes, a blob.
fn leaf(
    value: &JsValue,
    source: &JsObject,
    from: &mut Context,
    allow_shared: bool,
) -> JsResult<Option<Tree>> {
    if let Ok(date) = JsDate::from_object(source.clone()) {
        let time = date.get_time(from)?.as_number().unwrap_or(f64::NAN);
        return Ok(Some(Tree::Date(time)));
    }
    if let Ok(regexp) = JsRegExp::from_object(source.clone()) {
        return Ok(Some(Tree::RegExp {
            source: CloneText::from_str(&regexp.source(from)?),
            flags: CloneText::from_str(&regexp.flags(from)?),
        }));
    }
    if crate::blob::is_blob(value, from) {
        return copy_blob(value, source, from).map(Some);
    }
    if let Ok(buffer) = JsArrayBuffer::from_object(source.clone()) {
        let bytes = buffer.to_vec().ok_or_else(|| clone_error(from, value))?;
        return Ok(Some(Tree::ArrayBuffer(bytes)));
    }
    if allow_shared && let Ok(shared) = JsSharedArrayBuffer::from_object(source.clone()) {
        return Ok(Some(Tree::SharedArrayBuffer(shared.inner())));
    }
    copy_view(value, source, from, allow_shared)
}

fn copy_blob(value: &JsValue, source: &JsObject, from: &mut Context) -> JsResult<Tree> {
    let bytes = crate::blob::blob_bytes(value, from)?;
    let media_type = source
        .get(js_string!("type"), from)?
        .to_string(from)?
        .to_std_string_escaped();
    let name = source
        .get(js_string!("name"), from)?
        .as_string()
        .map(|name| name.to_std_string_escaped());
    let modified = source
        .get(js_string!("lastModified"), from)?
        .as_number()
        .filter(|_| name.is_some());
    Ok(Tree::Blob {
        bytes,
        media_type,
        name,
        modified,
    })
}

/// A typed array or a `DataView`, as the bytes it shows.
fn copy_view(
    value: &JsValue,
    source: &JsObject,
    from: &mut Context,
    allow_shared: bool,
) -> JsResult<Option<Tree>> {
    let (kind, byte_offset, byte_length, buffer_val) =
        if let Ok(array) = JsTypedArray::from_object(source.clone()) {
            // A detached array has no kind to cross as.
            let kind = array.kind().ok_or_else(|| clone_error(from, value))?;
            let view_kind = ViewKind::of(kind).ok_or_else(|| clone_error(from, value))?;
            (
                view_kind,
                array.byte_offset(from)?,
                array.byte_length(from)?,
                array.buffer(from)?,
            )
        } else if let Ok(dv) = JsDataView::from_object(source.clone()) {
            (
                ViewKind::DataView,
                dv.byte_offset(from)? as usize,
                dv.byte_length(from)? as usize,
                dv.buffer(from)?,
            )
        } else {
            return Ok(None);
        };
    if let Some(buffer) = buffer_val
        .as_object()
        .and_then(|buffer| JsSharedArrayBuffer::from_object(buffer).ok())
    {
        if !allow_shared {
            return Err(clone_error(from, value));
        }
        return Ok(Some(Tree::SharedView {
            kind,
            buffer: buffer.inner(),
            byte_offset,
            byte_length,
        }));
    }
    let bytes = if let Some(buffer) = buffer_val
        .as_object()
        .and_then(|buffer| JsArrayBuffer::from_object(buffer).ok())
    {
        buffer.to_vec().ok_or_else(|| clone_error(from, value))?
    } else {
        crate::encoding::bytes_of(value, from)?.unwrap_or_default()
    };
    Ok(Some(Tree::View {
        kind,
        bytes,
        byte_offset,
        byte_length,
    }))
}

/// A map, a set or an array: an object whose items are other values.
fn collection(
    source: &JsObject,
    from: &mut Context,
    seen: &mut Seen,
    allow_shared: bool,
    ports: &[JsObject],
) -> JsResult<Option<Tree>> {
    if let Ok(map) = JsMap::from_object(source.clone()) {
        let mut raw_pairs = Vec::new();
        map.for_each_native(|k, v| {
            raw_pairs.push((k, v));
            Ok(())
        })?;
        let mut pairs = Vec::with_capacity(raw_pairs.len());
        for (k, v) in raw_pairs {
            let key = copy(&k, from, seen, allow_shared, ports)?;
            let item = copy(&v, from, seen, allow_shared, ports)?;
            pairs.push((key, item));
        }
        return Ok(Some(Tree::Map(pairs)));
    }
    if let Ok(set) = JsSet::from_object(source.clone()) {
        let mut raw_items = Vec::with_capacity(set.size());
        set.for_each_native(|v| {
            raw_items.push(v);
            Ok(())
        })?;
        let mut items = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            items.push(copy(&item, from, seen, allow_shared, ports)?);
        }
        return Ok(Some(Tree::Set(items)));
    }
    if source.is_array() {
        if let Some(raw_items) = source.try_dense_array_elements() {
            let mut items = Vec::with_capacity(raw_items.len());
            for item in raw_items {
                items.push(copy(&item, from, seen, allow_shared, ports)?);
            }
            return Ok(Some(Tree::Array(items)));
        }
        let array = JsArray::from_object(source.clone())?;
        let length = array.length(from)?;
        let mut items = Vec::with_capacity(length as usize);
        for at in 0..length {
            items.push(copy(
                &array.get(at, from)?,
                from,
                seen,
                allow_shared,
                ports,
            )?);
        }
        return Ok(Some(Tree::Array(items)));
    }
    Ok(None)
}

/// A plain object or an error: its own enumerable properties, by name.
fn fields(
    _value: &JsValue,
    source: &JsObject,
    from: &mut Context,
    seen: &mut Seen,
    allow_shared: bool,
    ports: &[JsObject],
) -> JsResult<Tree> {
    if source.is::<boa_engine::builtins::error::Error>() {
        return copy_error(source, from, seen, allow_shared, ports);
    }
    if let Some(entries) = source.try_ordinary_enumerable_data_entries() {
        let mut fields = Vec::with_capacity(entries.len());
        for (name, item) in entries {
            fields.push((
                CloneText::from_js(&name),
                copy(&item, from, seen, allow_shared, ports)?,
            ));
        }
        return Ok(Tree::Object(fields));
    }
    let own_keys = source.own_property_keys(from)?;
    let mut names: Vec<JsString> = Vec::with_capacity(own_keys.len());
    for key in own_keys {
        let name = match &key {
            PropertyKey::String(s) => s.clone(),
            PropertyKey::Index(i) => JsString::from(i.get().to_string()),
            PropertyKey::Symbol(_) => continue,
        };
        if let Some(desc) = source.get_own_property(key, from)?
            && desc.expect_enumerable()
        {
            names.push(name);
        }
    }
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let item = source.get(name.clone(), from)?;
        fields.push((
            CloneText::from_js(&name),
            copy(&item, from, seen, allow_shared, ports)?,
        ));
    }
    Ok(Tree::Object(fields))
}

/// The names of the errors the structured clone keeps; any other becomes `Error`.
const ERROR_NAMES: [&str; 7] = [
    "Error",
    "EvalError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "TypeError",
    "URIError",
];

/// An error as the HTML structured clone carries it: its name when it is one of the standard
/// ones, its `stack` text, and its own `message` and `cause`. Anything else it has — `code`, a custom name —
/// stays behind.
fn copy_error(
    source: &JsObject,
    from: &mut Context,
    seen: &mut Seen,
    allow_shared: bool,
    ports: &[JsObject],
) -> JsResult<Tree> {
    let name = source.get(js_string!("name"), from)?.to_string(from)?;
    let name = name.to_std_string_escaped();
    let name = if ERROR_NAMES.contains(&name.as_str()) {
        name
    } else {
        "Error".to_owned()
    };
    let mut fields = vec![(
        CloneText::from_str("name"),
        Tree::String(CloneText::from_str(&name)),
    )];
    // The stack is text made when the error was, wherever the engine keeps it.
    let stack = source.get(js_string!("stack"), from)?;
    if let Some(stack) = stack.as_string() {
        fields.push((
            CloneText::from_str("stack"),
            Tree::String(CloneText::from_js(&stack)),
        ));
    }
    for key in ["message", "cause"] {
        if source.has_own_property(JsString::from(key), from)? {
            let item = source.get(JsString::from(key), from)?;
            fields.push((
                CloneText::from_str(key),
                copy(&item, from, seen, allow_shared, ports)?,
            ));
        }
    }
    Ok(Tree::Error(fields))
}

/// The items of an array or an iterator, as a list.
pub(crate) fn entries(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let from = context
        .intrinsics()
        .constructors()
        .array()
        .constructor()
        .get(js_string!("from"), context)?;
    let list = crate::call(
        context,
        &from,
        &JsValue::undefined(),
        std::slice::from_ref(value),
    )?;
    let Some(list) = list.as_object() else {
        return Ok(Vec::new());
    };
    let list = JsArray::from_object(list)?;
    (0..list.length(context)?)
        .map(|at| list.get(at, context))
        .collect()
}

/// `tree`, made again in `context`'s realm.
pub(super) fn into(tree: &Tree, context: &mut Context) -> JsResult<JsValue> {
    make(tree, context, &mut Vec::new(), &[])
}

/// Like [`into`], resolving [`Tree::TransferredPort`] entries from `ports`.
pub(super) fn into_with_ports(
    tree: &Tree,
    ports: &[JsObject],
    context: &mut Context,
) -> JsResult<JsValue> {
    make(tree, context, &mut Vec::new(), ports)
}

/// What has been made so far, in the order it was met, for [`Tree::Seen`] to point back at.
type Made = Vec<JsObject>;

fn make(tree: &Tree, to: &mut Context, made: &mut Made, ports: &[JsObject]) -> JsResult<JsValue> {
    Ok(match tree {
        Tree::Undefined => JsValue::undefined(),
        Tree::Null => JsValue::null(),
        Tree::Bool(b) => (*b).into(),
        Tree::Number(n) => (*n).into(),
        Tree::String(text) => text.to_js_string().into(),
        Tree::BigInt(text) => {
            boa_engine::JsBigInt::from_string(text).map_or(JsValue::undefined(), JsValue::from)
        }
        Tree::TransferredPort(index) => match ports.get(*index) {
            Some(port) => keep(made, port.clone()),
            None => JsValue::undefined(),
        },
        Tree::Seen(at) => made
            .get(*at)
            .cloned()
            .map_or(JsValue::undefined(), JsValue::from),
        Tree::Date(time) => {
            let date = JsDate::new(to);
            date.set_time(*time, to)?;
            keep(made, date.into())
        }
        Tree::RegExp { source, flags } => {
            let regexp = JsRegExp::new(source.to_js_string(), flags.to_js_string(), to)?;
            keep(made, regexp.into())
        }
        Tree::Blob { .. } => make_blob(tree, to, made)?,
        Tree::ArrayBuffer(bytes) => {
            let block = AlignedVec::from_slice(0, bytes);
            let buffer = JsArrayBuffer::from_byte_block(block, to)?;
            keep(made, buffer.into())
        }
        Tree::SharedArrayBuffer(shared) => {
            let buffer = JsSharedArrayBuffer::from_buffer(shared.clone(), to);
            keep(made, buffer.into())
        }
        Tree::View {
            kind,
            bytes,
            byte_offset,
            byte_length,
        } => make_view(*kind, bytes, *byte_offset, *byte_length, to, made)?,
        Tree::SharedView {
            kind,
            buffer,
            byte_offset,
            byte_length,
        } => make_shared_view(*kind, buffer, *byte_offset, *byte_length, to, made)?,
        Tree::Map(_) | Tree::Set(_) | Tree::Array(_) => make_collection(tree, to, made, ports)?,
        Tree::Object(fields) => {
            let proto = to.intrinsics().constructors().object().prototype();
            let object = JsObject::with_object_proto_in(proto, to.heap_mut());
            made.push(object.clone());
            for (name, item) in fields {
                let item = make(item, to, made, ports)?;
                object.create_data_property_or_throw(name.to_js_string(), item, to)?;
            }
            object.into()
        }
        Tree::Error(fields) => make_error(fields, to, made, ports)?,
    })
}

/// An error of the class its name says, with the fields it was cloned with as the properties an
/// error has: not listed. A name that is not a standard one — only a clone made by hand has such a
/// name — stays as the error's own.
fn make_error(
    fields: &[(CloneText, Tree)],
    to: &mut Context,
    made: &mut Made,
    ports: &[JsObject],
) -> JsResult<JsValue> {
    let name = fields.iter().find_map(|(key, item)| match item {
        Tree::String(text) if key.eq_ascii("name") => Some(text.to_string_lossy()),
        _ => None,
    });
    let native = match name.as_deref() {
        Some("EvalError") => JsNativeError::eval(),
        Some("RangeError") => JsNativeError::range(),
        Some("ReferenceError") => JsNativeError::reference(),
        Some("SyntaxError") => JsNativeError::syntax(),
        Some("TypeError") => JsNativeError::typ(),
        Some("URIError") => JsNativeError::uri(),
        _ => JsNativeError::error(),
    };
    let object = native.into_opaque(to);
    made.push(object.clone());
    let standard = name
        .as_deref()
        .is_none_or(|name| ERROR_NAMES.contains(&name));
    for (key, item) in fields {
        if standard && key.eq_ascii("name") {
            continue;
        }
        let item = make(item, to, made, ports)?;
        crate::native::hidden(&object, key.to_js_string(), item, to)?;
    }
    Ok(object.into())
}

/// Records `object` as made, and answers it as a value.
fn keep(made: &mut Made, object: JsObject) -> JsValue {
    made.push(object.clone());
    object.into()
}

fn make_blob(tree: &Tree, to: &mut Context, made: &mut Made) -> JsResult<JsValue> {
    let Tree::Blob {
        bytes,
        media_type,
        name,
        modified,
    } = tree
    else {
        return Ok(JsValue::undefined());
    };
    let data = crate::encoding::uint8_array_from_slice(to, bytes)?;
    let parts: JsValue = JsArray::from_iter([JsValue::from(data)], to).into();
    let options = crate::native::object(to);
    options.set(
        js_string!("type"),
        JsString::from(media_type.as_str()),
        false,
        to,
    )?;
    let class = crate::native::global(to, if name.is_some() { "File" } else { "Blob" })?;
    let class = class
        .as_object()
        .ok_or_else(|| type_error("Blob is not a constructor"))?;
    let blob = match name {
        Some(name) => {
            let modified = modified.unwrap_or_default();
            options.set(js_string!("lastModified"), modified, false, to)?;
            let args = [parts, JsString::from(name.as_str()).into(), options.into()];
            class.construct(&args, None, to)?
        }
        None => class.construct(&[parts, options.into()], None, to)?,
    };
    Ok(keep(made, blob))
}

fn make_view(
    kind: ViewKind,
    bytes: &[u8],
    byte_offset: usize,
    byte_length: usize,
    to: &mut Context,
    made: &mut Made,
) -> JsResult<JsValue> {
    let block = AlignedVec::from_slice(0, bytes);
    let buffer = JsArrayBuffer::from_byte_block(block, to)?;
    let full = byte_offset == 0 && byte_length == bytes.len();
    let view = match kind.boa() {
        Some(boa_kind) if full => js_typed_array_from_kind(boa_kind, buffer, to)?,
        Some(_) => {
            let (ctor_name, elem_size) = kind.ctor_and_elem_size();
            let length = byte_length / elem_size;
            crate::native::construct_global(
                to,
                ctor_name,
                &[
                    buffer.into(),
                    (byte_offset as f64).into(),
                    (length as f64).into(),
                ],
            )?
            .into()
        }
        None => JsDataView::from_js_array_buffer(
            buffer,
            Some(byte_offset as u64),
            Some(byte_length as u64),
            to,
        )?
        .into(),
    };
    if let Some(object) = view.as_object() {
        made.push(object.clone());
    }
    Ok(view)
}

fn make_shared_view(
    kind: ViewKind,
    buffer: &boa_engine::builtins::array_buffer::SharedArrayBuffer,
    byte_offset: usize,
    byte_length: usize,
    to: &mut Context,
    made: &mut Made,
) -> JsResult<JsValue> {
    let sab: JsValue = JsSharedArrayBuffer::from_buffer(buffer.clone(), to).into();
    let (ctor_name, elem_size) = kind.ctor_and_elem_size();
    let length = byte_length / elem_size;
    let view = crate::native::construct_global(
        to,
        ctor_name,
        &[sab, (byte_offset as f64).into(), (length as f64).into()],
    )?;
    Ok(keep(made, view))
}

fn make_collection(
    tree: &Tree,
    to: &mut Context,
    made: &mut Made,
    ports: &[JsObject],
) -> JsResult<JsValue> {
    Ok(match tree {
        Tree::Map(pairs) => {
            let map = JsMap::new(to);
            made.push(map.clone().into());
            for (key, item) in pairs {
                let key = make(key, to, made, ports)?;
                let item = make(item, to, made, ports)?;
                map.set(key, item, to)?;
            }
            map.into()
        }
        Tree::Set(items) => {
            let set = JsSet::new(to);
            made.push(set.clone().into());
            for item in items {
                let item = make(item, to, made, ports)?;
                set.add(item, to)?;
            }
            set.into()
        }
        Tree::Array(items) => {
            let array = JsArray::new(to)?;
            made.push(array.clone().into());
            for (at, item) in items.iter().enumerate() {
                let item = make(item, to, made, ports)?;
                array.create_data_property_or_throw(at as u32, item, to)?;
            }
            array.into()
        }
        _ => JsValue::undefined(),
    })
}

//! What the runtime's native modules share: reading arguments, making functions, and making
//! classes that behave as Node's and the web's do when JavaScript extends them.
//!
//! A class here is a native constructor and a prototype of native methods. It can be extended
//! three ways, and each works:
//!
//! - `new Readable(options)`: the constructor makes the object on its own prototype.
//! - `class Parser extends Transform { constructor() { super() } }`: `super()` constructs with the
//!   subclass as `new.target`, and the object is made on the subclass's prototype.
//! - `function Parser() { Transform.call(this) } util.inherits(Parser, Transform)`: older npm code,
//!   which calls the constructor as a plain function on an object it already made. The
//!   constructor then sets up that object and answers it, as Node's own ES5 constructors do.
//!
//! Each class is a native [`boa_engine::native_function::NativeFunctionObject`] constructor using
//! [`NativeCallBehavior`] directly — no `Proxy` wrapper or side-channel `this` handoff is needed.
//! During `[[Construct]]` (`new` / `super()`), `context.is_native_construct()` is `true` and `this`
//! is `new.target`; during ordinary `[[Call]]`, the engine either forwards the caller's `this`
//! verbatim (`ForwardThis`) or rejects the call (`RejectClass` / `RejectNative`).
//!
//! This module is also the embedder's toolkit: the native functions, classes and objects a host
//! defining `obsidian`, `electron` or a document's own API builds its modules out of. Every
//! item here is public for that; the runtime's own modules use the same ones.

use std::cell::RefCell;
use std::collections::HashMap;

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction,
    builtins::promise::ResolvingFunctions,
    heap::HeapObj,
    js_string,
    native_function::{NativeCallBehavior, NativeFunctionPointer},
    object::{FunctionObjectBuilder, builtins::JsArray},
    property::{Attribute, PropertyDescriptor},
};

/// Maximum number of short ASCII host property keys cached per isolate thread.
const KEY_CACHE_LIMIT: usize = 1024;
/// Maximum byte length of a property key eligible for per-thread interning.
const KEY_CACHE_MAX_LEN: usize = 64;

thread_local! {
    static HOST_KEY_CACHE: RefCell<HashMap<Box<str>, JsString>> =
        RefCell::new(HashMap::new());
}

/// 已发布属性持有独立的 JsString 引用，休眠只归还当前线程的查找表。
pub(crate) fn release_host_keys() {
    HOST_KEY_CACHE.take();
}

/// Returns a cached [`JsString`] for short ASCII host property/method/error-code keys so repeated
/// host lookups (`native::get`, `native::global`, class registration) avoid per-call allocation.
#[inline]
pub fn intern_key(key: &str) -> JsString {
    if key.len() > KEY_CACHE_MAX_LEN || !key.is_ascii() {
        return JsString::from(key);
    }
    HOST_KEY_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(existing) = map.get(key) {
            return existing.clone();
        }
        let s = JsString::from(key);
        if map.is_empty() {
            map.reserve(128);
        }
        if map.len() < KEY_CACHE_LIMIT {
            map.insert(Box::from(key), s.clone());
        }
        s
    })
}

#[test]
fn idle_release_preserves_host_keys_and_rebuilds_cache() {
    release_host_keys();
    let key = intern_key("retainedHostProperty");
    assert_eq!(HOST_KEY_CACHE.with_borrow(HashMap::len), 1);
    release_host_keys();
    release_host_keys();
    assert_eq!(HOST_KEY_CACHE.with_borrow(HashMap::capacity), 0);
    assert_eq!(key, intern_key("retainedHostProperty"));
    assert_eq!(HOST_KEY_CACHE.with_borrow(HashMap::len), 1);
}

/// Promise resolving functions stored inside GC-traced structs or closure captures.
#[derive(Clone, boa_heap::Trace)]
pub(crate) struct HeapResolvers {
    pub(crate) resolve: HeapObj,
    pub(crate) reject: HeapObj,
}

impl HeapResolvers {
    pub(crate) fn from_resolvers(resolvers: ResolvingFunctions) -> Self {
        Self {
            resolve: HeapObj::from_js_object(resolvers.resolve.into()),
            reject: HeapObj::from_js_object(resolvers.reject.into()),
        }
    }

    pub(crate) fn resolve(&self, value: JsValue, context: &mut Context) -> JsResult<JsValue> {
        self.resolve
            .to_js_object()
            .call(&JsValue::undefined(), &[value], context)
    }

    pub(crate) fn reject(&self, reason: JsValue, context: &mut Context) -> JsResult<JsValue> {
        self.reject
            .to_js_object()
            .call(&JsValue::undefined(), &[reason], context)
    }
}

/// The argument at `at`, or `undefined` when the call gave fewer.
pub fn arg(args: &[JsValue], at: usize) -> JsValue {
    args.get(at).cloned().unwrap_or_default()
}

/// `value` converted to a string as JavaScript's `String(value)` does, which may run its
/// `toString` and so may throw. A lone surrogate, which Rust's text cannot hold, becomes
/// U+FFFD, as Node's bindings and a browser's `USVString` have it.
pub fn text_of(value: &JsValue, context: &mut Context) -> JsResult<String> {
    Ok(value.to_string(context)?.to_std_string_lossy())
}

/// Zero-copy UTF-8 text view for an ASCII Latin-1 `JsString`, falling back to an owned `String`
/// for non-ASCII or non-string values. Avoids heap allocation on hot paths without holding a
/// mutable borrow of `Context`.
pub(crate) enum FastText {
    Ascii(JsString),
    Owned(String),
}

impl FastText {
    #[inline]
    pub(crate) fn from_value(value: &JsValue, context: &mut Context) -> JsResult<Self> {
        if let Some(s) = value.as_string()
            && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
            && bytes.is_ascii()
        {
            return Ok(Self::Ascii(s));
        }
        let js = value.to_string(context)?;
        if let boa_engine::string::JsStrVariant::Latin1(bytes) = js.as_str().variant()
            && bytes.is_ascii()
        {
            return Ok(Self::Ascii(js));
        }
        Ok(Self::Owned(js.to_std_string_lossy()))
    }

    #[inline]
    pub(crate) fn from_arg(args: &[JsValue], at: usize, context: &mut Context) -> JsResult<Self> {
        match args.get(at) {
            Some(v) => Self::from_value(v, context),
            None => Ok(Self::Ascii(js_string!("undefined"))),
        }
    }

    #[inline]
    pub(crate) fn from_js_string(s: JsString) -> Self {
        if let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
            && bytes.is_ascii()
        {
            return Self::Ascii(s);
        }
        Self::Owned(s.to_std_string_lossy())
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Ascii(s) => match s.as_str().variant() {
                boa_engine::string::JsStrVariant::Latin1(bytes) => {
                    std::str::from_utf8(bytes).unwrap_or("")
                }
                boa_engine::string::JsStrVariant::Utf16(_) => "",
            },
            Self::Owned(s) => s.as_str(),
        }
    }
}

/// The argument at `at` converted to a string as `String(value)` does: [`text_of`] of [`arg`].
pub fn arg_text(args: &[JsValue], at: usize, context: &mut Context) -> JsResult<String> {
    text_of(&arg(args, at), context)
}

/// `text` as a JavaScript string value.
pub fn js_text(text: &str) -> JsValue {
    JsString::from(text).into()
}

/// A `TypeError` with `message`.
pub fn type_error(message: impl Into<String>) -> JsError {
    JsNativeError::typ().with_message(message.into()).into()
}

/// A native constructor that refuses to construct: `new X` is a `TypeError`, as for an interface
/// with no constructor.
pub fn illegal_constructor(_: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Err(type_error("Illegal constructor"))
}

/// An `Error` with `message`.
pub fn error(message: impl Into<String>) -> JsError {
    JsNativeError::error().with_message(message.into()).into()
}

/// A `RangeError` with `message`.
pub fn range_error(message: impl Into<String>) -> JsError {
    JsNativeError::range().with_message(message.into()).into()
}

/// An `Error` with Node's `code` on it: `ERR_INVALID_ARG_TYPE`, `ENOENT`, `ABORT_ERR`.
pub fn coded_error(context: &mut Context, message: &str, code: &str) -> JsError {
    let error = JsNativeError::error()
        .with_message(message.to_owned())
        .into_opaque(context);
    let _ = error.set(js_string!("code"), intern_key(code), false, context);
    JsError::from_opaque(error.into())
}

/// A `TypeError` with Node's `code` on it: `ERR_INVALID_URL` of `new URL('nonsense')`.
pub fn coded_type_error(context: &mut Context, message: &str, code: &str) -> JsError {
    let error = JsNativeError::typ()
        .with_message(message.to_owned())
        .into_opaque(context);
    let _ = error.set(js_string!("code"), intern_key(code), false, context);
    JsError::from_opaque(error.into())
}

/// The same, as a value: what a callback or an `error` event is handed.
pub fn coded_error_value(context: &mut Context, message: &str, code: &str) -> JsValue {
    coded_error(context, message, code)
        .into_opaque(context)
        .unwrap_or_default()
}

/// Node's `ERR_INVALID_ARG_TYPE`: a `TypeError` saying `name` must be `expected` and what it
/// was instead, as `The "file" argument must be of type string. Received undefined`.
pub fn invalid_arg_type(
    context: &mut Context,
    name: &str,
    expected: &str,
    value: &JsValue,
) -> JsError {
    let kind = if name.contains('.') {
        "property"
    } else {
        "argument"
    };
    let message = format!(
        "The \"{name}\" {kind} must be {expected}. Received {}",
        received(value, context)
    );
    coded_type_error(context, &message, "ERR_INVALID_ARG_TYPE")
}

/// Node's `ERR_INVALID_ARG_VALUE`: a `TypeError` for a `name` of the right type but a value
/// that will not do, `reason` saying why: `The argument 'file' cannot be empty. Received ''`.
pub fn invalid_arg_value(
    context: &mut Context,
    name: &str,
    value: &JsValue,
    reason: &str,
) -> JsError {
    let shown = match value.to_string(context) {
        Ok(text) if !value.is_object() => format!("'{}'", text.to_std_string_escaped()),
        _ => received(value, context),
    };
    let message = format!("The argument '{name}' {reason}. Received {shown}");
    coded_type_error(context, &message, "ERR_INVALID_ARG_VALUE")
}

/// How Node's argument errors name what they were given.
pub(crate) fn received(value: &JsValue, context: &mut Context) -> String {
    if value.is_null_or_undefined() {
        return crate::print(value);
    }
    if value.is_callable() {
        return "function".into();
    }
    if let Some(object) = value.as_object() {
        let constructor = object.get(js_string!("constructor"), context).ok();
        let name = get(
            constructor.as_ref().unwrap_or(&JsValue::undefined()),
            "name",
            context,
        )
        .map(|n| crate::print(&n))
        .unwrap_or_default();
        return if name.is_empty() {
            "an instance of Object".into()
        } else {
            format!("an instance of {name}")
        };
    }
    if value.is_string() {
        return format!("type string ('{}')", crate::print(value));
    }
    format!("type {} ({})", value.type_of(), crate::print(value))
}

/// A new empty object on `Object.prototype` (backed by a shared shape with in-object slots).
pub fn object(context: &mut Context) -> JsObject {
    let proto = context.intrinsics().constructors().object().prototype();
    object_with_proto(context, Some(proto))
}

/// A new empty ordinary object with `proto` (`None` for a `null`-prototype object) backed by
/// the realm's shared shape tree and in-object property slots.
pub(crate) fn object_with_proto(
    context: &mut Context,
    proto: impl Into<Option<JsObject>>,
) -> JsObject {
    JsObject::from_proto_and_data_with_shared_shape_in(
        &context.root_shape,
        proto,
        boa_engine::builtins::OrdinaryObject,
        &mut context.heap,
    )
    .upcast()
}

/// A new native data object with `proto` backed by the realm's shared native shape tree so all
/// instances of the same class share one [`ShapeCell`] and hit monomorphic property/getter ICs.
pub(crate) fn native_object<T: boa_engine::object::NativeObject>(
    context: &mut Context,
    proto: impl Into<Option<JsObject>>,
    data: T,
) -> JsObject {
    JsObject::from_proto_and_data_with_shared_shape_in(
        &context.root_shape,
        proto,
        data,
        &mut context.heap,
    )
    .upcast()
}

/// A new prototype object inheriting `parent` (or `Object.prototype`), eagerly promoted to an
/// exclusive fast-mode `PROTOTYPE_SHAPE` so installing methods/accessors never pollutes shared
/// shape trees while keeping all inherited methods and getters cacheable by `CacheIR` `ProtoLoad`
/// / `ProtoGetter` inline caches.
pub(crate) fn prototype_object(context: &mut Context, parent: Option<JsObject>) -> JsObject {
    let proto_base =
        parent.unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    let prototype = object_with_proto(context, proto_base);
    prototype.mark_as_prototype_in(context.heap_mut());
    prototype
}

/// A native function `name` of `length` parameters, running `f`.
pub fn function(
    context: &mut Context,
    name: &str,
    length: usize,
    f: NativeFunctionPointer,
) -> JsObject {
    function_with_name(context, intern_key(name), length, f)
}

/// 用已有的 JS 名称创建本世界的独立函数，避免复制属性名或再次查询宿主键缓存。
pub fn function_with_name(
    context: &mut Context,
    name: JsString,
    length: usize,
    f: NativeFunctionPointer,
) -> JsObject {
    let realm = context.realm().clone();
    FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(f))
        .name(name)
        .length(length)
        .build_in(context.heap_mut())
        .into()
}

/// A function holding `captures`, which it is handed each time it is called.
pub fn closure<T: boa_heap::Trace + 'static>(
    context: &mut Context,
    name: &str,
    length: usize,
    f: fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue>,
    captures: T,
) -> JsObject {
    let realm = context.realm().clone();
    FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(f, captures),
    )
    .name(intern_key(name))
    .length(length)
    .build_in(context.heap_mut())
    .into()
}

/// A function a [`closure`] runs: the receiver, the arguments, its captures, the context.
pub type ClosureFn<T> = fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue>;

/// `promise.then(ok, err)` where both reactions hold `captures`: `ok` runs with the value the
/// promise is fulfilled with, `err` with the reason it is rejected with. Answers the promise
/// `then` made.
pub fn then<T: boa_heap::Trace + Clone + 'static>(
    context: &mut Context,
    promise: &JsValue,
    ok: ClosureFn<T>,
    err: ClosureFn<T>,
    captures: T,
) -> JsResult<JsValue> {
    let ok = closure(context, "", 1, ok, captures.clone());
    let err = closure(context, "", 1, err, captures);
    invoke(promise, "then", &[ok.into(), err.into()], context)
}

/// A property that is there but not listed: a method, or state kept on an object.
pub fn hidden(
    target: &JsObject,
    key: impl Into<boa_engine::property::PropertyKey>,
    value: impl Into<JsValue>,
    context: &mut Context,
) -> JsResult<()> {
    target.define_property_or_throw(
        key,
        PropertyDescriptor::builder()
            .value(value)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// Methods on `target`, listed nowhere, as a class's own are.
pub fn methods(
    context: &mut Context,
    target: &JsObject,
    list: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<()> {
    let realm = context.realm().clone();
    for (name, length, f) in list {
        let key = intern_key(name);
        let method: JsObject = FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(*f))
            .name(key.clone())
            .length(*length)
            .build_in(context.heap_mut())
            .into();
        hidden(target, key, method, context)?;
    }
    Ok(())
}

/// Fast-path single non-enumerable method insertion onto a freshly allocated ordinary object.
pub(crate) fn insert_method_fast(
    realm: &boa_engine::realm::Realm,
    heap: &mut boa_engine::heap::Heap,
    target: &JsObject,
    key: JsString,
    length: usize,
    f: NativeFunctionPointer,
) {
    let method: JsObject = FunctionObjectBuilder::new(realm, NativeFunction::from_fn_ptr(f))
        .name(key.clone())
        .length(length)
        .build_in(heap)
        .into();
    target.borrow_mut().insert_in(
        key,
        PropertyDescriptor::builder()
            .value(method)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        heap,
    );
}

/// Fast-path version of [`methods`] for freshly allocated ordinary extensible objects (e.g.
/// newly created prototypes), inserting each non-enumerable method directly via `insert_in`.
pub(crate) fn install_methods_fast(
    context: &mut Context,
    target: &JsObject,
    list: &[(&str, usize, NativeFunctionPointer)],
) {
    let realm = context.realm().clone();
    let heap = context.heap_mut();
    for (name, length, f) in list {
        insert_method_fast(&realm, heap, target, intern_key(name), *length, *f);
    }
}

/// A WebIDL interface's operations and attributes on its prototype: enumerable, writable and
/// configurable operations, enumerable and configurable accessors, as WebIDL defines them
/// (and Node's web classes have them), where [`methods`] and [`accessors`] list nothing.
pub fn interface_members(
    context: &mut Context,
    target: &JsObject,
    operations: &[(&str, usize, NativeFunctionPointer)],
    attributes: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)],
) -> JsResult<()> {
    for (name, length, f) in operations {
        let method = function(context, name, *length, *f);
        target.define_property_or_throw(
            intern_key(name),
            PropertyDescriptor::builder()
                .value(method)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    for (name, get, set) in attributes {
        let getter = function(context, &format!("get {name}"), 0, *get);
        let mut descriptor = PropertyDescriptor::builder()
            .get(getter)
            .enumerable(true)
            .configurable(true);
        if let Some(set) = set {
            descriptor = descriptor.set(function(context, &format!("set {name}"), 1, *set));
        }
        target.define_property_or_throw(intern_key(name), descriptor, context)?;
    }
    Ok(())
}

/// Functions on `target` as plain properties: a module's exports.
pub fn exports(
    context: &mut Context,
    target: &JsObject,
    list: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<()> {
    for (name, length, f) in list {
        let method = function(context, name, *length, *f);
        target.set(intern_key(name), method, false, context)?;
    }
    Ok(())
}

/// Accessors on `target`: a getter each, and a setter where there is one.
pub fn accessors(
    context: &mut Context,
    target: &JsObject,
    list: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)],
) -> JsResult<()> {
    for (name, get, set) in list {
        let getter = function(context, &format!("get {name}"), 0, *get);
        let mut descriptor = PropertyDescriptor::builder()
            .get(getter)
            .enumerable(false)
            .configurable(true);
        if let Some(set) = set {
            descriptor = descriptor.set(function(context, &format!("set {name}"), 1, *set));
        }
        target.define_property_or_throw(intern_key(name), descriptor, context)?;
    }
    Ok(())
}

/// A property of `value` when it is an object; `undefined` otherwise.
pub fn get(value: &JsValue, key: &str, context: &mut Context) -> JsResult<JsValue> {
    match value.as_object() {
        Some(object) => object.get(intern_key(key), context),
        None => Ok(JsValue::undefined()),
    }
}

/// A property of `value` using an already-constructed [`JsString`] key (zero cache lookup).
pub fn get_key(value: &JsValue, key: JsString, context: &mut Context) -> JsResult<JsValue> {
    match value.as_object() {
        Some(object) => object.get(key, context),
        None => Ok(JsValue::undefined()),
    }
}

/// Calls the method `name` of `target` with `args`.
pub fn invoke(
    target: &JsValue,
    name: &str,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let method = get(target, name, context)?;
    crate::call(context, &method, target, args)
}

/// The items of an array (or anything with a `length` and indices), as a list.
pub fn list_of(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let Some(object) = value.as_object() else {
        return Ok(Vec::new());
    };
    if let Ok(array) = JsArray::from_object(object.clone()) {
        return (0..array.length(context)?)
            .map(|at| array.get(at, context))
            .collect();
    }
    let length = object
        .get(js_string!("length"), context)?
        .to_length(context)?;
    (0..length).map(|at| object.get(at, context)).collect()
}

/// The items of anything `Array.from` takes (an iterable such as a `Set` or a `Map`'s entries
/// as well as an array-like), as a list. Where [`list_of`] reads only indices, this runs the
/// iterator.
pub fn list_from(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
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

/// A JavaScript array of `items`.
pub fn array(context: &mut Context, items: Vec<JsValue>) -> JsValue {
    JsArray::from_iter(items, context).into()
}

/// A global by name.
pub fn global(context: &mut Context, name: &str) -> JsResult<JsValue> {
    context.global_object().get(intern_key(name), context)
}

/// Remembers the global `Buffer` and its `prototype` as what the runtime makes buffers with.
pub(crate) fn keep_buffer_class(context: &mut Context) -> JsResult<()> {
    let class = global(context, "Buffer")?.as_object();
    let proto = match &class {
        Some(c) => c.get(js_string!("prototype"), context)?.as_object(),
        None => None,
    };
    let state = crate::shared(context);
    *state.buffer_class.borrow_mut() = class;
    *state.buffer_proto.borrow_mut() = proto;
    Ok(())
}

/// The `Buffer` class the runtime made, whatever the global `Buffer` is now. An embedder that
/// takes Node's globals off a page's global object (Electron's renderer without Node) leaves
/// the runtime's own streams, files and network able to make buffers.
pub(crate) fn buffer_class(context: &mut Context) -> JsResult<JsObject> {
    let kept = crate::shared(context).buffer_class.borrow().clone();
    match kept {
        Some(class) => Ok(class),
        None => global(context, "Buffer")?
            .as_object()
            .ok_or_else(|| type_error("Buffer is not installed")),
    }
}

/// Cached `Buffer.prototype` matching [`buffer_class`].
pub(crate) fn buffer_proto(context: &mut Context) -> JsResult<JsObject> {
    if let Some(proto) = crate::shared(context).buffer_proto.borrow().clone() {
        return Ok(proto);
    }
    let proto = buffer_class(context)?
        .get(js_string!("prototype"), context)?
        .as_object()
        .ok_or_else(|| type_error("Buffer is not installed"))?;
    *crate::shared(context).buffer_proto.borrow_mut() = Some(proto.clone());
    Ok(proto)
}

/// `new Name(...args)`, for the global class `Name`.
pub fn construct_global(context: &mut Context, name: &str, args: &[JsValue]) -> JsResult<JsObject> {
    let class = global(context, name)?;
    let class = class
        .as_object()
        .filter(|c| c.is_constructor())
        .ok_or_else(|| type_error(format!("{name} is not a constructor")))?;
    class.construct(args, None, context)
}

/// Whether `prototype` is `ancestor` or inherits it.
pub fn inherits(prototype: &JsObject, ancestor: &JsObject) -> bool {
    let mut at = Some(prototype.clone());
    // Bounded, against a prototype chain made circular by a proxy.
    for _ in 0..10_000 {
        match at {
            None => return false,
            Some(object) if JsObject::equals(&object, ancestor) => return true,
            Some(object) => at = object.prototype(),
        }
    }
    false
}

/// Whether `value` is an instance of the class whose prototype is `prototype`.
pub fn is_instance(value: &JsValue, prototype: &JsObject) -> bool {
    value
        .as_object()
        .and_then(|o| o.prototype())
        .is_some_and(|p| inherits(&p, prototype))
}

/// The object a class's constructor sets up (see the module's comment). Constructed (`new` /
/// `super()`), `context.is_native_construct()` is `true` and `this` is `new.target`, so the
/// object is made on `new.target.prototype`. Called without `new` (`Transform.call(this)` /
/// `Readable()`), `this` is the caller's receiver: if it is a non-global object, it is set up
/// in place; otherwise a fresh instance is created on `prototype`.
fn instance(this: &JsValue, prototype: &JsObject, context: &mut Context) -> JsResult<JsObject> {
    if context.is_native_construct() {
        let own = match this.as_object() {
            Some(new_target) => new_target
                .get(js_string!("prototype"), context)?
                .as_object(),
            None => None,
        };
        return Ok(object_with_proto(
            context,
            own.unwrap_or_else(|| prototype.clone()),
        ));
    }
    if let Some(target) = this.as_object() {
        let global = context.global_object();
        if !JsObject::equals(&target, &global) {
            return Ok(target);
        }
    }
    Ok(object_with_proto(context, prototype.clone()))
}

/// How a class sets up an object made by, or handed to, its constructor.
pub type Init = fn(&JsObject, &[JsValue], &mut Context) -> JsResult<()>;

/// A class to make with [`class`].
pub struct ClassSpec<'a> {
    /// The class's name, as `Class.name` and a stack trace show it.
    pub name: &'a str,
    /// The constructor's `length`: how many parameters it declares.
    pub length: usize,
    /// Sets up the object the constructor was called on or made.
    pub init: Init,
    /// The class it extends: its constructor. The prototype inherits the parent's, and the
    /// constructor the parent constructor, so statics are inherited as with `class … extends`.
    pub parent: Option<&'a JsObject>,
    /// The prototype's methods: name, `length` and function.
    pub methods: &'a [(&'a str, usize, NativeFunctionPointer)],
    /// The prototype's accessors: name, getter and optional setter.
    pub accessors: &'a [(
        &'a str,
        NativeFunctionPointer,
        Option<NativeFunctionPointer>,
    )],
    /// The constructor's own methods: name, `length` and function.
    pub statics: &'a [(&'a str, usize, NativeFunctionPointer)],
    /// Whether, and how, the class refuses to be called without `new`. `Class()` and
    /// `Class.call(this)` then throw, and `util.inherits` cannot make a function-style subclass
    /// of it. Node's own classes (`Readable`, `EventEmitter`) allow the call, so the default is
    /// `None`.
    pub new_only: Option<NewOnly>,
}

/// What a class that refuses a call without `new` throws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewOnly {
    /// V8's own, for an ES `class`: `TypeError: Class constructor X cannot be invoked without
    /// 'new'`.
    Class,
    /// Electron's native classes (`BrowserWindow` in 39): `Error: Requires constructor call`.
    Native,
}

impl Default for ClassSpec<'_> {
    fn default() -> Self {
        ClassSpec {
            name: "",
            length: 0,
            init: |_, _, _| Ok(()),
            parent: None,
            methods: &[],
            accessors: &[],
            statics: &[],
            new_only: None,
        }
    }
}

/// What a class's native constructor does: makes or takes the object, and sets it up.
fn construct(
    this: &JsValue,
    args: &[JsValue],
    (prototype, init): &(HeapObj, InitBox),
    context: &mut Context,
) -> JsResult<JsValue> {
    let target = instance(this, &prototype.to_js_object(), context)?;
    (init.0)(&target, args, context)?;
    Ok(target.into())
}

/// An [`Init`] the collector may hold: a function pointer has nothing in it to trace.
#[derive(Clone, Copy)]
struct InitBox(Init);

// SAFETY: a function pointer holds no garbage-collected value.
impl boa_heap::Trace for InitBox {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

/// Makes a native class: answers its constructor and prototype (no `Proxy` wrapper).
/// It is not made a global; see [`define_global`].
pub fn class(context: &mut Context, spec: ClassSpec<'_>) -> JsResult<(JsObject, JsObject)> {
    let parent_prototype = match spec.parent {
        Some(parent) => parent.get(js_string!("prototype"), context)?.as_object(),
        None => None,
    };
    let prototype = prototype_object(context, parent_prototype);
    let call_behavior = match spec.new_only {
        None => NativeCallBehavior::ForwardThis,
        Some(NewOnly::Class) => NativeCallBehavior::RejectClass,
        Some(NewOnly::Native) => NativeCallBehavior::RejectNative,
    };
    let realm = context.realm().clone();
    let constructor: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            construct,
            (
                HeapObj::from_js_object(prototype.clone()),
                InitBox(spec.init),
            ),
        ),
    )
    .name(intern_key(spec.name))
    .length(spec.length)
    .constructor(true)
    .call_behavior(call_behavior)
    .build_in(context.heap_mut())
    .into();
    if let Some(parent) = spec.parent {
        constructor.set_prototype_in(Some(parent.clone()), context.heap_mut());
    }
    methods(context, &prototype, spec.methods)?;
    accessors(context, &prototype, spec.accessors)?;
    constructor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype.clone())
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    methods(context, &constructor, spec.statics)?;
    hidden(
        &prototype,
        js_string!("constructor"),
        constructor.clone(),
        context,
    )?;
    Ok((constructor, prototype))
}

/// A native function `name` of `length` parameters that `new` can call.
pub fn constructor(
    context: &mut Context,
    name: &str,
    length: usize,
    f: NativeFunctionPointer,
) -> JsObject {
    let realm = context.realm().clone();
    FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(f))
        .name(intern_key(name))
        .length(length)
        .constructor(true)
        .build_in(context.heap_mut())
        .into()
}

/// A plain class: what [`plain_class`] makes from this.
///
/// Unlike [`class`] it is not wrapped in a `Proxy`, so a call without `new` (or
/// `Foo.call(this)`) runs `construct` with no `this`, and `construct` must refuse it itself.
/// Its methods are not listed (`for..in` skips them) and its getters are.
pub struct PlainClass<'a> {
    /// The class's name: the constructor's `name`.
    pub name: &'a str,
    /// What `new` runs; it is handed `new.target` as `this`.
    pub construct: NativeFunctionPointer,
    /// The constructor's `length`.
    pub length: usize,
    /// The prototype the class's own prototype inherits (a prototype, not a constructor as
    /// [`ClassSpec::parent`] is); `Object.prototype` when none.
    pub parent: Option<JsObject>,
    /// The prototype's methods: name, parameter count, function.
    pub methods: &'a [(&'a str, usize, NativeFunctionPointer)],
    /// The prototype's read-only accessors: name and getter.
    pub getters: &'a [(&'a str, NativeFunctionPointer)],
}

/// The constructor and prototype of a [`PlainClass`], linked both ways. Putting the constructor
/// somewhere (a global, a namespace) is the caller's.
pub fn plain_class(context: &mut Context, spec: PlainClass<'_>) -> JsResult<(JsObject, JsObject)> {
    let class = constructor(context, spec.name, spec.length, spec.construct);
    let prototype = prototype_object(context, spec.parent);
    methods(context, &prototype, spec.methods)?;
    for (name, f) in spec.getters {
        let getter = function(context, &format!("get {name}"), 0, *f);
        prototype.define_property_or_throw(
            intern_key(name),
            PropertyDescriptor::builder()
                .get(getter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    hidden(
        &prototype,
        js_string!("constructor"),
        class.clone(),
        context,
    )?;
    class.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype.clone())
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    Ok((class, prototype))
}

/// `value` as the global `name`, writable and configurable so an embedder can put its own in
/// its place.
pub fn define_global(context: &mut Context, name: &str, value: impl Into<JsValue>) -> JsResult<()> {
    context.register_global_property(
        intern_key(name),
        value,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )
}

/// What makes a global, the first time it is read.
pub type GlobalMaker = fn(&mut Context) -> JsResult<JsValue>;
#[derive(Clone, Copy)]
struct MakerBox(GlobalMaker);

// SAFETY: a function pointer holds no garbage-collected value.
impl boa_heap::Trace for MakerBox {
    #[inline]
    fn trace(&self, _visitor: &mut boa_heap::Visitor) {}
}

/// A global made the first time it is read — or written, which simply puts the new value in its
/// place. Every realm (each worker's too) starts with all of them, and makes only the ones its
/// scripts touch.
///
/// The global stays an accessor, its value kept in a cell the getter and setter share: turning
/// it into a data property once made would be the plain way, but Boa's lookup of a global by
/// name, cached by an earlier read, then calls the next `new Name()` without its `new.target`.
pub fn lazy_global(context: &mut Context, name: &str, make: GlobalMaker) -> JsResult<()> {
    let key = intern_key(name);
    let cell = JsObject::with_null_proto_in(context.heap_mut());
    let realm = context.realm().clone();
    let getter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, _, (cell, make, name): &(HeapObj, MakerBox, String), context| {
                let cell = &cell.to_js_object();
                if cell.has_own_property(js_string!("value"), context)? {
                    return cell.get(js_string!("value"), context);
                }
                let value = (make.0)(context)?;
                cell.set(js_string!("value"), value.clone(), false, context)?;
                // The record is Verve's own; a `Context` that is not a Verve runtime has none.
                if let Some(state) = context.get_data::<std::rc::Rc<crate::Shared>>() {
                    state
                        .lazy_values
                        .borrow_mut()
                        .insert(name.clone(), value.clone());
                }
                Ok(value)
            },
            (
                HeapObj::from_js_object(cell.clone()),
                MakerBox(make),
                name.to_owned(),
            ),
        ),
    )
    .name(JsString::from(format!("get {name}")))
    .build_in(context.heap_mut());
    let setter = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |_, args, cell: &HeapObj, context| {
                cell.to_js_object()
                    .set(js_string!("value"), arg(args, 0), false, context)?;
                Ok(JsValue::undefined())
            },
            HeapObj::from_js_object(cell),
        ),
    )
    .name(JsString::from(format!("set {name}")))
    .length(1)
    .build_in(context.heap_mut());
    context.global_object().define_property_or_throw(
        key,
        PropertyDescriptor::builder()
            .get(getter)
            .set(setter)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// The lazy global `name`'s value, when something has already read it: a hook that mends one
/// in place asks this, so it never makes a global nothing asked for.
pub(crate) fn lazy_value(context: &Context, name: &str) -> Option<JsValue> {
    crate::shared(context)
        .lazy_values
        .borrow()
        .get(name)
        .cloned()
}

/// A promise already settled with `outcome`: resolved with its value, or rejected with its error.
pub fn settled(outcome: JsResult<JsValue>, context: &mut Context) -> JsResult<JsValue> {
    use boa_engine::object::builtins::JsPromise;
    match outcome {
        Ok(value) => Ok(JsPromise::resolve(value, context)?.into()),
        Err(error) => Ok(JsPromise::reject(error, context)?.into()),
    }
}

/// Coerces an `EventInit` dictionary member to the WebIDL primitive type indicated by its
/// `default` value (`DOMString`, `double`, or `boolean`).
pub(crate) fn coerce_event_field(
    name: &str,
    default: &JsValue,
    value: JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    if default.is_string() {
        return Ok(JsValue::from(value.to_string(context)?));
    }
    if default.is_number() {
        let n = value.to_number(context)?;
        if name == "elapsedTime" && !n.is_finite() {
            return Err(type_error("The provided float value is non-finite."));
        }
        return Ok(JsValue::from(n));
    }
    if default.is_boolean() {
        return Ok(JsValue::from(value.to_boolean()));
    }
    Ok(value)
}

/// Strict WebIDL `sequence<T>` iteration via `[Symbol.iterator]` (throws `TypeError` for
/// primitives, `null`, and non-iterable array-like objects such as `{ length: 1 }`).
pub(crate) fn iterate_sequence(value: &JsValue, context: &mut Context) -> JsResult<Vec<JsValue>> {
    let Some(object) = value.as_object() else {
        return Err(type_error("The provided value is not iterable."));
    };
    let iterator_fn = object.get(boa_engine::JsSymbol::iterator(), context)?;
    if !iterator_fn.is_callable() {
        return Err(type_error("The provided value is not iterable."));
    }
    let iterator = crate::call(context, &iterator_fn, value, &[])?;
    let Some(iter_obj) = iterator.as_object() else {
        return Err(type_error("Iterator result is not an object."));
    };
    let next_fn = iter_obj.get(js_string!("next"), context)?;
    let mut items = Vec::new();
    loop {
        let step = crate::call(context, &next_fn, &iterator, &[])?;
        let Some(step_obj) = step.as_object() else {
            return Err(type_error("Iterator result is not an object."));
        };
        if step_obj.get(js_string!("done"), context)?.to_boolean() {
            break;
        }
        items.push(step_obj.get(js_string!("value"), context)?);
    }
    Ok(items)
}

//! The objects a script holds, built natively in Boa over [`crate::dom`].
//!
//! Every class — `Node`, `Element`, `HTMLInputElement`, `Document`, `MouseEvent`… — is a
//! constructor made here from Rust functions, with Rust functions on its prototype. A node's
//! object is one of Verve's event targets (`verve::dom_events::host_target`), so `Node` extends
//! the realm's own `EventTarget` and an event dispatched at a node travels the tree: Verve's
//! dispatch asks [`events::parent`] what each target is in.
//!
//! An object that stands for something else the document keeps — a node's `classList`, its
//! `style`, a `<style>`'s sheet — carries a [`Handle`]: what kind of thing, and its number.
pub mod animation;
pub mod attr;
pub mod caret;
pub mod clipboard;
pub mod computed;
pub mod cssom;
pub mod custom;
pub mod data_transfer;
pub mod document;
pub mod element;
pub mod events;
pub mod fetch;
pub(crate) mod file_reader;
pub mod fonts;
pub(crate) mod form_data;
pub(crate) mod frames;
mod geometry;
pub mod iframe;
mod legacy;
pub mod live;
mod messages;
pub mod mse;
mod named;
pub mod navigation;
pub mod node;
mod node_subtypes;
pub mod numeric;
pub mod observers;
pub(crate) mod origin;
pub mod permissions;
pub mod platform;
pub mod range;
pub mod range_rects;
pub mod remote_window;
pub mod reveal;
pub mod slot;
pub(crate) mod submission;
pub mod svg;
pub mod template;
pub mod traversal;
pub mod validation;
pub mod window;
pub(crate) mod window_proxy;
pub mod xhr;

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::JsPromise,
    property::{Attribute, PropertyDescriptor},
};
use boa_heap::Trace;
use verve::native::{self, arg, function, get, text_of, type_error};

use crate::dom::NodeId;
use crate::state::shared;

/// A method: its name, how many arguments it declares, and the native.
pub type Method = (&'static str, usize, NativeFunctionPointer);
/// Runs the native `f` in a microtask, through the global `queueMicrotask`. If a script has
/// broken that there is no one to tell, and nothing else to do: the work is dropped.
/// The runtime's own microtask queue is not reachable from here, so a script that has replaced
/// `queueMicrotask` is what decides whether this runs.
pub fn queue_microtask(context: &mut Context, name: &str, f: NativeFunctionPointer) {
    let task = function(context, name, 0, f);
    let queue = context
        .global_object()
        .get(js_string!("queueMicrotask"), context);
    if let Ok(queue) = queue {
        let _ = verve::call(context, &queue, &JsValue::undefined(), &[task.into()]);
    }
}

/// An accessor: its name, its getter and its setter.
pub type Accessor = (
    &'static str,
    Option<NativeFunctionPointer>,
    Option<NativeFunctionPointer>,
);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    ClassList,
    SandboxList,
    Style,
    /// `getComputedStyle`'s answer, read-only.
    Computed,
    Dataset,
    /// A CSSOM sheet (a `<style>`'s, or a `new CSSStyleSheet()`), by its number in the CSSOM.
    Sheet,
    /// A CSSOM rule, by its number.
    Rule,
    /// A sheet's or a rule's `cssRules`, by the sheet's or rule's number.
    RuleList,
    /// A CSSOM rule's `style`, by the rule's number.
    RuleStyle,
    /// A sheet's, an `@media`'s or an `@import`'s `media`, by its number.
    MediaList,
    /// One block of an `@font-feature-values` rule (`rule.styleset`): the rule's number times
    /// eight, and the block's kind.
    FeatureMap,
    /// A `CanvasRenderingContext2D`, by the canvas it draws into.
    #[cfg(feature = "canvas")]
    Context2d,
    /// A `CanvasGradient`, by its number.
    #[cfg(feature = "canvas")]
    Gradient,
    /// A `CanvasPattern`, by its number.
    #[cfg(feature = "canvas")]
    Pattern,
    /// A `Path2D`, by its number.
    #[cfg(feature = "canvas")]
    Path,
    /// An `ImageBitmap`, by its number.
    #[cfg(feature = "canvas")]
    Bitmap,
    /// An `OffscreenCanvas`, by its canvas's number.
    #[cfg(feature = "canvas")]
    Offscreen,
    /// An `ImageBitmapRenderingContext`, by the canvas it shows.
    #[cfg(feature = "canvas")]
    BitmapRenderer,
    /// WebGPU host object handles backed by `verve_gpu::webgpu::WebGpuEngine`.
    #[cfg(feature = "gpu")]
    Gpu,
    #[cfg(feature = "gpu")]
    GpuAdapter,
    #[cfg(feature = "gpu")]
    GpuDevice,
    #[cfg(feature = "gpu")]
    GpuQueue,
    #[cfg(feature = "gpu")]
    GpuBuffer,
    #[cfg(feature = "gpu")]
    GpuTexture,
    #[cfg(feature = "gpu")]
    GpuTextureView,
    #[cfg(feature = "gpu")]
    GpuSampler,
    #[cfg(feature = "gpu")]
    GpuBindGroupLayout,
    #[cfg(feature = "gpu")]
    GpuBindGroup,
    #[cfg(feature = "gpu")]
    GpuPipelineLayout,
    #[cfg(feature = "gpu")]
    GpuShaderModule,
    #[cfg(feature = "gpu")]
    GpuRenderPipeline,
    #[cfg(feature = "gpu")]
    GpuComputePipeline,
    #[cfg(feature = "gpu")]
    GpuCommandEncoder,
    #[cfg(feature = "gpu")]
    GpuRenderPassEncoder,
    #[cfg(feature = "gpu")]
    GpuComputePassEncoder,
    #[cfg(feature = "gpu")]
    GpuCommandBuffer,
    #[cfg(feature = "gpu")]
    GpuQuerySet,
    #[cfg(feature = "gpu")]
    GpuCanvasContext,
    /// WebGL 1/2 rendering contexts and GL object handles.
    #[cfg(feature = "gpu")]
    WebGlContext,
    #[cfg(feature = "gpu")]
    WebGl2Context,
    #[cfg(feature = "gpu")]
    WebGlBuffer,
    #[cfg(feature = "gpu")]
    WebGlTexture,
    #[cfg(feature = "gpu")]
    WebGlShader,
    #[cfg(feature = "gpu")]
    WebGlProgram,
    #[cfg(feature = "gpu")]
    WebGlFramebuffer,
    #[cfg(feature = "gpu")]
    WebGlRenderbuffer,
    #[cfg(feature = "gpu")]
    WebGlVertexArrayObject,
    #[cfg(feature = "gpu")]
    WebGlSampler,
    #[cfg(feature = "gpu")]
    WebGlUniformLocation,
    #[cfg(feature = "gpu")]
    WebGlSync,
    #[cfg(feature = "gpu")]
    WebGlQuery,
    #[cfg(feature = "gpu")]
    WebGlTransformFeedback,
    CustomRegistry,
    /// An `ElementInternals` bound to its host element `id`.
    ElementInternals,
    /// An instance whose state is all in its own properties.
    Plain,
    /// An `Attr`: `id` is its element (`NONE` once it was taken off), `serial` its attribute.
    Attr,
}
#[derive(Debug, Trace, JsData)]
pub struct Handle {
    #[boa_heap(ignore)]
    pub kind: Kind,
    #[boa_heap(ignore)]
    pub id: u32,
    /// For a computed style: the part of the element, if any, that it is about.
    #[boa_heap(ignore)]
    pub target: computed::Target,
    /// For an `Attr`: the number of the attribute it was taken of.
    #[boa_heap(ignore)]
    pub serial: u32,
}
pub fn handle(value: &JsValue) -> Option<(Kind, u32)> {
    let object = value.as_object()?;
    let handle = object.downcast_ref::<Handle>()?;
    Some((handle.kind, handle.id))
}
pub fn handle_of(value: &JsValue, kind: Kind) -> Option<u32> {
    handle(value).filter(|(k, _)| *k == kind).map(|(_, id)| id)
}

/// Gives `promise` a handler that does nothing, so that its rejection is not reported as one
/// nobody handled. The promise `catch` returns is of no use to anyone, so it is dropped.
pub fn mark_handled(promise: &JsPromise, context: &mut Context) {
    let realm = context.realm().clone();
    let ignore = NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined()))
        .to_js_function_in(&realm, context.heap_mut());
    let _ = promise.catch(ignore, context);
}

/// A `DOMException` of `name` (`NotFoundError`, `HierarchyRequestError`, `SyntaxError`…).
pub fn dom_error(context: &mut Context, message: &str, name: &str) -> JsError {
    verve::dom_events::exception(context, message, name)
}

/// The node `value` is the object of, if it is a node's.
pub fn node_id(value: &JsValue) -> Option<NodeId> {
    let object = value.as_object()?;
    verve::dom_events::host_id(&object).and_then(node::node_of_host)
}
pub fn node_of(value: &JsValue) -> JsResult<NodeId> {
    node_id(value).ok_or_else(|| type_error("Illegal invocation: not a Node"))
}

/// A node argument: a `TypeError` naming the method when it is not one.
pub fn node_arg(args: &[JsValue], index: usize, method: &str, class: &str) -> JsResult<NodeId> {
    node_id(&arg(args, index)).ok_or_else(|| {
        type_error(format!(
            "Failed to execute '{method}' on '{class}': parameter {} is not of type 'Node'.",
            index + 1
        ))
    })
}

/// Borrows `value` as UTF-8 without heap allocation when it is pure ASCII Latin1,
/// falling back to `to_std_string_escaped` otherwise.
#[inline]
pub(crate) fn js_str_cow(value: &JsString) -> std::borrow::Cow<'_, str> {
    if let boa_engine::string::JsStrVariant::Latin1(bytes) = value.as_str().variant()
        && bytes.is_ascii()
        && let Ok(s) = std::str::from_utf8(bytes)
    {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(value.to_std_string_escaped())
}

/// Calls `f` with the string representation of `value`, avoiding heap allocation when `value`
/// is already an ASCII Latin1 `JsString`.
#[inline]
pub(crate) fn with_value_str<R>(
    value: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&mut Context, &str) -> JsResult<R>,
) -> JsResult<R> {
    if let Some(js) = value.as_string() {
        let cow = js_str_cow(&js);
        return f(context, &cow);
    }
    let owned = text_of(value, context)?;
    f(context, &owned)
}

/// Calls `f` with argument `index` converted to a string, avoiding heap allocation for ASCII
/// Latin1 `JsString` arguments.
#[inline]
pub(crate) fn with_arg_str<R>(
    args: &[JsValue],
    index: usize,
    context: &mut Context,
    f: impl FnOnce(&mut Context, &str) -> JsResult<R>,
) -> JsResult<R> {
    let value = arg(args, index);
    with_value_str(&value, context, f)
}

/// The argument as a string, or `None` when it is `undefined` or `null`.
pub fn opt_string(
    args: &[JsValue],
    index: usize,
    context: &mut Context,
) -> JsResult<Option<String>> {
    let value = arg(args, index);
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    Ok(Some(text_of(&value, context)?))
}
pub fn set(
    object: &JsObject,
    key: &str,
    value: impl Into<JsValue>,
    context: &mut Context,
) -> JsResult<()> {
    object.set(JsString::from(key), value.into(), true, context)?;
    Ok(())
}

/// `object[name](...args)`, looked up the way JavaScript looks it up. `undefined` when there is
/// no such method.
pub fn call_method(
    object: &JsValue,
    name: &str,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let method = get(object, name, context)?;
    match method.as_callable() {
        Some(method) => method.call(object, args, context),
        None => Ok(JsValue::undefined()),
    }
}

/// One WebIDL interface as the DOM has it: unlike `verve::native::PlainClass` its methods and
/// accessors are listed (enumerable), it carries a `Symbol.toStringTag`, it extends a class made
/// here by name, and it is remembered in the document's registry.
pub struct WebIdlClass<'a> {
    pub name: &'static str,
    pub length: usize,
    pub construct: NativeFunctionPointer,
    /// The class it extends, by name (one made here, or `EventTarget`, `Event`…).
    pub parent: Option<&'a str>,
    pub methods: &'a [Method],
    pub accessors: &'a [Accessor],
    pub statics: &'a [Method],
    /// Whether the constructor is a global of the window's.
    pub global: bool,
}

/// Makes an interface and remembers it by name.
pub fn webidl_class(
    context: &mut Context,
    spec: WebIdlClass<'_>,
) -> JsResult<(JsObject, JsObject)> {
    let parent = spec.parent.map(|name| {
        crate::state::class_of(context, name)
            .unwrap_or_else(|| panic!("the parent class {name} is made first"))
    });
    let mut builder = boa_engine::object::ConstructorBuilder::new(
        context,
        NativeFunction::from_fn_ptr(spec.construct),
    );
    builder
        .name(spec.name)
        .length(spec.length)
        .constructor(true);
    if let Some((constructor, prototype)) = &parent {
        builder.inherit(prototype.clone());
        builder.custom_prototype(constructor.clone());
    }
    for (name, length, f) in spec.statics {
        builder.static_method(
            NativeFunction::from_fn_ptr(*f),
            JsString::from(*name),
            *length,
        );
    }
    let built = builder.build();
    let (constructor, prototype) = (built.constructor(), built.prototype());
    extend_prototype(context, &prototype, spec.methods, spec.accessors)?;
    let class_name = JsString::from(spec.name);
    prototype.define_property_or_throw(
        boa_engine::JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(class_name.clone())
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    let world = verve::current_world(context);
    shared(context)
        .borrow_mut()
        .classes
        .insert((world, spec.name), (constructor.clone(), prototype.clone()));
    if spec.global {
        context.register_global_property(
            class_name,
            constructor.clone(),
            Attribute::WRITABLE | Attribute::CONFIGURABLE,
        )?;
    }
    Ok((constructor, prototype))
}

/// Puts `methods` and `accessors` on `prototype`, over what is there.
pub fn extend_prototype(
    context: &mut Context,
    prototype: &JsObject,
    methods: &[Method],
    accessors: &[Accessor],
) -> JsResult<()> {
    for (name, length, f) in methods {
        let key = native::intern_key(name);
        let made = native::function_with_name(context, key.clone(), *length, *f);
        prototype.define_property_or_throw(
            key,
            PropertyDescriptor::builder()
                .value(made)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    // 临时缓冲在同一原型内复用。访问器名不参与普通属性查找，不占用宿主键缓存。
    let mut buffer = String::new();
    for (name, get, set) in accessors {
        let mut accessor = |prefix: &str, length, callback| {
            buffer.clear();
            buffer.push_str(prefix);
            buffer.push_str(name);
            native::function_with_name(context, JsString::from(buffer.as_str()), length, callback)
        };
        let getter = get.map(|f| accessor("get ", 0, f));
        let setter = set.map(|f| accessor("set ", 1, f));
        define_accessor(context, prototype, JsString::from(*name), getter, setter)?;
    }
    Ok(())
}

fn define_accessor(
    context: &mut Context,
    prototype: &JsObject,
    key: JsString,
    getter: Option<JsObject>,
    setter: Option<JsObject>,
) -> JsResult<()> {
    let mut descriptor = PropertyDescriptor::builder()
        .enumerable(true)
        .configurable(true);
    if let Some(getter) = getter {
        descriptor = descriptor.get(getter);
    }
    if let Some(setter) = setter {
        descriptor = descriptor.set(setter);
    }
    prototype.define_property_or_throw(key, descriptor, context)?;
    Ok(())
}

/// The object a native constructor builds for something that is no node: on `new_target`'s
/// prototype, so a subclass's methods are found on it, holding `kind` and `id`.
pub fn handle_instance(
    new_target: &JsValue,
    kind: Kind,
    id: u32,
    context: &mut Context,
) -> JsResult<JsObject> {
    let prototype = prototype_of_target(new_target, context)?;
    Ok(JsObject::from_proto_and_data_in(
        prototype,
        Handle {
            kind,
            id,
            target: computed::Target::default(),
            serial: 0,
        },
        context.heap_mut(),
    ))
}

/// The prototype an object made with `new` takes: `new.target`'s.
pub fn prototype_of_target(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let Some(target) = new_target.as_object() else {
        return Err(type_error(
            "Class constructor cannot be invoked without 'new'",
        ));
    };
    Ok(target
        .get(js_string!("prototype"), context)?
        .as_object()
        .unwrap_or_else(|| context.intrinsics().constructors().object().prototype()))
}

/// An instance of one of the classes made here, made by the host itself.
pub fn native_instance(context: &mut Context, class: &str, kind: Kind, id: u32) -> JsObject {
    let prototype = crate::state::class_prototype(context, class);
    JsObject::from_proto_and_data_in(
        prototype,
        Handle {
            kind,
            id,
            target: computed::Target::default(),
            serial: 0,
        },
        context.heap_mut(),
    )
}

/// The constructor of a class made here, by name.
pub fn constructor_of(context: &Context, name: &str) -> Option<JsObject> {
    crate::state::class_of(context, name).map(|(c, _)| c)
}

/// Sets `(key, value)` pairs on a fresh object: an event's `init`, a rect.
pub fn dictionary(context: &mut Context, pairs: &[(&str, JsValue)]) -> JsResult<JsObject> {
    let object = native::object(context);
    for (key, value) in pairs {
        object.set(JsString::from(*key), value.clone(), false, context)?;
    }
    Ok(object)
}

/// WebIDL constants of interfaces that have no installer of their own to put them on.
const CONSTANTS: &[(&str, &[(&str, i32)])] = &[
    (
        "Range",
        &[
            ("START_TO_START", 0),
            ("START_TO_END", 1),
            ("END_TO_END", 2),
            ("END_TO_START", 3),
        ],
    ),
    (
        "CSSRule",
        &[
            ("STYLE_RULE", 1),
            ("CHARSET_RULE", 2),
            ("IMPORT_RULE", 3),
            ("MEDIA_RULE", 4),
            ("FONT_FACE_RULE", 5),
            ("PAGE_RULE", 6),
            ("KEYFRAMES_RULE", 7),
            ("KEYFRAME_RULE", 8),
            ("MARGIN_RULE", 9),
            ("NAMESPACE_RULE", 10),
            ("COUNTER_STYLE_RULE", 11),
            ("SUPPORTS_RULE", 12),
            ("FONT_FEATURE_VALUES_RULE", 14),
        ],
    ),
    (
        "KeyboardEvent",
        &[
            ("DOM_KEY_LOCATION_STANDARD", 0),
            ("DOM_KEY_LOCATION_LEFT", 1),
            ("DOM_KEY_LOCATION_RIGHT", 2),
            ("DOM_KEY_LOCATION_NUMPAD", 3),
        ],
    ),
    (
        "HTMLMediaElement",
        &[
            ("NETWORK_EMPTY", 0),
            ("NETWORK_IDLE", 1),
            ("NETWORK_LOADING", 2),
            ("NETWORK_NO_SOURCE", 3),
            ("HAVE_NOTHING", 0),
            ("HAVE_METADATA", 1),
            ("HAVE_CURRENT_DATA", 2),
            ("HAVE_FUTURE_DATA", 3),
            ("HAVE_ENOUGH_DATA", 4),
        ],
    ),
];

/// Puts each interface's constants on its interface object and its prototype, read-only and
/// enumerable, as WebIDL does: `Range.START_TO_END` and `range.START_TO_END` alike.
pub(crate) fn install_constants(context: &mut Context) -> JsResult<()> {
    for (class, constants) in CONSTANTS {
        let Some((interface, prototype)) = crate::state::class_of(context, class) else {
            continue;
        };
        for (name, value) in *constants {
            for target in [&interface, &prototype] {
                target.define_property_or_throw(
                    JsString::from(*name),
                    PropertyDescriptor::builder()
                        .value(*value)
                        .writable(false)
                        .enumerable(true)
                        .configurable(false),
                    context,
                )?;
            }
        }
    }
    Ok(())
}

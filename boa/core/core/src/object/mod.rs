//! Boa's representation of a JavaScript object and builtin object wrappers
//!
//! For the builtin object wrappers, please see [`object::builtins`][builtins] for implementors.

pub use guard::{ObjectGuard, ObjectGuardMut, PropertiesView, PropertiesViewMut};
#[doc(hidden)]
pub use jsobject::fallback_heap_allocated_bytes;
pub use jsobject::{RecursionLimiter, Ref, RefMut};
pub use operations::IntegrityLevel;
pub use property_map::*;

use crate::{
    Context, JsString, JsSymbol, JsValue,
    builtins::function::ConstructorKind,
    context::intrinsics::StandardConstructor,
    heap::{HeapObj, HeapVal},
    js_string,
    native_function::{NativeCallBehavior, NativeFunction, NativeFunctionObject},
    property::{Attribute, PropertyDescriptor, PropertyKey},
    realm::Realm,
    string::StaticJsStrings,
};

use boa_heap::Trace;
use std::{any::Any, fmt::Debug};

#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod cell;
pub(crate) mod clone_fast;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod dictionary;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod elements;
pub(crate) mod guard;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod header;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod internal_methods;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod protectors;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod prototype;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod slots;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod string_cell;

pub mod builtins;
mod datatypes;
mod jsobject;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod operations;
mod property_map;

pub mod shape;

#[doc(hidden)]
pub use builtins::*;

pub use datatypes::JsData;
pub use internal_methods::host_exotic::HostExotic;
pub use internal_methods::legacy_platform::LegacyPlatformObject;
pub use jsobject::*;

/// Const `constructor`, usually set on prototypes as a key to point to their respective constructor object.
pub const CONSTRUCTOR: JsString = js_string!("constructor");

/// Const `prototype`, usually set on constructors as a key to point to their respective prototype object.
pub const PROTOTYPE: JsString = js_string!("prototype");

/// A type alias for an object prototype.
///
/// A `None` values means that the prototype is the `null` value.
pub type JsPrototype = Option<JsObject>;

/// This trait allows Rust types to be passed around as objects.
///
/// This is automatically implemented when a type implements `Any`, `Trace`, and `JsData`.
pub trait NativeObject: Any + Trace + JsData {
    /// Convert the Rust type which implements `NativeObject` to a `&dyn Any`.
    fn as_any(&self) -> &dyn Any;

    /// Convert the Rust type which implements `NativeObject` to a `&mut dyn Any`.
    fn as_mut_any(&mut self) -> &mut dyn Any;

    /// Gets the type name of the value.
    fn type_name_of_value(&self) -> &'static str;
}

impl<T: Any + Trace + JsData> NativeObject for T {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }

    fn type_name_of_value(&self) -> &'static str {
        std::any::type_name_of_val(self)
    }
}

impl dyn NativeObject {
    /// Returns `true` if the inner type is the same as `T`.
    #[inline]
    pub fn is<T: NativeObject>(&self) -> bool {
        let any: &dyn Any = self;
        any.is::<T>()
    }

    /// Returns some reference to the inner value if it is of type `T`, or
    /// `None` if it isn't.
    #[inline]
    pub fn downcast_ref<T: NativeObject>(&self) -> Option<&T> {
        let any: &dyn Any = self;
        any.downcast_ref::<T>()
    }

    /// Returns some mutable reference to the inner value if it is of type `T`, or
    /// `None` if it isn't.
    #[inline]
    pub fn downcast_mut<T: NativeObject>(&mut self) -> Option<&mut T> {
        let any: &mut dyn Any = self;
        any.downcast_mut::<T>()
    }

    /// Returns a reference to the inner value as type `dyn T`.
    ///
    /// # Safety
    ///
    /// The contained value must be of type `T`. Calling this method
    /// with the incorrect type is *undefined behavior*.
    #[inline]
    pub unsafe fn downcast_ref_unchecked<T: NativeObject>(&self) -> &T {
        debug_assert!(self.is::<T>());
        let ptr: *const dyn NativeObject = self;
        // SAFETY: caller guarantees that T is the correct type
        unsafe { &*ptr.cast::<T>() }
    }

    /// Returns a mutable reference to the inner value as type `dyn T`.
    ///
    /// # Safety
    ///
    /// The contained value must be of type `T`. Calling this method
    /// with the incorrect type is *undefined behavior*.
    #[inline]
    pub unsafe fn downcast_mut_unchecked<T: NativeObject>(&mut self) -> &mut T {
        debug_assert!(self.is::<T>());
        // SAFETY: caller guarantees that T is the correct type
        let ptr: *mut dyn NativeObject = self;
        unsafe { &mut *ptr.cast::<T>() }
    }
}

/// A Private Name.
#[derive(Clone, Debug, PartialEq, Eq, Trace)]
pub struct PrivateName {
    /// The `[[Description]]` internal slot of the private name.
    description: JsString,

    /// The unique identifier of the private name.
    id: usize,
}

impl PrivateName {
    /// Create a new private name.
    pub(crate) const fn new(description: JsString, id: usize) -> Self {
        Self { description, id }
    }
}

/// The representation of private object elements.
#[derive(Clone, Debug)]
pub enum PrivateElement {
    /// A private field.
    Field(JsValue),

    /// A private method.
    Method(JsObject),

    /// A private element accessor.
    Accessor {
        /// A getter function.
        getter: Option<JsObject>,

        /// A setter function.
        setter: Option<JsObject>,
    },
}

/// In-heap storage representation for private elements stored inside `Context::private_elements`.
#[derive(Clone, Debug, Trace)]
#[doc(hidden)]
#[allow(missing_docs)]
pub enum StoredPrivateElement {
    Field(HeapVal),
    Method(HeapObj),
    Accessor {
        getter: Option<HeapObj>,
        setter: Option<HeapObj>,
    },
}

impl StoredPrivateElement {
    pub(crate) fn from_private_element(element: PrivateElement) -> Self {
        match element {
            PrivateElement::Field(value) => Self::Field(HeapVal::from_js_value(value)),
            PrivateElement::Method(method) => Self::Method(HeapObj::from_js_object(method)),
            PrivateElement::Accessor { getter, setter } => Self::Accessor {
                getter: getter.map(HeapObj::from_js_object),
                setter: setter.map(HeapObj::from_js_object),
            },
        }
    }

    pub(crate) fn to_private_element(&self) -> PrivateElement {
        match self {
            Self::Field(value) => PrivateElement::Field(value.to_js_value()),
            Self::Method(method) => PrivateElement::Method(method.to_js_object()),
            Self::Accessor { getter, setter } => PrivateElement::Accessor {
                getter: getter.as_ref().map(HeapObj::to_js_object),
                setter: setter.as_ref().map(HeapObj::to_js_object),
            },
        }
    }
}

/// The functions binding.
///
/// Specifies what is the name of the function object (`name` property),
/// and the binding name of the function object which can be different
/// from the function name.
///
/// The only way to construct this is with the `From` trait.
///
/// There are two implementations:
///  - From a single type `T` which implements `Into<FunctionBinding>` which sets the binding
///    name and the function name to the same value.
///  - From a tuple `(B: Into<PropertyKey>, N: Into<JsString>)`, where the `B` is the binding name
///    and the `N` is the function name.
#[derive(Debug, Clone)]
pub struct FunctionBinding {
    pub(crate) binding: PropertyKey,
    pub(crate) name: JsString,
}

impl From<JsString> for FunctionBinding {
    #[inline]
    fn from(name: JsString) -> Self {
        Self {
            binding: name.clone().into(),
            name,
        }
    }
}

impl From<JsSymbol> for FunctionBinding {
    #[inline]
    fn from(binding: JsSymbol) -> Self {
        Self {
            name: binding.fn_name(),
            binding: binding.into(),
        }
    }
}

impl<B, N> From<(B, N)> for FunctionBinding
where
    B: Into<PropertyKey>,
    N: Into<JsString>,
{
    fn from((binding, name): (B, N)) -> Self {
        Self {
            binding: binding.into(),
            name: name.into(),
        }
    }
}

/// Builder for creating native function objects
#[derive(Debug)]
pub struct FunctionObjectBuilder<'realm> {
    realm: &'realm Realm,
    function: NativeFunction,
    constructor: Option<ConstructorKind>,
    call_behavior: NativeCallBehavior,
    name: JsString,
    length: usize,
}

impl<'realm> FunctionObjectBuilder<'realm> {
    /// Create a new `FunctionBuilder` for creating a native function.
    #[inline]
    #[must_use]
    pub fn new(realm: &'realm Realm, function: NativeFunction) -> Self {
        Self {
            realm,
            function,
            constructor: None,
            call_behavior: NativeCallBehavior::Default,
            name: js_string!(),
            length: 0,
        }
    }

    /// Specify the name property of object function object.
    ///
    /// The default is `""` (empty string).
    #[must_use]
    pub fn name<N>(mut self, name: N) -> Self
    where
        N: Into<JsString>,
    {
        self.name = name.into();
        self
    }

    /// Specify the length property of object function object.
    ///
    /// How many arguments this function takes.
    ///
    /// The default is `0`.
    #[inline]
    #[must_use]
    pub const fn length(mut self, length: usize) -> Self {
        self.length = length;
        self
    }

    /// Specify whether the object function object can be called with `new` keyword.
    ///
    /// The default is `false`.
    #[must_use]
    pub fn constructor(mut self, yes: bool) -> Self {
        self.constructor = yes.then_some(ConstructorKind::Base);
        self
    }

    /// Specify how ordinary `[[Call]]` (invocation without `new`) behaves when `constructor(true)`.
    #[inline]
    #[must_use]
    pub const fn call_behavior(mut self, behavior: NativeCallBehavior) -> Self {
        self.call_behavior = behavior;
        self
    }

    /// Build the function object.
    #[must_use]
    pub fn build(self) -> JsFunction {
        with_fallback_heap(|heap| self.build_in(heap))
    }

    /// Build the function object in `heap`.
    #[must_use]
    pub fn build_in(mut self, heap: &mut boa_heap::Heap) -> JsFunction {
        self.function.materialize_in(heap);
        let template = self.realm.intrinsics().templates().native_function();
        let data = NativeFunctionObject {
            f: self.function,
            fast_cell_ctor: None,
            name: self.name.clone(),
            constructor: self.constructor,
            call_behavior: self.call_behavior,
            realm: Some(self.realm.clone()),
        };
        let object = if heap.is_live(template.shape().cell_ptr()) {
            template.create_native_function_in(data, self.length, self.name, heap)
        } else {
            let proto = self
                .realm
                .intrinsics()
                .constructors()
                .function()
                .prototype();
            let obj = JsObject::new_unique_in(proto, data, heap).upcast();
            let ro = Attribute::CONFIGURABLE;
            obj.insert_in(
                js_string!("length"),
                PropertyDescriptor::builder()
                    .value(self.length)
                    .writable(ro.writable())
                    .enumerable(ro.enumerable())
                    .configurable(ro.configurable()),
                heap,
            );
            obj.insert_in(
                js_string!("name"),
                PropertyDescriptor::builder()
                    .value(self.name)
                    .writable(ro.writable())
                    .enumerable(ro.enumerable())
                    .configurable(ro.configurable()),
                heap,
            );
            obj
        };

        JsFunction::from_object_unchecked(object)
    }
}

/// Builder for creating objects with properties.
///
/// # Examples
///
/// ```
/// # use boa_engine::{
/// #     Context,
/// #     JsValue,
/// #     NativeFunction,
/// #     object::ObjectInitializer,
/// #     property::Attribute,
/// #     js_string,
/// # };
/// let mut context = Context::default();
/// let object = ObjectInitializer::new(&mut context)
///     .property(js_string!("hello"), js_string!("world"), Attribute::all())
///     .property(1, 1, Attribute::all())
///     .function(
///         NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined())),
///         js_string!("func"),
///         0,
///     )
///     .build();
/// ```
///
/// The equivalent in JavaScript would be:
/// ```text
/// let object = {
///     hello: "world",
///     "1": 1,
///     func: function() {}
/// }
/// ```
#[derive(Debug)]
pub struct ObjectInitializer<'ctx> {
    context: &'ctx mut Context,
    object: JsObject,
}

impl<'ctx> ObjectInitializer<'ctx> {
    /// Create a new `ObjectBuilder`.
    #[inline]
    pub fn new(context: &'ctx mut Context) -> Self {
        let proto = context.intrinsics().constructors().object().prototype();
        let object = JsObject::with_object_proto_in(proto, &mut context.heap);
        Self { context, object }
    }

    /// Create a new `ObjectBuilder` with custom [`NativeObject`] data.
    pub fn with_native_data<T: NativeObject>(data: T, context: &'ctx mut Context) -> Self {
        let proto = context.intrinsics().constructors().object().prototype();
        let object = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            proto,
            data,
            &mut context.heap,
        )
        .upcast();
        Self { context, object }
    }

    /// Create a new `ObjectBuilder` with custom [`NativeObject`] data and custom prototype.
    pub fn with_native_data_and_proto<T: NativeObject>(
        data: T,
        proto: JsObject,
        context: &'ctx mut Context,
    ) -> Self {
        let object = JsObject::from_proto_and_data_with_shared_shape_in(
            &context.root_shape,
            proto,
            data,
            &mut context.heap,
        )
        .upcast();
        Self { context, object }
    }

    /// Add a function to the object.
    pub fn function<B>(&mut self, function: NativeFunction, binding: B, length: usize) -> &mut Self
    where
        B: Into<FunctionBinding>,
    {
        let binding = binding.into();
        let function = FunctionObjectBuilder::new(self.context.vm.realm(), function)
            .name(binding.name)
            .length(length)
            .constructor(false)
            .build_in(&mut self.context.heap);

        self.object.borrow_mut().insert_in(
            binding.binding,
            PropertyDescriptor::builder()
                .value(function)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            &mut self.context.heap,
        );
        self
    }

    /// Add a property to the object.
    pub fn property<K, V>(&mut self, key: K, value: V, attribute: Attribute) -> &mut Self
    where
        K: Into<PropertyKey>,
        V: Into<JsValue>,
    {
        let property = PropertyDescriptor::builder()
            .value(value)
            .writable(attribute.writable())
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable());
        self.object
            .borrow_mut()
            .insert_in(key, property, &mut self.context.heap);
        self
    }

    /// Add new accessor property to the object.
    ///
    /// # Panics
    ///
    /// If both getter or setter are [`None`].
    pub fn accessor<K>(
        &mut self,
        key: K,
        get: Option<JsFunction>,
        set: Option<JsFunction>,
        attribute: Attribute,
    ) -> &mut Self
    where
        K: Into<PropertyKey>,
    {
        // Accessors should have at least one function.
        assert!(set.is_some() || get.is_some());

        let property = PropertyDescriptor::builder()
            .maybe_get(get)
            .maybe_set(set)
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable());
        self.object
            .borrow_mut()
            .insert_in(key, property, &mut self.context.heap);
        self
    }

    /// Build the object.
    #[inline]
    pub fn build(&mut self) -> JsObject {
        self.object.clone()
    }

    /// Gets the context used to create the object.
    #[inline]
    pub fn context(&mut self) -> &mut Context {
        self.context
    }
}

/// Builder for creating constructors objects, like `Array`.
#[derive(Debug)]
pub struct ConstructorBuilder<'ctx> {
    context: &'ctx mut Context,
    function: NativeFunction,
    static_properties: Vec<(PropertyKey, PropertyDescriptor)>,
    has_prototype_property: bool,
    prototype: JsObject,
    name: JsString,
    length: usize,
    callable: bool,
    kind: Option<ConstructorKind>,
    inherit: Option<JsPrototype>,
    custom_prototype: Option<JsPrototype>,
}

impl<'ctx> ConstructorBuilder<'ctx> {
    /// Create a new `ConstructorBuilder`.
    #[inline]
    pub fn new(context: &'ctx mut Context, function: NativeFunction) -> ConstructorBuilder<'ctx> {
        let prototype = JsObject::with_null_proto_in(&mut context.heap);
        Self {
            context,
            function,
            static_properties: Vec::new(),
            prototype,
            length: 0,
            name: js_string!(),
            callable: true,
            kind: Some(ConstructorKind::Base),
            inherit: None,
            custom_prototype: None,
            has_prototype_property: true,
        }
    }

    /// Add new method to the constructors prototype.
    pub fn method<B>(&mut self, function: NativeFunction, binding: B, length: usize) -> &mut Self
    where
        B: Into<FunctionBinding>,
    {
        let binding = binding.into();
        let function = FunctionObjectBuilder::new(self.context.vm.realm(), function)
            .name(binding.name)
            .length(length)
            .constructor(false)
            .build_in(&mut self.context.heap);

        self.prototype.insert_in(
            binding.binding,
            PropertyDescriptor::builder()
                .value(function)
                .writable(true)
                .enumerable(false)
                .configurable(true),
            &mut self.context.heap,
        );
        self
    }

    /// Add new static method to the constructors object itself.
    pub fn static_method<B>(
        &mut self,
        function: NativeFunction,
        binding: B,
        length: usize,
    ) -> &mut Self
    where
        B: Into<FunctionBinding>,
    {
        let binding = binding.into();
        let function = FunctionObjectBuilder::new(self.context.vm.realm(), function)
            .name(binding.name)
            .length(length)
            .constructor(false)
            .build_in(&mut self.context.heap);

        self.static_properties.push((
            binding.binding,
            PropertyDescriptor::builder()
                .value(function)
                .writable(true)
                .enumerable(false)
                .configurable(true)
                .build(),
        ));
        self
    }

    /// Add new data property to the constructor's prototype.
    pub fn property<K, V>(&mut self, key: K, value: V, attribute: Attribute) -> &mut Self
    where
        K: Into<PropertyKey>,
        V: Into<JsValue>,
    {
        let property = PropertyDescriptor::builder()
            .value(value)
            .writable(attribute.writable())
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable());
        self.prototype
            .insert_in(key, property, &mut self.context.heap);
        self
    }

    /// Add new static data property to the constructor object itself.
    pub fn static_property<K, V>(&mut self, key: K, value: V, attribute: Attribute) -> &mut Self
    where
        K: Into<PropertyKey>,
        V: Into<JsValue>,
    {
        let property = PropertyDescriptor::builder()
            .value(value)
            .writable(attribute.writable())
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable())
            .build();
        self.static_properties.push((key.into(), property));
        self
    }

    /// Add new accessor property to the constructor's prototype.
    pub fn accessor<K>(
        &mut self,
        key: K,
        get: Option<JsFunction>,
        set: Option<JsFunction>,
        attribute: Attribute,
    ) -> &mut Self
    where
        K: Into<PropertyKey>,
    {
        let property = PropertyDescriptor::builder()
            .maybe_get(get)
            .maybe_set(set)
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable());
        self.prototype
            .insert_in(key, property, &mut self.context.heap);
        self
    }

    /// Add new static accessor property to the constructor object itself.
    pub fn static_accessor<K>(
        &mut self,
        key: K,
        get: Option<JsFunction>,
        set: Option<JsFunction>,
        attribute: Attribute,
    ) -> &mut Self
    where
        K: Into<PropertyKey>,
    {
        let property = PropertyDescriptor::builder()
            .maybe_get(get)
            .maybe_set(set)
            .enumerable(attribute.enumerable())
            .configurable(attribute.configurable())
            .build();
        self.static_properties.push((key.into(), property));
        self
    }

    /// Add new property to the constructor's prototype.
    pub fn property_descriptor<K, P>(&mut self, key: K, property: P) -> &mut Self
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        let property = property.into();
        self.prototype
            .insert_in(key, property, &mut self.context.heap);
        self
    }

    /// Add new static property to the constructor object itself.
    pub fn static_property_descriptor<K, P>(&mut self, key: K, property: P) -> &mut Self
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.static_properties.push((key.into(), property.into()));
        self
    }

    /// Specify how many arguments the constructor function takes.
    ///
    /// Default is `0`.
    #[inline]
    pub fn length(&mut self, length: usize) -> &mut Self {
        self.length = length;
        self
    }

    /// Specify the name of the constructor function.
    ///
    /// Default is `"[object]"`
    pub fn name<N>(&mut self, name: N) -> &mut Self
    where
        N: AsRef<str>,
    {
        self.name = name.as_ref().into();
        self
    }

    /// Specify whether the constructor function can be called.
    ///
    /// Default is `true`
    #[inline]
    pub fn callable(&mut self, callable: bool) -> &mut Self {
        self.callable = callable;
        self
    }

    /// Specify whether the constructor function can be called with `new` keyword.
    ///
    /// Default is `true`
    #[inline]
    pub fn constructor(&mut self, constructor: bool) -> &mut Self {
        self.kind = constructor.then_some(ConstructorKind::Base);
        self
    }

    /// Specify the parent prototype which objects created by this constructor
    /// inherit from.
    ///
    /// Default is `Object.prototype`
    pub fn inherit<O: Into<JsPrototype>>(&mut self, prototype: O) -> &mut Self {
        self.inherit = Some(prototype.into());
        self
    }

    /// Specify the `[[Prototype]]` internal field of this constructor.
    ///
    /// Default is `Function.prototype`
    pub fn custom_prototype<O: Into<JsPrototype>>(&mut self, prototype: O) -> &mut Self {
        self.custom_prototype = Some(prototype.into());
        self
    }

    /// Specify whether the constructor function has a 'prototype' property.
    ///
    /// Default is `true`
    #[inline]
    pub fn has_prototype_property(&mut self, has_prototype_property: bool) -> &mut Self {
        self.has_prototype_property = has_prototype_property;
        self
    }

    /// Return the current context.
    #[inline]
    pub fn context(&mut self) -> &mut Context {
        self.context
    }

    /// Build the constructor function object.
    #[must_use]
    pub fn build(mut self) -> StandardConstructor {
        let length = PropertyDescriptor::builder()
            .value(self.length)
            .writable(false)
            .enumerable(false)
            .configurable(true);
        let name = PropertyDescriptor::builder()
            .value(self.name.clone())
            .writable(false)
            .enumerable(false)
            .configurable(true);

        let prototype = {
            if let Some(proto) = self.inherit.take() {
                self.prototype
                    .set_prototype_in(proto, &mut self.context.heap);
            } else {
                let obj_proto = self
                    .context
                    .intrinsics()
                    .constructors()
                    .object()
                    .prototype();
                self.prototype
                    .set_prototype_in(Some(obj_proto), &mut self.context.heap);
            }
            self.prototype
        };

        let constructor = {
            self.function.materialize_in(&mut self.context.heap);
            let data = NativeFunctionObject {
                f: self.function,
                fast_cell_ctor: None,
                name: self.name.clone(),
                constructor: self.kind,
                call_behavior: NativeCallBehavior::Default,
                realm: Some(self.context.realm().clone()),
            };
            let ctor_proto = if let Some(proto) = self.custom_prototype.take() {
                proto
            } else {
                Some(
                    self.context
                        .intrinsics()
                        .constructors()
                        .function()
                        .prototype(),
                )
            };
            let constructor =
                JsObject::from_proto_and_data_in(ctor_proto, data, &mut self.context.heap);
            {
                let mut ctor_mut = constructor.borrow_mut();
                for (key, prop) in self.static_properties {
                    ctor_mut.insert_in(key, prop, &mut self.context.heap);
                }
                ctor_mut.insert_in(StaticJsStrings::LENGTH, length, &mut self.context.heap);
                ctor_mut.insert_in(js_string!("name"), name, &mut self.context.heap);
                if self.has_prototype_property {
                    ctor_mut.insert_in(
                        PROTOTYPE,
                        PropertyDescriptor::builder()
                            .value(prototype.clone())
                            .writable(false)
                            .enumerable(false)
                            .configurable(false),
                        &mut self.context.heap,
                    );
                }
            }
            constructor
        };

        {
            let mut prototype = prototype.borrow_mut();
            prototype.insert_in(
                CONSTRUCTOR,
                PropertyDescriptor::builder()
                    .value(constructor.clone())
                    .writable(true)
                    .enumerable(false)
                    .configurable(true),
                &mut self.context.heap,
            );
        }

        StandardConstructor::new(JsFunction::from_object_unchecked(constructor), prototype)
    }
}

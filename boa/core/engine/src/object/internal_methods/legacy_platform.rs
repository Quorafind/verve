//! WebIDL legacy platform objects: objects with an indexed or a named property getter, such as
//! `document.someForm`, `form.someInput`, `form[0]` and `select[0]` ([WebIDL §3.9][spec]).
//!
//! A host describes the properties with a [`LegacyPlatformObject`] and makes the object with
//! [`JsObject::from_proto_and_data_legacy_platform_in`]. Its internal methods are the ordinary ones
//! with WebIDL's `[[GetOwnProperty]]`, `[[Set]]`, `[[DefineOwnProperty]]`, `[[Delete]]`,
//! `[[PreventExtensions]]` and `[[OwnPropertyKeys]]`. No lookup on such an object is inline
//! cached: its properties follow the host's state (a document's tree), not the object's shape.
//!
//! [spec]: https://webidl.spec.whatwg.org/#es-legacy-platform-objects

use super::{
    InternalMethodPropertyContext, InternalObjectMethods, ORDINARY_INTERNAL_METHODS,
    ordinary_define_own_property, ordinary_delete, ordinary_get, ordinary_get_own_property,
    ordinary_has_property, ordinary_own_property_keys, ordinary_set_with_own_descriptor,
    ordinary_try_get,
};
use crate::{
    Context, JsResult, JsString, JsValue,
    object::{JsObject, NativeObject, shape::slot::SlotAttributes},
    property::{PropertyDescriptor, PropertyKey},
};

/// The indexed and named properties of a kind of legacy platform object, as its WebIDL interface
/// declares them. The implementing type is usually a unit struct: the methods are given the
/// object, and read whatever they need from it and from the context.
///
/// Supported property indices are always `0..length`, as they are for every interface in HTML
/// and DOM.
pub trait LegacyPlatformObject: 'static {
    /// The interface has `[LegacyOverrideBuiltIns]`: a named property hides a property of the
    /// same name on the prototype chain (`document.title` with `<form name=title>`).
    const OVERRIDE_BUILTINS: bool = false;
    /// The interface has `[LegacyUnenumerableNamedProperties]`.
    const UNENUMERABLE_NAMED: bool = false;
    /// The interface has an indexed property getter.
    const INDEXED: bool = false;
    /// The interface has an indexed property setter.
    const INDEXED_SETTER: bool = false;
    /// The interface has a named property getter.
    const NAMED: bool = false;
    /// The interface has a named property setter.
    const NAMED_SETTER: bool = false;
    /// The interface has a named property deleter.
    const NAMED_DELETER: bool = false;

    /// How many indices are supported: they are `0..length`.
    fn length(_object: &JsObject, _context: &mut Context) -> JsResult<u32> {
        Ok(0)
    }

    /// The indexed property getter, for an index below [`length`](Self::length).
    fn get_index(_object: &JsObject, _index: u32, _context: &mut Context) -> JsResult<JsValue> {
        Ok(JsValue::undefined())
    }

    /// The indexed property setter.
    fn set_index(
        _object: &JsObject,
        _index: u32,
        _value: JsValue,
        _context: &mut Context,
    ) -> JsResult<()> {
        Ok(())
    }

    /// The named property getter: `None` when `name` is not a supported property name.
    fn get_named(
        _object: &JsObject,
        _name: &JsString,
        _context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        Ok(None)
    }

    /// Whether `name` is a supported property name. The default asks
    /// [`get_named`](Self::get_named); a host whose getter makes a new object each time (a
    /// collection) should answer without it.
    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        Ok(Self::get_named(object, name, context)?.is_some())
    }

    /// The supported property names, in the interface's order.
    fn names(_object: &JsObject, _context: &mut Context) -> JsResult<Vec<JsString>> {
        Ok(Vec::new())
    }

    /// The named property setter.
    fn set_named(
        _object: &JsObject,
        _name: &JsString,
        _value: JsValue,
        _context: &mut Context,
    ) -> JsResult<()> {
        Ok(())
    }

    /// The named property deleter: whether the property was deleted.
    fn delete_named(
        _object: &JsObject,
        _name: &JsString,
        _context: &mut Context,
    ) -> JsResult<bool> {
        Ok(false)
    }
}

/// The internal methods of a legacy platform object whose properties `H` describes.
pub(crate) const fn legacy_platform_methods<H: LegacyPlatformObject>() -> InternalObjectMethods {
    InternalObjectMethods {
        __prevent_extensions__: prevent_extensions,
        __get_own_property__: get_own_property::<H>,
        __define_own_property__: define_own_property::<H>,
        __has_property__: has_property,
        __get__: get,
        __try_get__: try_get,
        __set__: set::<H>,
        __delete__: delete::<H>,
        __own_property_keys__: own_property_keys::<H>,
        ..ORDINARY_INTERNAL_METHODS
    }
}

/// The vtable for `H`, made once at compile time.
struct Methods<H>(std::marker::PhantomData<H>);

impl<H: LegacyPlatformObject> Methods<H> {
    const METHODS: InternalObjectMethods = legacy_platform_methods::<H>();
}

impl JsObject {
    /// Creates a WebIDL legacy platform object with `prototype` and `data`, whose indexed and
    /// named properties `H` describes (see [`LegacyPlatformObject`]).
    pub fn from_proto_and_data_legacy_platform_in<H, O, T>(
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self
    where
        H: LegacyPlatformObject,
        O: Into<Option<Self>>,
        T: NativeObject,
    {
        let methods: &'static InternalObjectMethods = &Methods::<H>::METHODS;
        Self::from_proto_and_data_with_methods_in(prototype, data, methods, heap)
    }
}

/// `P` as a name, for the named properties: symbols have none.
fn name_of(key: &PropertyKey) -> Option<JsString> {
    match key {
        PropertyKey::String(name) => Some(name.clone()),
        PropertyKey::Index(index) => Some(JsString::from(index.get().to_string().as_str())),
        PropertyKey::Symbol(_) => None,
    }
}

/// The index `P` is, when the object has indexed properties: those keys never name a named
/// property.
fn index_of<H: LegacyPlatformObject>(key: &PropertyKey) -> Option<u32> {
    match key {
        PropertyKey::Index(index) if H::INDEXED => Some(index.get()),
        _ => None,
    }
}

/// The named property visibility algorithm (WebIDL §3.9): whether `name` is a supported name
/// that neither an own property nor, without `[LegacyOverrideBuiltIns]`, a property on the
/// prototype chain hides.
fn named_visible<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: &PropertyKey,
    name: &JsString,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    // 1. If P is not a supported property name of O, then return false.
    if !H::supports_name(obj, name, context)? {
        return Ok(false);
    }
    // 2. If O has an own property named P, then return false.
    if obj.borrow().properties().contains_key(key) {
        return Ok(false);
    }
    // 3. If O implements an interface that has the [LegacyOverrideBuiltIns] extended
    //    attribute, then return true.
    if H::OVERRIDE_BUILTINS {
        return Ok(true);
    }
    // 4. Let prototype be O.[[GetPrototypeOf]]().
    // 5. While prototype is not null:
    let mut prototype = obj.__get_prototype_of__(context)?;
    while let Some(object) = prototype {
        // 1. If prototype is not a named properties object, and prototype has an own property
        //    named P, then return false.
        if object.__get_own_property__(key, context)?.is_some() {
            return Ok(false);
        }
        // 2. Set prototype to prototype.[[GetPrototypeOf]]().
        prototype = object.__get_prototype_of__(context)?;
    }
    // 6. Return true.
    Ok(true)
}

/// `LegacyPlatformObjectGetOwnProperty(O, P, ignoreNamedProps)`.
fn legacy_get_own_property<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: &PropertyKey,
    mut ignore_named: bool,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<PropertyDescriptor>> {
    // 1. If O supports indexed properties and P is an array index, then:
    if let Some(index) = index_of::<H>(key) {
        // 2. If index is a supported property index, then: return { [[Value]]: the indexed
        //    getter's result, [[Writable]]: whether there is an indexed setter,
        //    [[Enumerable]]: true, [[Configurable]]: true }.
        if index < H::length(obj, context)? {
            let value = H::get_index(obj, index, context)?;
            return Ok(Some(
                PropertyDescriptor::builder()
                    .value(value)
                    .writable(H::INDEXED_SETTER)
                    .enumerable(true)
                    .configurable(true)
                    .build(),
            ));
        }
        // 3. Set ignoreNamedProps to true.
        ignore_named = true;
    }
    // 2. If O supports named properties and ignoreNamedProps is false, then:
    if H::NAMED
        && !ignore_named
        && let Some(name) = name_of(key)
        && named_visible::<H>(obj, key, &name, context)?
        && let Some(value) = H::get_named(obj, &name, context)?
    {
        return Ok(Some(
            PropertyDescriptor::builder()
                .value(value)
                .writable(H::NAMED_SETTER)
                .enumerable(!H::UNENUMERABLE_NAMED)
                .configurable(true)
                .build(),
        ));
    }
    // 3. Return OrdinaryGetOwnProperty(O, P).
    ordinary_get_own_property(obj, key, context)
}

/// Keeps the VM from inline caching what was found: the host decides what is there.
fn uncached(context: &mut InternalMethodPropertyContext<'_>) {
    context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
}

#[allow(clippy::unnecessary_wraps)]
fn prevent_extensions(_: &JsObject, _: &mut Context) -> JsResult<bool> {
    // [[PreventExtensions]]: return false.
    Ok(false)
}

fn get_own_property<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<PropertyDescriptor>> {
    let found = legacy_get_own_property::<H>(obj, key, false, context);
    uncached(context);
    found
}

fn has_property(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let found = ordinary_has_property(obj, key, context);
    uncached(context);
    found
}

fn get(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<JsValue> {
    let value = ordinary_get(obj, key, receiver, context);
    uncached(context);
    value
}

fn try_get(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<JsValue>> {
    let value = ordinary_try_get(obj, key, receiver, context);
    uncached(context);
    value
}

/// `[[Set]]` (WebIDL §3.9.2).
fn set<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: PropertyKey,
    value: JsValue,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    // 1. If O and Receiver are the same object, then:
    if receiver
        .as_object()
        .is_some_and(|receiver| JsObject::equals(obj, &receiver))
    {
        // 1. If O implements an interface with an indexed property setter and P is an array
        //    index, then invoke the indexed property setter with P and V, and return true.
        if H::INDEXED_SETTER
            && let Some(index) = index_of::<H>(&key)
        {
            H::set_index(obj, index, value, context)?;
            uncached(context);
            return Ok(true);
        }
        // 2. If O implements an interface with a named property setter and P is a String, then
        //    invoke the named property setter with P and V, and return true.
        if H::NAMED_SETTER
            && index_of::<H>(&key).is_none()
            && let Some(name) = name_of(&key)
        {
            H::set_named(obj, &name, value, context)?;
            uncached(context);
            return Ok(true);
        }
    }
    // 2. Let ownDesc be LegacyPlatformObjectGetOwnProperty(O, P, true).
    let own = legacy_get_own_property::<H>(obj, &key, true, context)?;
    // 3. Perform ? OrdinarySetWithOwnDescriptor(O, P, V, Receiver, ownDesc).
    let done = ordinary_set_with_own_descriptor(obj, key, value, receiver, own, context);
    uncached(context);
    done
}

/// `[[DefineOwnProperty]]` (WebIDL §3.9.3).
fn define_own_property<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: &PropertyKey,
    desc: PropertyDescriptor,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    uncached(context);
    // 1. If O supports indexed properties and P is an array index, then:
    if let Some(index) = index_of::<H>(key) {
        // 1. If IsDataDescriptor(Desc) is false, then return false.
        // 2. If O does not implement an interface with an indexed property setter, then return
        //    false.
        if !desc.is_data_descriptor() || !H::INDEXED_SETTER {
            return Ok(false);
        }
        // 3. Invoke the indexed property setter on O with P and Desc.[[Value]].
        let value = desc.value().cloned().unwrap_or_default();
        H::set_index(obj, index, value, context)?;
        // 4. Return true.
        return Ok(true);
    }
    // 2. If O supports named properties, O does not implement an interface with the [Global]
    //    extended attribute, Type(P) is String, and P is not an unforgeable property name of O:
    if H::NAMED
        && let Some(name) = name_of(key)
    {
        // 1. Let creating be true if P is not a supported property name, and false otherwise.
        let creating = !H::supports_name(obj, &name, context)?;
        // 2. If O implements an interface with the [LegacyOverrideBuiltIns] extended attribute
        //    or O does not have an own property named P, then:
        if H::OVERRIDE_BUILTINS || !obj.borrow().properties().contains_key(key) {
            // 1. If creating is false and O does not implement an interface with a named
            //    property setter, then return false.
            if !creating && !H::NAMED_SETTER {
                return Ok(false);
            }
            // 2. If O implements an interface with a named property setter, then:
            if H::NAMED_SETTER {
                // 1. If IsDataDescriptor(Desc) is false, then return false.
                if !desc.is_data_descriptor() {
                    return Ok(false);
                }
                // 2. Invoke the named property setter on O with P and Desc.[[Value]].
                let value = desc.value().cloned().unwrap_or_default();
                H::set_named(obj, &name, value, context)?;
                // 3. Return true.
                return Ok(true);
            }
        }
    }
    // 3. Return ! OrdinaryDefineOwnProperty(O, P, Desc).
    ordinary_define_own_property(obj, key, desc, context)
}

/// `[[Delete]]` (WebIDL §3.9.4).
fn delete<H: LegacyPlatformObject>(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    uncached(context);
    // 1. If O supports indexed properties and P is an array index, then: if index is not a
    //    supported property index, then return true; otherwise return false.
    if let Some(index) = index_of::<H>(key) {
        return Ok(index >= H::length(obj, context)?);
    }
    // 2. If O supports named properties, O does not implement an interface with the [Global]
    //    extended attribute and the result of calling the named property visibility algorithm
    //    with property name P and object O is true, then:
    if H::NAMED
        && let Some(name) = name_of(key)
        && named_visible::<H>(obj, key, &name, context)?
    {
        // 1. If O does not implement an interface with a named property deleter, then return
        //    false.
        if !H::NAMED_DELETER {
            return Ok(false);
        }
        // 2-4. Invoke the deleter; if it says deletion failed, return false; return true.
        return H::delete_named(obj, &name, context);
    }
    // 3-4. The own property, as OrdinaryDelete would.
    ordinary_delete(obj, key, context)
}

/// `[[OwnPropertyKeys]]` (WebIDL §3.9.6).
fn own_property_keys<H: LegacyPlatformObject>(
    obj: &JsObject,
    context: &mut Context,
) -> JsResult<Vec<PropertyKey>> {
    // 1. Let keys be a new empty list of ECMAScript String and Symbol values.
    let mut keys = Vec::new();
    // 2. If O supports indexed properties, then for each index of O's supported property
    //    indices, in ascending numerical order, append ! ToString(index) to keys.
    if H::INDEXED {
        let length = H::length(obj, context)?;
        keys.extend((0..length).map(PropertyKey::from));
    }
    // 3. If O supports named properties, then for each P of O's supported property names that
    //    is visible according to the named property visibility algorithm, append P to keys.
    if H::NAMED {
        let names = H::names(obj, context)?;
        let context = &mut InternalMethodPropertyContext::new(context);
        for name in names {
            let key = PropertyKey::from(name.clone());
            if index_of::<H>(&key).is_none() && named_visible::<H>(obj, &key, &name, context)? {
                keys.push(key);
            }
        }
    }
    // 4-5. Each own string-keyed property in ascending chronological order of property
    //      creation, then each own symbol-keyed property.
    keys.extend(ordinary_own_property_keys(obj, context)?);
    Ok(keys)
}

#[cfg(test)]
mod tests;

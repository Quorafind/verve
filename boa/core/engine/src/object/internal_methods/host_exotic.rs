//! Host exotic objects: objects whose internal methods a host decides, for what neither the
//! ordinary methods nor a `Proxy` can be. HTML's `WindowProxy` is one: it stands for a browsing
//! context, forwards every operation of code of its origin to the `Window` the context shows now
//! (which changes when a frame navigates), and answers code of another origin with a dozen
//! properties only.
//!
//! A host describes the object with a [`HostExotic`] and makes it with
//! [`JsObject::from_proto_and_data_host_exotic_in`]. For each operation the host first names the
//! object it is forwarded to ([`HostExotic::forward_to`]); Boa then runs that object's own
//! internal method, with the receiver kept. When the host names none, the host's own methods
//! answer. Unlike a `Proxy`, nothing is checked against a target: the host keeps what its
//! specification requires. No lookup on such an object is inline cached.

use super::{InternalMethodPropertyContext, InternalObjectMethods, ORDINARY_INTERNAL_METHODS};
use crate::{
    Context, JsResult, JsValue,
    object::{JsObject, JsPrototype, NativeObject, shape::slot::SlotAttributes},
    property::{PropertyDescriptor, PropertyKey},
};

/// The internal methods of a kind of host exotic object, used when
/// [`forward_to`](Self::forward_to) names no object to forward to.
pub trait HostExotic: 'static {
    /// The object an operation on `object` is forwarded to as it is, or `None` for the host's
    /// own answer. Asked once for each operation.
    fn forward_to(object: &JsObject, context: &mut Context) -> JsResult<Option<JsObject>>;

    /// `[[GetPrototypeOf]]`.
    fn get_prototype_of(object: &JsObject, context: &mut Context) -> JsResult<JsPrototype>;

    /// `[[SetPrototypeOf]]`.
    fn set_prototype_of(
        object: &JsObject,
        prototype: JsPrototype,
        context: &mut Context,
    ) -> JsResult<bool>;

    /// `[[IsExtensible]]`.
    fn is_extensible(object: &JsObject, context: &mut Context) -> JsResult<bool>;

    /// `[[PreventExtensions]]`.
    fn prevent_extensions(object: &JsObject, context: &mut Context) -> JsResult<bool>;

    /// `[[GetOwnProperty]]`.
    fn get_own_property(
        object: &JsObject,
        key: &PropertyKey,
        context: &mut Context,
    ) -> JsResult<Option<PropertyDescriptor>>;

    /// `[[DefineOwnProperty]]`.
    fn define_own_property(
        object: &JsObject,
        key: &PropertyKey,
        desc: PropertyDescriptor,
        context: &mut Context,
    ) -> JsResult<bool>;

    /// `[[HasProperty]]`.
    fn has_property(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool>;

    /// `[[Get]]`.
    fn get(
        object: &JsObject,
        key: &PropertyKey,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<JsValue>;

    /// `[[Set]]`.
    fn set(
        object: &JsObject,
        key: PropertyKey,
        value: JsValue,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<bool>;

    /// `[[Delete]]`.
    fn delete(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool>;

    /// `[[OwnPropertyKeys]]`.
    fn own_property_keys(object: &JsObject, context: &mut Context) -> JsResult<Vec<PropertyKey>>;
}

/// The internal methods of a host exotic object that `H` describes.
pub(crate) const fn host_exotic_methods<H: HostExotic>() -> InternalObjectMethods {
    InternalObjectMethods {
        __get_prototype_of__: get_prototype_of::<H>,
        __set_prototype_of__: set_prototype_of::<H>,
        __is_extensible__: is_extensible::<H>,
        __prevent_extensions__: prevent_extensions::<H>,
        __get_own_property__: get_own_property::<H>,
        __define_own_property__: define_own_property::<H>,
        __has_property__: has_property::<H>,
        __get__: get::<H>,
        __try_get__: try_get::<H>,
        __set__: set::<H>,
        __delete__: delete::<H>,
        __own_property_keys__: own_property_keys::<H>,
        ..ORDINARY_INTERNAL_METHODS
    }
}

/// The vtable for `H`, made once at compile time.
struct Methods<H>(std::marker::PhantomData<H>);

impl<H: HostExotic> Methods<H> {
    const METHODS: InternalObjectMethods = host_exotic_methods::<H>();
}

impl JsObject {
    /// Creates a host exotic object with `prototype` and `data`, whose internal methods `H`
    /// decides (see [`HostExotic`]).
    pub fn from_proto_and_data_host_exotic_in<H, O, T>(
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self
    where
        H: HostExotic,
        O: Into<Option<Self>>,
        T: NativeObject,
    {
        let methods: &'static InternalObjectMethods = &Methods::<H>::METHODS;
        Self::from_proto_and_data_with_methods_in(prototype, data, methods, heap)
    }
}

/// Keeps the VM from inline caching what was found: what is there is the host's to say, and a
/// slot of the object forwarded to is not one of this object's.
fn uncached(context: &mut InternalMethodPropertyContext<'_>) {
    context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
}

/// `receiver`, or the object forwarded to when the receiver is the exotic object itself: what a
/// getter or setter of the object forwarded to sees as `this`.
fn receiver_for(obj: &JsObject, target: &JsObject, receiver: JsValue) -> JsValue {
    match receiver.as_object() {
        Some(object) if JsObject::equals(&object, obj) => target.clone().into(),
        _ => receiver,
    }
}

fn get_prototype_of<H: HostExotic>(obj: &JsObject, context: &mut Context) -> JsResult<JsPrototype> {
    match H::forward_to(obj, context)? {
        Some(target) => target.__get_prototype_of__(context),
        None => H::get_prototype_of(obj, context),
    }
}

fn set_prototype_of<H: HostExotic>(
    obj: &JsObject,
    prototype: JsPrototype,
    context: &mut Context,
) -> JsResult<bool> {
    H::set_prototype_of(obj, prototype, context)
}

fn is_extensible<H: HostExotic>(obj: &JsObject, context: &mut Context) -> JsResult<bool> {
    H::is_extensible(obj, context)
}

fn prevent_extensions<H: HostExotic>(obj: &JsObject, context: &mut Context) -> JsResult<bool> {
    H::prevent_extensions(obj, context)
}

fn get_own_property<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<PropertyDescriptor>> {
    let found = match H::forward_to(obj, context)? {
        Some(target) => target.__get_own_property__(key, context),
        None => H::get_own_property(obj, key, context),
    };
    uncached(context);
    found
}

fn define_own_property<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    desc: PropertyDescriptor,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let done = match H::forward_to(obj, context)? {
        Some(target) => target.__define_own_property__(key, desc, context),
        None => H::define_own_property(obj, key, desc, context),
    };
    uncached(context);
    done
}

fn has_property<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let found = match H::forward_to(obj, context)? {
        Some(target) => target.__has_property__(key, context),
        None => H::has_property(obj, key, context),
    };
    uncached(context);
    found
}

fn get<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<JsValue> {
    let value = match H::forward_to(obj, context)? {
        Some(target) => {
            let receiver = receiver_for(obj, &target, receiver);
            target.__get__(key, receiver, context)
        }
        None => H::get(obj, key, receiver, context),
    };
    uncached(context);
    value
}

fn try_get<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<JsValue>> {
    let value = match H::forward_to(obj, context)? {
        Some(target) => {
            let receiver = receiver_for(obj, &target, receiver);
            target.__try_get__(key, receiver, context)
        }
        None if H::has_property(obj, key, context)? => {
            H::get(obj, key, receiver, context).map(Some)
        }
        None => Ok(None),
    };
    uncached(context);
    value
}

fn set<H: HostExotic>(
    obj: &JsObject,
    key: PropertyKey,
    value: JsValue,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let done = match H::forward_to(obj, context)? {
        Some(target) => {
            let receiver = receiver_for(obj, &target, receiver);
            target.__set__(key, value, receiver, context)
        }
        None => H::set(obj, key, value, receiver, context),
    };
    uncached(context);
    done
}

fn delete<H: HostExotic>(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let done = match H::forward_to(obj, context)? {
        Some(target) => target.__delete__(key, context),
        None => H::delete(obj, key, context),
    };
    uncached(context);
    done
}

fn own_property_keys<H: HostExotic>(
    obj: &JsObject,
    context: &mut Context,
) -> JsResult<Vec<PropertyKey>> {
    match H::forward_to(obj, context)? {
        Some(target) => target.__own_property_keys__(context),
        None => H::own_property_keys(obj, context),
    }
}

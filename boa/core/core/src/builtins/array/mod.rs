//! Core `Array` exotic object representation, allocation, dense helpers, and exotic internal methods.
//!
//! ECMAScript `Array` constructor and prototype methods live in `boa_builtins::array`.

use boa_heap::Trace;
use boa_jit_abi::{ElementsKind, ObjectFlags};

use crate::{
    Context, JsResult,
    error::JsNativeError,
    object::{
        JsData, JsObject, ObjectGuardMut,
        cell::alloc_array_cell_in,
        cell_to_js_object,
        elements::make_holey,
        guard::array_length_descriptor,
        internal_methods::{
            InternalMethodPropertyContext, InternalObjectMethods, ORDINARY_INTERNAL_METHODS_BASE,
            is_compatible_property_descriptor, ordinary_define_own_property, ordinary_delete,
            ordinary_get, ordinary_get_own_property, ordinary_set, ordinary_try_get,
        },
        protectors::ProtectorKind,
        shape::{slot::SlotAttributes, v2::ShapeCell},
    },
    property::{PropertyDescriptor, PropertyKey},
    string::StaticJsStrings,
    value::JsValue,
};

#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod array_iterator;
#[doc(hidden)]
#[allow(missing_docs, unreachable_pub)]
pub mod fast;

#[doc(hidden)]
#[allow(missing_docs)]
pub use array_iterator::ArrayIterator;

/// JavaScript `Array` exotic object marker (`JsData`).
#[derive(Debug, Clone, Copy, Trace)]
#[boa_heap(empty)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct Array;

/// Definitions of the internal object methods for array exotic objects.
///
/// [spec]: https://tc39.es/ecma262/#sec-array-exotic-objects
pub(crate) static ARRAY_EXOTIC_INTERNAL_METHODS: InternalObjectMethods = InternalObjectMethods {
    __get_own_property__: array_exotic_get_own_property,
    __define_own_property__: array_exotic_define_own_property,
    __get__: array_exotic_get,
    __try_get__: array_exotic_try_get,
    __set__: array_exotic_set,
    __delete__: array_exotic_delete,
    __own_property_keys__: array_exotic_own_property_keys,
    ..ORDINARY_INTERNAL_METHODS_BASE
};

impl JsData for Array {
    fn internal_methods(&self) -> &'static InternalObjectMethods {
        &ARRAY_EXOTIC_INTERNAL_METHODS
    }
}

impl Array {
    /// Optimized helper function that sets the inline length of an array when writable and dense.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn set_length(o: &JsObject, len: u64, context: &mut Context) -> JsResult<()> {
        if o.is_array()
            && !o.is_prototype_or_watched()
            && let Ok(new_len) = u32::try_from(len)
            && o.array_length_writable()
        {
            let old_len = o.array_length();
            if new_len == old_len {
                return Ok(());
            }
            if new_len > old_len {
                let mut borrowed = o.borrow_mut();
                let kind = borrowed.properties().elements_kind();
                if kind == ElementsKind::Empty || kind.is_packed() {
                    borrowed
                        .properties_mut()
                        .transition_elements_kind_in(make_holey(kind), &mut context.heap);
                }
                drop(borrowed);
                o.set_array_length(new_len);
                return Ok(());
            }
            if !o.borrow().properties().is_dictionary_elements() {
                o.borrow_mut()
                    .properties_mut()
                    .truncate_dense_in(new_len, &mut context.heap);
                o.set_array_length(new_len);
                return Ok(());
            }
        }

        o.set(StaticJsStrings::LENGTH, len, true, context)?;
        Ok(())
    }

    /// Utility for constructing `Array` objects.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-arraycreate
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn array_create(
        length: u64,
        prototype: Option<JsObject>,
        context: &mut Context,
    ) -> JsResult<JsObject> {
        let Ok(len) = u32::try_from(length) else {
            return Err(JsNativeError::range()
                .with_message("array exceeded max size")
                .into());
        };
        let kind = if len == 0 {
            ElementsKind::Empty
        } else {
            ElementsKind::HoleyInt32
        };

        if prototype.is_none() {
            return Ok(context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(len, None, kind, &mut context.heap));
        }

        let prototype =
            prototype.unwrap_or_else(|| context.intrinsics().constructors().array().prototype());

        if context
            .intrinsics()
            .templates()
            .array()
            .has_prototype(&prototype)
        {
            return Ok(context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(len, None, kind, &mut context.heap));
        }

        let base_shape = context.root_shape.array().cell_ptr();
        let with_proto = ShapeCell::transition_change_prototype_in(
            base_shape,
            Some(prototype.cell_ptr()),
            &mut context.heap,
        );
        let shape = if kind == ElementsKind::Empty {
            with_proto
        } else {
            ShapeCell::transition_elements_kind_in(with_proto, kind, &mut context.heap)
        };
        let cell = alloc_array_cell_in(shape, ObjectFlags::EMPTY, len, &mut context.heap);
        Ok(cell_to_js_object(cell))
    }

    /// Utility for constructing `Array` objects from an iterator of `JsValue`s.
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-createarrayfromlist
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn create_array_from_list<I>(elements: I, context: &mut Context) -> JsObject
    where
        I: IntoIterator<Item = JsValue>,
    {
        let elements: Vec<JsValue> = elements.into_iter().collect();
        context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .array()
            .create_array_from_values_in(&elements, &mut context.heap)
    }

    /// Checks whether `o` is a plain extensible `ArrayObjectCell` with writable `length`, no own
    /// named properties, default `Array.prototype` of the current realm, intact `NoElements`
    /// protector, and non-dictionary elements storage.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn plain_dense_array<'a>(
        o: &'a JsObject,
        context: &Context,
    ) -> Option<(ObjectGuardMut<'a>, u32)> {
        if !o.is_array()
            || o.is_prototype_or_watched()
            || !o.array_length_writable()
            || !context.protectors().is_intact(ProtectorKind::NoElements)
        {
            return None;
        }
        let expected_array_proto = context.intrinsics().constructors().array().prototype();
        let object = o.try_borrow_mut().ok()?;
        let shape = object.shape();
        if !object.extensible()
            || shape.property_count() != 0
            || shape.prototype_ptr() != Some(expected_array_proto.cell_ptr())
            || shape.elements_kind() == ElementsKind::Dictionary
        {
            return None;
        }
        Some((object, o.array_length()))
    }

    /// `push` onto a packed [plain dense array](Self::plain_dense_array).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn push_dense(o: &JsObject, args: &[JsValue], context: &mut Context) -> Option<u64> {
        let (mut object, len) = Self::plain_dense_array(o, context)?;
        let kind = object.properties().elements_kind();
        if kind != ElementsKind::Empty && !kind.is_packed() {
            return None;
        }
        let new_len = u64::from(len) + args.len() as u64;
        if new_len >= u64::from(u32::MAX) {
            return None;
        }
        let mut properties = object.properties_mut();
        for value in args {
            let pushed = properties.push_dense_array_in(value, &mut context.heap);
            debug_assert!(pushed, "packed plain array push must stay dense");
        }
        Some(new_len)
    }

    /// Appends a single element to an array (used by `Opcode::PushIteratorToArray`).
    pub(crate) fn push_one(this: &JsValue, value: JsValue, context: &mut Context) -> JsResult<()> {
        let o = this.to_object(context)?;
        if Self::push_dense(&o, std::slice::from_ref(&value), context).is_some() {
            return Ok(());
        }
        let len = o.length_of_array_like(context)?;
        if len >= 2u64.pow(53) - 1 {
            return Err(JsNativeError::typ()
                .with_message(
                    "the length + the number of arguments exceed the maximum safe integer limit",
                )
                .into());
        }
        o.set(len, value, true, context)?;
        Self::set_length(&o, len + 1, context)?;
        Ok(())
    }
}

/// `[[GetOwnProperty]]` for array exotic objects: synthesizes inline `"length"` descriptor.
#[allow(clippy::unnecessary_wraps)]
fn array_exotic_get_own_property(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<PropertyDescriptor>> {
    if matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH) {
        context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
        return Ok(Some(array_length_descriptor(obj.cell_ptr())));
    }
    ordinary_get_own_property(obj, key, context)
}

/// `[[Get]]` for array exotic objects: reads inline `"length"` and dense indices directly.
fn array_exotic_get(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<JsValue> {
    match key {
        PropertyKey::String(s) if *s == StaticJsStrings::LENGTH => {
            context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
            Ok(JsValue::new(obj.array_length()))
        }
        PropertyKey::Index(index) => {
            if let Some(val) = obj.borrow().properties().get_dense_property(index.get()) {
                return Ok(val);
            }
            ordinary_get(obj, key, receiver, context)
        }
        _ => ordinary_get(obj, key, receiver, context),
    }
}

/// Combined `HasProperty` + `[[Get]]` for array exotic objects.
fn array_exotic_try_get(
    obj: &JsObject,
    key: &PropertyKey,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<Option<JsValue>> {
    match key {
        PropertyKey::String(s) if *s == StaticJsStrings::LENGTH => {
            context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
            Ok(Some(JsValue::new(obj.array_length())))
        }
        PropertyKey::Index(index) => {
            if let Some(val) = obj.borrow().properties().get_dense_property(index.get()) {
                return Ok(Some(val));
            }
            ordinary_try_get(obj, key, receiver, context)
        }
        _ => ordinary_try_get(obj, key, receiver, context),
    }
}

/// `[[Set]]` for array exotic objects.
fn array_exotic_set(
    obj: &JsObject,
    key: PropertyKey,
    value: JsValue,
    receiver: JsValue,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let is_self_receiver = receiver
        .as_object()
        .is_some_and(|recv| JsObject::equals(obj, &recv));
    match &key {
        PropertyKey::String(s) if *s == StaticJsStrings::LENGTH => {
            context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
            if is_self_receiver {
                if !obj.array_length_writable() {
                    return Ok(false);
                }
                return array_set_length(
                    obj,
                    &PropertyDescriptor::builder().value(value).build(),
                    context,
                );
            }
            ordinary_set(obj, key, value, receiver, context)
        }
        PropertyKey::Index(index) if is_self_receiver && !obj.is_prototype_or_watched() => {
            if obj.borrow_mut().properties_mut().set_dense_existing_in(
                index.get(),
                &value,
                &mut context.heap,
            ) {
                return Ok(true);
            }
            ordinary_set(obj, key, value, receiver, context)
        }
        _ => ordinary_set(obj, key, value, receiver, context),
    }
}

/// `[[Delete]]` for array exotic objects: `"length"` is non-configurable and always returns `false`.
fn array_exotic_delete(
    obj: &JsObject,
    key: &PropertyKey,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    if matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH) {
        return Ok(false);
    }
    ordinary_delete(obj, key, context)
}

/// `[[OwnPropertyKeys]]` for array exotic objects.
#[allow(clippy::unnecessary_wraps)]
fn array_exotic_own_property_keys(
    obj: &JsObject,
    _context: &mut Context,
) -> JsResult<Vec<PropertyKey>> {
    let mut keys = Vec::new();
    let ordered_indexes = {
        let borrowed = obj.borrow();
        let props = borrowed.properties();
        let mut indexes = props.index_property_keys_vec();
        if props.is_dictionary_elements() {
            indexes.sort_unstable();
        }
        indexes
    };
    keys.extend(ordered_indexes.into_iter().map(Into::into));
    keys.push(StaticJsStrings::LENGTH.into());
    keys.extend(obj.borrow().shape().keys());
    Ok(keys)
}

/// Define an own property for an array exotic object.
fn array_exotic_define_own_property(
    obj: &JsObject,
    key: &PropertyKey,
    desc: PropertyDescriptor,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    match key {
        PropertyKey::String(s) if *s == StaticJsStrings::LENGTH => {
            context.slot().attributes |= SlotAttributes::NOT_CACHEABLE;
            array_set_length(obj, &desc, context)
        }
        PropertyKey::Index(index) => {
            let index = index.get();
            let old_len = obj.array_length();
            if index >= old_len && !obj.array_length_writable() {
                return Ok(false);
            }
            if ordinary_define_own_property(obj, key, desc, context)? {
                if index >= old_len {
                    obj.set_array_length(index + 1);
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
        _ => ordinary_define_own_property(obj, key, desc, context),
    }
}

fn shrink_dictionary_array_elements(
    obj: &JsObject,
    new_len: u32,
    new_writable: bool,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let ordered_keys = {
        let mut keys: Vec<u32> = obj
            .borrow()
            .properties()
            .index_property_keys_vec()
            .into_iter()
            .filter(|idx| *idx >= new_len && *idx < u32::MAX)
            .collect();
        keys.sort_unstable_by(|a, b| b.cmp(a));
        keys
    };
    for index in ordered_keys {
        if !obj.__delete__(&index.into(), context)? {
            obj.set_array_length(index + 1);
            if !new_writable {
                obj.set_array_length_writable(false);
            }
            return Ok(false);
        }
    }
    if !new_writable {
        obj.set_array_length_writable(false);
    }
    Ok(true)
}

fn grow_or_keep_array_length(
    obj: &JsObject,
    old_len: u32,
    new_len: u32,
    desc: &PropertyDescriptor,
    old_len_desc: PropertyDescriptor,
    context: &mut InternalMethodPropertyContext<'_>,
) -> bool {
    let new_len_desc = PropertyDescriptor::builder()
        .value(new_len)
        .maybe_writable(desc.writable())
        .maybe_enumerable(desc.enumerable())
        .maybe_configurable(desc.configurable())
        .build();
    if !is_compatible_property_descriptor(obj.extensible(), new_len_desc, Some(old_len_desc)) {
        return false;
    }
    if new_len > old_len {
        let mut borrowed = obj.borrow_mut();
        let cur_kind = borrowed.properties().elements_kind();
        if cur_kind == ElementsKind::Empty || cur_kind.is_packed() {
            borrowed
                .properties_mut()
                .transition_elements_kind_in(make_holey(cur_kind), &mut context.heap);
        }
        drop(borrowed);
        obj.set_array_length(new_len);
    }
    if desc.writable() == Some(false) {
        obj.set_array_length_writable(false);
    }
    true
}

/// Abstract operation `ArraySetLength ( A, Desc )`
fn array_set_length(
    obj: &JsObject,
    desc: &PropertyDescriptor,
    context: &mut InternalMethodPropertyContext<'_>,
) -> JsResult<bool> {
    let Some(new_len_val) = desc.value() else {
        let current = array_length_descriptor(obj.cell_ptr());
        if !is_compatible_property_descriptor(obj.extensible(), desc.clone(), Some(current)) {
            return Ok(false);
        }
        if desc.writable() == Some(false) {
            obj.set_array_length_writable(false);
        }
        return Ok(true);
    };

    let new_len = new_len_val.to_u32(context)?;
    let number_len = new_len_val.to_number(context)?;
    #[allow(clippy::float_cmp)]
    if f64::from(new_len) != number_len {
        return Err(JsNativeError::range()
            .with_message("bad length for array")
            .into());
    }

    let old_len = obj.array_length();
    let old_writable = obj.array_length_writable();
    let old_len_desc = array_length_descriptor(obj.cell_ptr());
    if new_len >= old_len {
        return Ok(grow_or_keep_array_length(
            obj,
            old_len,
            new_len,
            desc,
            old_len_desc,
            context,
        ));
    }

    if !old_writable {
        return Ok(false);
    }
    let new_writable = desc.writable().unwrap_or(true);
    let temp_desc = PropertyDescriptor::builder()
        .value(new_len)
        .writable(true)
        .maybe_enumerable(desc.enumerable())
        .maybe_configurable(desc.configurable())
        .build();
    if !is_compatible_property_descriptor(obj.extensible(), temp_desc, Some(old_len_desc)) {
        return Ok(false);
    }
    obj.set_array_length(new_len);

    if !obj.borrow().properties().is_dictionary_elements() {
        obj.borrow_mut()
            .properties_mut()
            .truncate_dense_in(new_len, &mut context.heap);
        if !new_writable {
            obj.set_array_length_writable(false);
        }
        return Ok(true);
    }
    shrink_dictionary_array_elements(obj, new_len, new_writable, context)
}

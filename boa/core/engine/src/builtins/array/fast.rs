//! Spec-preserving dense fast paths for `Array.prototype.concat`, `Array.prototype.slice`,
//! `Array.prototype.forEach`, and array-like argument extraction (`Function.prototype.apply` /
//! `CreateListFromArrayLike`).

use thin_vec::ThinVec;

use crate::{
    Context, JsObject, JsValue,
    builtins::function::arguments::UnmappedArguments,
    heap::HeapVal,
    native_function::{NativeFunctionObject, NativeFunctionPointer},
    object::{
        CONSTRUCTOR, ErasedObject, IndexedProperties, Ref,
        internal_methods::ORDINARY_INTERNAL_METHODS,
    },
    property::PropertyKey,
    symbol::JsSymbol,
    value::JsVariant,
};

use super::Array;

/// Whether `get` is the intrinsic getter of `%Array%[@@species]`.
fn is_intrinsic_species_getter(get: &JsValue) -> bool {
    let Some(function) = get.as_object() else {
        return false;
    };
    let Some(native) = function.try_downcast_ref::<NativeFunctionObject>() else {
        return false;
    };
    let Some(pointer) = native.f.as_fn_ptr() else {
        return false;
    };
    let intrinsic: NativeFunctionPointer = Array::get_species;
    pointer as usize == intrinsic as usize
}

/// Whether an object holds no own indexed elements.
fn has_no_indexed_elements(object: &JsObject) -> bool {
    object
        .try_borrow()
        .is_ok_and(|obj| obj.properties().index_property_keys().next().is_none())
}

/// Checks that `Array.prototype` -> `Object.prototype` -> `null` is intact with no indexed
/// elements on either prototype.
fn clean_array_prototype_chain(context: &Context) -> Option<(JsObject, JsObject)> {
    let intrinsics = context.intrinsics();
    let array_prototype = intrinsics.constructors().array().prototype();
    let object_prototype = intrinsics.constructors().object().prototype();
    let proto_of_array = array_prototype.try_borrow().ok()?.prototype()?;
    if !JsObject::equals(&proto_of_array, &object_prototype)
        || object_prototype.try_borrow().ok()?.prototype().is_some()
    {
        return None;
    }
    if !has_no_indexed_elements(&array_prototype) || !has_no_indexed_elements(&object_prototype) {
        return None;
    }
    Some((array_prototype, object_prototype))
}

/// Checks that `ArraySpeciesCreate(O, len)` for a default-shaped `Array` of the current realm is
/// observably equivalent to creating a fresh `%Array%` with no user-visible lookups or getters.
fn array_species_is_default(context: &Context) -> Option<(JsObject, JsObject)> {
    let (array_prototype, object_prototype) = clean_array_prototype_chain(context)?;
    let array_ctor = context.intrinsics().constructors().array().constructor();
    let ctor_key = PropertyKey::from(CONSTRUCTOR);
    let ctor_ok = array_prototype
        .try_borrow()
        .ok()?
        .properties()
        .get(&ctor_key)
        .and_then(|desc| desc.value().and_then(JsValue::as_object))
        .is_some_and(|ctor| JsObject::equals(&ctor, &array_ctor));
    if !ctor_ok {
        return None;
    }
    let species_key = PropertyKey::from(JsSymbol::species());
    let species_ok = array_ctor
        .try_borrow()
        .ok()?
        .properties()
        .get(&species_key)
        .and_then(|desc| desc.get().cloned())
        .is_some_and(|getter| is_intrinsic_species_getter(&getter));
    species_ok.then_some((array_prototype, object_prototype))
}

/// Checks that `concat` on default-shaped arrays and plain objects will not observe a custom
/// `constructor`, `@@species`, or prototype `@@isConcatSpreadable`.
fn concat_realm_clean(context: &Context) -> Option<JsObject> {
    let (array_prototype, object_prototype) = array_species_is_default(context)?;
    let spread_key = PropertyKey::from(JsSymbol::is_concat_spreadable());
    if array_prototype
        .try_borrow()
        .ok()?
        .properties()
        .contains_key(&spread_key)
        || object_prototype
            .try_borrow()
            .ok()?
            .properties()
            .contains_key(&spread_key)
    {
        return None;
    }
    Some(object_prototype)
}

/// Returns the dense element count if `indexed` uses dense storage.
#[inline]
fn dense_len(indexed: &IndexedProperties) -> Option<usize> {
    match indexed {
        IndexedProperties::DenseI32(v) => Some(v.len()),
        IndexedProperties::DenseF64(v) => Some(v.len()),
        IndexedProperties::DenseElement(v) => Some(v.len()),
        IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => None,
    }
}

/// Checks that `o` is a default-shaped dense `Array` whose `length` equals its dense element count.
/// Caller is responsible for validating the prototype chain.
fn dense_array_ref(o: &JsObject, array_shape: usize) -> Option<(Ref<'_, ErasedObject>, usize)> {
    if !o.is_array() {
        return None;
    }
    let obj = o.try_borrow().ok()?;
    let props = obj.properties();
    if props.shape.to_addr_usize() != array_shape {
        return None;
    }
    let len = props.storage.first()?.as_js_value().as_number()?;
    let elements = dense_len(&props.indexed_properties)?;
    if len.to_bits() != (elements as f64).to_bits() {
        return None;
    }
    Some((obj, elements))
}

/// Copies dense indexed properties into a newly allocated `Vec<JsValue>`.
pub(crate) fn copy_dense_to_vec(indexed: &IndexedProperties) -> Vec<JsValue> {
    match indexed {
        IndexedProperties::DenseI32(v) => v.iter().map(|&x| JsValue::new(x)).collect(),
        IndexedProperties::DenseF64(v) => v.iter().map(|&x| JsValue::new(x)).collect(),
        IndexedProperties::DenseElement(v) => v.iter().map(HeapVal::to_js_value).collect(),
        IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => {
            unreachable!("caller validated dense storage")
        }
    }
}

/// Copies dense indexed properties into a pre-sized slice (`out.len() == elements`).
pub(crate) fn copy_dense_into_slice(indexed: &IndexedProperties, out: &mut [JsValue]) {
    match indexed {
        IndexedProperties::DenseI32(v) => {
            for (dst, &src) in out.iter_mut().zip(v.iter()) {
                *dst = JsValue::new(src);
            }
        }
        IndexedProperties::DenseF64(v) => {
            for (dst, &src) in out.iter_mut().zip(v.iter()) {
                *dst = JsValue::new(src);
            }
        }
        IndexedProperties::DenseElement(v) => {
            for (dst, src) in out.iter_mut().zip(v.iter()) {
                *dst = src.to_js_value();
            }
        }
        IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => {
            unreachable!("caller validated dense storage")
        }
    }
}

/// Appends dense elements of `indexed` into `out`.
fn append_dense_values(indexed: &IndexedProperties, out: &mut ThinVec<JsValue>) {
    match indexed {
        IndexedProperties::DenseI32(v) => out.extend(v.iter().map(|&x| JsValue::new(x))),
        IndexedProperties::DenseF64(v) => out.extend(v.iter().map(|&x| JsValue::new(x))),
        IndexedProperties::DenseElement(v) => out.extend(v.iter().map(HeapVal::to_js_value)),
        IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => {
            unreachable!("caller validated dense storage")
        }
    }
}

/// Whether `o` is a plain ordinary non-array object whose prototype is `Object.prototype` or `null`
/// and that has no own `@@isConcatSpreadable` property (so `IsConcatSpreadable(o)` is `false`
/// without invoking any traps or getters).
fn is_non_spreadable_plain_object(
    o: &JsObject,
    object_prototype: &JsObject,
    spread_key: &PropertyKey,
) -> bool {
    let vtable = o.vtable();
    if o.is_array()
        || o.is::<crate::builtins::Proxy>()
        || vtable.__get__ as usize != ORDINARY_INTERNAL_METHODS.__get__ as usize
        || vtable.__get_prototype_of__ as usize
            != ORDINARY_INTERNAL_METHODS.__get_prototype_of__ as usize
    {
        return false;
    }
    let Ok(borrowed) = o.try_borrow() else {
        return false;
    };
    let proto_ok = match borrowed.prototype() {
        None => true,
        Some(proto) => JsObject::equals(&proto, object_prototype),
    };
    proto_ok && !borrowed.properties().contains_key(spread_key)
}

impl Array {
    /// Returns a borrowed reference and dense element count if `o` is either:
    /// - a default-shaped dense `Array` of the current realm with intact prototype chain, or
    /// - a default-shaped dense `UnmappedArguments` object with clean `Object.prototype`,
    ///
    /// and its `length` equals its dense element count (no holes).
    pub(crate) fn plain_dense_array_like<'a>(
        o: &'a JsObject,
        context: &Context,
    ) -> Option<(Ref<'a, ErasedObject>, usize)> {
        let templates = context.intrinsics().templates();
        if o.is_array() {
            let array_shape = templates.array().shape().to_addr_usize();
            let (obj, elements) = dense_array_ref(o, array_shape)?;
            clean_array_prototype_chain(context)?;
            return Some((obj, elements));
        }
        if o.is::<UnmappedArguments>() {
            let args_shape = templates.unmapped_arguments().shape().to_addr_usize();
            let obj = o.try_borrow().ok()?;
            let props = obj.properties();
            if props.shape.to_addr_usize() != args_shape {
                return None;
            }
            let len = props.storage.first()?.as_js_value().as_number()?;
            let elements = dense_len(&props.indexed_properties)?;
            if len.to_bits() != (elements as f64).to_bits() {
                return None;
            }
            let object_prototype = context.intrinsics().constructors().object().prototype();
            if object_prototype.try_borrow().ok()?.prototype().is_some()
                || !has_no_indexed_elements(&object_prototype)
            {
                return None;
            }
            return Some((obj, elements));
        }
        None
    }

    /// Fast element read for `Array.prototype.forEach`: if `o` is still a default-shaped dense
    /// array containing own element `index`, reads it directly without prototype or virtual-method
    /// dispatch. Own data properties shadow the prototype chain regardless of prototype mutations.
    #[inline]
    pub(crate) fn dense_element_at(
        o: &JsObject,
        index: u64,
        array_shape: usize,
    ) -> Option<JsValue> {
        if !o.is_array() {
            return None;
        }
        let idx = usize::try_from(index).ok()?;
        let obj = o.try_borrow().ok()?;
        let props = obj.properties();
        if props.shape.to_addr_usize() != array_shape {
            return None;
        }
        match &props.indexed_properties {
            IndexedProperties::DenseI32(v) => v.get(idx).map(|&x| JsValue::new(x)),
            IndexedProperties::DenseF64(v) => v.get(idx).map(|&x| JsValue::new(x)),
            IndexedProperties::DenseElement(v) => v.get(idx).map(HeapVal::to_js_value),
            IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => None,
        }
    }

    /// Dense fast path for `Array.prototype.concat`. Returns `None` to fall back to the full spec
    /// algorithm whenever any guard fails.
    pub(crate) fn concat_dense(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> Option<JsObject> {
        let this_obj = this.as_object()?;
        let array_shape = context
            .intrinsics()
            .templates()
            .array()
            .shape()
            .to_addr_usize();
        let (this_len, mut all_i32) = {
            let (borrowed, len) = dense_array_ref(&this_obj, array_shape)?;
            let is_i32 = matches!(
                borrowed.properties().indexed_properties,
                IndexedProperties::DenseI32(_)
            );
            (len, is_i32)
        };
        let object_prototype = concat_realm_clean(context)?;
        let spread_key = PropertyKey::from(JsSymbol::is_concat_spreadable());

        let mut total: u64 = this_len as u64;
        for arg in args {
            if let Some(arg_obj) = arg.as_object() {
                if let Some((borrowed, len)) = dense_array_ref(&arg_obj, array_shape) {
                    if len > 0
                        && !matches!(
                            borrowed.properties().indexed_properties,
                            IndexedProperties::DenseI32(_)
                        )
                    {
                        all_i32 = false;
                    }
                    total = total.checked_add(len as u64)?;
                } else if is_non_spreadable_plain_object(&arg_obj, &object_prototype, &spread_key) {
                    all_i32 = false;
                    total = total.checked_add(1)?;
                } else {
                    return None;
                }
            } else {
                if !matches!(arg.variant(), JsVariant::Integer32(_)) {
                    all_i32 = false;
                }
                total = total.checked_add(1)?;
            }
        }

        if total >= u64::from(u32::MAX) {
            return None;
        }
        let cap = usize::try_from(total).ok()?;

        let indexed = if all_i32 {
            let mut out = ThinVec::<i32>::with_capacity(cap);
            {
                let borrowed = this_obj.borrow();
                if let IndexedProperties::DenseI32(v) = &borrowed.properties().indexed_properties {
                    out.extend_from_slice(v.as_slice());
                }
            }
            for arg in args {
                if let Some(arg_obj) = arg.as_object() {
                    let borrowed = arg_obj.borrow();
                    if let IndexedProperties::DenseI32(v) =
                        &borrowed.properties().indexed_properties
                    {
                        out.extend_from_slice(v.as_slice());
                    }
                } else if let JsVariant::Integer32(n) = arg.variant() {
                    out.push(n);
                }
            }
            IndexedProperties::DenseI32(out)
        } else {
            let mut out = ThinVec::<JsValue>::with_capacity(cap);
            {
                let borrowed = this_obj.borrow();
                append_dense_values(&borrowed.properties().indexed_properties, &mut out);
            }
            for arg in args {
                if let Some(arg_obj) = arg.as_object()
                    && arg_obj.is_array()
                {
                    let borrowed = arg_obj.borrow();
                    append_dense_values(&borrowed.properties().indexed_properties, &mut out);
                } else {
                    out.push(arg.clone());
                }
            }
            IndexedProperties::from_dense_js_value(out)
        };

        Some(
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_with_indexed_properties_in(
                    Array,
                    vec![JsValue::new(cap)],
                    indexed,
                    &mut context.heap,
                ),
        )
    }

    /// Dense fast path for `Array.prototype.slice` after `start` and `end` have been resolved.
    pub(crate) fn slice_dense(
        o: &JsObject,
        start: u64,
        end: u64,
        context: &mut Context,
    ) -> Option<JsObject> {
        let (borrowed, elements) = Self::plain_dense_array_like(o, context)?;
        if o.is_array() {
            array_species_is_default(context)?;
        }
        let from = usize::try_from(start).ok()?;
        let to = usize::try_from(end).ok()?;
        if from > to || to > elements {
            return None;
        }
        let count = to - from;
        let indexed = if count == 0 {
            IndexedProperties::default()
        } else {
            match &borrowed.properties().indexed_properties {
                IndexedProperties::DenseI32(v) => {
                    let mut out = ThinVec::with_capacity(count);
                    out.extend_from_slice(&v[from..to]);
                    IndexedProperties::DenseI32(out)
                }
                IndexedProperties::DenseF64(v) => {
                    let mut out = ThinVec::with_capacity(count);
                    out.extend_from_slice(&v[from..to]);
                    IndexedProperties::DenseF64(out)
                }
                IndexedProperties::DenseElement(v) => {
                    let mut out = ThinVec::with_capacity(count);
                    out.extend_from_slice(&v[from..to]);
                    IndexedProperties::DenseElement(out)
                }
                IndexedProperties::SparseElement(_) | IndexedProperties::SparseProperty(_) => {
                    return None;
                }
            }
        };
        drop(borrowed);
        Some(
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_with_indexed_properties_in(
                    Array,
                    vec![JsValue::new(count)],
                    indexed,
                    &mut context.heap,
                ),
        )
    }
}

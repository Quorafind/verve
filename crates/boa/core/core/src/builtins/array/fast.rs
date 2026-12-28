//! Spec-preserving dense fast paths for `Array.prototype.concat`, `Array.prototype.slice`,
//! `Array.prototype.forEach`, and array-like argument extraction (`Function.prototype.apply` /
//! `CreateListFromArrayLike`).

use boa_heap::CellPtr;
use boa_jit_abi::ElementsKind;

use crate::{
    Context, JsObject, JsValue,
    builtins::function::arguments::UnmappedArguments,
    object::{
        ObjectGuard, PropertiesView,
        elements::{Elements, join_elements_kind, merge_dense_kinds, value_to_element_traced},
        internal_methods::ORDINARY_INTERNAL_METHODS,
        protectors::ProtectorKind,
    },
    property::PropertyKey,
    symbol::JsSymbol,
};

use super::Array;

/// Checks that `ArraySpeciesCreate(O, len)` for a default-shaped `Array` of the current realm is
/// observably equivalent to creating a fresh `%Array%` via O(1) protector reads.
#[inline]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn array_species_is_default(context: &Context) -> bool {
    let p = context.protectors();
    p.is_intact(ProtectorKind::NoElements) && p.is_intact(ProtectorKind::ArraySpecies)
}

/// Checks that `concat` on default-shaped arrays and plain objects will not observe a custom
/// `constructor`, `@@species`, or prototype `@@isConcatSpreadable`.
fn concat_realm_clean(context: &Context) -> Option<JsObject> {
    if !array_species_is_default(context) {
        return None;
    }
    let intrinsics = context.intrinsics();
    let array_prototype = intrinsics.constructors().array().prototype();
    let object_prototype = intrinsics.constructors().object().prototype();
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

/// Checks that `o` is a default-shaped packed `ArrayObjectCell` whose prototype is `array_proto`.
fn dense_array_ref(o: &JsObject, array_proto: CellPtr) -> Option<(ObjectGuard<'_>, usize)> {
    if !o.is_array() {
        return None;
    }
    let obj = o.try_borrow().ok()?;
    let shape = obj.shape();
    if shape.property_count() != 0 || shape.prototype_ptr() != Some(array_proto) {
        return None;
    }
    let kind = shape.elements_kind();
    if kind != ElementsKind::Empty && !kind.is_packed() {
        return None;
    }
    let len = o.array_length() as usize;
    Some((obj, len))
}

/// Copies `len` packed dense indexed elements into a newly allocated `Vec<JsValue>`.
#[doc(hidden)]
#[allow(missing_docs)]
pub fn copy_dense_to_vec(props: PropertiesView<'_>, len: usize) -> Vec<JsValue> {
    if len == 0 {
        return Vec::new();
    }
    let elems = props
        .dense_elements()
        .expect("caller validated packed dense elements");
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let idx = u32::try_from(i).expect("dense element index fits in u32");
        out.push(
            elems
                .get_js_value(idx)
                .expect("packed dense slot must not be a hole"),
        );
    }
    out
}

/// Copies `out.len()` packed dense indexed elements into a pre-sized slice.
#[doc(hidden)]
#[allow(missing_docs)]
pub fn copy_dense_into_slice(props: PropertiesView<'_>, out: &mut [JsValue]) {
    if out.is_empty() {
        return;
    }
    let elems = props
        .dense_elements()
        .expect("caller validated packed dense elements");
    for (i, dst) in out.iter_mut().enumerate() {
        let idx = u32::try_from(i).expect("dense element index fits in u32");
        *dst = elems
            .get_js_value(idx)
            .expect("packed dense slot must not be a hole");
    }
}

/// Copies `0..len` packed elements from `src` into `dst` starting at `cursor`.
fn append_dense_elements(src: &JsObject, dst: Elements, cursor: &mut u32) {
    let len = src.array_length();
    if len == 0 {
        return;
    }
    let borrowed = src.borrow();
    let Some(src_elems) = borrowed.properties().dense_elements() else {
        return;
    };
    for i in 0..len {
        let val = src_elems
            .get_traced(i)
            .expect("packed dense slot must not be a hole");
        dst.set_raw(*cursor, val);
        *cursor += 1;
    }
}

/// Whether `o` is a plain ordinary non-array object whose prototype is `Object.prototype` or `null`
/// and that has no own `@@isConcatSpreadable` property.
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
    /// - a default-shaped packed `Array` of the current realm with intact prototype chain, or
    /// - a default-shaped packed `UnmappedArguments` object with clean `Object.prototype`,
    ///
    /// and its `length` equals its contiguous dense element count (no holes).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn plain_dense_array_like<'a>(
        o: &'a JsObject,
        context: &Context,
    ) -> Option<(ObjectGuard<'a>, usize)> {
        if !context.protectors().is_intact(ProtectorKind::NoElements) {
            return None;
        }
        if o.is_array() {
            let array_proto = context.intrinsics().constructors().array().prototype();
            return dense_array_ref(o, array_proto.cell_ptr());
        }
        if o.is::<UnmappedArguments>() {
            let base = context
                .intrinsics()
                .templates()
                .unmapped_arguments()
                .shape()
                .as_view();
            let obj = o.try_borrow().ok()?;
            let props = obj.properties();
            let shape = props.shape();
            if !shape.is_shared()
                || shape.property_count() != base.property_count()
                || shape.prototype_ptr() != base.prototype_ptr()
                || shape.shape_cell().descriptors_ptr() != base.shape_cell().descriptors_ptr()
            {
                return None;
            }
            let kind = shape.elements_kind();
            if kind != ElementsKind::Empty && !kind.is_packed() {
                return None;
            }
            // NOTE: `UnmappedArguments.length` remains in named slot 0.
            let len_f = props.get_slot_value(0).as_number()?;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let len = len_f as u32;
            if len_f.to_bits() != f64::from(len).to_bits() {
                return None;
            }
            if len > 0 {
                let elems = props.dense_elements()?;
                if elems.capacity() < len || !elems.has_element(len - 1) {
                    return None;
                }
            }
            return Some((obj, len as usize));
        }
        None
    }

    /// Checks that `o` is a default-shaped dense (packed or holey) `Array` of the current realm
    /// with intact `NoElements` protector.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn plain_dense_or_holey_array<'a>(
        o: &'a JsObject,
        context: &Context,
    ) -> Option<(ObjectGuard<'a>, usize)> {
        if !o.is_array() || !context.protectors().is_intact(ProtectorKind::NoElements) {
            return None;
        }
        let array_proto = context.intrinsics().constructors().array().prototype();
        let obj = o.try_borrow().ok()?;
        let shape = obj.shape();
        if shape.property_count() != 0 || shape.prototype_ptr() != Some(array_proto.cell_ptr()) {
            return None;
        }
        let kind = shape.elements_kind();
        if kind != ElementsKind::Empty && !kind.is_packed() && !kind.is_holey() {
            return None;
        }
        let len = o.array_length() as usize;
        Some((obj, len))
    }

    /// Fast element read for `Array.prototype.forEach`: if `o` is a dense `ArrayObjectCell`
    /// containing own element `index`, reads it directly without prototype dispatch.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn dense_element_at(o: &JsObject, index: u64) -> Option<JsValue> {
        if !o.is_array() {
            return None;
        }
        let idx = u32::try_from(index).ok()?;
        let obj = o.try_borrow().ok()?;
        obj.properties().get_dense_property(idx)
    }

    /// Zero-clone raw element read for T2 `Array.prototype.forEach` batch execution.
    /// Returns `None` if `o` is no longer a dense array, `index` is out of bounds, or the slot is a hole.
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn dense_raw_element_at(o: &JsObject, index: u64) -> Option<boa_heap::RawValue> {
        if !o.is_array() {
            return None;
        }
        let idx = u32::try_from(index).ok()?;
        if idx >= o.array_length() {
            return None;
        }
        let obj = o.try_borrow().ok()?;
        let elems = obj.properties().dense_elements()?;
        if idx >= elems.capacity() {
            return None;
        }
        let raw = elems.get_raw(idx);
        (!raw.is_hole()).then_some(raw)
    }

    /// Dense fast path for `Array.prototype.concat`. Returns `None` to fall back to the full spec
    /// algorithm whenever any guard fails.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn concat_dense(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> Option<JsObject> {
        let this_obj = this.as_object()?;
        let array_proto = context.intrinsics().constructors().array().prototype();
        let array_proto_ptr = array_proto.cell_ptr();
        let (this_len, mut out_kind) = {
            let (borrowed, len) = dense_array_ref(&this_obj, array_proto_ptr)?;
            (len, borrowed.properties().elements_kind())
        };
        let object_prototype = concat_realm_clean(context)?;
        let spread_key = PropertyKey::from(JsSymbol::is_concat_spreadable());

        let mut total: u64 = this_len as u64;
        for arg in args {
            if let Some(arg_obj) = arg.as_object() {
                if let Some((borrowed, len)) = dense_array_ref(&arg_obj, array_proto_ptr) {
                    if len > 0 {
                        out_kind =
                            merge_dense_kinds(out_kind, borrowed.properties().elements_kind());
                    }
                    total = total.checked_add(len as u64)?;
                } else if is_non_spreadable_plain_object(&arg_obj, &object_prototype, &spread_key) {
                    out_kind = join_elements_kind(out_kind, arg, false);
                    total = total.checked_add(1)?;
                } else {
                    return None;
                }
            } else {
                out_kind = join_elements_kind(out_kind, arg, false);
                total = total.checked_add(1)?;
            }
        }

        if total >= u64::from(u32::MAX) {
            return None;
        }
        let total_u32 = u32::try_from(total).ok()?;
        if total_u32 == 0 {
            return Some(
                context
                    .vm
                    .realm()
                    .intrinsics()
                    .templates()
                    .array()
                    .create_array_in(0, None, ElementsKind::Empty, &mut context.heap),
            );
        }

        let dst = Elements::alloc_in(total_u32, &mut context.heap);
        let mut cursor = 0u32;
        append_dense_elements(&this_obj, dst, &mut cursor);
        for arg in args {
            if let Some(arg_obj) = arg.as_object()
                && arg_obj.is_array()
            {
                append_dense_elements(&arg_obj, dst, &mut cursor);
            } else {
                dst.set_raw(cursor, value_to_element_traced(arg));
                cursor += 1;
            }
        }
        debug_assert_eq!(cursor, total_u32);
        Some(
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(total_u32, Some(dst), out_kind, &mut context.heap),
        )
    }

    /// Dense fast path for `Array.prototype.slice` after `start` and `end` have been resolved.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn slice_dense(
        o: &JsObject,
        start: u64,
        end: u64,
        context: &mut Context,
    ) -> Option<JsObject> {
        let (borrowed, elements) = Self::plain_dense_array_like(o, context)?;
        if o.is_array() && !array_species_is_default(context) {
            return None;
        }
        let from = u32::try_from(start).ok()?;
        let to = u32::try_from(end).ok()?;
        let elements_u32 = u32::try_from(elements).ok()?;
        if from > to || to > elements_u32 {
            return None;
        }
        let count = to - from;
        if count == 0 {
            drop(borrowed);
            return Some(
                context
                    .vm
                    .realm()
                    .intrinsics()
                    .templates()
                    .array()
                    .create_array_in(0, None, ElementsKind::Empty, &mut context.heap),
            );
        }
        let src_kind = borrowed.properties().elements_kind();
        let src_elems = borrowed.properties().dense_elements()?;
        drop(borrowed);
        let sliced = src_elems.slice_clone_in(from, to, &mut context.heap);
        Some(
            context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(count, Some(sliced), src_kind, &mut context.heap),
        )
    }
}

//! Fast in-isolate object cloning and host typed-array access helpers.
//!
//! All helpers maintain Moving-GC safety (re-reading live `CellPtr`s through rooted
//! [`JsObject`] / [`TempRoot`] handles across every allocation or recursive callback),
//! generational write barriers (`mark_dirty_cell`), and external RC leaf finalizers.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue, ValueTag, mark_dirty_cell};
use boa_jit_abi::{ElementsKind, InstanceType, ObjectFlags};

use crate::{
    Context, JsResult, JsValue,
    builtins::{
        DataView,
        array_buffer::{AlignedVec, ArrayBuffer, BufferObject},
        canonicalize_keyed_collection_key,
        map::ordered_map::OrderedMap,
        set::ordered_set::OrderedSet,
        typed_array::{TypedArray, TypedArrayKind},
    },
    heap::TracedValue,
    js_str,
    object::{
        JsObject,
        builtins::{JsMap, JsSet},
        cell::{
            alloc_ordinary_cell_in, cell_array_buffer_data, cell_array_buffer_data_mut,
            cell_array_length, cell_data_view_snapshot, cell_get_inobject, cell_get_inobject_raw,
            cell_header, cell_is_array, cell_is_array_buffer, cell_is_map, cell_is_ordinary,
            cell_is_typed_array, cell_set_inobject, cell_shape, cell_shape_ptr,
            cell_typed_array_ref,
        },
        cell_to_js_object,
        elements::Elements,
        shape::{
            slot::SlotAttributes,
            v2::{PropertyKind, ShapeCell, SlotLocation, TempRoot, borrow_descriptors},
        },
        slots::SlotArray,
    },
    property::PropertyKey,
};

const DEFAULT_DATA_ATTRS: SlotAttributes = SlotAttributes::WRITABLE
    .union(SlotAttributes::ENUMERABLE)
    .union(SlotAttributes::CONFIGURABLE);

#[inline]
const fn needs_recursive_clone(raw: RawValue) -> bool {
    matches!(raw.tag(), ValueTag::Object | ValueTag::Symbol)
}

#[inline]
fn usize_to_traced(v: usize) -> TracedValue {
    if let Ok(i) = i32::try_from(v) {
        TracedValue::from_i32(i)
    } else {
        #[allow(clippy::cast_precision_loss)]
        TracedValue::from_f64(v as f64)
    }
}

/// Validates that `shape` describes a non-exclusive plain `Object.prototype` shape whose own
/// properties are all default enumerable/writable/configurable string-keyed data properties
/// (excluding `"__bytes"`, which Verve uses to recognize `Blob`/`File` objects) laid out
/// contiguously across `inobject` and `SlotArray` slots.
#[inline]
fn verify_plain_ordinary_shape(
    shape: &ShapeCell,
    expected_proto: CellPtr,
    cache: &mut [(u32, u16, u32); 4],
) -> Option<(u16, u32)> {
    if shape.is_exclusive()
        || shape.elements_kind != ElementsKind::Empty
        || shape.prototype_ptr() != Some(expected_proto)
    {
        return None;
    }
    let count = shape.property_count();
    if count == 0 {
        return Some((0, 0));
    }
    let slot_idx = (shape.id as usize) & 3;
    let cached = cache[slot_idx];
    if cached.0 == shape.id {
        return Some((cached.1, cached.2));
    }

    let inobj_cap = shape.inobject_capacity.get();
    let desc_ptr = shape.descriptors_ptr()?;
    let entries = borrow_descriptors(desc_ptr).borrow_entries(count);
    let inobj_cap_usize = usize::from(inobj_cap);
    for (i, entry) in entries.iter().enumerate() {
        if entry.details.kind != PropertyKind::Data
            || entry.details.attributes != DEFAULT_DATA_ATTRS
        {
            return None;
        }
        let PropertyKey::String(ref key) = entry.key else {
            return None;
        };
        if key.len() == 7 && key.as_str() == js_str!("__bytes") {
            return None;
        }
        let expected_loc = if i < inobj_cap_usize {
            #[allow(clippy::cast_possible_truncation)]
            SlotLocation::InObject(i as u16)
        } else {
            #[allow(clippy::cast_possible_truncation)]
            SlotLocation::OutOfObject((i - inobj_cap_usize) as u32)
        };
        if entry.details.location != expected_loc {
            return None;
        }
    }
    let inobj_used = u16::try_from(count.min(u32::from(inobj_cap))).ok()?;
    let out_used = count.saturating_sub(u32::from(inobj_cap));
    cache[slot_idx] = (shape.id, inobj_used, out_used);
    Some((inobj_used, out_used))
}

impl JsObject {
    /// Fast coarse tag for `OrdinaryObjectCell`.
    pub const CLONE_KIND_ORDINARY: u8 = 0;
    /// Fast coarse tag for `Array`.
    pub const CLONE_KIND_ARRAY: u8 = 1;
    /// Fast coarse tag for `Map`.
    pub const CLONE_KIND_MAP: u8 = 2;
    /// Fast coarse tag for `ArrayBuffer`.
    pub const CLONE_KIND_ARRAY_BUFFER: u8 = 3;
    /// Fast coarse tag for `TypedArray`.
    pub const CLONE_KIND_TYPED_ARRAY: u8 = 4;
    /// Fast coarse tag for `DataView`.
    pub const CLONE_KIND_DATA_VIEW: u8 = 5;
    /// Fast coarse tag for `Function` / `BoundFunction`.
    pub const CLONE_KIND_FUNCTION: u8 = 6;
    /// Fast coarse tag for `Proxy`.
    pub const CLONE_KIND_PROXY: u8 = 7;
    /// Fast coarse tag for `NativeObjectCell` (`Set`, `Date`, `RegExp`, `Error`, wrappers, host objects).
    pub const CLONE_KIND_OTHER: u8 = 8;

    /// Returns a coarse `CLONE_KIND_*` tag directly from the object's `ShapeCell::instance_type`
    /// without borrowing or calling into JavaScript.
    #[inline]
    #[must_use]
    pub fn fast_clone_kind(&self) -> u8 {
        match cell_shape(self.cell_ptr()).instance_type {
            InstanceType::Ordinary => Self::CLONE_KIND_ORDINARY,
            InstanceType::Array => Self::CLONE_KIND_ARRAY,
            InstanceType::Map => Self::CLONE_KIND_MAP,
            InstanceType::ArrayBuffer => Self::CLONE_KIND_ARRAY_BUFFER,
            InstanceType::TypedArray => Self::CLONE_KIND_TYPED_ARRAY,
            InstanceType::DataView => Self::CLONE_KIND_DATA_VIEW,
            InstanceType::Function | InstanceType::BoundFunction => Self::CLONE_KIND_FUNCTION,
            InstanceType::Proxy => Self::CLONE_KIND_PROXY,
            _ => Self::CLONE_KIND_OTHER,
        }
    }

    /// Checks whether `self` qualifies for same-`ShapeCell` plain ordinary object cloning,
    /// returning `Some((inobj_used, out_used))` on success and caching verified shape IDs in `cache`.
    #[inline]
    #[must_use]
    pub fn check_plain_ordinary_shape(
        &self,
        expected_proto: &Self,
        cache: &mut [(u32, u16, u32); 4],
    ) -> Option<(u16, u32)> {
        let src_cell = self.cell_ptr();
        if !cell_is_ordinary(src_cell) {
            return None;
        }
        verify_plain_ordinary_shape(cell_shape(src_cell), expected_proto.cell_ptr(), cache)
    }

    /// Fast same-`ShapeCell` structured clone for a plain ordinary object already verified by
    /// [`Self::check_plain_ordinary_shape`].
    pub fn try_clone_ordinary_with_layout<S, FAlloc, FChild>(
        &self,
        inobj_used: u16,
        out_used: u32,
        state: &mut S,
        mut on_alloc: FAlloc,
        mut clone_child: FChild,
        context: &mut Context,
    ) -> JsResult<Option<Self>>
    where
        FAlloc: FnMut(&mut S, Self),
        FChild: FnMut(&mut S, &JsValue, &mut Context) -> JsResult<JsValue>,
    {
        let src_cell = self.cell_ptr();

        // Empty plain object fast path.
        if inobj_used == 0 && out_used == 0 {
            let shape_ptr = cell_shape_ptr(src_cell);
            let copy_cell =
                alloc_ordinary_cell_in(shape_ptr, ObjectFlags::EMPTY, context.heap_mut());
            let copy = cell_to_js_object(copy_cell);
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        // Check whether every slot holds a safe primitive (zero RC touches via raw slot reads).
        let inobj_n = usize::from(inobj_used);
        let mut has_complex = false;
        for i in 0..inobj_n {
            if let Some(raw) = cell_get_inobject_raw(src_cell, i)
                && needs_recursive_clone(raw)
            {
                has_complex = true;
                break;
            }
        }
        if !has_complex && out_used > 0 {
            let Some(src_slots) = SlotArray::from_raw_value(cell_header(src_cell).slots_raw())
            else {
                return Ok(None);
            };
            if src_slots.capacity() < out_used {
                return Ok(None);
            }
            for j in 0..out_used {
                if needs_recursive_clone(src_slots.get_raw(j)) {
                    has_complex = true;
                    break;
                }
            }
        }

        // Pure primitive leaf object: zero recursive calls, zero JsValue boxing, zero Vec allocs.
        if !has_complex {
            let copy_cell = alloc_ordinary_cell_in(
                cell_shape_ptr(self.cell_ptr()),
                ObjectFlags::EMPTY,
                context.heap_mut(),
            );
            let live_src = self.cell_ptr();
            for i in 0..inobj_n {
                cell_set_inobject(copy_cell, i, cell_get_inobject(live_src, i));
            }
            let copy = cell_to_js_object(copy_cell);
            if out_used > 0 {
                let dst_slots = SlotArray::alloc_in(out_used, context.heap_mut());
                let live_src = self.cell_ptr();
                let live_copy = copy.cell_ptr();
                let src_slots = SlotArray::from_raw_value(cell_header(live_src).slots_raw())
                    .expect("verified source SlotArray");
                for j in 0..out_used {
                    dst_slots.set(j, src_slots.get(j));
                }
                cell_header(live_copy).set_slots(live_copy, dst_slots.to_raw_value());
            }
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        // General fast path with nested objects / symbols.
        // Allocate target initialized to UNDEFINED and register in `seen` BEFORE recursing.
        let shape_root = TempRoot::new(cell_shape_ptr(self.cell_ptr()));
        let copy_cell = alloc_ordinary_cell_in(
            shape_root.cell_ptr(),
            ObjectFlags::EMPTY,
            context.heap_mut(),
        );
        let copy = cell_to_js_object(copy_cell);
        if out_used > 0 {
            let dst_slots = SlotArray::alloc_in(out_used, context.heap_mut());
            let live_copy = copy.cell_ptr();
            cell_header(live_copy).set_slots(live_copy, dst_slots.to_raw_value());
        }
        on_alloc(state, copy.clone());

        // Clone in-object slots.
        for i in 0..inobj_n {
            let live_src = self.cell_ptr();
            if cell_shape_ptr(live_src) != shape_root.cell_ptr() {
                // Source shape mutated re-entrantly by a nested getter; finish via dynamic lookup.
                return self
                    .finish_reentrant_ordinary_clone(
                        &copy,
                        &shape_root,
                        i,
                        state,
                        &mut clone_child,
                        context,
                    )
                    .map(Some);
            }
            let tv = cell_get_inobject(live_src, i);
            if needs_recursive_clone(tv.raw()) {
                let js_val = tv.into_js_value();
                let cloned = clone_child(state, &js_val, context)?;
                cell_set_inobject(copy.cell_ptr(), i, TracedValue::from_js_value(cloned));
            } else {
                cell_set_inobject(copy.cell_ptr(), i, tv);
            }
        }

        // Clone out-of-object SlotArray slots.
        for j in 0..out_used {
            let live_src = self.cell_ptr();
            if cell_shape_ptr(live_src) != shape_root.cell_ptr() {
                return self
                    .finish_reentrant_ordinary_clone(
                        &copy,
                        &shape_root,
                        inobj_n + (j as usize),
                        state,
                        &mut clone_child,
                        context,
                    )
                    .map(Some);
            }
            let src_slots = SlotArray::from_raw_value(cell_header(live_src).slots_raw())
                .expect("verified source SlotArray");
            let tv = src_slots.get(j);
            if needs_recursive_clone(tv.raw()) {
                let js_val = tv.into_js_value();
                let cloned = clone_child(state, &js_val, context)?;
                let dst_slots = SlotArray::from_raw_value(cell_header(copy.cell_ptr()).slots_raw())
                    .expect("allocated target SlotArray");
                dst_slots.set(j, TracedValue::from_js_value(cloned));
            } else {
                let dst_slots = SlotArray::from_raw_value(cell_header(copy.cell_ptr()).slots_raw())
                    .expect("allocated target SlotArray");
                dst_slots.set(j, tv);
            }
        }

        Ok(Some(copy))
    }

    #[cold]
    fn finish_reentrant_ordinary_clone<S, FChild>(
        &self,
        copy: &Self,
        shape_root: &TempRoot,
        from_index: usize,
        state: &mut S,
        clone_child: &mut FChild,
        context: &mut Context,
    ) -> JsResult<Self>
    where
        FChild: FnMut(&mut S, &JsValue, &mut Context) -> JsResult<JsValue>,
    {
        // Snapshot remaining keys from the original shape's descriptor array.
        let keys: Vec<PropertyKey> = {
            // SAFETY: `shape_root` keeps the original `ShapeCell` alive.
            let sc = unsafe { ShapeCell::from_cell(shape_root.cell_ptr()) };
            let count = sc.property_count();
            sc.descriptors_ptr()
                .map(|dp| {
                    borrow_descriptors(dp)
                        .borrow_entries(count)
                        .iter()
                        .skip(from_index)
                        .map(|e| e.key.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        for key in keys {
            let val = self.get(key.clone(), context)?;
            let cloned = clone_child(state, &val, context)?;
            copy.create_data_property_or_throw(key, cloned, context)?;
        }
        Ok(copy.clone())
    }

    /// Fast pre-allocated dense `Array` structured clone (zero intermediate `Vec`, zero JS calls).
    ///
    /// Returns `Ok(None)` for non-arrays, dictionary arrays, arrays with own named properties, or
    /// sparse arrays whose backing `Elements` capacity is smaller than `length`.
    pub fn try_clone_array_fast<S, FAlloc, FChild>(
        &self,
        state: &mut S,
        mut on_alloc: FAlloc,
        mut clone_child: FChild,
        context: &mut Context,
    ) -> JsResult<Option<Self>>
    where
        FAlloc: FnMut(&mut S, Self),
        FChild: FnMut(&mut S, &JsValue, &mut Context) -> JsResult<JsValue>,
    {
        let src_cell = self.cell_ptr();
        if !cell_is_array(src_cell) {
            return Ok(None);
        }
        let shape = cell_shape(src_cell);
        if shape.is_dictionary()
            || shape.property_count() != 0
            || shape.elements_kind == ElementsKind::Dictionary
        {
            return Ok(None);
        }
        let len = cell_array_length(src_cell);
        if len == 0 {
            let copy = context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(0, None, ElementsKind::Empty, &mut context.heap);
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }
        let Some(src_elems) = Elements::from_raw_value(cell_header(src_cell).elements_raw()) else {
            return Ok(None);
        };
        if src_elems.capacity() < len {
            return Ok(None);
        }

        let src_kind = shape.elements_kind;
        let mut has_complex = false;
        let mut has_hole = false;
        for k in 0..len {
            let raw = src_elems.get_raw(k);
            if raw.is_hole() {
                has_hole = true;
            } else if needs_recursive_clone(raw) {
                has_complex = true;
                break;
            }
        }

        // Pure primitive leaf array fast path: no recursion possible, preserve exact ElementsKind.
        if !has_complex {
            let dst_elems = Elements::alloc_in(len, context.heap_mut());
            let live_src = self.cell_ptr();
            let live_src_elems = Elements::from_raw_value(cell_header(live_src).elements_raw())
                .expect("verified source ElementsCell");
            for k in 0..len {
                if let Some(tv) = live_src_elems.get_traced(k) {
                    dst_elems.set_raw(k, tv);
                }
            }
            let copy = context
                .vm
                .realm()
                .intrinsics()
                .templates()
                .array()
                .create_array_in(len, Some(dst_elems), src_kind, &mut context.heap);
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        // Array containing nested objects / symbols: pre-allocate with HoleyAny so holes during
        // construction are valid if observed by a nested getter, register in `seen`, then populate.
        let dst_elems = Elements::alloc_in(len, context.heap_mut());
        let copy = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .array()
            .create_array_in(
                len,
                Some(dst_elems),
                ElementsKind::HoleyAny,
                &mut context.heap,
            );
        let initial_copy_shape = TempRoot::new(cell_shape_ptr(copy.cell_ptr()));
        on_alloc(state, copy.clone());

        for k in 0..len {
            let live_src = self.cell_ptr();
            let src_shape = cell_shape(live_src);
            if src_shape.is_dictionary() || src_shape.elements_kind == ElementsKind::Dictionary {
                // Source mutated re-entrantly into dictionary mode; fall back for remaining indices.
                for rest in k..len {
                    if self.has_own_property(rest, context)? {
                        let val = self.get(rest, context)?;
                        let cloned = clone_child(state, &val, context)?;
                        copy.create_data_property_or_throw(rest, cloned, context)?;
                    }
                }
                return Ok(Some(copy));
            }
            let Some(live_src_elems) =
                Elements::from_raw_value(cell_header(live_src).elements_raw())
            else {
                has_hole = true;
                continue;
            };
            if k >= live_src_elems.capacity() {
                has_hole = true;
                continue;
            }
            let raw = live_src_elems.get_raw(k);
            if raw.is_hole() {
                has_hole = true;
                continue;
            }
            if needs_recursive_clone(raw) {
                let js_val = live_src_elems.get_js_value(k).expect("non-hole element");
                let cloned = clone_child(state, &js_val, context)?;
                if let Some(live_dst_elems) =
                    Elements::from_raw_value(cell_header(copy.cell_ptr()).elements_raw())
                    && k < live_dst_elems.capacity()
                    && !live_dst_elems.is_cow()
                {
                    live_dst_elems.set_raw(k, TracedValue::from_js_value(cloned));
                } else {
                    copy.create_data_property_or_throw(k, cloned, context)?;
                }
            } else if let Some(tv) = live_src_elems.get_traced(k) {
                if let Some(live_dst_elems) =
                    Elements::from_raw_value(cell_header(copy.cell_ptr()).elements_raw())
                    && k < live_dst_elems.capacity()
                    && !live_dst_elems.is_cow()
                {
                    live_dst_elems.set_raw(k, tv);
                } else {
                    copy.create_data_property_or_throw(k, tv.into_js_value(), context)?;
                }
            }
        }

        // Tighten back to PackedAny when there were no holes and the copy's shape is untouched.
        if !has_hole && cell_shape_ptr(copy.cell_ptr()) == initial_copy_shape.cell_ptr() {
            let base = context.intrinsics().templates().array().shape().cell_ptr();
            let packed_shape = ShapeCell::transition_elements_kind_in(
                base,
                ElementsKind::PackedAny,
                context.heap_mut(),
            );
            let live_copy = copy.cell_ptr();
            cell_header(live_copy).set_shape(live_copy, packed_shape);
        }

        Ok(Some(copy))
    }

    /// Copies the bytes of an `ArrayBuffer` directly into an [`AlignedVec`] in a single `memcpy`.
    /// Returns `None` if this object is not an `ArrayBuffer` or is detached.
    #[inline]
    #[must_use]
    pub fn copy_array_buffer_bytes(&self) -> Option<AlignedVec<u8>> {
        let cell = self.cell_ptr();
        if !cell_is_array_buffer(cell) {
            return None;
        }
        let bytes = cell_array_buffer_data(cell)?;
        Some(AlignedVec::from_slice(0, &bytes))
    }

    /// Allocates a new `ArrayBuffer` in the current realm directly from `byte_block` without
    /// looking up `ArrayBuffer.prototype` through `get_prototype_from_constructor`.
    #[inline]
    #[must_use]
    pub fn new_array_buffer_from_block_fast(
        byte_block: AlignedVec<u8>,
        context: &mut Context,
    ) -> Self {
        let proto = context
            .intrinsics()
            .constructors()
            .array_buffer()
            .prototype();
        JsObject::new_in(
            &context.root_shape,
            proto,
            ArrayBuffer::from_data(byte_block, JsValue::undefined()),
            &mut context.heap,
        )
        .upcast()
    }

    /// Reads `(kind, buffer, byte_offset, array_length, is_shared)` directly from a
    /// `TypedArrayObjectCell` with zero snapshot allocation and zero atomic fences.
    #[inline]
    #[must_use]
    pub fn typed_array_clone_info(&self) -> Option<(TypedArrayKind, Self, u64, Option<u64>, bool)> {
        let cell = self.cell_ptr();
        if !cell_is_typed_array(cell) {
            return None;
        }
        let ta = cell_typed_array_ref(cell);
        let buf = cell_to_js_object(ta.buffer_cell());
        Some((
            ta.kind,
            buf,
            ta.byte_offset.get(),
            ta.array_length(),
            ta.is_shared(),
        ))
    }

    /// Allocates a fixed-length `TypedArray` view directly over an owned `ArrayBuffer` without
    /// invoking the JS constructor. Returns `None` if bounds/length require JS constructor fallback.
    #[must_use]
    pub fn try_new_typed_array_view_fast(
        kind: TypedArrayKind,
        buffer: &Self,
        byte_offset: u64,
        array_length: Option<u64>,
        context: &mut Context,
    ) -> Option<Self> {
        let buf_cell = buffer.cell_ptr();
        if !cell_is_array_buffer(buf_cell) {
            return None;
        }
        let buf_len = cell_array_buffer_data(buf_cell)?.len() as u64;
        let elem_size = kind.element_size();
        let (byte_len, arr_len) = if let Some(len) = array_length {
            let blen = len.checked_mul(elem_size)?;
            if byte_offset.checked_add(blen)? > buf_len {
                return None;
            }
            (Some(blen), Some(len))
        } else {
            if byte_offset > buf_len || !(buf_len - byte_offset).is_multiple_of(elem_size) {
                return None;
            }
            (None, None)
        };
        let typed_buf = buffer.clone().downcast::<ArrayBuffer>().ok()?;
        let constructors = context.intrinsics().constructors();
        let proto = match kind {
            TypedArrayKind::Int8 => constructors.typed_int8_array().prototype(),
            TypedArrayKind::Uint8 => constructors.typed_uint8_array().prototype(),
            TypedArrayKind::Uint8Clamped => constructors.typed_uint8clamped_array().prototype(),
            TypedArrayKind::Int16 => constructors.typed_int16_array().prototype(),
            TypedArrayKind::Uint16 => constructors.typed_uint16_array().prototype(),
            TypedArrayKind::Int32 => constructors.typed_int32_array().prototype(),
            TypedArrayKind::Uint32 => constructors.typed_uint32_array().prototype(),
            #[cfg(feature = "float16")]
            TypedArrayKind::Float16 => constructors.typed_float16_array().prototype(),
            TypedArrayKind::Float32 => constructors.typed_float32_array().prototype(),
            TypedArrayKind::Float64 => constructors.typed_float64_array().prototype(),
            TypedArrayKind::BigInt64 => constructors.typed_bigint64_array().prototype(),
            TypedArrayKind::BigUint64 => constructors.typed_biguint64_array().prototype(),
        };
        let ta = TypedArray::new(
            BufferObject::from_buffer(typed_buf),
            kind,
            byte_offset,
            byte_len,
            arr_len,
        );
        Some(JsObject::new_in(&context.root_shape, proto, ta, &mut context.heap).upcast())
    }

    /// Reads `(buffer, byte_offset, byte_length, is_shared)` directly from a `DataViewObjectCell`.
    #[inline]
    #[must_use]
    pub fn data_view_clone_info(&self) -> Option<(Self, u64, Option<u64>, bool)> {
        let dv = cell_data_view_snapshot(self.cell_ptr())?;
        let is_shared = dv.viewed_array_buffer.is_shared();
        let buf = cell_to_js_object(dv.viewed_array_buffer.cell_ptr());
        Some((buf, dv.byte_offset, dv.byte_length, is_shared))
    }

    /// Allocates a `DataView` directly over an owned `ArrayBuffer` without invoking the JS constructor.
    #[must_use]
    pub fn try_new_data_view_fast(
        buffer: &Self,
        byte_offset: u64,
        byte_length: Option<u64>,
        context: &mut Context,
    ) -> Option<Self> {
        let buf_cell = buffer.cell_ptr();
        if !cell_is_array_buffer(buf_cell) {
            return None;
        }
        let buf_len = cell_array_buffer_data(buf_cell)?.len() as u64;
        if let Some(len) = byte_length {
            if byte_offset.checked_add(len)? > buf_len {
                return None;
            }
        } else if byte_offset > buf_len {
            return None;
        }
        let typed_buf = buffer.clone().downcast::<ArrayBuffer>().ok()?;
        let proto = context.intrinsics().constructors().data_view().prototype();
        let dv = DataView {
            viewed_array_buffer: BufferObject::from_buffer(typed_buf),
            byte_offset,
            byte_length,
        };
        Some(JsObject::new_in(&context.root_shape, proto, dv, &mut context.heap).upcast())
    }

    /// Fast native `Map` structured clone (zero JS iterator / `Map.prototype.set` overhead).
    ///
    /// When all keys and values are non-object, non-symbol primitives, directly clones the
    /// underlying `OrderedMap` hash table with zero re-hashing.
    pub fn try_clone_map_fast<S, FAlloc, FChild>(
        &self,
        state: &mut S,
        mut on_alloc: FAlloc,
        mut clone_child: FChild,
        context: &mut Context,
    ) -> JsResult<Option<Self>>
    where
        FAlloc: FnMut(&mut S, Self),
        FChild: FnMut(&mut S, &JsValue, &mut Context) -> JsResult<JsValue>,
    {
        if !cell_is_map(self.cell_ptr()) {
            return Ok(None);
        }
        let (is_empty, cloned_primitive_map, raw_pairs) = {
            let Some(src_map) = self.downcast_ref::<OrderedMap<JsValue>>() else {
                return Ok(None);
            };
            if src_map.is_empty() {
                (true, None, Vec::new())
            } else if src_map
                .iter()
                .all(|(k, v)| !k.is_object() && !k.is_symbol() && !v.is_object() && !v.is_symbol())
            {
                (false, Some(src_map.clone()), Vec::new())
            } else {
                let mut pairs = Vec::with_capacity(src_map.len());
                for (k, v) in src_map.iter() {
                    pairs.push((k, v));
                }
                (false, None, pairs)
            }
        };

        if is_empty {
            let copy: Self = JsMap::new(context).into();
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        if let Some(cloned_map) = cloned_primitive_map {
            let proto = context.intrinsics().constructors().map().prototype();
            let copy = Self::from_proto_and_data_with_shared_shape_in(
                &context.root_shape,
                proto,
                cloned_map,
                &mut context.heap,
            )
            .upcast();
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        let copy: Self = JsMap::new(context).into();
        on_alloc(state, copy.clone());

        let mut out_map = OrderedMap::<JsValue>::with_capacity(raw_pairs.len());
        for (k, v) in raw_pairs {
            let ck = if k.is_object() || k.is_symbol() {
                clone_child(state, &k, context)?
            } else {
                k
            };
            let cv = if v.is_object() || v.is_symbol() {
                clone_child(state, &v, context)?
            } else {
                v
            };
            out_map.insert(canonicalize_keyed_collection_key(ck), cv);
        }

        if let Some(mut dst) = copy.downcast_mut::<OrderedMap<JsValue>>() {
            if dst.is_empty() {
                *dst = out_map;
            } else {
                for (k, v) in out_map.iter() {
                    dst.insert(k, v);
                }
            }
        }
        mark_dirty_cell(copy.cell_ptr());
        Ok(Some(copy))
    }

    /// Fast native `Set` structured clone (zero JS iterator / `Set.prototype.add` overhead).
    ///
    /// When all entries are non-object, non-symbol primitives, directly clones the underlying
    /// `OrderedSet` hash table with zero re-hashing.
    pub fn try_clone_set_fast<S, FAlloc, FChild>(
        &self,
        state: &mut S,
        mut on_alloc: FAlloc,
        mut clone_child: FChild,
        context: &mut Context,
    ) -> JsResult<Option<Self>>
    where
        FAlloc: FnMut(&mut S, Self),
        FChild: FnMut(&mut S, &JsValue, &mut Context) -> JsResult<JsValue>,
    {
        let (is_empty, cloned_primitive_set, raw_items) = {
            let Some(src_set) = self.downcast_ref::<OrderedSet>() else {
                return Ok(None);
            };
            if src_set.is_empty() {
                (true, None, Vec::new())
            } else if src_set.iter().all(|v| !v.is_object() && !v.is_symbol()) {
                (false, Some(src_set.clone()), Vec::new())
            } else {
                let mut items = Vec::with_capacity(src_set.len());
                for v in src_set.iter() {
                    items.push(v);
                }
                (false, None, items)
            }
        };

        if is_empty {
            let copy: Self = JsSet::new(context).into();
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        if let Some(cloned_set) = cloned_primitive_set {
            let proto = context.intrinsics().constructors().set().prototype();
            let copy = Self::from_proto_and_data_with_shared_shape_in(
                &context.root_shape,
                proto,
                cloned_set,
                &mut context.heap,
            )
            .upcast();
            on_alloc(state, copy.clone());
            return Ok(Some(copy));
        }

        let copy: Self = JsSet::new(context).into();
        on_alloc(state, copy.clone());

        let mut out_set = OrderedSet::with_capacity(raw_items.len());
        for item in raw_items {
            let cloned = if item.is_object() || item.is_symbol() {
                clone_child(state, &item, context)?
            } else {
                item
            };
            out_set.add(canonicalize_keyed_collection_key(cloned));
        }

        if let Some(mut dst) = copy.downcast_mut::<OrderedSet>() {
            if dst.is_empty() {
                *dst = out_set;
            } else {
                for v in out_set.iter() {
                    dst.add(v);
                }
            }
        }
        mark_dirty_cell(copy.cell_ptr());
        Ok(Some(copy))
    }

    /// Borrows the writable byte slice of a `Uint8Array` backed by an owned `ArrayBuffer` directly
    /// from its `TypedArrayObjectCell` without snapshots or atomic fences.
    ///
    /// - `None`: `self` is not a `Uint8Array`.
    /// - `Some(None)`: `self` is backed by a `SharedArrayBuffer` (caller should use fallback).
    /// - `Some(Some(result))`: `f` was invoked with the valid writable byte slice (`&mut []` if detached or OOB).
    #[inline]
    pub fn with_uint8_array_bytes_mut<R>(
        &self,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<Option<R>> {
        let cell = self.cell_ptr();
        if !cell_is_typed_array(cell) {
            return None;
        }
        let ta = cell_typed_array_ref(cell);
        if ta.kind != TypedArrayKind::Uint8 {
            return None;
        }
        if ta.is_shared() {
            return Some(None);
        }
        let buf_cell = ta.buffer_cell();
        let byte_offset = ta.byte_offset.get() as usize;
        let array_len = ta.array_length();
        let Some(mut data) = cell_array_buffer_data_mut(buf_cell) else {
            return Some(Some(f(&mut [])));
        };
        let buf_len = data.len();
        let slice = match array_len {
            Some(len) => {
                let len = len as usize;
                match byte_offset.checked_add(len) {
                    Some(end) if end <= buf_len => &mut data[byte_offset..end],
                    _ => &mut [],
                }
            }
            None => {
                if byte_offset <= buf_len {
                    &mut data[byte_offset..]
                } else {
                    &mut []
                }
            }
        };
        Some(Some(f(slice)))
    }

    /// Allocates a plain 2-slot ordinary object sharing `template`'s `ShapeCell` and writes two
    /// `usize` numeric values directly into inline slots 0 and 1 (zero property lookup, zero
    /// shape transition, zero JS `[[Set]]`).
    ///
    /// Returns `None` if `template` does not match `expected_proto` or lacks 2 inline slots.
    #[inline]
    #[must_use]
    pub fn alloc_two_usize_from_template(
        template: &Self,
        expected_proto: &Self,
        slot0: usize,
        slot1: usize,
        context: &mut Context,
    ) -> Option<Self> {
        let tpl_cell = template.cell_ptr();
        if !cell_is_ordinary(tpl_cell) {
            return None;
        }
        let shape_ptr = cell_shape_ptr(tpl_cell);
        // SAFETY: `shape_ptr` is a live `ShapeCell` while no GC runs.
        let shape = unsafe { ShapeCell::from_cell(shape_ptr) };
        if shape.is_exclusive()
            || shape.elements_kind != ElementsKind::Empty
            || shape.property_count() != 2
            || shape.inobject_capacity.get() < 2
            || shape.prototype_ptr() != Some(expected_proto.cell_ptr())
        {
            return None;
        }
        let copy_cell = alloc_ordinary_cell_in(shape_ptr, ObjectFlags::EMPTY, context.heap_mut());
        // Pure scalar slots: no write barrier, no RC finalizer needed.
        cell_set_inobject(copy_cell, 0, usize_to_traced(slot0));
        cell_set_inobject(copy_cell, 1, usize_to_traced(slot1));
        Some(cell_to_js_object(copy_cell))
    }
}

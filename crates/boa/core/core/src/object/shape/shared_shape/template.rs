use core::any::TypeId;

use boa_heap::{CellPtr, Heap, Trace};
use boa_jit_abi::{ElementsKind, ObjectFlags};

use crate::builtins::{Array, OrdinaryObject, function::OrdinaryFunction};
use crate::heap::TracedValue;
use crate::native_function::NativeFunctionObject;
use crate::object::cell::{
    AccessorPair, alloc_array_cell_in, alloc_array_cell_with_backing_in, alloc_function_cell_in,
    alloc_native_cell_in, alloc_ordinary_cell_in, cell_header, cell_set_inobject,
};
use crate::object::elements::Elements;
use crate::object::shape::v2::{PropertyKind, ShapeCell, TempRoot, borrow_descriptors};
use crate::object::shape::{HeapShape, Shape};
use crate::object::slots::SlotArray;
use crate::object::{JsData, JsObject, NativeObject, cell_to_js_object};
use crate::{JsString, JsValue};

/// Pre-built object template holding a shared [`ShapeCell`] bound to ordinary, array, or native
/// object layout.
#[derive(Debug, Clone, Trace)]
pub struct ObjectTemplate {
    shape: HeapShape,
}

impl ObjectTemplate {
    /// Creates an [`ObjectTemplate`] from a rooted [`Shape`] handle.
    #[inline]
    #[must_use]
    pub fn from_shape(shape: &Shape) -> Self {
        Self {
            shape: shape.to_heap_shape(),
        }
    }

    /// Checks if the template's shape has `prototype`.
    #[inline]
    #[must_use]
    pub fn has_prototype(&self, prototype: &JsObject) -> bool {
        self.shape.has_prototype(prototype)
    }

    /// Transitions the template to `prototype`.
    pub fn set_prototype(&mut self, prototype: JsObject, heap: &mut Heap) -> &mut Self {
        self.shape = self
            .shape
            .change_prototype_transition(&Some(prototype), heap);
        self
    }

    /// Returns the underlying [`HeapShape`] of this template.
    #[inline]
    #[must_use]
    pub const fn shape(&self) -> &HeapShape {
        &self.shape
    }

    /// Instantiates a JS object from this template with empty indexed properties.
    ///
    /// Accessor entries in the template's descriptor table consume two consecutive values
    /// `(get, set)` from `storage` and pack them into a single [`AccessorPair`] cell so every
    /// property occupies exactly 1 slot.
    #[must_use]
    pub fn create_in<T: NativeObject>(
        &self,
        data: T,
        storage: Vec<JsValue>,
        heap: &mut Heap,
    ) -> JsObject {
        let is_ordinary = TypeId::of::<T>() == TypeId::of::<OrdinaryObject>();
        let is_array = TypeId::of::<T>() == TypeId::of::<Array>();
        let is_function = TypeId::of::<T>() == TypeId::of::<OrdinaryFunction>();
        debug_assert_eq!(is_ordinary, self.shape.is_ordinary_kind());
        debug_assert_eq!(is_array, self.shape.is_array_kind());
        debug_assert_eq!(is_function, self.shape.is_function_kind());

        let shape_root = TempRoot::new(self.shape.cell_ptr());
        let packed = pack_template_values(&shape_root, storage, heap);

        let inobj_cap = if is_ordinary {
            usize::from(self.shape.as_view().inobject_capacity())
        } else {
            0
        };
        let out_count = packed.len().saturating_sub(inobj_cap);
        let slots_root = if out_count == 0 {
            None
        } else {
            let cap = u32::try_from(out_count).expect("template slot count fits in u32");
            let arr = SlotArray::alloc_in(cap, heap);
            for (idx, val) in packed[inobj_cap..].iter().enumerate() {
                let idx_u32 = u32::try_from(idx).expect("slot index fits in u32");
                arr.set(idx_u32, val.to_traced());
            }
            Some(TempRoot::new(arr.cell_ptr()))
        };

        let obj_cell = if is_ordinary {
            alloc_ordinary_cell_in(shape_root.cell_ptr(), ObjectFlags::EMPTY, heap)
        } else if is_array {
            alloc_array_cell_in(shape_root.cell_ptr(), ObjectFlags::EMPTY, 0, heap)
        } else if is_function {
            let mut slot = Some(data);
            let any: &mut dyn core::any::Any = &mut slot;
            let func = any
                .downcast_mut::<Option<OrdinaryFunction>>()
                .and_then(Option::take)
                .expect("OrdinaryFunction");
            alloc_function_cell_in(shape_root.cell_ptr(), ObjectFlags::EMPTY, func, heap)
        } else {
            let vtable = data.internal_methods();
            alloc_native_cell_in(
                shape_root.cell_ptr(),
                ObjectFlags::EMPTY,
                vtable,
                data,
                heap,
            )
        };

        if let Some(ref slots) = slots_root {
            cell_header(obj_cell).set_slots(
                obj_cell,
                slots
                    .cell_ptr()
                    .to_raw_value()
                    .expect("SlotArray fits in RawValue"),
            );
        }
        if is_ordinary {
            for (idx, val) in packed.iter().take(inobj_cap).enumerate() {
                cell_set_inobject(obj_cell, idx, val.to_traced());
            }
        }
        cell_to_js_object(obj_cell)
    }

    /// Fast zero-`Vec` constructor specialized for built-in [`NativeFunctionObject`] methods
    /// sharing the `(length, name)` template shape, bypassing `pack_template_values` and
    /// descriptor scanning during `Realm::initialize` (S-1b).
    #[must_use]
    pub fn create_native_function_in(
        &self,
        data: NativeFunctionObject,
        length: usize,
        name: JsString,
        heap: &mut Heap,
    ) -> JsObject {
        debug_assert!(!self.shape.is_ordinary_kind());
        debug_assert!(!self.shape.is_array_kind());
        debug_assert!(!self.shape.is_function_kind());
        let shape_root = TempRoot::new(self.shape.cell_ptr());
        let slots = SlotArray::alloc_in(2, heap);
        slots.set(0, TracedValue::from_js_value(JsValue::new(length)));
        slots.set(1, TracedValue::from_js_value(JsValue::new(name)));
        let slots_root = TempRoot::new(slots.cell_ptr());

        let vtable = data.internal_methods();
        let obj_cell = alloc_native_cell_in(
            shape_root.cell_ptr(),
            ObjectFlags::EMPTY,
            vtable,
            data,
            heap,
        );
        cell_header(obj_cell).set_slots(
            obj_cell,
            slots_root
                .cell_ptr()
                .to_raw_value()
                .expect("SlotArray fits in RawValue"),
        );
        cell_to_js_object(obj_cell)
    }

    /// Direct fast constructor for a 40B [`ArrayObjectCell`] with inline `length`, optional
    /// prebuilt dense [`Elements`], and target [`ElementsKind`].
    #[must_use]
    pub fn create_array_in(
        &self,
        length: u32,
        elements: Option<Elements>,
        kind: ElementsKind,
        heap: &mut Heap,
    ) -> JsObject {
        debug_assert!(self.shape.is_array_kind());
        let elem_root = elements.map(|e| TempRoot::new(e.cell_ptr()));
        let base_shape = self.shape.cell_ptr();
        let shape = if kind == ElementsKind::Empty {
            base_shape
        } else {
            ShapeCell::transition_elements_kind_in(base_shape, kind, heap)
        };
        let obj_cell = alloc_array_cell_in(shape, ObjectFlags::EMPTY, length, heap);
        if let Some(ref elems) = elem_root {
            cell_header(obj_cell).set_elements(
                obj_cell,
                elems
                    .cell_ptr()
                    .to_raw_value()
                    .expect("ElementsCell fits in RawValue"),
            );
        }
        cell_to_js_object(obj_cell)
    }

    /// Direct fast constructor for a packed 40B [`ArrayObjectCell`] populated from `values`.
    #[must_use]
    pub fn create_array_from_values_in(&self, values: &[JsValue], heap: &mut Heap) -> JsObject {
        let len = u32::try_from(values.len()).expect("array literal length fits in u32");
        let (elems, kind) = Elements::from_slice_in(values, heap);
        self.create_array_in(len, elems, kind, heap)
    }

    /// Direct fast constructor for an [`ArrayObjectCell`] whose shape already defines `named.len()`
    /// trailing named properties stored in a [`SlotArray`] (e.g. `RegExp` match arrays).
    #[must_use]
    pub fn create_array_with_named_slots_from_shape_in(
        shape: CellPtr,
        values: &[JsValue],
        named: &[JsValue],
        heap: &mut Heap,
    ) -> JsObject {
        let len = u32::try_from(values.len()).expect("array literal length fits in u32");
        let (elems, _) = Elements::from_slice_in(values, heap);
        let elem_root = elems.map(|e| TempRoot::new(e.cell_ptr()));

        let slot_arr = SlotArray::alloc_in(
            u32::try_from(named.len()).expect("named slot count fits in u32"),
            heap,
        );
        for (i, val) in named.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            slot_arr.set(i as u32, TracedValue::from_js_value(val.clone()));
        }
        let slot_root = TempRoot::new(slot_arr.cell_ptr());

        let obj_cell = alloc_array_cell_in(shape, ObjectFlags::EMPTY, len, heap);
        if let Some(ref er) = elem_root {
            cell_header(obj_cell).set_elements(
                obj_cell,
                er.cell_ptr()
                    .to_raw_value()
                    .expect("ElementsCell fits in RawValue"),
            );
        }
        cell_header(obj_cell).set_slots(
            obj_cell,
            slot_root
                .cell_ptr()
                .to_raw_value()
                .expect("SlotArrayCell fits in RawValue"),
        );
        cell_to_js_object(obj_cell)
    }

    /// Specialized `RegExp` match array constructor (`[matched, cap1, ...]` with named slots
    /// `index`, `input`, `groups = undefined`), returning a raw `CellPtr` with zero `ThinVec` or
    /// `RawGlobalSlot` overhead and full Moving-GC safety.
    #[must_use]
    pub fn create_regexp_match_cell_in(
        shape: CellPtr,
        input: &JsString,
        start: usize,
        end: usize,
        caps: &[Option<(usize, usize)>],
        heap: &mut Heap,
    ) -> CellPtr {
        let len = u32::try_from(caps.len() + 1).expect("regexp match length fits in u32");
        let shape_root = TempRoot::new(shape);
        let elems = Elements::alloc_in(len, heap);
        let elem_root = TempRoot::new(elems.cell_ptr());
        let is_latin1 = input.as_str().is_latin1();
        let make_sub = |s: usize, e: usize, heap: &mut Heap| {
            if is_latin1 && let Some(bytes) = input.as_str().as_latin1() {
                crate::object::string_cell::alloc_traced_latin1_in(&bytes[s..e], heap)
            } else {
                TracedValue::from_string(input.get_expect(s..e))
            }
        };
        let m0 = make_sub(start, end, heap);
        Elements::from_cell(elem_root.cell_ptr()).set_raw(0, m0);
        for (i, cap) in caps.iter().copied().enumerate() {
            let val = if let Some((cs, ce)) = cap {
                make_sub(cs, ce, heap)
            } else {
                TracedValue::undefined()
            };
            #[allow(clippy::cast_possible_truncation)]
            Elements::from_cell(elem_root.cell_ptr()).set_raw(i as u32 + 1, val);
        }

        // SAFETY: `start` (number), `input` (`JsString`, non-GC RC leaf), and `undefined` hold no
        // GC-managed cell pointers and remain valid across `SlotArray` allocation.
        let slot_arr = unsafe {
            SlotArray::from_non_gc_3_in(
                TracedValue::from_js_value(JsValue::from(start)),
                TracedValue::from_string(input.clone()),
                TracedValue::undefined(),
                heap,
            )
        };
        let slot_root = TempRoot::new(slot_arr.cell_ptr());

        alloc_array_cell_with_backing_in(
            &shape_root,
            ObjectFlags::EMPTY,
            len,
            &slot_root,
            &elem_root,
            heap,
        )
    }

    /// `HeapString`-aware variant of [`Self::create_regexp_match_cell_in`] that avoids copying a
    /// nursery `StringCell` into an out-of-line [`JsString`] before constructing the match array.
    #[cfg(feature = "jit")]
    #[must_use]
    pub fn create_regexp_match_cell_from_heap_latin1_in(
        shape: CellPtr,
        input_cell: CellPtr,
        start: usize,
        end: usize,
        caps: &[Option<(usize, usize)>],
        heap: &mut Heap,
    ) -> CellPtr {
        use crate::object::string_cell::{
            MAX_HEAP_STRING_BYTES, alloc_traced_latin1_in, string_cell_as_latin1,
        };
        use core::mem::MaybeUninit;

        let len = u32::try_from(caps.len() + 1).expect("regexp match length fits in u32");
        let shape_root = TempRoot::new(shape);
        let input_root = TempRoot::new(input_cell);
        let elems = Elements::alloc_in(len, heap);
        let elem_root = TempRoot::new(elems.cell_ptr());

        let make_sub = |s: usize, e: usize, heap: &mut Heap| -> TracedValue {
            let sub_len = e - s;
            if sub_len == 0 {
                return TracedValue::from_string(boa_string::StaticJsStrings::EMPTY_STRING);
            }
            if sub_len == 1 {
                // SAFETY: `input_root` keeps the Latin-1 `StringCell` live and updated across GC.
                let byte = unsafe { string_cell_as_latin1(input_root.cell_ptr()) }
                    .expect("rooted HeapString is Latin-1")[s];
                return TracedValue::from_string(boa_string::StaticJsStrings::latin1_char(byte));
            }
            if sub_len <= MAX_HEAP_STRING_BYTES {
                let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
                // SAFETY: Copy out of the live `StringCell` into stack memory before allocation.
                let copied: &[u8] = unsafe {
                    let src = string_cell_as_latin1(input_root.cell_ptr())
                        .expect("rooted HeapString is Latin-1");
                    let dst = core::slice::from_raw_parts_mut(
                        stack_buf.as_mut_ptr().cast::<u8>(),
                        sub_len,
                    );
                    dst.copy_from_slice(&src[s..e]);
                    core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), sub_len)
                };
                alloc_traced_latin1_in(copied, heap)
            } else {
                // SAFETY: `input_root` is live prior to allocation; copy out before touching `heap`.
                let owned = unsafe { string_cell_as_latin1(input_root.cell_ptr()) }
                    .expect("rooted HeapString is Latin-1")[s..e]
                    .to_vec();
                alloc_traced_latin1_in(&owned, heap)
            }
        };

        let m0 = make_sub(start, end, heap);
        Elements::from_cell(elem_root.cell_ptr()).set_raw(0, m0);
        for (i, cap) in caps.iter().copied().enumerate() {
            let val = if let Some((cs, ce)) = cap {
                make_sub(cs, ce, heap)
            } else {
                TracedValue::undefined()
            };
            #[allow(clippy::cast_possible_truncation)]
            Elements::from_cell(elem_root.cell_ptr()).set_raw(i as u32 + 1, val);
        }

        let slot_arr = SlotArray::alloc_in(3, heap);
        let live_input = input_root
            .cell_ptr()
            .to_heap_string_raw_value()
            .expect("rooted HeapString has valid raw value");
        slot_arr.set(0, TracedValue::from_js_value(JsValue::from(start)));
        slot_arr.set(1, TracedValue::clone_from_raw(live_input));
        slot_arr.set(2, TracedValue::undefined());
        let slot_root = TempRoot::new(slot_arr.cell_ptr());

        alloc_array_cell_with_backing_in(
            &shape_root,
            ObjectFlags::EMPTY,
            len,
            &slot_root,
            &elem_root,
            heap,
        )
    }

    /// Zero-safepoint TLAB batch bump constructor for a Latin-1 `RegExp` match array.
    ///
    /// Pre-computes the exact aligned byte budget for `m[0]`, all participating Latin-1 capture
    /// substrings (`<= MAX_HEAP_STRING_BYTES`), the dense `ElementsCell`, the 3-slot
    /// `SlotArrayCell` (`[index, input, undefined]`), and the 40-byte `ArrayObjectCell`.
    /// When the active `Bump` window can fit the entire batch, allocates and initializes every cell
    /// sequentially without touching `Heap`, `TempRoot`, `should_collect`, or TLAB sync/refresh.
    /// Returns `None` without modifying `bump` when the batch does not fit or any substring exceeds
    /// `MAX_HEAP_STRING_BYTES`.
    #[cfg(feature = "jit")]
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn try_bump_regexp_match_cell_latin1(
        match_shape: CellPtr,
        input_raw: boa_heap::RawValue,
        bytes: &[u8],
        start: usize,
        end: usize,
        caps: &[Option<(usize, usize)>],
        skip_group0: bool,
        bump: &mut boa_jit_abi::Bump,
        perm_latin1_chars: *const boa_heap::RawValue,
    ) -> Option<CellPtr> {
        use core::cell::Cell;
        use core::mem::size_of;
        use core::ptr;

        use boa_heap::{
            CELL_ALIGN, CellHeader, RawValue, ValueTag, align_up, register_cell_finalizer,
        };
        use boa_jit_abi::{
            ARRAY_FLAGS_OFFSET, ARRAY_LENGTH_OFFSET, ELEMENTS_CAPACITY_OFFSET,
            ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET, SLOT_ARRAY_CAPACITY_OFFSET,
            SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET, STRING_CELL_DATA_OFFSET,
        };
        use boa_string::StaticJsStrings;

        use crate::object::cell::{ARRAY_LENGTH_WRITABLE, ArrayObjectCell};
        use crate::object::elements::elements_shape_word;
        use crate::object::header::ObjectHeader;
        use crate::object::slots::slot_array_shape_word;
        use crate::object::string_cell::{
            MAX_HEAP_STRING_BYTES, try_bump_alloc_latin1_string_cell,
        };

        if bump.cursor == 0 || caps.len() > 16 {
            return None;
        }
        let len = caps.len() + 1;
        let elems_bytes = ELEMENTS_DATA_OFFSET + len * size_of::<TracedValue>();
        let slots_bytes = SLOT_ARRAY_DATA_OFFSET + 3 * size_of::<TracedValue>();
        let array_bytes = size_of::<ArrayObjectCell>();
        let mut total_bytes = elems_bytes + slots_bytes + array_bytes;

        let sub_alloc_size = |s: usize, e: usize| -> Option<usize> {
            let n = e - s;
            if n <= 1 {
                Some(0)
            } else if n <= MAX_HEAP_STRING_BYTES {
                Some(align_up(STRING_CELL_DATA_OFFSET + n, CELL_ALIGN))
            } else {
                None
            }
        };
        if !skip_group0 {
            total_bytes += sub_alloc_size(start, end)?;
        }
        for &(cs, ce) in caps.iter().flatten() {
            total_bytes += sub_alloc_size(cs, ce)?;
        }
        let needed_end = bump.cursor.checked_add(total_bytes)?;
        if needed_end > bump.limit {
            return None;
        }
        let orig_cursor = bump.cursor;

        // 1. Allocate `m[0]` (unless caller proved `m[0]` is unread) and participating captures.
        let mut elem_raws = [RawValue::UNDEFINED; 17];
        let bump_sub = |s: usize, e: usize, bump: &mut boa_jit_abi::Bump| -> Option<RawValue> {
            let n = e - s;
            if n == 0 {
                return Some(crate::value::inner::pack_string_leaf(
                    StaticJsStrings::EMPTY_STRING,
                ));
            }
            if n == 1 {
                if !perm_latin1_chars.is_null() {
                    // SAFETY: `perm_latin1_chars` points to the realm's immortal 256-entry Latin-1 table.
                    return Some(unsafe { *perm_latin1_chars.add(usize::from(bytes[s])) });
                }
                return Some(crate::value::inner::pack_string_leaf(
                    StaticJsStrings::latin1_char(bytes[s]),
                ));
            }
            try_bump_alloc_latin1_string_cell(bump, n, |dst| {
                dst.copy_from_slice(&bytes[s..e]);
            })
        };
        if !skip_group0 {
            elem_raws[0] = bump_sub(start, end, bump)?;
        }
        for (i, cap) in caps.iter().copied().enumerate() {
            if let Some((cs, ce)) = cap {
                elem_raws[i + 1] = bump_sub(cs, ce, bump)?;
            }
        }

        // 2. Bump-allocate and initialize `ElementsCell` (all entries are HeapString/Static/Undef).
        let elems_addr = bump.cursor;
        bump.cursor = elems_addr + elems_bytes;
        let elems_base = ptr::with_exposed_provenance_mut::<u8>(elems_addr);
        #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
        // SAFETY: `[elems_addr, elems_addr + elems_bytes)` is freshly reserved 8B-aligned nursery
        // memory pre-validated against `bump.limit`; all element raw values hold no external RC.
        unsafe {
            elems_base.cast::<u64>().write(elements_shape_word());
            elems_base
                .add(ELEMENTS_CAPACITY_OFFSET)
                .cast::<u32>()
                .write(len as u32);
            elems_base
                .add(ELEMENTS_FLAGS_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(0));
            let dst = elems_base.add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
            for (i, &raw) in elem_raws.iter().take(len).enumerate() {
                dst.add(i).write(raw);
            }
        }
        let elems_raw = CellPtr::from_addr(elems_addr)?.to_raw_value()?;

        // 3. Bump-allocate and initialize 3-slot `SlotArrayCell`: `[index, input, undefined]`.
        let slots_addr = bump.cursor;
        bump.cursor = slots_addr + slots_bytes;
        let slots_base = ptr::with_exposed_provenance_mut::<u8>(slots_addr);
        let slots_cell = CellPtr::from_addr(slots_addr)?;
        let index_val = i32::try_from(start).map_or_else(
            |_| TracedValue::from_js_value(JsValue::from(start)),
            TracedValue::from_i32,
        );
        let (input_val, need_slots_fin) = if skip_group0 {
            (TracedValue::undefined(), false)
        } else if input_raw.tag() == ValueTag::HeapString {
            (TracedValue::clone_from_raw(input_raw), false)
        } else {
            let tv = TracedValue::clone_from_raw(input_raw);
            let fin = tv.needs_rc_finalizer();
            (tv, fin)
        };
        #[allow(clippy::cast_ptr_alignment)]
        // SAFETY: `[slots_addr, slots_addr + slots_bytes)` is freshly reserved 8B-aligned nursery
        // memory; finalizer is registered below whenever `input_val` carries an external RC leaf.
        unsafe {
            slots_base.cast::<u64>().write(slot_array_shape_word());
            slots_base
                .add(SLOT_ARRAY_CAPACITY_OFFSET)
                .cast::<u32>()
                .write(3u32);
            slots_base
                .add(SLOT_ARRAY_USED_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(3u32));
            let data = slots_base.add(SLOT_ARRAY_DATA_OFFSET).cast::<TracedValue>();
            data.add(0).write(index_val);
            data.add(1).write(input_val);
            data.add(2).write(TracedValue::undefined());
        }
        if need_slots_fin {
            register_cell_finalizer(slots_cell);
        }
        let slots_raw = slots_cell.to_raw_value()?;

        // 4. Bump-allocate and initialize 40B `ArrayObjectCell`.
        let arr_addr = bump.cursor;
        bump.cursor = arr_addr + array_bytes;
        debug_assert_eq!(bump.cursor - orig_cursor, total_bytes);
        let arr_base = ptr::with_exposed_provenance_mut::<u8>(arr_addr);
        #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
        // SAFETY: `[arr_addr, arr_addr + array_bytes)` is freshly reserved 8B-aligned nursery
        // memory; `match_shape` is a live shared `ShapeCell` and `slots_raw`/`elems_raw` are valid.
        unsafe {
            arr_base
                .cast::<CellHeader>()
                .write(CellHeader::from_heap_shape(match_shape));
            ObjectHeader::init_fields_raw(arr_base, slots_raw, elems_raw, ObjectFlags::EMPTY);
            arr_base
                .add(ARRAY_LENGTH_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(len as u32));
            arr_base
                .add(ARRAY_FLAGS_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(ARRAY_LENGTH_WRITABLE));
        }
        CellPtr::from_addr(arr_addr)
    }
}

enum PackedSlot {
    Value(JsValue),
    Cell(TempRoot),
}

impl PackedSlot {
    fn to_traced(&self) -> TracedValue {
        match self {
            Self::Value(v) => TracedValue::from_js_value(v.clone()),
            Self::Cell(root) => TracedValue::from_cell_ptr(root.cell_ptr()),
        }
    }
}

fn pack_template_values(
    shape_root: &TempRoot,
    storage: Vec<JsValue>,
    heap: &mut Heap,
) -> Vec<PackedSlot> {
    // SAFETY: `shape_root` keeps the template's `ShapeCell` live.
    let (prop_count, kinds): (usize, Vec<PropertyKind>) = {
        let sc = unsafe { ShapeCell::from_cell(shape_root.cell_ptr()) };
        let count = sc.property_count();
        if count == 0 {
            return Vec::new();
        }
        let desc = borrow_descriptors(sc.descriptors_ptr().expect("shared template descriptors"));
        let entries = desc.snapshot_prefix(count);
        (
            count as usize,
            entries.into_iter().map(|e| e.details.kind).collect(),
        )
    };
    let mut iter = storage.into_iter();
    let mut out = Vec::with_capacity(prop_count);
    for kind in kinds {
        match kind {
            PropertyKind::Data => {
                let v = iter.next().unwrap_or_else(JsValue::undefined);
                out.push(PackedSlot::Value(v));
            }
            PropertyKind::Accessor => {
                let get = iter.next().unwrap_or_else(JsValue::undefined);
                let set = iter.next().unwrap_or_else(JsValue::undefined);
                let pair = AccessorPair::alloc_in(get, set, heap);
                out.push(PackedSlot::Cell(TempRoot::new(pair)));
            }
        }
    }
    debug_assert!(iter.next().is_none());
    out
}

//! Core JIT v2 object heap cells (`OrdinaryObjectCell` 64B, `ArrayObjectCell` 40B,
//! `NativeObjectCell` 56B) and auxiliary property/private-element storage cells.
//!
//! All JavaScript objects in the engine share exactly three GC [`CellKind`]s:
//! - [`ORDINARY_OBJECT_CELL_KIND`]: fixed 64B [`OrdinaryObjectCell`] (`ObjectHeader` + 4 inline
//!   `TracedValue` slots, no vtable word).
//! - [`ARRAY_OBJECT_CELL_KIND`]: fixed 40B [`ArrayObjectCell`] (`ObjectHeader` + inline `length`
//!   + `array_flags`, 0 inline property slots).
//! - [`NATIVE_OBJECT_CELL_KIND`]: fixed 56B non-generic [`NativeObjectCell`] (`ObjectHeader` +
//!   `vtable` + `Box<dyn NativeCellData>`).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::{Any, TypeId};
use core::cell::{Cell, RefCell};
use core::mem::{align_of, offset_of, size_of};
use core::ptr;

use boa_heap::{
    CELL_ALIGN, CellKind, CellPtr, CellRef, Heap, RawValue, SizeRule, Trace, Visitor,
    cell_prefix_ref, managed_payload_ref, mark_dirty_cell,
};
use boa_jit_abi::{
    ARRAY_FLAGS_OFFSET, ARRAY_LENGTH_OFFSET, INOBJECT_SLOTS_OFFSET, InstanceType,
    OBJECT_HEADER_SIZE, ObjectFlags,
};
use rustc_hash::{FxBuildHasher, FxHashMap};
use thin_vec::ThinVec;

use crate::builtins::{Array, OrdinaryObject, array::ARRAY_EXOTIC_INTERNAL_METHODS};
use crate::heap::{HeapRefCell, HeapVal, TracedValue};
use crate::property::PropertyKey;
use crate::{JsString, JsValue};

use super::header::ObjectHeader;
use super::internal_methods::{
    InternalObjectMethods, ORDINARY_INTERNAL_METHODS,
    immutable_prototype::IMMUTABLE_PROTOTYPE_EXOTIC_INTERNAL_METHODS,
};
use super::shape::slot::{Slot, SlotAttributes};
use super::shape::v2::ShapeCell;
use super::{
    BorrowError, BorrowMutError, NativeObject, PrivateName, Ref, RefMut, StoredPrivateElement,
};

/// Number of inline property slots embedded inside every 64B [`OrdinaryObjectCell`].
pub(crate) const ORDINARY_INOBJECT_SLOTS: usize = 4;
/// Word offset (`32 / 8`) of the first inline slot in [`OrdinaryObjectCell`].
pub(crate) const ORDINARY_INOBJECT_START_WORDS: u16 = 4;
/// Word size (`40 / 8`) of [`ArrayObjectCell`] (0 inline property slots).
pub(crate) const ARRAY_INOBJECT_START_WORDS: u16 = 5;
/// Word size (`56 / 8`) of [`NativeObjectCell`] (0 inline slots).
pub(crate) const NATIVE_INOBJECT_START_WORDS: u16 = 7;

/// Bit 0 of `ArrayObjectCell::array_flags`: `length` property is writable (default `1`).
pub(crate) const ARRAY_LENGTH_WRITABLE: u32 = 1 << 0;

/// 64-byte (single cache line) heap cell for all ordinary JavaScript objects.
#[repr(C)]
pub(crate) struct OrdinaryObjectCell {
    pub(crate) header: ObjectHeader,
    pub(crate) inobject: [TracedValue; ORDINARY_INOBJECT_SLOTS],
}

/// 40-byte heap cell for all JavaScript `Array` objects (including `Array.prototype`).
#[repr(C)]
pub(crate) struct ArrayObjectCell {
    pub(crate) header: ObjectHeader,
    pub(crate) length: Cell<u32>,
    pub(crate) array_flags: Cell<u32>,
}

/// Zero-overhead wrapper carrying a ZST `unit` field so erased mutable borrows need no `unsafe`.
struct NativeSlot<T: NativeObject> {
    unit: (),
    inner: T,
}

impl<T: NativeObject> Trace for NativeSlot<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        self.inner.trace(visitor);
    }
}

/// Type-erased native payload held behind a single off-heap `Box` inside [`NativeObjectCell`].
pub(crate) trait NativeCellData: Trace {
    fn data_type_id(&self) -> TypeId;
    fn data_type_name(&self) -> &'static str;
    fn as_any_refcell(&self) -> &dyn Any;
    fn try_borrow_unit(&self) -> Result<Ref<'_, ()>, BorrowError>;
    fn try_borrow_mut_unit(&self) -> Result<RefMut<'_, ()>, BorrowMutError>;
}

struct NativeBox<T: NativeObject>(HeapRefCell<NativeSlot<T>>);

impl<T: NativeObject> Trace for NativeBox<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        self.0.trace(visitor);
    }
}

impl<T: NativeObject> NativeCellData for NativeBox<T> {
    #[inline]
    fn data_type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }

    #[inline]
    fn data_type_name(&self) -> &'static str {
        core::any::type_name::<T>()
    }

    #[inline]
    fn as_any_refcell(&self) -> &dyn Any {
        &self.0
    }

    #[inline]
    fn try_borrow_unit(&self) -> Result<Ref<'_, ()>, BorrowError> {
        self.0.try_borrow().map(|r| Ref::map(r, |slot| &slot.unit))
    }

    #[inline]
    fn try_borrow_mut_unit(&self) -> Result<RefMut<'_, ()>, BorrowMutError> {
        self.0
            .try_borrow_mut()
            .map(|r| RefMut::map(r, |slot| &mut slot.unit))
    }
}

/// 56-byte fixed non-generic heap cell for all builtin, exotic, and host native objects.
#[repr(C)]
pub(crate) struct NativeObjectCell {
    pub(crate) header: ObjectHeader,
    pub(crate) vtable: &'static InternalObjectMethods,
    pub(crate) data: Box<dyn NativeCellData>,
}

const _: () = {
    assert!(size_of::<OrdinaryObjectCell>() == 64);
    assert!(align_of::<OrdinaryObjectCell>() == CELL_ALIGN);
    assert!(offset_of!(OrdinaryObjectCell, header) == 0);
    assert!(offset_of!(OrdinaryObjectCell, inobject) == OBJECT_HEADER_SIZE);
    assert!(INOBJECT_SLOTS_OFFSET == OBJECT_HEADER_SIZE);

    assert!(size_of::<ArrayObjectCell>() == 40);
    assert!(align_of::<ArrayObjectCell>() == CELL_ALIGN);
    assert!(offset_of!(ArrayObjectCell, header) == 0);
    assert!(offset_of!(ArrayObjectCell, length) == ARRAY_LENGTH_OFFSET);
    assert!(offset_of!(ArrayObjectCell, array_flags) == ARRAY_FLAGS_OFFSET);

    assert!(size_of::<NativeObjectCell>() == 56);
    assert!(align_of::<NativeObjectCell>() == CELL_ALIGN);
    assert!(offset_of!(NativeObjectCell, header) == 0);
};

fn trace_array_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `ArrayObjectCell`.
    let obj = unsafe { cell_prefix_ref::<ArrayObjectCell>(cell.cell_ptr()) };
    obj.header.trace(visitor);
}

/// Static [`CellKind`] for all 40B JavaScript `Array` objects.
pub(crate) static ARRAY_OBJECT_CELL_KIND: CellKind = CellKind {
    name: "ArrayObjectCell",
    size: SizeRule::Fixed(size_of::<ArrayObjectCell>()),
    trace: trace_array_object_cell,
    finalize: None,
    type_id: TypeId::of::<ArrayObjectCell>,
};

fn trace_ordinary_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `OrdinaryObjectCell`.
    let obj = unsafe { cell_prefix_ref::<OrdinaryObjectCell>(cell.cell_ptr()) };
    obj.header.trace(visitor);
    for slot in &obj.inobject {
        slot.trace(visitor);
    }
}

fn finalize_ordinary_object_cell(cell: CellRef<'_>) {
    // SAFETY: Invoked at most once on a dead/tearing-down `OrdinaryObjectCell` before sweep.
    let obj = unsafe { cell_prefix_ref::<OrdinaryObjectCell>(cell.cell_ptr()) };
    for slot in &obj.inobject {
        slot.clear();
    }
}

/// Static [`CellKind`] for all 64B ordinary JS objects.
pub(crate) static ORDINARY_OBJECT_CELL_KIND: CellKind = CellKind {
    name: "OrdinaryObjectCell",
    size: SizeRule::Fixed(size_of::<OrdinaryObjectCell>()),
    trace: trace_ordinary_object_cell,
    finalize: Some(finalize_ordinary_object_cell),
    type_id: TypeId::of::<OrdinaryObjectCell>,
};

fn trace_native_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `NativeObjectCell`.
    let obj = unsafe { cell_prefix_ref::<NativeObjectCell>(cell.cell_ptr()) };
    obj.header.trace(visitor);
    obj.data.trace(visitor);
}

fn finalize_native_object_cell(cell: CellRef<'_>) {
    let base = cell.as_ptr();
    // SAFETY: Invoked at most once on a dead/tearing-down `NativeObjectCell` before sweep;
    // drops the off-heap `Box<dyn NativeCellData>` at its verified field offset.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        let data_ptr = base
            .add(offset_of!(NativeObjectCell, data))
            .cast_mut()
            .cast::<Box<dyn NativeCellData>>();
        ptr::drop_in_place(data_ptr);
    }
}

/// Static [`CellKind`] for all 56B non-generic native/builtin/host JS objects.
pub(crate) static NATIVE_OBJECT_CELL_KIND: CellKind = CellKind {
    name: "NativeObjectCell",
    size: SizeRule::Fixed(size_of::<NativeObjectCell>()),
    trace: trace_native_object_cell,
    finalize: Some(finalize_native_object_cell),
    type_id: TypeId::of::<NativeObjectCell>,
};

/// Immutable `(get, set)` pair stored in a single property slot (`1 property = 1 slot`).
#[derive(Debug, Trace)]
pub(crate) struct AccessorPair {
    pub(crate) get: HeapVal,
    pub(crate) set: HeapVal,
}

impl AccessorPair {
    #[inline]
    #[must_use]
    pub(crate) fn alloc_in(get: JsValue, set: JsValue, heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self {
            get: HeapVal::from_js_value(get),
            set: HeapVal::from_js_value(set),
        })
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<AccessorPair>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}

/// Entry stored inside a transitional [`DictProperties`] table.
#[derive(Debug, Trace)]
pub(crate) struct DictEntry {
    #[boa_heap(ignore)]
    pub(crate) key: PropertyKey,
    #[boa_heap(ignore)]
    pub(crate) attributes: SlotAttributes,
    pub(crate) value: TracedValue,
}

/// Insertion-ordered hash table backing dictionary-mode named properties (replaced in J3-C).
#[derive(Debug, Default, Trace)]
pub(crate) struct DictPropertiesInner {
    pub(crate) entries: Vec<DictEntry>,
    #[boa_heap(ignore)]
    pub(crate) map: FxHashMap<PropertyKey, u32>,
    #[boa_heap(ignore)]
    pub(crate) version: u32,
}

/// Heap-managed dictionary property container (`ManagedCell<DictProperties>`).
#[derive(Debug, Default, Trace)]
pub(crate) struct DictProperties(pub(crate) HeapRefCell<DictPropertiesInner>);

impl DictProperties {
    #[must_use]
    pub(crate) fn alloc_in(entries: Vec<DictEntry>, heap: &mut Heap) -> CellPtr {
        let mut map = FxHashMap::with_capacity_and_hasher(entries.len(), FxBuildHasher);
        for (idx, entry) in entries.iter().enumerate() {
            let idx_u32 = u32::try_from(idx).expect("dictionary property count fits in u32");
            map.insert(entry.key.clone(), idx_u32);
        }
        let version = u32::try_from(entries.len()).unwrap_or(u32::MAX);
        heap.alloc_managed_raw(Self(HeapRefCell::new(DictPropertiesInner {
            entries,
            map,
            version,
        })))
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<DictProperties>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }

    #[inline]
    #[must_use]
    pub(crate) fn lookup(cell: CellPtr, key: &PropertyKey) -> Option<Slot> {
        let inner = Self::from_cell(cell).0.borrow();
        let &idx = inner.map.get(key)?;
        Some(Slot {
            index: idx,
            attributes: inner.entries[idx as usize].attributes,
        })
    }

    #[must_use]
    pub(crate) fn keys(cell: CellPtr) -> Vec<PropertyKey> {
        let inner = Self::from_cell(cell).0.borrow();
        inner
            .entries
            .iter()
            .map(|e| &e.key)
            .filter(|k| matches!(k, PropertyKey::String(_)))
            .chain(
                inner
                    .entries
                    .iter()
                    .map(|e| &e.key)
                    .filter(|k| matches!(k, PropertyKey::Symbol(_))),
            )
            .cloned()
            .collect()
    }

    pub(crate) fn collect_enumerable_string_keys(cell: CellPtr, out: &mut Vec<JsString>) {
        let inner = Self::from_cell(cell).0.borrow();
        for entry in &inner.entries {
            if entry.attributes.contains(SlotAttributes::ENUMERABLE)
                && let PropertyKey::String(s) = &entry.key
            {
                out.push(s.clone());
            }
        }
    }

    #[must_use]
    pub(crate) fn has_enumerable_string_key(cell: CellPtr) -> bool {
        let inner = Self::from_cell(cell).0.borrow();
        inner.entries.iter().any(|entry| {
            entry.attributes.contains(SlotAttributes::ENUMERABLE)
                && matches!(entry.key, PropertyKey::String(_))
        })
    }

    #[inline]
    #[must_use]
    pub(crate) fn len(cell: CellPtr) -> usize {
        Self::from_cell(cell).0.borrow().entries.len()
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_entry(cell: CellPtr, idx: usize) -> Option<(SlotAttributes, TracedValue)> {
        let inner = Self::from_cell(cell).0.borrow();
        let entry = inner.entries.get(idx)?;
        Some((entry.attributes, entry.value.clone()))
    }

    #[inline]
    pub(crate) fn set_value(cell: CellPtr, idx: usize, val: TracedValue) -> bool {
        let is_obj = val.is_object();
        let mut inner = Self::from_cell(cell).0.borrow_mut();
        let Some(entry) = inner.entries.get_mut(idx) else {
            return false;
        };
        drop(entry.value.replace(val));
        drop(inner);
        if is_obj {
            mark_dirty_cell(cell);
        }
        true
    }

    /// Inserts or updates a property in place. Returns `(slot_index, existed, attrs_changed)`.
    pub(crate) fn insert_or_update(
        cell: CellPtr,
        key: PropertyKey,
        attributes: SlotAttributes,
        value: TracedValue,
    ) -> (u32, bool, bool) {
        let is_obj = value.is_object();
        let mut inner = Self::from_cell(cell).0.borrow_mut();
        let result = if let Some(&idx) = inner.map.get(&key) {
            let entry = &mut inner.entries[idx as usize];
            let attrs_changed = entry.attributes != attributes;
            entry.attributes = attributes;
            drop(entry.value.replace(value));
            if attrs_changed {
                inner.version = inner.version.wrapping_add(1);
            }
            (idx, true, attrs_changed)
        } else {
            let idx = u32::try_from(inner.entries.len()).expect("dictionary slot fits in u32");
            inner.map.insert(key.clone(), idx);
            inner.entries.push(DictEntry {
                key,
                attributes,
                value,
            });
            inner.version = inner.version.wrapping_add(1);
            (idx, false, false)
        };
        drop(inner);
        if is_obj {
            mark_dirty_cell(cell);
        }
        result
    }

    pub(crate) fn remove(cell: CellPtr, key: &PropertyKey) -> bool {
        let mut inner = Self::from_cell(cell).0.borrow_mut();
        let Some(idx) = inner.map.remove(key) else {
            return false;
        };
        let idx_usize = idx as usize;
        inner.entries.remove(idx_usize);
        for new_idx in idx_usize..inner.entries.len() {
            let k = inner.entries[new_idx].key.clone();
            if let Some(slot) = inner.map.get_mut(&k) {
                *slot = u32::try_from(new_idx).expect("dictionary index fits in u32");
            }
        }
        inner.version = inner.version.wrapping_add(1);
        drop(inner);
        mark_dirty_cell(cell);
        true
    }
}

/// Heap cell storing an object's `[[PrivateElements]]` inside `Context::private_elements`.
#[derive(Debug, Default, Trace)]
pub(crate) struct PrivateElementsCell(
    pub(crate) HeapRefCell<ThinVec<(PrivateName, StoredPrivateElement)>>,
);

impl PrivateElementsCell {
    #[inline]
    #[must_use]
    pub(crate) fn alloc_in(
        list: ThinVec<(PrivateName, StoredPrivateElement)>,
        heap: &mut Heap,
    ) -> CellPtr {
        heap.alloc_managed_raw(Self(HeapRefCell::new(list)))
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<PrivateElementsCell>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}

// ---- Core cell accessors and constructors ----

#[inline]
#[must_use]
pub(crate) fn cell_header<'a>(cell: CellPtr) -> &'a ObjectHeader {
    // SAFETY: Every JS object cell begins with an initialized `ObjectHeader` and stays immobile
    // for `'a` while no GC runs.
    unsafe { ObjectHeader::from_cell(cell) }
}

#[inline]
#[must_use]
pub(crate) fn cell_shape_ptr(cell: CellPtr) -> CellPtr {
    cell_header(cell).shape_ptr()
}

#[inline]
#[must_use]
pub(crate) fn cell_is_ordinary(cell: CellPtr) -> bool {
    let shape_ptr = cell_shape_ptr(cell);
    // SAFETY: `shape_ptr` is a live `ShapeCell` on the mutator thread.
    let shape = unsafe { ShapeCell::from_cell(shape_ptr) };
    ptr::eq(shape.instance_kind, &raw const ORDINARY_OBJECT_CELL_KIND)
}

#[inline]
#[must_use]
pub(crate) fn cell_is_array(cell: CellPtr) -> bool {
    let shape_ptr = cell_shape_ptr(cell);
    // SAFETY: `shape_ptr` is a live `ShapeCell` on the mutator thread.
    let shape = unsafe { ShapeCell::from_cell(shape_ptr) };
    let is_arr = shape.instance_type == InstanceType::Array;
    debug_assert_eq!(
        is_arr,
        ptr::eq(shape.instance_kind, &raw const ARRAY_OBJECT_CELL_KIND)
    );
    is_arr
}

#[inline]
#[must_use]
pub(crate) fn cell_uses_header_borrow(cell: CellPtr) -> bool {
    let shape_ptr = cell_shape_ptr(cell);
    // SAFETY: `shape_ptr` is a live `ShapeCell` on the mutator thread.
    let shape = unsafe { ShapeCell::from_cell(shape_ptr) };
    !ptr::eq(shape.instance_kind, &raw const NATIVE_OBJECT_CELL_KIND)
}

#[inline]
fn cell_ordinary_ref<'a>(cell: CellPtr) -> &'a OrdinaryObjectCell {
    debug_assert!(cell_is_ordinary(cell));
    // SAFETY: Verified `OrdinaryObjectCell` via its `ShapeCell::instance_kind`.
    unsafe { cell_prefix_ref::<OrdinaryObjectCell>(cell) }
}

#[inline]
fn cell_array_ref<'a>(cell: CellPtr) -> &'a ArrayObjectCell {
    debug_assert!(cell_is_array(cell));
    // SAFETY: Verified `ArrayObjectCell` via its `ShapeCell::instance_type`.
    unsafe { cell_prefix_ref::<ArrayObjectCell>(cell) }
}

#[inline]
fn cell_native_ref<'a>(cell: CellPtr) -> &'a NativeObjectCell {
    debug_assert!(!cell_uses_header_borrow(cell));
    // SAFETY: Verified `NativeObjectCell` via its `ShapeCell::instance_kind`.
    unsafe { cell_prefix_ref::<NativeObjectCell>(cell) }
}

#[inline]
#[must_use]
pub(crate) fn cell_array_length(cell: CellPtr) -> u32 {
    cell_array_ref(cell).length.get()
}

#[inline]
pub(crate) fn cell_set_array_length(cell: CellPtr, len: u32) {
    cell_array_ref(cell).length.set(len);
}

#[inline]
#[must_use]
pub(crate) fn cell_array_length_writable(cell: CellPtr) -> bool {
    (cell_array_ref(cell).array_flags.get() & ARRAY_LENGTH_WRITABLE) != 0
}

#[inline]
pub(crate) fn cell_set_array_length_writable(cell: CellPtr, writable: bool) {
    let flags = &cell_array_ref(cell).array_flags;
    let cur = flags.get();
    if writable {
        flags.set(cur | ARRAY_LENGTH_WRITABLE);
    } else {
        flags.set(cur & !ARRAY_LENGTH_WRITABLE);
    }
}

#[inline]
#[must_use]
pub(crate) fn cell_vtable(cell: CellPtr) -> &'static InternalObjectMethods {
    if cell_is_ordinary(cell) {
        if cell_header(cell).is_immutable_proto() {
            &IMMUTABLE_PROTOTYPE_EXOTIC_INTERNAL_METHODS
        } else {
            &ORDINARY_INTERNAL_METHODS
        }
    } else if cell_is_array(cell) {
        &ARRAY_EXOTIC_INTERNAL_METHODS
    } else {
        cell_native_ref(cell).vtable
    }
}

#[inline]
#[must_use]
pub(crate) fn cell_type_name(cell: CellPtr) -> &'static str {
    if cell_is_ordinary(cell) {
        core::any::type_name::<OrdinaryObject>()
    } else if cell_is_array(cell) {
        core::any::type_name::<Array>()
    } else {
        cell_native_ref(cell).data.data_type_name()
    }
}

#[inline]
#[must_use]
pub(crate) fn cell_get_inobject(cell: CellPtr, idx: usize) -> TracedValue {
    cell_ordinary_ref(cell).inobject[idx].clone()
}

#[inline]
pub(crate) fn cell_set_inobject(cell: CellPtr, idx: usize, val: TracedValue) {
    let is_obj = val.is_object();
    drop(cell_ordinary_ref(cell).inobject[idx].replace(val));
    if is_obj {
        mark_dirty_cell(cell);
    }
}

#[inline]
pub(crate) fn cell_clear_inobject(cell: CellPtr) {
    let obj = cell_ordinary_ref(cell);
    for slot in &obj.inobject {
        slot.clear();
    }
}

/// Allocates a 64B [`OrdinaryObjectCell`] with empty `slots`/`elements` (`RawValue::NULL`) and
/// 4 `undefined` inline slots.
#[must_use]
pub(crate) fn alloc_ordinary_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    heap: &mut Heap,
) -> CellPtr {
    // SAFETY: `shape` is a live `ShapeCell` whose `instance_kind` is `ORDINARY_OBJECT_CELL_KIND`.
    debug_assert!(ptr::eq(
        unsafe { ShapeCell::from_cell(shape) }.instance_kind,
        &raw const ORDINARY_OBJECT_CELL_KIND,
    ));
    heap.alloc_heap_shaped_raw(shape, size_of::<OrdinaryObjectCell>(), |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 64 bytes (`ObjectHeader` + 4 slots).
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            let inobj = base.add(INOBJECT_SLOTS_OFFSET).cast::<TracedValue>();
            for i in 0..ORDINARY_INOBJECT_SLOTS {
                inobj.add(i).write(TracedValue::undefined());
            }
        }
    })
}

/// Allocates a 40B [`ArrayObjectCell`] with inline `length`, writable `length` flag, and empty
/// `slots`/`elements` (`RawValue::NULL`).
#[must_use]
pub(crate) fn alloc_array_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    length: u32,
    heap: &mut Heap,
) -> CellPtr {
    // SAFETY: `shape` is a live `ShapeCell` whose `instance_kind` is `ARRAY_OBJECT_CELL_KIND`.
    debug_assert!(ptr::eq(
        unsafe { ShapeCell::from_cell(shape) }.instance_kind,
        &raw const ARRAY_OBJECT_CELL_KIND,
    ));
    heap.alloc_heap_shaped_raw(shape, size_of::<ArrayObjectCell>(), |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 40 bytes at verified ABI offsets.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            base.add(ARRAY_LENGTH_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(length));
            base.add(ARRAY_FLAGS_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(ARRAY_LENGTH_WRITABLE));
        }
    })
}

/// Allocates a 56B non-generic [`NativeObjectCell`] with empty `slots`/`elements` (`RawValue::NULL`).
#[must_use]
pub(crate) fn alloc_native_cell_in<T: NativeObject>(
    shape: CellPtr,
    flags: ObjectFlags,
    vtable: &'static InternalObjectMethods,
    data: T,
    heap: &mut Heap,
) -> CellPtr {
    // SAFETY: `shape` is a live `ShapeCell` whose `instance_kind` is `NATIVE_OBJECT_CELL_KIND`.
    debug_assert!(ptr::eq(
        unsafe { ShapeCell::from_cell(shape) }.instance_kind,
        &raw const NATIVE_OBJECT_CELL_KIND,
    ));
    let boxed: Box<dyn NativeCellData> = Box::new(NativeBox(HeapRefCell::new(NativeSlot {
        unit: (),
        inner: data,
    })));
    heap.alloc_heap_shaped_raw(shape, size_of::<NativeObjectCell>(), |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 56 bytes at verified field offsets.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            base.add(offset_of!(NativeObjectCell, vtable))
                .cast::<&'static InternalObjectMethods>()
                .write(vtable);
            base.add(offset_of!(NativeObjectCell, data))
                .cast::<Box<dyn NativeCellData>>()
                .write(boxed);
        }
    })
}

// ---- Dynamic type checks and downcasting ----

thread_local! {
    /// Per-thread ZST `RefCell<OrdinaryObject>` pool so `downcast_ref/mut::<OrdinaryObject>`
    /// returns standard `Ref`/`RefMut` without `unsafe impl Sync` or extra bytes on 64B cells.
    static ORDINARY_ZST_POOL: &'static [RefCell<OrdinaryObject>; 16] =
        Box::leak(Box::new(core::array::from_fn(|_| RefCell::new(OrdinaryObject))));

    /// Per-thread ZST `RefCell<Array>` pool for compatibility `downcast_ref/mut::<Array>` calls.
    static ARRAY_ZST_POOL: &'static [RefCell<Array>; 16] =
        Box::leak(Box::new(core::array::from_fn(|_| RefCell::new(Array))));
}

#[inline]
#[must_use]
pub(crate) fn cell_is<U: NativeObject>(cell: CellPtr) -> bool {
    if cell_is_ordinary(cell) {
        TypeId::of::<U>() == TypeId::of::<OrdinaryObject>()
    } else if cell_is_array(cell) {
        TypeId::of::<U>() == TypeId::of::<Array>()
    } else {
        cell_native_ref(cell).data.data_type_id() == TypeId::of::<U>()
    }
}

#[inline]
fn borrow_zst_ref<'a, Z: NativeObject, U: NativeObject>(
    pool: &'static [RefCell<Z>; 16],
    header: &ObjectHeader,
    fallible: bool,
) -> Option<Ref<'a, U>> {
    if header.is_mutably_borrowed() {
        assert!(fallible, "Object already mutably borrowed");
        return None;
    }
    let r = pool.iter().find_map(|slot| slot.try_borrow().ok())?;
    Some(Ref::map(r, |v| {
        let any: &dyn Any = v;
        any.downcast_ref::<U>()
            .expect("TypeId verified for ZST cell payload")
    }))
}

#[inline]
fn borrow_zst_mut<'a, Z: NativeObject, U: NativeObject>(
    pool: &'static [RefCell<Z>; 16],
    cell: CellPtr,
    header: &ObjectHeader,
    fallible: bool,
) -> Option<RefMut<'a, U>> {
    if header.is_borrowed() {
        assert!(fallible, "Object already borrowed");
        return None;
    }
    let guard = pool.iter().find_map(|slot| slot.try_borrow_mut().ok())?;
    mark_dirty_cell(cell);
    Some(RefMut::map(guard, |v| {
        let any: &mut dyn Any = v;
        any.downcast_mut::<U>()
            .expect("TypeId verified for ZST cell payload")
    }))
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    if cell_is_ordinary(cell) {
        return (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>()).then(|| {
            let pool = ORDINARY_ZST_POOL.with(|p| *p);
            borrow_zst_ref::<OrdinaryObject, U>(pool, cell_header(cell), false)
        })?;
    }
    if cell_is_array(cell) {
        return (TypeId::of::<U>() == TypeId::of::<Array>()).then(|| {
            let pool = ARRAY_ZST_POOL.with(|p| *p);
            borrow_zst_ref::<Array, U>(pool, cell_header(cell), false)
        })?;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
    Some(Ref::map(rc.borrow(), |slot| &slot.inner))
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    if cell_is_ordinary(cell) {
        return (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>()).then(|| {
            let pool = ORDINARY_ZST_POOL.with(|p| *p);
            borrow_zst_mut::<OrdinaryObject, U>(pool, cell, cell_header(cell), false)
        })?;
    }
    if cell_is_array(cell) {
        return (TypeId::of::<U>() == TypeId::of::<Array>()).then(|| {
            let pool = ARRAY_ZST_POOL.with(|p| *p);
            borrow_zst_mut::<Array, U>(pool, cell, cell_header(cell), false)
        })?;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
    let guard = RefMut::map(rc.borrow_mut(), |slot| &mut slot.inner);
    mark_dirty_cell(cell);
    Some(guard)
}

#[inline]
pub(crate) fn cell_try_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    if cell_is_ordinary(cell) {
        return (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>()).then(|| {
            let pool = ORDINARY_ZST_POOL.with(|p| *p);
            borrow_zst_ref::<OrdinaryObject, U>(pool, cell_header(cell), true)
        })?;
    }
    if cell_is_array(cell) {
        return (TypeId::of::<U>() == TypeId::of::<Array>()).then(|| {
            let pool = ARRAY_ZST_POOL.with(|p| *p);
            borrow_zst_ref::<Array, U>(pool, cell_header(cell), true)
        })?;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
    rc.try_borrow()
        .ok()
        .map(|r| Ref::map(r, |slot| &slot.inner))
}

#[cfg(feature = "jit")]
#[inline]
pub(crate) fn cell_try_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    if cell_is_ordinary(cell) {
        return (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>()).then(|| {
            let pool = ORDINARY_ZST_POOL.with(|p| *p);
            borrow_zst_mut::<OrdinaryObject, U>(pool, cell, cell_header(cell), true)
        })?;
    }
    if cell_is_array(cell) {
        return (TypeId::of::<U>() == TypeId::of::<Array>()).then(|| {
            let pool = ARRAY_ZST_POOL.with(|p| *p);
            borrow_zst_mut::<Array, U>(pool, cell, cell_header(cell), true)
        })?;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
    let guard = rc
        .try_borrow_mut()
        .ok()
        .map(|r| RefMut::map(r, |slot| &mut slot.inner))?;
    mark_dirty_cell(cell);
    Some(guard)
}

#[inline]
pub(crate) fn cell_borrow_native_unit<'a>(cell: CellPtr) -> Result<Ref<'a, ()>, BorrowError> {
    cell_native_ref(cell).data.try_borrow_unit()
}

#[inline]
pub(crate) fn cell_borrow_native_mut_unit<'a>(
    cell: CellPtr,
) -> Result<RefMut<'a, ()>, BorrowMutError> {
    let guard = cell_native_ref(cell).data.try_borrow_mut_unit()?;
    mark_dirty_cell(cell);
    Ok(guard)
}

#[inline]
pub(crate) fn cell_borrow_native_typed<'a, T: NativeObject>(
    cell: CellPtr,
) -> Result<Ref<'a, T>, BorrowError> {
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<T>>>()
        .expect("typed JsObject<T> must match NativeObjectCell payload");
    rc.try_borrow().map(|r| Ref::map(r, |slot| &slot.inner))
}

#[inline]
pub(crate) fn cell_borrow_native_mut_typed<'a, T: NativeObject>(
    cell: CellPtr,
) -> Result<RefMut<'a, T>, BorrowMutError> {
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<T>>>()
        .expect("typed JsObject<T> must match NativeObjectCell payload");
    let guard = rc
        .try_borrow_mut()
        .map(|r| RefMut::map(r, |slot| &mut slot.inner))?;
    mark_dirty_cell(cell);
    Ok(guard)
}

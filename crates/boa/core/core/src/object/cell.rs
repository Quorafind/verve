//! Core JIT v2 object heap cells (`OrdinaryObjectCell`, `ArrayObjectCell` 40B,
//! `ArrayBufferObjectCell`, `TypedArrayObjectCell` 64B, `DataViewObjectCell` 64B,
//! `NativeObjectCell` 56B) and auxiliary property/private-element storage cells.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::{Any, TypeId};
use core::cell::{Cell, RefCell};
use core::mem::{align_of, offset_of, size_of};
use core::ptr;

use boa_heap::{
    CELL_ALIGN, CellKind, CellPtr, CellRef, Heap, RawValue, SizeRule, Trace, Visitor,
    cell_prefix_ref, cell_ptr_from_raw_value, managed_payload_ref, mark_dirty_cell,
    raw_value_slot_ref, register_cell_finalizer,
};
use boa_jit_abi::{
    ARRAY_BUFFER_BYTE_LENGTH_OFFSET, ARRAY_BUFFER_DATA_OFFSET, ARRAY_BUFFER_FLAGS_OFFSET,
    ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET, ARRAY_FLAGS_OFFSET, ARRAY_LENGTH_OFFSET,
    DATA_VIEW_BUFFER_OFFSET, DATA_VIEW_BYTE_LENGTH_OFFSET, DATA_VIEW_BYTE_OFFSET_OFFSET,
    DATA_VIEW_FLAG_AUTO_LENGTH, DATA_VIEW_FLAG_SHARED_BUFFER, DATA_VIEW_FLAGS_OFFSET,
    FUNCTION_CONTEXT_OFFSET, FUNCTION_ENTRY_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    FUNCTION_FLAT_PREFIX_SIZE, FUNCTION_HOME_OBJECT_OFFSET, FUNCTION_INITIAL_SHAPE_OFFSET,
    FUNCTION_SFI_OFFSET, INOBJECT_SLOTS_OFFSET, InstanceType, OBJECT_HEADER_SIZE, ObjectFlags,
    SfiFlags, TYPED_ARRAY_ARRAY_LENGTH_OFFSET, TYPED_ARRAY_BUFFER_OFFSET,
    TYPED_ARRAY_BYTE_OFFSET_OFFSET, TYPED_ARRAY_FLAG_AUTO_LENGTH, TYPED_ARRAY_FLAG_SHARED_BUFFER,
    TYPED_ARRAY_FLAGS_OFFSET, TYPED_ARRAY_KIND_OFFSET,
};
use thin_vec::ThinVec;

use crate::JsValue;
use crate::builtins::{
    Array, DataView, OrdinaryObject,
    array::ARRAY_EXOTIC_INTERNAL_METHODS,
    array_buffer::{ArrayBuffer, BufferObject, SharedArrayBuffer},
    function::{CONSTRUCTOR_INTERNAL_METHODS, FUNCTION_INTERNAL_METHODS, OrdinaryFunction},
    map::{MapIterator, map_iterator::RawMapStep, ordered_map::OrderedMap},
    typed_array::{TypedArray, TypedArrayKind, object::TYPED_ARRAY_EXOTIC_INTERNAL_METHODS},
};
use crate::heap::{HeapRefCell, HeapVal, TracedValue};
use crate::vm::{CodeBlock, SharedFunctionInfo};

use super::header::ObjectHeader;
use super::internal_methods::{
    InternalObjectMethods, ORDINARY_INTERNAL_METHODS,
    immutable_prototype::IMMUTABLE_PROTOTYPE_EXOTIC_INTERNAL_METHODS,
};
use super::shape::v2::{ShapeCell, TempRoot};
use super::{
    BorrowError, BorrowMutError, JsObject, NativeObject, PrivateName, Ref, RefMut,
    StoredPrivateElement, cell_to_js_object,
};

/// Default number of inline property slots embedded inside a plain [`OrdinaryObjectCell`].
pub const ORDINARY_INOBJECT_SLOTS: usize = 4;
/// Word offset (`32 / 8`) of the first inline slot in [`OrdinaryObjectCell`].
pub const ORDINARY_INOBJECT_START_WORDS: u16 = 4;
/// Word size (`40 / 8`) of [`ArrayObjectCell`] (0 inline property slots).
pub const ARRAY_INOBJECT_START_WORDS: u16 = 5;
/// Word size of [`ArrayBufferObjectCell`] (0 inline property slots).
pub const ARRAY_BUFFER_INOBJECT_START_WORDS: u16 =
    (size_of::<ArrayBufferObjectCell>() / CELL_ALIGN) as u16;
/// Word size (`64 / 8`) of [`TypedArrayObjectCell`] (0 inline property slots).
pub const TYPED_ARRAY_INOBJECT_START_WORDS: u16 = 8;
/// Word size (`64 / 8`) of [`DataViewObjectCell`] (0 inline property slots).
pub const DATA_VIEW_INOBJECT_START_WORDS: u16 = 8;
/// Word size of [`FunctionObjectCell`] (0 inline property slots).
pub const FUNCTION_INOBJECT_START_WORDS: u16 =
    (size_of::<FunctionObjectCell>() / CELL_ALIGN) as u16;
/// Word size (`40 / 8`) of [`MapObjectCell`] (0 inline property slots).
pub const MAP_INOBJECT_START_WORDS: u16 = 5;
/// Word size (`56 / 8`) of [`NativeObjectCell`] (0 inline slots).
pub const NATIVE_INOBJECT_START_WORDS: u16 = 7;

/// Bit 0 of `ArrayObjectCell::array_flags`: `length` property is writable (default `1`).
pub const ARRAY_LENGTH_WRITABLE: u32 = 1 << 0;

/// Variable-size heap cell prefix for ordinary JavaScript objects (`32 + inobject_capacity * 8`).
#[repr(C)]
pub struct OrdinaryObjectCell {
    pub header: ObjectHeader,
}

/// 40-byte heap cell for all JavaScript `Array` objects (including `Array.prototype`).
#[repr(C)]
pub struct ArrayObjectCell {
    pub header: ObjectHeader,
    pub length: Cell<u32>,
    pub array_flags: Cell<u32>,
}

/// Fixed-layout heap cell for JavaScript `ArrayBuffer` objects.
///
/// The first 64 bytes expose flat ABI fields (`data_ptr`, `byte_length`, `max_byte_length`,
/// `ab_flags`) directly readable by JIT code without borrowing; `detach_key` and inline
/// `RefCell<ArrayBuffer>` follow immediately with zero outer `Box` indirection.
#[repr(C)]
pub struct ArrayBufferObjectCell {
    pub header: ObjectHeader,
    pub data_ptr: Cell<*mut u8>,
    #[cfg(target_pointer_width = "32")]
    _data_ptr_pad: u32,
    pub byte_length: Cell<usize>,
    #[cfg(target_pointer_width = "32")]
    _byte_length_pad: u32,
    pub max_byte_length: Cell<u64>,
    pub ab_flags: Cell<u32>,
    _pad: u32,
    pub detach_key: TracedValue,
    pub backing: RefCell<ArrayBuffer>,
}

/// 64-byte (single cache line) finalizer-free heap cell for all JavaScript `TypedArray` views.
#[repr(C)]
pub struct TypedArrayObjectCell {
    pub header: ObjectHeader,
    pub buffer: Cell<RawValue>,
    pub byte_offset: Cell<u64>,
    pub array_length: Cell<u64>,
    pub kind: TypedArrayKind,
    pub ta_flags: u8,
    _pad: [u8; 6],
}

/// 64-byte (single cache line) finalizer-free heap cell for all JavaScript `DataView` objects.
#[repr(C)]
pub struct DataViewObjectCell {
    pub header: ObjectHeader,
    pub buffer: Cell<RawValue>,
    pub byte_offset: Cell<u64>,
    pub byte_length: Cell<u64>,
    pub dv_flags: u32,
    _pad: u32,
}

/// Fixed-layout heap cell for ECMAScript ordinary functions (`OrdinaryFunction`).
///
/// The first 80 bytes expose JIT-readable flat ABI fields (`sfi`, `context`, `feedback_cell`,
/// `entry`, `initial_shape`, `home_object`) followed immediately by inline
/// `HeapRefCell<OrdinaryFunction>` with zero outer `Box` indirection.
#[repr(C)]
pub struct FunctionObjectCell {
    pub header: ObjectHeader,
    pub sfi: Cell<RawValue>,
    pub context: Cell<RawValue>,
    pub feedback_cell: Cell<RawValue>,
    pub entry: Cell<usize>,
    pub initial_shape: Cell<RawValue>,
    pub home_object: Cell<RawValue>,
    pub data: HeapRefCell<OrdinaryFunction>,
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
pub trait NativeCellData: Trace {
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

/// 40-byte heap cell for JavaScript `Map` objects with lazy off-heap `OrderedMap` allocation.
///
/// Unpopulated maps (including T2 inline TLAB `Op::Allocate(map_shape, 5)` instances, which
/// initialize word 4 to `UNDEFINED_BITS`) store `0` or `UNDEFINED_BITS` in `inner`, avoiding
/// off-heap `Box` allocation and GC finalizer registration until the first mutable access.
#[repr(C)]
pub struct MapObjectCell {
    pub header: ObjectHeader,
    pub inner: Cell<usize>,
}

/// 56-byte fixed non-generic heap cell for all builtin, exotic, and host native objects.
#[repr(C)]
pub struct NativeObjectCell {
    pub header: ObjectHeader,
    pub vtable: &'static InternalObjectMethods,
    pub data: Box<dyn NativeCellData>,
    #[cfg(target_pointer_width = "32")]
    _pad32: [u32; 3],
}

const _: () = {
    type Ord = OrdinaryObjectCell;
    type Arr = ArrayObjectCell;
    type Ab = ArrayBufferObjectCell;
    type Ta = TypedArrayObjectCell;
    type Dv = DataViewObjectCell;
    type FnObj = FunctionObjectCell;
    type MapObj = MapObjectCell;
    type Nat = NativeObjectCell;
    assert!(
        size_of::<Ord>() == OBJECT_HEADER_SIZE
            && align_of::<Ord>() == CELL_ALIGN
            && offset_of!(Ord, header) == 0
            && INOBJECT_SLOTS_OFFSET == OBJECT_HEADER_SIZE
    );
    assert!(
        size_of::<Arr>() == 40
            && align_of::<Arr>() == CELL_ALIGN
            && offset_of!(Arr, header) == 0
            && offset_of!(Arr, length) == ARRAY_LENGTH_OFFSET
            && offset_of!(Arr, array_flags) == ARRAY_FLAGS_OFFSET
    );
    assert!(
        size_of::<Ab>().is_multiple_of(CELL_ALIGN)
            && align_of::<Ab>() == CELL_ALIGN
            && offset_of!(Ab, header) == 0
            && offset_of!(Ab, data_ptr) == ARRAY_BUFFER_DATA_OFFSET
            && offset_of!(Ab, byte_length) == ARRAY_BUFFER_BYTE_LENGTH_OFFSET
            && offset_of!(Ab, max_byte_length) == ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET
            && offset_of!(Ab, ab_flags) == ARRAY_BUFFER_FLAGS_OFFSET
            && offset_of!(Ab, detach_key) == 64
            && offset_of!(Ab, backing) == 72
    );
    assert!(
        size_of::<Ta>() == 64
            && align_of::<Ta>() == CELL_ALIGN
            && offset_of!(Ta, header) == 0
            && offset_of!(Ta, buffer) == TYPED_ARRAY_BUFFER_OFFSET
            && offset_of!(Ta, byte_offset) == TYPED_ARRAY_BYTE_OFFSET_OFFSET
            && offset_of!(Ta, array_length) == TYPED_ARRAY_ARRAY_LENGTH_OFFSET
            && offset_of!(Ta, kind) == TYPED_ARRAY_KIND_OFFSET
            && offset_of!(Ta, ta_flags) == TYPED_ARRAY_FLAGS_OFFSET
    );
    assert!(
        size_of::<Dv>() == 64
            && align_of::<Dv>() == CELL_ALIGN
            && offset_of!(Dv, header) == 0
            && offset_of!(Dv, buffer) == DATA_VIEW_BUFFER_OFFSET
            && offset_of!(Dv, byte_offset) == DATA_VIEW_BYTE_OFFSET_OFFSET
            && offset_of!(Dv, byte_length) == DATA_VIEW_BYTE_LENGTH_OFFSET
            && offset_of!(Dv, dv_flags) == DATA_VIEW_FLAGS_OFFSET
    );
    assert!(
        size_of::<FnObj>().is_multiple_of(CELL_ALIGN)
            && align_of::<FnObj>() == CELL_ALIGN
            && offset_of!(FnObj, header) == 0
            && offset_of!(FnObj, sfi) == FUNCTION_SFI_OFFSET
            && offset_of!(FnObj, context) == FUNCTION_CONTEXT_OFFSET
            && offset_of!(FnObj, feedback_cell) == FUNCTION_FEEDBACK_CELL_OFFSET
            && offset_of!(FnObj, entry) == FUNCTION_ENTRY_OFFSET
            && offset_of!(FnObj, initial_shape) == FUNCTION_INITIAL_SHAPE_OFFSET
            && offset_of!(FnObj, home_object) == FUNCTION_HOME_OBJECT_OFFSET
            && offset_of!(FnObj, data) == FUNCTION_FLAT_PREFIX_SIZE
    );
    assert!(
        size_of::<MapObj>() == 40
            && align_of::<MapObj>() == CELL_ALIGN
            && offset_of!(MapObj, header) == 0
            && offset_of!(MapObj, inner) == OBJECT_HEADER_SIZE
    );
    assert!(
        size_of::<Nat>() == 56 && align_of::<Nat>() == CELL_ALIGN && offset_of!(Nat, header) == 0
    );
};

const fn fixed_cell_kind<T: 'static>(
    name: &'static str,
    trace: fn(CellRef<'_>, &mut Visitor),
    finalize: Option<fn(CellRef<'_>)>,
) -> CellKind {
    CellKind {
        name,
        size: SizeRule::Fixed(size_of::<T>()),
        trace,
        finalize,
        type_id: TypeId::of::<T>,
    }
}

/// # Safety
/// `base.add(off)` must be aligned for `T` and writable within the cell allocation.
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn write_field<T>(base: *mut u8, off: usize, val: T) {
    // SAFETY: Forwarded from caller.
    unsafe { base.add(off).cast::<T>().write(val) };
}

fn trace_array_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `ArrayObjectCell`.
    unsafe { cell_prefix_ref::<ArrayObjectCell>(cell.cell_ptr()) }
        .header
        .trace(visitor);
}

pub static ARRAY_OBJECT_CELL_KIND: CellKind =
    fixed_cell_kind::<ArrayObjectCell>("ArrayObjectCell", trace_array_object_cell, None);

fn trace_array_buffer_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `ArrayBufferObjectCell`.
    let obj = unsafe { cell_prefix_ref::<ArrayBufferObjectCell>(cell.cell_ptr()) };
    obj.header.trace(visitor);
    obj.detach_key.trace(visitor);
}

fn finalize_array_buffer_object_cell(cell: CellRef<'_>) {
    let base = cell.as_ptr();
    // SAFETY: Invoked at most once on a dead `ArrayBufferObjectCell` before sweep; clears
    // `detach_key` RC leaf and drops inline `RefCell<ArrayBuffer>` backing.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        (*base
            .add(offset_of!(ArrayBufferObjectCell, detach_key))
            .cast::<TracedValue>())
        .clear();
        ptr::drop_in_place(
            base.add(offset_of!(ArrayBufferObjectCell, backing))
                .cast_mut()
                .cast::<RefCell<ArrayBuffer>>(),
        );
    }
}

pub static ARRAY_BUFFER_OBJECT_CELL_KIND: CellKind = fixed_cell_kind::<ArrayBufferObjectCell>(
    "ArrayBufferObjectCell",
    trace_array_buffer_object_cell,
    Some(finalize_array_buffer_object_cell),
);

fn trace_buffer_view_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Both `TypedArrayObjectCell` and `DataViewObjectCell` start with `ObjectHeader`
    // followed immediately at `+32` by `buffer: Cell<RawValue>`.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        ObjectHeader::from_cell(cell.cell_ptr()).trace(visitor);
        let buf = &*cell
            .as_ptr()
            .add(TYPED_ARRAY_BUFFER_OFFSET)
            .cast::<Cell<RawValue>>();
        visitor.visit_raw_value_slot(raw_value_slot_ref(buf));
    }
}

pub static TYPED_ARRAY_OBJECT_CELL_KIND: CellKind =
    fixed_cell_kind::<TypedArrayObjectCell>("TypedArrayObjectCell", trace_buffer_view_cell, None);
pub static DATA_VIEW_OBJECT_CELL_KIND: CellKind =
    fixed_cell_kind::<DataViewObjectCell>("DataViewObjectCell", trace_buffer_view_cell, None);

fn trace_function_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `FunctionObjectCell`.
    let obj = unsafe { cell_prefix_ref::<FunctionObjectCell>(cell.cell_ptr()) };
    obj.header.trace(visitor);
    visitor.visit_raw_value_slot(raw_value_slot_ref(&obj.sfi));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&obj.context));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&obj.feedback_cell));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&obj.initial_shape));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&obj.home_object));
    obj.data.trace(visitor);
}

fn finalize_function_object_cell(cell: CellRef<'_>) {
    let base = cell.as_ptr();
    // SAFETY: Invoked at most once on a dead/tearing-down `FunctionObjectCell` before sweep;
    // drops inline `HeapRefCell<OrdinaryFunction>` at its verified offset.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        ptr::drop_in_place(
            base.add(offset_of!(FunctionObjectCell, data))
                .cast_mut()
                .cast::<HeapRefCell<OrdinaryFunction>>(),
        );
    }
}

pub static FUNCTION_OBJECT_CELL_KIND: CellKind = fixed_cell_kind::<FunctionObjectCell>(
    "FunctionObjectCell",
    trace_function_object_cell,
    Some(finalize_function_object_cell),
);

#[inline]
fn ordinary_shape_gc(cell: CellRef<'_>) -> &ShapeCell {
    let shape_ptr = cell
        .heap_shape()
        .expect("OrdinaryObjectCell must carry a heap ShapeCell");
    // SAFETY: `cell.heap_shape()` follows moving-GC forwarding pointers to a live `ShapeCell`.
    unsafe { ShapeCell::from_cell(shape_ptr) }
}

fn ordinary_object_size(cell: CellRef<'_>) -> usize {
    usize::from(ordinary_shape_gc(cell).instance_words.get()) * CELL_ALIGN
}

#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn ordinary_inobj_slice<'a>(base: *const u8, cap: usize) -> &'a [TracedValue] {
    // SAFETY: Caller guarantees `base` is an `OrdinaryObjectCell` with `cap` initialized slots.
    unsafe { core::slice::from_raw_parts(base.add(INOBJECT_SLOTS_OFFSET).cast(), cap) }
}

fn trace_ordinary_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `OrdinaryObjectCell`.
    unsafe { ObjectHeader::from_cell(cell.cell_ptr()) }.trace(visitor);
    let cap = usize::from(ordinary_shape_gc(cell).inobject_capacity.get());
    // SAFETY: `cap == shape.inobject_capacity()`; all slots lie within `instance_words * 8`.
    for slot in unsafe { ordinary_inobj_slice(cell.as_ptr(), cap) } {
        slot.trace(visitor);
    }
}

fn finalize_ordinary_object_cell(cell: CellRef<'_>) {
    let cap = usize::from(ordinary_shape_gc(cell).inobject_capacity.get());
    // SAFETY: Invoked at most once before sweep; `ShapeCell` has no finalizer and stays readable.
    for slot in unsafe { ordinary_inobj_slice(cell.as_ptr(), cap) } {
        slot.clear();
    }
}

pub static ORDINARY_OBJECT_CELL_KIND: CellKind = CellKind {
    name: "OrdinaryObjectCell",
    size: SizeRule::Dynamic(ordinary_object_size),
    trace: trace_ordinary_object_cell,
    finalize: Some(finalize_ordinary_object_cell),
    type_id: TypeId::of::<OrdinaryObjectCell>,
};

#[inline]
fn map_cell_inner_ptr(cell: CellPtr) -> Option<*mut HeapRefCell<OrderedMap<JsValue>>> {
    // SAFETY: Caller verified `cell` is a live `MapObjectCell`.
    let raw = unsafe { cell_prefix_ref::<MapObjectCell>(cell) }
        .inner
        .get();
    if raw == 0 || (raw as u64) == boa_jit_abi::UNDEFINED_BITS {
        None
    } else {
        Some(raw as *mut HeapRefCell<OrderedMap<JsValue>>)
    }
}

#[inline]
fn map_cell_ensure_inner<'a>(cell: CellPtr) -> &'a HeapRefCell<OrderedMap<JsValue>> {
    if let Some(ptr) = map_cell_inner_ptr(cell) {
        // SAFETY: `ptr` came from `Box::into_raw` and lives until `finalize_map_object_cell`.
        return unsafe { &*ptr };
    }
    let ptr = Box::into_raw(Box::new(HeapRefCell::new(OrderedMap::new())));
    // SAFETY: Caller verified `cell` is a live `MapObjectCell`; pointer is freed by finalizer.
    unsafe { cell_prefix_ref::<MapObjectCell>(cell) }
        .inner
        .set(ptr as usize);
    register_cell_finalizer(cell);
    // SAFETY: Just allocated via `Box::into_raw`.
    unsafe { &*ptr }
}

fn trace_map_object_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    let ptr = cell.cell_ptr();
    // SAFETY: Invoked by STW GC on a live, initialized `MapObjectCell`.
    unsafe { cell_prefix_ref::<MapObjectCell>(ptr) }
        .header
        .trace(visitor);
    if let Some(inner) = map_cell_inner_ptr(ptr) {
        // SAFETY: Non-empty `MapObjectCell` owns `inner` until finalization.
        unsafe { &*inner }.trace(visitor);
    }
}

fn finalize_map_object_cell(cell: CellRef<'_>) {
    let ptr = cell.cell_ptr();
    if let Some(inner) = map_cell_inner_ptr(ptr) {
        // SAFETY: Invoked at most once on a dead/tearing-down `MapObjectCell` before sweep.
        unsafe {
            cell_prefix_ref::<MapObjectCell>(ptr).inner.set(0);
            drop(Box::from_raw(inner));
        }
    }
}

pub static MAP_OBJECT_CELL_KIND: CellKind = fixed_cell_kind::<MapObjectCell>(
    "MapObjectCell",
    trace_map_object_cell,
    Some(finalize_map_object_cell),
);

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

pub static NATIVE_OBJECT_CELL_KIND: CellKind = fixed_cell_kind::<NativeObjectCell>(
    "NativeObjectCell",
    trace_native_object_cell,
    Some(finalize_native_object_cell),
);

/// Immutable `(get, set)` pair stored in a single property slot (`1 property = 1 slot`).
#[derive(Debug, Trace)]
pub struct AccessorPair {
    pub get: HeapVal,
    pub set: HeapVal,
}

impl AccessorPair {
    #[inline]
    #[must_use]
    pub fn alloc_in(get: JsValue, set: JsValue, heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self {
            get: HeapVal::from_js_value(get),
            set: HeapVal::from_js_value(set),
        })
    }

    #[inline]
    #[must_use]
    pub fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<AccessorPair>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}

/// Heap cell storing an object's `[[PrivateElements]]` inside `Context::private_elements`.
#[derive(Debug, Default, Trace)]
pub struct PrivateElementsCell(pub HeapRefCell<ThinVec<(PrivateName, StoredPrivateElement)>>);

impl PrivateElementsCell {
    #[inline]
    #[must_use]
    pub fn alloc_in(
        list: ThinVec<(PrivateName, StoredPrivateElement)>,
        heap: &mut Heap,
    ) -> CellPtr {
        heap.alloc_managed_raw(Self(HeapRefCell::new(list)))
    }

    #[inline]
    #[must_use]
    pub fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: `cell` is a live `ManagedCell<PrivateElementsCell>` while no GC runs.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}

// ---- Core cell accessors and constructors ----

#[inline]
#[must_use]
pub fn cell_header<'a>(cell: CellPtr) -> &'a ObjectHeader {
    // SAFETY: Every JS object cell begins with an initialized `ObjectHeader` and stays immobile
    // for `'a` while no GC runs.
    unsafe { ObjectHeader::from_cell(cell) }
}

#[inline]
#[must_use]
pub fn cell_shape_ptr(cell: CellPtr) -> CellPtr {
    cell_header(cell).shape_ptr()
}

#[inline]
pub fn cell_shape<'a>(cell: CellPtr) -> &'a ShapeCell {
    // SAFETY: `cell_shape_ptr` is a live `ShapeCell` on the mutator thread.
    unsafe { ShapeCell::from_cell(cell_shape_ptr(cell)) }
}

#[inline]
#[must_use]
pub fn cell_is_ordinary(cell: CellPtr) -> bool {
    ptr::eq(
        cell_shape(cell).instance_kind,
        &raw const ORDINARY_OBJECT_CELL_KIND,
    )
}

#[inline]
#[must_use]
pub fn cell_is_array(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::Array
}

#[inline]
#[must_use]
pub fn cell_is_array_buffer(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::ArrayBuffer
}

#[inline]
#[must_use]
pub fn cell_is_typed_array(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::TypedArray
}

#[inline]
#[must_use]
pub fn cell_is_data_view(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::DataView
}

#[inline]
#[must_use]
pub fn cell_is_function(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::Function
}

#[inline]
#[must_use]
pub fn cell_is_map(cell: CellPtr) -> bool {
    cell_shape(cell).instance_type == InstanceType::Map
}

#[inline]
#[must_use]
pub fn cell_is_fixed_layout(cell: CellPtr) -> bool {
    !ptr::eq(
        cell_shape(cell).instance_kind,
        &raw const NATIVE_OBJECT_CELL_KIND,
    )
}

#[inline]
fn cell_ordinary_slot_ref<'a>(cell: CellPtr, idx: usize) -> &'a TracedValue {
    debug_assert!(
        idx < usize::from(cell_shape(cell).inobject_capacity.get()),
        "in-object slot index {idx} out of bounds"
    );
    // SAFETY: Verified `OrdinaryObjectCell` with `idx < inobject_capacity`; slot is 8-byte aligned.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell
            .as_ptr()
            .add(INOBJECT_SLOTS_OFFSET + idx * CELL_ALIGN)
            .cast::<TracedValue>()
    }
}

#[inline]
#[must_use]
pub fn cell_array_buffer_ref<'a>(cell: CellPtr) -> &'a ArrayBufferObjectCell {
    debug_assert!(cell_is_array_buffer(cell));
    // SAFETY: Verified `ArrayBufferObjectCell` via its `ShapeCell::instance_type`.
    unsafe { cell_prefix_ref::<ArrayBufferObjectCell>(cell) }
}

#[inline]
#[must_use]
pub fn cell_typed_array_ref<'a>(cell: CellPtr) -> &'a TypedArrayObjectCell {
    debug_assert!(cell_is_typed_array(cell));
    // SAFETY: Verified `TypedArrayObjectCell` via its `ShapeCell::instance_type`.
    unsafe { cell_prefix_ref::<TypedArrayObjectCell>(cell) }
}

#[inline]
fn cell_array_ref<'a>(cell: CellPtr) -> &'a ArrayObjectCell {
    debug_assert!(cell_is_array(cell));
    // SAFETY: Verified `ArrayObjectCell` via its `ShapeCell::instance_type`.
    unsafe { cell_prefix_ref(cell) }
}

#[inline]
fn cell_native_ref<'a>(cell: CellPtr) -> &'a NativeObjectCell {
    debug_assert!(!cell_is_fixed_layout(cell));
    // SAFETY: Verified `NativeObjectCell` via its `ShapeCell::instance_kind`.
    unsafe { cell_prefix_ref(cell) }
}

/// # Safety
/// `cell` must be a live `FunctionObjectCell` and `offset` must be a `Cell<RawValue>` prefix field.
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn cell_function_opt_ptr(cell: CellPtr, offset: usize) -> Option<CellPtr> {
    debug_assert!(cell_is_function(cell));
    // SAFETY: Forwarded from caller; `+32..80` is disjoint from `data` (`+80..`).
    cell_ptr_from_raw_value(unsafe { &*cell.as_ptr().add(offset).cast::<Cell<RawValue>>() }.get())
}

/// # Safety
/// `cell` must be a live `FunctionObjectCell` and `offset` must be a `Cell<RawValue>` prefix field.
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn cell_function_write_ptr(cell: CellPtr, offset: usize, target: CellPtr) {
    debug_assert!(cell_is_function(cell));
    let raw = target
        .to_raw_value()
        .expect("heap cell fits in 48-bit aligned RawValue");
    // SAFETY: Forwarded from caller; `+32..80` is disjoint from `data` (`+80..`).
    unsafe { &*cell.as_ptr().add(offset).cast::<Cell<RawValue>>() }.set(raw);
    mark_dirty_cell(cell);
}

#[inline]
#[allow(clippy::cast_ptr_alignment)]
fn cell_function_data_ref<'a>(cell: CellPtr) -> &'a HeapRefCell<OrdinaryFunction> {
    debug_assert!(cell_is_function(cell));
    // SAFETY: Verified `FunctionObjectCell`; `data` at `+80..` is disjoint from `+0..80`.
    unsafe { &*cell.as_ptr().add(FUNCTION_FLAT_PREFIX_SIZE).cast() }
}

#[inline]
fn take_typed<T: 'static, U: 'static>(data: T) -> U {
    let mut slot = Some(data);
    coerce_any_mut(&mut slot)
        .downcast_mut::<Option<U>>()
        .and_then(Option::take)
        .expect("verified TypeId")
}

#[inline]
#[must_use]
pub fn cell_function_sfi(cell: CellPtr) -> Option<CellPtr> {
    // SAFETY: `FUNCTION_SFI_OFFSET` (`+32`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_SFI_OFFSET) }
}
#[inline]
pub fn cell_function_set_sfi(cell: CellPtr, sfi: CellPtr) {
    // SAFETY: `FUNCTION_SFI_OFFSET` (`+32`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_write_ptr(cell, FUNCTION_SFI_OFFSET, sfi) };
}
#[inline]
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub fn cell_function_context(cell: CellPtr) -> Option<CellPtr> {
    // SAFETY: `FUNCTION_CONTEXT_OFFSET` (`+40`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_CONTEXT_OFFSET) }
}
#[inline]
#[must_use]
pub fn cell_function_feedback_cell(cell: CellPtr) -> Option<CellPtr> {
    // SAFETY: `FUNCTION_FEEDBACK_CELL_OFFSET` (`+48`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_FEEDBACK_CELL_OFFSET) }
}
#[inline]
pub fn cell_function_set_feedback_cell(cell: CellPtr, feedback_cell: CellPtr) {
    // SAFETY: `FUNCTION_FEEDBACK_CELL_OFFSET` (`+48`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_write_ptr(cell, FUNCTION_FEEDBACK_CELL_OFFSET, feedback_cell) };
}

/// Resets an idle `FunctionObjectCell` back to its lazy mmap code-cache stub when its decoded
/// `CodeBlock` was selected for bytecode flushing, and detaches cold `FeedbackVector`s on idle
/// non-JIT functions.
pub(crate) fn cell_function_flush_if_cold(
    cell: CellPtr,
    flushed_codes: &rustc_hash::FxHashMap<usize, CellPtr>,
) -> bool {
    if !cell_is_function(cell) {
        return false;
    }
    let data = cell_function_data_ref(cell);
    let Ok(mut func) = data.try_borrow_mut() else {
        return false;
    };
    let code_ptr = func.code.cell_ptr();
    if let Some(&stub_cell) = flushed_codes.get(&code_ptr.addr()) {
        func.code = crate::heap::HeapBox::from_cell_ptr(stub_cell);
        mark_dirty_cell(cell);
        if let Some(sfi_cell) = cell_function_sfi(cell) {
            SharedFunctionInfo::reset_to_lazy_stub(sfi_cell, stub_cell);
        }
        if let Some(fc_cell) = cell_function_feedback_cell(cell) {
            crate::vm::feedback::FeedbackCell::clear_vector(fc_cell);
        }
        return true;
    }
    #[cfg(feature = "jit")]
    if let Some(sfi_cell) = cell_function_sfi(cell)
        && SharedFunctionInfo::from_cell(sfi_cell)
            .baseline_code_cell()
            .is_some()
    {
        return false;
    }
    if CodeBlock::is_cold_for_feedback_cell(code_ptr)
        && let Some(fc_cell) = cell_function_feedback_cell(cell)
        && crate::vm::feedback::FeedbackCell::from_cell(fc_cell)
            .vector()
            .is_some()
    {
        crate::vm::feedback::FeedbackCell::clear_vector(fc_cell);
        return true;
    }
    false
}
#[inline]
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::cast_ptr_alignment)]
pub fn cell_function_entry(cell: CellPtr) -> usize {
    debug_assert!(cell_is_function(cell));
    // SAFETY: `FUNCTION_ENTRY_OFFSET` (`+56`) holds `Cell<usize>` disjoint from `data`.
    unsafe {
        &*cell
            .as_ptr()
            .add(FUNCTION_ENTRY_OFFSET)
            .cast::<Cell<usize>>()
    }
    .get()
}
#[inline]
#[allow(dead_code)]
#[allow(clippy::cast_ptr_alignment)]
pub fn cell_function_set_entry(cell: CellPtr, entry: usize) {
    debug_assert!(cell_is_function(cell));
    // SAFETY: `FUNCTION_ENTRY_OFFSET` (`+56`) holds `Cell<usize>` disjoint from `data`.
    unsafe {
        &*cell
            .as_ptr()
            .add(FUNCTION_ENTRY_OFFSET)
            .cast::<Cell<usize>>()
    }
    .set(entry);
}
#[inline]
#[must_use]
pub fn cell_function_initial_shape(cell: CellPtr) -> Option<CellPtr> {
    // SAFETY: `FUNCTION_INITIAL_SHAPE_OFFSET` (`+64`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_INITIAL_SHAPE_OFFSET) }
}
#[inline]
pub fn cell_function_set_initial_shape(cell: CellPtr, shape: CellPtr) {
    // SAFETY: `FUNCTION_INITIAL_SHAPE_OFFSET` (`+64`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_write_ptr(cell, FUNCTION_INITIAL_SHAPE_OFFSET, shape) };
}
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub fn cell_function_home_object_ptr(cell: CellPtr) -> Option<CellPtr> {
    if !cell_is_function(cell) {
        return None;
    }
    // SAFETY: `FUNCTION_HOME_OBJECT_OFFSET` (`+72`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_HOME_OBJECT_OFFSET) }
}
#[inline]
#[must_use]
pub fn cell_function_home_object(cell: CellPtr) -> Option<JsObject> {
    // SAFETY: `FUNCTION_HOME_OBJECT_OFFSET` (`+72`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_opt_ptr(cell, FUNCTION_HOME_OBJECT_OFFSET) }.map(cell_to_js_object)
}
#[inline]
pub fn cell_function_set_home_object(cell: CellPtr, obj: &JsObject) {
    // SAFETY: `FUNCTION_HOME_OBJECT_OFFSET` (`+72`) is a `Cell<RawValue>` prefix field.
    unsafe { cell_function_write_ptr(cell, FUNCTION_HOME_OBJECT_OFFSET, obj.cell_ptr()) };
}

/// Returns `(resolved_code, realm_global_cell, env_clean)` for an ordinary JS function cell
/// without allocating or triggering GC.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_function_inline_info(
    cell: CellPtr,
) -> Option<(crate::heap::HeapBox<CodeBlock>, CellPtr, bool)> {
    if !cell_is_function(cell) {
        return None;
    }
    let data = cell_function_data_ref(cell).try_borrow().ok()?;
    let resolved = CodeBlock::resolved(data.code());
    if resolved.is_lazy() {
        return None;
    }
    let global_env = data.realm.environment();
    let env_clean = !global_env.poisoned()
        && data
            .environments
            .current_declarative_ref(global_env)
            .is_some_and(|env| !env.with() && !env.poisoned());
    Some((resolved, data.realm.global_object().cell_ptr(), env_clean))
}

/// Returns `(resolved_code, realm_global_cell, env_clean, is_derived)` for an ordinary/class
/// constructor without class fields or private methods, without allocating or triggering GC.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_function_ctor_info(
    cell: CellPtr,
) -> Option<(crate::heap::HeapBox<CodeBlock>, CellPtr, bool, bool)> {
    if !cell_is_function(cell) {
        return None;
    }
    let data = cell_function_data_ref(cell).try_borrow().ok()?;
    if !data.get_fields().is_empty() || !data.get_private_methods().is_empty() {
        return None;
    }
    let resolved = CodeBlock::resolved(data.code());
    if resolved.is_lazy()
        || !resolved.has_prototype_property()
        || !resolved.is_ordinary()
        || resolved.in_class_field_initializer()
    {
        return None;
    }
    let global_env = data.realm.environment();
    let env_clean = !global_env.poisoned()
        && data
            .environments
            .current_declarative_ref(global_env)
            .is_some_and(|env| !env.with() && !env.poisoned());
    let is_derived = resolved.is_derived_constructor();
    Some((
        resolved,
        data.realm.global_object().cell_ptr(),
        env_clean,
        is_derived,
    ))
}

/// Returns `(ctor_shape, super_ctor_cell)` for a derived class constructor whose `[[Prototype]]`
/// directly points to another JS function object, without allocating or triggering GC.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_ctor_super_ptr(cell: CellPtr) -> Option<(CellPtr, CellPtr)> {
    let shape = cell_shape_ptr(cell);
    // SAFETY: `shape` is a live `ShapeCell` under no-GC.
    let sc = unsafe { ShapeCell::from_cell(shape) };
    if sc.is_dictionary() {
        return None;
    }
    let proto = sc.prototype_ptr()?;
    cell_is_function(proto).then_some((shape, proto))
}

/// Returns `(realm_global_cell, env_clean, env_ctx_bits)` for a direct pure-T2 callback call
/// Borrows a JS function's captured [`DeclarativeEnvironment`] at `env_idx` without allocating
/// or triggering GC, for T2 inline binding metadata snapshotting.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn with_cell_function_declarative_env<R>(
    cell: CellPtr,
    env_idx: u32,
    f: impl FnOnce(&crate::heap::HeapBox<crate::environments::DeclarativeEnvironment>) -> R,
) -> Option<R> {
    if !cell_is_function(cell) {
        return None;
    }
    let data = cell_function_data_ref(cell).try_borrow().ok()?;
    let env = data.environments.get(env_idx as usize)?;
    let crate::environments::Environment::Declarative(decl) = env else {
        return None;
    };
    Some(f(decl))
}

/// without allocating or triggering GC.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_function_direct_info(
    cell: CellPtr,
    env_idx: Option<u32>,
) -> Option<(CellPtr, bool, u64)> {
    if !cell_is_function(cell) {
        return None;
    }
    let data = cell_function_data_ref(cell).try_borrow().ok()?;
    let global_env = data.realm.environment();
    let env_clean = !global_env.poisoned()
        && data
            .environments
            .current_declarative_ref(global_env)
            .is_some_and(|env| !env.with() && !env.poisoned());
    let env_bits = if let Some(idx) = env_idx {
        let env = data.environments.get(idx as usize)?;
        let crate::environments::Environment::Declarative(decl) = env else {
            return None;
        };
        if decl.poisoned() {
            return None;
        }
        decl.context_cell()?.to_raw_value()?.to_bits()
    } else {
        RawValue::UNDEFINED.to_bits()
    };
    Some((data.realm.global_object().cell_ptr(), env_clean, env_bits))
}

#[inline]
fn buffer_object_from_raw(raw: RawValue, shared: bool) -> BufferObject {
    let buf = cell_ptr_from_raw_value(raw).expect("buffer view cell pointer live");
    if shared {
        BufferObject::from_shared_buffer(cell_to_js_object::<SharedArrayBuffer>(buf))
    } else {
        BufferObject::from_buffer(cell_to_js_object::<ArrayBuffer>(buf))
    }
}

impl TypedArrayObjectCell {
    #[inline]
    pub fn array_length(&self) -> Option<u64> {
        ((self.ta_flags & TYPED_ARRAY_FLAG_AUTO_LENGTH) == 0).then(|| self.array_length.get())
    }
    #[inline]
    pub const fn is_shared(&self) -> bool {
        (self.ta_flags & TYPED_ARRAY_FLAG_SHARED_BUFFER) != 0
    }
    #[inline]
    pub fn buffer_cell(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.buffer.get()).expect("TypedArrayObjectCell::buffer live")
    }
    #[inline]
    pub fn buffer_object(&self) -> BufferObject {
        buffer_object_from_raw(self.buffer.get(), self.is_shared())
    }
}

/// Writes flat 64B ABI fields of [`ArrayBufferObjectCell`] via disjoint pointers (`+32..60`).
#[inline]
pub fn cell_array_buffer_write_flat(cell: CellPtr, ptr: *mut u8, len: usize, max: u64, flags: u32) {
    debug_assert!(cell_is_array_buffer(cell));
    let b = cell.as_ptr();
    // SAFETY: `cell` is a live `ArrayBufferObjectCell`; `+32..60` is disjoint from `backing` (`+72..`).
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        (*b.add(ARRAY_BUFFER_DATA_OFFSET).cast::<Cell<*mut u8>>()).set(ptr);
        (*b.add(ARRAY_BUFFER_BYTE_LENGTH_OFFSET).cast::<Cell<usize>>()).set(len);
        (*b.add(ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET)
            .cast::<Cell<u64>>())
        .set(max);
        (*b.add(ARRAY_BUFFER_FLAGS_OFFSET).cast::<Cell<u32>>()).set(flags);
    }
}

#[inline]
pub fn cell_array_buffer_detach_key<'a>(cell: CellPtr) -> &'a TracedValue {
    debug_assert!(cell_is_array_buffer(cell));
    // SAFETY: `detach_key` at `+64..72` is disjoint from `backing` (`+72..`).
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell
            .as_ptr()
            .add(offset_of!(ArrayBufferObjectCell, detach_key))
            .cast()
    }
}

#[inline]
pub fn cell_array_buffer_data<'a>(cell: CellPtr) -> Option<Ref<'a, [u8]>> {
    Ref::filter_map(
        cell_array_buffer_ref(cell).backing.borrow(),
        ArrayBuffer::bytes,
    )
    .ok()
}

#[inline]
pub fn cell_array_buffer_data_mut<'a>(cell: CellPtr) -> Option<RefMut<'a, [u8]>> {
    RefMut::filter_map(
        cell_array_buffer_ref(cell).backing.borrow_mut(),
        ArrayBuffer::bytes_mut,
    )
    .ok()
}

/// Resolves `(backing_ab_cell, byte_offset, byte_length_opt, elem_size)` for a non-shared
/// `ArrayBuffer`, `TypedArray`, or `DataView` cell without invoking JS property getters.
#[inline]
fn cell_view_parts(cell: CellPtr) -> Option<(CellPtr, usize, Option<usize>, usize)> {
    if cell_is_array_buffer(cell) {
        return Some((cell, 0, None, 1));
    }
    if cell_is_typed_array(cell) {
        let ta = cell_typed_array_ref(cell);
        if (ta.ta_flags & TYPED_ARRAY_FLAG_SHARED_BUFFER) != 0 {
            return None;
        }
        let buf_cell = cell_ptr_from_raw_value(ta.buffer.get())?;
        if !cell_is_array_buffer(buf_cell) {
            return None;
        }
        let offset = usize::try_from(ta.byte_offset.get()).unwrap_or(usize::MAX);
        let elem_size = ta.kind.element_size() as usize;
        let len = if (ta.ta_flags & TYPED_ARRAY_FLAG_AUTO_LENGTH) != 0 {
            None
        } else {
            Some(
                usize::try_from(ta.array_length.get().saturating_mul(elem_size as u64))
                    .unwrap_or(usize::MAX),
            )
        };
        return Some((buf_cell, offset, len, elem_size));
    }
    if cell_is_data_view(cell) {
        // SAFETY: Verified `DataViewObjectCell` via `cell_is_data_view`.
        let dv = unsafe { cell_prefix_ref::<DataViewObjectCell>(cell) };
        if (dv.dv_flags & DATA_VIEW_FLAG_SHARED_BUFFER) != 0 {
            return None;
        }
        let buf_cell = cell_ptr_from_raw_value(dv.buffer.get())?;
        if !cell_is_array_buffer(buf_cell) {
            return None;
        }
        let offset = usize::try_from(dv.byte_offset.get()).unwrap_or(usize::MAX);
        let len = if (dv.dv_flags & DATA_VIEW_FLAG_AUTO_LENGTH) != 0 {
            None
        } else {
            Some(usize::try_from(dv.byte_length.get()).unwrap_or(usize::MAX))
        };
        return Some((buf_cell, offset, len, 1));
    }
    None
}

#[inline]
fn clamp_view_range(
    total_len: usize,
    offset: usize,
    fixed_len: Option<usize>,
    elem_size: usize,
) -> (usize, usize) {
    if offset > total_len {
        return (0, 0);
    }
    match fixed_len {
        None => {
            let avail = total_len - offset;
            let byte_len = if elem_size <= 1 {
                avail
            } else {
                (avail / elem_size) * elem_size
            };
            (offset, offset + byte_len)
        }
        Some(len) => match offset.checked_add(len) {
            Some(end) if end <= total_len => (offset, end),
            _ => (0, 0),
        },
    }
}

/// Borrows the live byte slice of an `ArrayBuffer`, `TypedArray`, or `DataView` cell directly
/// without allocating or invoking JavaScript getters. Returns `None` for non-views or views backed
/// by a `SharedArrayBuffer`.
#[inline]
pub fn cell_view_byte_slice_with<R>(cell: CellPtr, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let (buf_cell, offset, fixed_len, elem_size) = cell_view_parts(cell)?;
    let Some(all) = cell_array_buffer_data(buf_cell) else {
        return Some(f(&[]));
    };
    let (start, end) = clamp_view_range(all.len(), offset, fixed_len, elem_size);
    Some(f(&all[start..end]))
}

/// Mutably borrows the live byte slice of an `ArrayBuffer`, `TypedArray`, or `DataView` cell
/// directly without allocating or invoking JavaScript getters. Returns `None` for non-views or
/// views backed by a `SharedArrayBuffer`.
#[inline]
pub fn cell_view_byte_slice_mut_with<R>(
    cell: CellPtr,
    f: impl FnOnce(&mut [u8]) -> R,
) -> Option<R> {
    let (buf_cell, offset, fixed_len, elem_size) = cell_view_parts(cell)?;
    let Some(mut all) = cell_array_buffer_data_mut(buf_cell) else {
        return Some(f(&mut []));
    };
    let (start, end) = clamp_view_range(all.len(), offset, fixed_len, elem_size);
    Some(f(&mut all[start..end]))
}

#[inline]
pub fn cell_typed_array_snapshot(cell: CellPtr) -> Option<TypedArray> {
    if !cell_is_typed_array(cell) {
        return None;
    }
    let ta = cell_typed_array_ref(cell);
    let len = ta.array_length();
    Some(TypedArray::new(
        ta.buffer_object(),
        ta.kind,
        ta.byte_offset.get(),
        len.map(|n| n * ta.kind.element_size()),
        len,
    ))
}

#[inline]
pub fn cell_data_view_snapshot(cell: CellPtr) -> Option<DataView> {
    if !cell_is_data_view(cell) {
        return None;
    }
    // SAFETY: Verified `DataViewObjectCell` via `cell_is_data_view`.
    let dv = unsafe { cell_prefix_ref::<DataViewObjectCell>(cell) };
    let shared = (dv.dv_flags & DATA_VIEW_FLAG_SHARED_BUFFER) != 0;
    let len = ((dv.dv_flags & DATA_VIEW_FLAG_AUTO_LENGTH) == 0).then(|| dv.byte_length.get());
    Some(DataView {
        viewed_array_buffer: buffer_object_from_raw(dv.buffer.get(), shared),
        byte_offset: dv.byte_offset.get(),
        byte_length: len,
    })
}

#[inline]
#[must_use]
pub fn cell_array_length(cell: CellPtr) -> u32 {
    cell_array_ref(cell).length.get()
}

#[inline]
pub fn cell_set_array_length(cell: CellPtr, len: u32) {
    cell_array_ref(cell).length.set(len);
}

#[inline]
#[must_use]
pub fn cell_array_length_writable(cell: CellPtr) -> bool {
    (cell_array_ref(cell).array_flags.get() & ARRAY_LENGTH_WRITABLE) != 0
}

#[inline]
pub fn cell_set_array_length_writable(cell: CellPtr, writable: bool) {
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
pub fn cell_vtable(cell: CellPtr) -> &'static InternalObjectMethods {
    match cell_shape(cell).instance_type {
        InstanceType::Ordinary => {
            if cell_header(cell).is_immutable_proto() {
                &IMMUTABLE_PROTOTYPE_EXOTIC_INTERNAL_METHODS
            } else {
                &ORDINARY_INTERNAL_METHODS
            }
        }
        InstanceType::Array => &ARRAY_EXOTIC_INTERNAL_METHODS,
        InstanceType::ArrayBuffer | InstanceType::DataView | InstanceType::Map => {
            &ORDINARY_INTERNAL_METHODS
        }
        InstanceType::TypedArray => &TYPED_ARRAY_EXOTIC_INTERNAL_METHODS,
        InstanceType::Function => {
            let is_ctor = cell_function_sfi(cell).is_some_and(|sfi| {
                SharedFunctionInfo::from_cell(sfi)
                    .flags
                    .get()
                    .contains(SfiFlags::HAS_PROTOTYPE_PROPERTY)
            });
            if is_ctor {
                &CONSTRUCTOR_INTERNAL_METHODS
            } else {
                &FUNCTION_INTERNAL_METHODS
            }
        }
        _ => cell_native_ref(cell).vtable,
    }
}

#[inline]
#[must_use]
pub fn cell_type_name(cell: CellPtr) -> &'static str {
    match cell_shape(cell).instance_type {
        InstanceType::Ordinary => core::any::type_name::<OrdinaryObject>(),
        InstanceType::Array => core::any::type_name::<Array>(),
        InstanceType::ArrayBuffer => core::any::type_name::<ArrayBuffer>(),
        InstanceType::TypedArray => core::any::type_name::<TypedArray>(),
        InstanceType::DataView => core::any::type_name::<DataView>(),
        InstanceType::Function => core::any::type_name::<OrdinaryFunction>(),
        InstanceType::Map => core::any::type_name::<OrderedMap<JsValue>>(),
        _ => cell_native_ref(cell).data.data_type_name(),
    }
}

#[inline]
#[must_use]
pub fn cell_get_inobject(cell: CellPtr, idx: usize) -> TracedValue {
    cell_ordinary_slot_ref(cell, idx).clone()
}

/// Reads an in-object property slot's raw NaN-boxed bits without touching refcounts or GC.
#[inline]
#[must_use]
pub fn cell_get_inobject_raw(cell: CellPtr, idx: usize) -> Option<RawValue> {
    let shape = cell_shape(cell);
    if !shape.is_ordinary_kind() || idx >= usize::from(shape.inobject_capacity.get()) {
        return None;
    }
    Some(RawValue::from_bits(
        cell_ordinary_slot_ref(cell, idx).to_bits(),
    ))
}

#[inline]
pub fn cell_set_inobject(cell: CellPtr, idx: usize, val: TracedValue) {
    let needs_wb = val.is_gc_cell();
    let is_rc = val.needs_rc_finalizer();
    drop(cell_ordinary_slot_ref(cell, idx).replace(val));
    if needs_wb {
        mark_dirty_cell(cell);
    } else if is_rc {
        let hdr = cell_header(cell);
        let flags = hdr.flags.get();
        if !flags.contains(ObjectFlags::HAS_RC_FINALIZER) {
            hdr.flags.set(flags | ObjectFlags::HAS_RC_FINALIZER);
            register_cell_finalizer(cell);
        }
    }
}

#[inline]
pub fn cell_clear_inobject(cell: CellPtr) {
    let cap = usize::from(cell_shape(cell).inobject_capacity.get());
    // SAFETY: Verified `OrdinaryObjectCell` with `cap == shape.inobject_capacity()`.
    for slot in unsafe { ordinary_inobj_slice(cell.as_ptr(), cap) } {
        slot.clear();
    }
}

pub fn cell_layout_for_type<T: NativeObject>(
    data: &T,
) -> (
    &'static CellKind,
    InstanceType,
    boa_jit_abi::ElementsKind,
    u16,
) {
    use boa_jit_abi::ElementsKind::Empty;
    let id = TypeId::of::<T>();
    if id == TypeId::of::<TypedArray>() {
        let ek = coerce_any(data)
            .downcast_ref::<TypedArray>()
            .expect("TypedArray")
            .kind()
            .to_elements_kind();
        return (
            &TYPED_ARRAY_OBJECT_CELL_KIND,
            InstanceType::TypedArray,
            ek,
            TYPED_ARRAY_INOBJECT_START_WORDS,
        );
    }
    let (k, t, s): (&'static CellKind, InstanceType, u16) = if id == TypeId::of::<OrdinaryObject>()
    {
        (
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ORDINARY_INOBJECT_START_WORDS,
        )
    } else if id == TypeId::of::<Array>() {
        (
            &ARRAY_OBJECT_CELL_KIND,
            InstanceType::Array,
            ARRAY_INOBJECT_START_WORDS,
        )
    } else if id == TypeId::of::<ArrayBuffer>() {
        (
            &ARRAY_BUFFER_OBJECT_CELL_KIND,
            InstanceType::ArrayBuffer,
            ARRAY_BUFFER_INOBJECT_START_WORDS,
        )
    } else if id == TypeId::of::<DataView>() {
        (
            &DATA_VIEW_OBJECT_CELL_KIND,
            InstanceType::DataView,
            DATA_VIEW_INOBJECT_START_WORDS,
        )
    } else if id == TypeId::of::<OrdinaryFunction>() {
        (
            &FUNCTION_OBJECT_CELL_KIND,
            InstanceType::Function,
            FUNCTION_INOBJECT_START_WORDS,
        )
    } else if id == TypeId::of::<OrderedMap<JsValue>>() {
        (
            &MAP_OBJECT_CELL_KIND,
            InstanceType::Map,
            MAP_INOBJECT_START_WORDS,
        )
    } else {
        (
            &NATIVE_OBJECT_CELL_KIND,
            InstanceType::Boxed,
            NATIVE_INOBJECT_START_WORDS,
        )
    };
    (k, t, Empty, s)
}

/// Allocates a variable-size [`OrdinaryObjectCell`] sized by `shape.instance_words`.
#[must_use]
pub fn alloc_ordinary_cell_in(shape: CellPtr, flags: ObjectFlags, heap: &mut Heap) -> CellPtr {
    // SAFETY: `shape` is a live `ShapeCell` whose `instance_kind` is `ORDINARY_OBJECT_CELL_KIND`.
    let sc = unsafe { ShapeCell::from_cell(shape) };
    let cap = usize::from(sc.inobject_capacity.get());
    let total_bytes = usize::from(sc.instance_words.get()) * CELL_ALIGN;
    heap.alloc_heap_shaped_raw_lazy_fin(shape, total_bytes, |base| {
        // SAFETY: `base` is 8-byte aligned and writable for `total_bytes`.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            let inobj = base.add(INOBJECT_SLOTS_OFFSET).cast::<TracedValue>();
            for i in 0..cap {
                inobj.add(i).write(TracedValue::undefined());
            }
        }
    })
}

/// Allocates a 40B [`ArrayObjectCell`] with inline `length` and writable flag.
#[must_use]
pub fn alloc_array_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    length: u32,
    heap: &mut Heap,
) -> CellPtr {
    heap.alloc_heap_shaped_raw_lazy_fin(shape, size_of::<ArrayObjectCell>(), |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 40 bytes at verified ABI offsets.
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            write_field(base, ARRAY_LENGTH_OFFSET, Cell::new(length));
            write_field(base, ARRAY_FLAGS_OFFSET, Cell::new(ARRAY_LENGTH_WRITABLE));
        }
    })
}

/// Allocates a 40B [`ArrayObjectCell`] initialized directly with pre-rooted `slots` and `elements`
/// pointers (`TempRoot`-protected across allocation), eliminating separate setter write barriers.
#[must_use]
pub fn alloc_array_cell_with_backing_in(
    shape_root: &TempRoot,
    flags: ObjectFlags,
    length: u32,
    slots_root: &TempRoot,
    elems_root: &TempRoot,
    heap: &mut Heap,
) -> CellPtr {
    let shape = shape_root.cell_ptr();
    heap.alloc_heap_shaped_raw_lazy_fin(shape, size_of::<ArrayObjectCell>(), |base| {
        // Re-read rooted pointers AFTER heap allocation (which may have triggered moving GC).
        let slots_raw = slots_root
            .cell_ptr()
            .to_raw_value()
            .expect("SlotArrayCell fits in RawValue");
        let elems_raw = elems_root
            .cell_ptr()
            .to_raw_value()
            .expect("ElementsCell fits in RawValue");
        // SAFETY: `base` is 8-byte aligned and writable for 40 bytes at verified ABI offsets.
        unsafe {
            ObjectHeader::init_fields_raw(base, slots_raw, elems_raw, flags);
            write_field(base, ARRAY_LENGTH_OFFSET, Cell::new(length));
            write_field(base, ARRAY_FLAGS_OFFSET, Cell::new(ARRAY_LENGTH_WRITABLE));
        }
    })
}

fn alloc_view_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    buf: &BufferObject,
    off: u64,
    len_opt: Option<u64>,
    kind_prefix: Option<u8>,
    heap: &mut Heap,
) -> CellPtr {
    const _: () = assert!(
        TYPED_ARRAY_FLAG_SHARED_BUFFER == 1
            && TYPED_ARRAY_FLAG_AUTO_LENGTH == 2
            && DATA_VIEW_FLAG_SHARED_BUFFER == 1
            && DATA_VIEW_FLAG_AUTO_LENGTH == 2
    );
    let mut vf = u8::from(buf.is_shared());
    let len = len_opt.unwrap_or_else(|| {
        vf |= 2;
        u64::MAX
    });
    let tail = if let Some(k) = kind_prefix {
        [k, vf, 0, 0, 0, 0, 0, 0]
    } else {
        let f = u32::from(vf).to_ne_bytes();
        [f[0], f[1], f[2], f[3], 0, 0, 0, 0]
    };
    let cell = heap.alloc_heap_shaped_raw(shape, 64, |b| {
        let raw = buf
            .cell_ptr()
            .to_raw_value()
            .expect("buffer fits in RawValue");
        // SAFETY: `b` is 8-byte aligned and writable for 64 bytes matching both view cell layouts.
        unsafe {
            ObjectHeader::init_fields_raw(b, RawValue::NULL, RawValue::NULL, flags);
            write_field(b, 32, Cell::new(raw));
            write_field(b, 40, Cell::new(off));
            write_field(b, 48, Cell::new(len));
            write_field(b, 56, tail);
        }
    });
    mark_dirty_cell(cell);
    cell
}

/// Allocates a fixed-layout [`FunctionObjectCell`] with inline `HeapRefCell<OrdinaryFunction>`
/// and lazily bound [`SharedFunctionInfo`].
#[must_use]
pub fn alloc_function_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    func: OrdinaryFunction,
    heap: &mut Heap,
) -> CellPtr {
    let existing_sfi = func.code.sfi.get();
    let top_ctx = func.environments.top_context_cell();
    let sfi_raw = existing_sfi
        .and_then(CellPtr::to_raw_value)
        .unwrap_or(RawValue::NULL);
    let ctx_raw = top_ctx
        .and_then(CellPtr::to_raw_value)
        .unwrap_or(RawValue::NULL);
    let cell = heap.alloc_heap_shaped_raw(shape, size_of::<FunctionObjectCell>(), |b| {
        // SAFETY: `b` is 8-byte aligned and writable for `FunctionObjectCell` fields.
        unsafe {
            ObjectHeader::init_fields_raw(b, RawValue::NULL, RawValue::NULL, flags);
            write_field(b, FUNCTION_SFI_OFFSET, Cell::new(sfi_raw));
            write_field(b, FUNCTION_CONTEXT_OFFSET, Cell::new(ctx_raw));
            write_field(b, FUNCTION_FEEDBACK_CELL_OFFSET, Cell::new(RawValue::NULL));
            write_field(b, FUNCTION_ENTRY_OFFSET, Cell::new(0usize));
            write_field(b, FUNCTION_INITIAL_SHAPE_OFFSET, Cell::new(RawValue::NULL));
            write_field(b, FUNCTION_HOME_OBJECT_OFFSET, Cell::new(RawValue::NULL));
            write_field(b, FUNCTION_FLAT_PREFIX_SIZE, HeapRefCell::new(func));
        }
    });
    if existing_sfi.is_none() {
        let func_root = TempRoot::new(cell);
        let code_cell = cell_function_data_ref(func_root.cell_ptr())
            .borrow()
            .code
            .cell_ptr();
        let sfi_cell = CodeBlock::shared_function_info_for_cell(code_cell, heap);
        let live = func_root.cell_ptr();
        cell_function_set_sfi(live, sfi_cell);
        cell_function_data_ref(live).borrow().set_owner(live);
        live
    } else {
        cell_function_data_ref(cell).borrow().set_owner(cell);
        mark_dirty_cell(cell);
        cell
    }
}

/// Allocates a 40B [`MapObjectCell`] with lazy off-heap [`OrderedMap`] allocation.
///
/// Empty maps skip off-heap `Box` allocation and GC finalizer registration entirely.
#[must_use]
pub fn alloc_map_cell_in(
    shape: CellPtr,
    flags: ObjectFlags,
    data: Option<OrderedMap<JsValue>>,
    heap: &mut Heap,
) -> CellPtr {
    match data {
        Some(map) if !map.is_empty() => {
            let ptr = Box::into_raw(Box::new(HeapRefCell::new(map))) as usize;
            let cell = heap.alloc_heap_shaped_raw(shape, size_of::<MapObjectCell>(), |base| {
                // SAFETY: `base` is 8-byte aligned and writable for 40 bytes.
                unsafe {
                    ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
                    write_field(base, OBJECT_HEADER_SIZE, Cell::new(ptr));
                }
            });
            mark_dirty_cell(cell);
            cell
        }
        _ => heap.alloc_heap_shaped_raw_lazy_fin(shape, size_of::<MapObjectCell>(), |base| {
            // SAFETY: `base` is 8-byte aligned and writable for 40 bytes.
            unsafe {
                ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
                write_field(base, OBJECT_HEADER_SIZE, Cell::new(0usize));
            }
        }),
    }
}

/// Allocates the fixed-layout or native heap cell matching `T`.
#[must_use]
pub fn alloc_object_cell_in<T: NativeObject>(
    shape: CellPtr,
    flags: ObjectFlags,
    data: T,
    heap: &mut Heap,
) -> CellPtr {
    let id = TypeId::of::<T>();
    if id == TypeId::of::<OrdinaryObject>() {
        alloc_ordinary_cell_in(shape, flags, heap)
    } else if id == TypeId::of::<Array>() {
        alloc_array_cell_in(shape, flags, 0, heap)
    } else if id == TypeId::of::<ArrayBuffer>() {
        let mut ab: ArrayBuffer = take_typed(data);
        let key = ab.take_init_detach_key();
        let key_is_obj = key.is_object();
        let cell = heap.alloc_heap_shaped_raw(shape, size_of::<ArrayBufferObjectCell>(), |b| {
            let (ptr, len, max, ab_flags) = ab.compute_flat_fields();
            // SAFETY: `b` is 8-byte aligned and writable for `ArrayBufferObjectCell` fields.
            unsafe {
                ObjectHeader::init_fields_raw(b, RawValue::NULL, RawValue::NULL, flags);
                write_field(b, ARRAY_BUFFER_DATA_OFFSET, Cell::new(ptr));
                write_field(b, ARRAY_BUFFER_BYTE_LENGTH_OFFSET, Cell::new(len));
                write_field(b, ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET, Cell::new(max));
                write_field(b, ARRAY_BUFFER_FLAGS_OFFSET, Cell::new(ab_flags));
                write_field(b, 60, 0u32);
                write_field(b, 64, TracedValue::from_js_value(key));
                write_field(b, 72, RefCell::new(ab));
            }
        });
        if key_is_obj {
            mark_dirty_cell(cell);
        }
        cell
    } else if id == TypeId::of::<TypedArray>() {
        let ta = coerce_any(&data)
            .downcast_ref::<TypedArray>()
            .expect("TypedArray");
        alloc_view_cell_in(
            shape,
            flags,
            ta.viewed_array_buffer(),
            ta.byte_offset(),
            ta.raw_array_length(),
            Some(ta.kind() as u8),
            heap,
        )
    } else if id == TypeId::of::<DataView>() {
        let dv = coerce_any(&data)
            .downcast_ref::<DataView>()
            .expect("DataView");
        alloc_view_cell_in(
            shape,
            flags,
            &dv.viewed_array_buffer,
            dv.byte_offset,
            dv.byte_length,
            None,
            heap,
        )
    } else if id == TypeId::of::<OrdinaryFunction>() {
        alloc_function_cell_in(shape, flags, take_typed(data), heap)
    } else if id == TypeId::of::<OrderedMap<JsValue>>() {
        alloc_map_cell_in(shape, flags, Some(take_typed(data)), heap)
    } else {
        let vtable = data.internal_methods();
        alloc_native_cell_in(shape, flags, vtable, data, heap)
    }
}

/// Allocates a 56B non-generic [`NativeObjectCell`].
#[must_use]
pub fn alloc_native_cell_in<T: NativeObject>(
    shape: CellPtr,
    flags: ObjectFlags,
    vtable: &'static InternalObjectMethods,
    data: T,
    heap: &mut Heap,
) -> CellPtr {
    let boxed: Box<dyn NativeCellData> = Box::new(NativeBox(HeapRefCell::new(NativeSlot {
        unit: (),
        inner: data,
    })));
    heap.alloc_heap_shaped_raw(shape, size_of::<NativeObjectCell>(), |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 56 bytes at verified field offsets.
        unsafe {
            ObjectHeader::init_fields_raw(base, RawValue::NULL, RawValue::NULL, flags);
            write_field(base, offset_of!(NativeObjectCell, vtable), vtable);
            write_field(base, offset_of!(NativeObjectCell, data), boxed);
        }
    })
}

// ---- Dynamic type checks and downcasting ----

thread_local! {
    static ORDINARY_ZST_POOL: &'static [RefCell<OrdinaryObject>; 16] =
        Box::leak(Box::new(core::array::from_fn(|_| RefCell::new(OrdinaryObject))));
    static ARRAY_ZST_POOL: &'static [RefCell<Array>; 16] =
        Box::leak(Box::new(core::array::from_fn(|_| RefCell::new(Array))));
    static EMPTY_MAP_POOL: &'static [HeapRefCell<OrderedMap<JsValue>>; 16] =
        Box::leak(Box::new(core::array::from_fn(|_| HeapRefCell::new(OrderedMap::new()))));
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
pub fn cell_map_get_raw(cell: CellPtr, key: RawValue) -> Result<Option<RawValue>, ()> {
    if !cell_is_map(cell) {
        return Err(());
    }
    let Some(ptr) = map_cell_inner_ptr(cell) else {
        return Ok(None);
    };
    // SAFETY: Verified non-empty `MapObjectCell`; pointer lives until finalization.
    let map = unsafe { &*ptr }.borrow();
    Ok(map.get_raw(key))
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_map_has_raw(cell: CellPtr, key: RawValue) -> Option<bool> {
    if !cell_is_map(cell) {
        return None;
    }
    let Some(ptr) = map_cell_inner_ptr(cell) else {
        return Some(false);
    };
    // SAFETY: Verified non-empty `MapObjectCell`; pointer lives until finalization.
    let map = unsafe { &*ptr }.borrow();
    Some(map.contains_raw(key))
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_map_delete_raw(cell: CellPtr, key: RawValue) -> Option<bool> {
    if !cell_is_map(cell) {
        return None;
    }
    let Some(ptr) = map_cell_inner_ptr(cell) else {
        return Some(false);
    };
    // SAFETY: Verified non-empty `MapObjectCell`; pointer lives until finalization.
    let mut map = unsafe { &*ptr }.borrow_mut();
    // Removing an entry can never introduce a new old->young reference.
    Some(map.remove_raw(key))
}

/// 仅初始化堆外的锁计数器，不增加 GC 引用。空 Map 也要保留锁以观察后续插入。
#[inline]
pub(crate) fn cell_map_iterator_lock_handle(cell: CellPtr) -> std::rc::Rc<Cell<u32>> {
    assert!(cell_is_map(cell), "Map iterator requires a Map");
    map_cell_ensure_inner(cell).borrow_mut().lock_handle()
}

/// 迭代器持有的 Map 在加锁时已初始化。每步重新借用，保留重入冲突的回退路径。
#[inline]
pub(crate) fn cell_map_iterator_entries(
    map: &crate::heap::HeapObj<OrderedMap<JsValue>>,
) -> Option<Ref<'_, OrderedMap<JsValue>>> {
    let cell = map.cell_ptr();
    if !cell_is_map(cell) {
        return None;
    }
    map_cell_ensure_inner(cell).try_borrow().ok()
}

/// 最后一个迭代器释放锁后，只移除墓碑并重排已有条目，不增加 GC 引用。
#[inline]
pub(crate) fn cell_map_compact_after_iteration(cell: CellPtr) {
    assert!(cell_is_map(cell), "Map iterator requires a Map");
    map_cell_ensure_inner(cell).borrow_mut().drop_tombstones();
}

/// 仅允许移动游标或移除迭代器已有的 Map 引用，不向调用方暴露免写屏障的可变借用。
#[inline]
pub(crate) fn cell_advance_map_iterator(cell: CellPtr, require_entry: bool) -> RawMapStep {
    if cell_is_fixed_layout(cell) {
        return RawMapStep::NotApplicable;
    }
    let Some(slot) = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<MapIterator>>>()
    else {
        return RawMapStep::NotApplicable;
    };
    let Ok(mut guard) = slot.try_borrow_mut() else {
        return RawMapStep::NotApplicable;
    };
    guard.inner.advance_raw_inner(require_entry)
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_map_set_raw(cell: CellPtr, key: RawValue, val: RawValue) -> bool {
    if !cell_is_map(cell) {
        return false;
    }
    let mut map = map_cell_ensure_inner(cell).borrow_mut();
    map.insert_raw(key, val);
    boa_heap::mark_dirty_edge(cell, key);
    boa_heap::mark_dirty_edge(cell, val);
    true
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_set_add_raw(cell: CellPtr, val: RawValue) -> Option<bool> {
    if cell_is_fixed_layout(cell) {
        return None;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<crate::builtins::set::ordered_set::OrderedSet>>>()?;
    let added = rc.borrow_mut().inner.add_raw(val);
    boa_heap::mark_dirty_edge(cell, val);
    Some(added)
}

#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline]
#[must_use]
pub fn cell_set_delete_raw(cell: CellPtr, val: RawValue) -> Option<bool> {
    if cell_is_fixed_layout(cell) {
        return None;
    }
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<crate::builtins::set::ordered_set::OrderedSet>>>()?;
    // Deleting can never introduce a new old->young pointer.
    Some(rc.borrow_mut().inner.delete_raw(val))
}

#[inline]
#[must_use]
pub fn cell_is<U: NativeObject>(cell: CellPtr) -> bool {
    match cell_shape(cell).instance_type {
        InstanceType::Ordinary => TypeId::of::<U>() == TypeId::of::<OrdinaryObject>(),
        InstanceType::Array => TypeId::of::<U>() == TypeId::of::<Array>(),
        InstanceType::ArrayBuffer => TypeId::of::<U>() == TypeId::of::<ArrayBuffer>(),
        InstanceType::TypedArray => TypeId::of::<U>() == TypeId::of::<TypedArray>(),
        InstanceType::DataView => TypeId::of::<U>() == TypeId::of::<DataView>(),
        InstanceType::Function => TypeId::of::<U>() == TypeId::of::<OrdinaryFunction>(),
        InstanceType::Map => TypeId::of::<U>() == TypeId::of::<OrderedMap<JsValue>>(),
        _ => cell_native_ref(cell).data.data_type_id() == TypeId::of::<U>(),
    }
}

#[inline]
fn coerce_any<T: 'static>(v: &T) -> &dyn Any {
    v
}

#[inline]
fn coerce_any_mut<T: 'static>(v: &mut T) -> &mut dyn Any {
    v
}

#[inline]
fn borrow_zst_ref<'a, Z: NativeObject, U: NativeObject>(
    pool: &'static [RefCell<Z>; 16],
) -> Option<Ref<'a, U>> {
    let r = pool.iter().find_map(|s| s.try_borrow().ok())?;
    Some(Ref::map(r, |v| {
        coerce_any(v).downcast_ref::<U>().expect("ZST TypeId")
    }))
}

#[inline]
fn borrow_zst_mut<'a, Z: NativeObject, U: NativeObject>(
    pool: &'static [RefCell<Z>; 16],
    cell: CellPtr,
) -> Option<RefMut<'a, U>> {
    let g = pool.iter().find_map(|s| s.try_borrow_mut().ok())?;
    mark_dirty_cell(cell);
    Some(RefMut::map(g, |v| {
        coerce_any_mut(v).downcast_mut::<U>().expect("ZST TypeId")
    }))
}

#[inline]
#[track_caller]
fn cell_downcast_ref_inner<'a, U: NativeObject>(
    cell: CellPtr,
    fallible: bool,
) -> Option<Ref<'a, U>> {
    match cell_shape(cell).instance_type {
        InstanceType::Ordinary => (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>())
            .then(|| borrow_zst_ref::<OrdinaryObject, U>(ORDINARY_ZST_POOL.with(|p| *p)))?,
        InstanceType::Array => (TypeId::of::<U>() == TypeId::of::<Array>())
            .then(|| borrow_zst_ref::<Array, U>(ARRAY_ZST_POOL.with(|p| *p)))?,
        InstanceType::ArrayBuffer if TypeId::of::<U>() == TypeId::of::<ArrayBuffer>() => {
            let b = &cell_array_buffer_ref(cell).backing;
            let g = if fallible {
                b.try_borrow().ok()?
            } else {
                b.borrow()
            };
            Some(Ref::map(g, |ab| {
                coerce_any(ab).downcast_ref::<U>().expect("ArrayBuffer")
            }))
        }
        InstanceType::Function if TypeId::of::<U>() == TypeId::of::<OrdinaryFunction>() => {
            let rc = cell_function_data_ref(cell);
            let g = if fallible {
                rc.try_borrow().ok()?
            } else {
                rc.borrow()
            };
            g.set_owner(cell);
            Some(Ref::map(g, |f| {
                coerce_any(f).downcast_ref::<U>().expect("OrdinaryFunction")
            }))
        }
        InstanceType::Map if TypeId::of::<U>() == TypeId::of::<OrderedMap<JsValue>>() => {
            if let Some(ptr) = map_cell_inner_ptr(cell) {
                // SAFETY: Verified non-empty `MapObjectCell`; pointer lives until finalization.
                let rc = unsafe { &*ptr };
                let g = if fallible {
                    rc.try_borrow().ok()?
                } else {
                    rc.borrow()
                };
                Some(Ref::map(g, |m| {
                    coerce_any(m).downcast_ref::<U>().expect("OrderedMap")
                }))
            } else {
                let pool = EMPTY_MAP_POOL.with(|p| *p);
                let g = pool.iter().find_map(|s| s.try_borrow().ok())?;
                Some(Ref::map(g, |m| {
                    coerce_any(m).downcast_ref::<U>().expect("OrderedMap")
                }))
            }
        }
        InstanceType::ArrayBuffer
        | InstanceType::TypedArray
        | InstanceType::DataView
        | InstanceType::Function
        | InstanceType::Map => None,
        _ => {
            let rc = cell_native_ref(cell)
                .data
                .as_any_refcell()
                .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
            let g = if fallible {
                rc.try_borrow().ok()?
            } else {
                rc.borrow()
            };
            Some(Ref::map(g, |slot| &slot.inner))
        }
    }
}

#[inline]
#[track_caller]
fn cell_downcast_mut_inner<'a, U: NativeObject>(
    cell: CellPtr,
    fallible: bool,
) -> Option<RefMut<'a, U>> {
    match cell_shape(cell).instance_type {
        InstanceType::Ordinary => (TypeId::of::<U>() == TypeId::of::<OrdinaryObject>())
            .then(|| borrow_zst_mut::<OrdinaryObject, U>(ORDINARY_ZST_POOL.with(|p| *p), cell))?,
        InstanceType::Array => (TypeId::of::<U>() == TypeId::of::<Array>())
            .then(|| borrow_zst_mut::<Array, U>(ARRAY_ZST_POOL.with(|p| *p), cell))?,
        InstanceType::ArrayBuffer if TypeId::of::<U>() == TypeId::of::<ArrayBuffer>() => {
            let b = &cell_array_buffer_ref(cell).backing;
            let mut g = if fallible {
                b.try_borrow_mut().ok()?
            } else {
                b.borrow_mut()
            };
            g.set_owner(cell);
            Some(RefMut::map(g, |ab| {
                coerce_any_mut(ab).downcast_mut::<U>().expect("ArrayBuffer")
            }))
        }
        InstanceType::Function if TypeId::of::<U>() == TypeId::of::<OrdinaryFunction>() => {
            let rc = cell_function_data_ref(cell);
            let g = if fallible {
                rc.try_borrow_mut().ok()?
            } else {
                rc.borrow_mut()
            };
            g.set_owner(cell);
            mark_dirty_cell(cell);
            Some(RefMut::map(g, |f| {
                coerce_any_mut(f)
                    .downcast_mut::<U>()
                    .expect("OrdinaryFunction")
            }))
        }
        InstanceType::Map if TypeId::of::<U>() == TypeId::of::<OrderedMap<JsValue>>() => {
            let rc = map_cell_ensure_inner(cell);
            let g = if fallible {
                rc.try_borrow_mut().ok()?
            } else {
                rc.borrow_mut()
            };
            mark_dirty_cell(cell);
            Some(RefMut::map(g, |m| {
                coerce_any_mut(m).downcast_mut::<U>().expect("OrderedMap")
            }))
        }
        InstanceType::ArrayBuffer
        | InstanceType::TypedArray
        | InstanceType::DataView
        | InstanceType::Function
        | InstanceType::Map => None,
        _ => {
            let rc = cell_native_ref(cell)
                .data
                .as_any_refcell()
                .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
            let g = if fallible {
                rc.try_borrow_mut().ok()?
            } else {
                rc.borrow_mut()
            };
            mark_dirty_cell(cell);
            Some(RefMut::map(g, |slot| &mut slot.inner))
        }
    }
}

#[inline]
#[track_caller]
pub fn cell_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    cell_downcast_ref_inner::<U>(cell, false)
}

#[inline]
#[track_caller]
pub fn cell_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    cell_downcast_mut_inner::<U>(cell, false)
}

#[inline]
pub fn cell_try_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    cell_downcast_ref_inner::<U>(cell, true)
}

/// Fast direct read-only borrow for a caller-verified `NativeObjectCell` (e.g. after checking a
/// native builtin's template `Shape`), preserving full `TypeId` and `RefCell` borrow checks while
/// skipping `InstanceType` dispatch and `Ref::map` wrapping.
#[inline]
pub fn cell_with_native_downcast_ref<U: NativeObject, R>(
    cell: CellPtr,
    f: impl FnOnce(&U) -> R,
) -> Option<R> {
    let rc = cell_native_ref(cell)
        .data
        .as_any_refcell()
        .downcast_ref::<HeapRefCell<NativeSlot<U>>>()?;
    let g = rc.try_borrow().ok()?;
    Some(f(&g.inner))
}

#[inline]
pub fn cell_try_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    cell_downcast_mut_inner::<U>(cell, true)
}

#[inline]
pub fn cell_borrow_native_unit<'a>(cell: CellPtr) -> Result<Ref<'a, ()>, BorrowError> {
    cell_native_ref(cell).data.try_borrow_unit()
}

#[inline]
pub fn cell_borrow_native_mut_unit<'a>(cell: CellPtr) -> Result<RefMut<'a, ()>, BorrowMutError> {
    let guard = cell_native_ref(cell).data.try_borrow_mut_unit()?;
    mark_dirty_cell(cell);
    Ok(guard)
}

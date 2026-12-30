//! Unsafe memory primitives, cell headers, and aligned backing regions.
//!
//! All `unsafe` code in `boa_heap` lives in this module; every other module is
//! `#![forbid(unsafe_code)]`.

use core::alloc::Layout;
use core::any::TypeId;
use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{align_of, size_of};
use core::ptr::{self, NonNull};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error};

use boa_jit_abi::{
    CELL_ALIGN, FORWARDING_BIT, HEAP_SHAPE_BIT, RawValue, SHAPE_INSTANCE_KIND_OFFSET,
};

use crate::gc::Visitor;
use crate::immix::BlockSideTable;
use crate::managed::{ManagedCell, managed_shape};
use crate::trace::Trace;

mod global_slab;
mod immix_pool;
mod scope_arena;
pub(crate) use global_slab::{GlobalSlab, GlobalSlabPtr};
pub use global_slab::{
    GlobalSlot, GlobalSlotHeader, RawGlobalSlot, RawWeakSlot, clone_raw_global, clone_raw_weak,
    drop_raw_global, drop_raw_weak, raw_global_equals, raw_global_value, raw_weak_cell_ptr,
};
pub(crate) use immix_pool::ImmixBlockPool;
use immix_pool::ImmixSlotLease;
pub(crate) use scope_arena::{RawScopeSlot, ScopeArena, ScopeArenaInner};

/// Size and alignment in bytes of every `ImmixSpace` block (32 `KiB`).
pub const BLOCK_SIZE: usize = 32 * 1024;
/// Size in bytes of every `ImmixSpace` line (256 B).
pub const LINE_SIZE: usize = 256;
/// Number of lines in one `ImmixSpace` block (128).
pub const LINES_PER_BLOCK: usize = BLOCK_SIZE / LINE_SIZE;
/// Bitmask aligning any address inside an `ImmixSpace` block down to its block base.
pub const BLOCK_MASK: usize = !(BLOCK_SIZE - 1);
/// Maximum byte size routed to `ImmixSpace`; larger cells go to `LargeSpace` (16 `KiB` + 256 B,
/// covering 2048-slot dense `ElementsCell`s without hitting global `LargeSpace` malloc/free).
pub const LARGE_THRESHOLD: usize = 16 * 1024 + 256;
/// Number of `u64` words in a per-block bitmap with 1 bit per 8 bytes (64).
pub const BITMAP_WORDS: usize = BLOCK_SIZE / CELL_ALIGN / 64;
/// Byte size of the leading header reserved in every `ImmixSpace` block: offset `0..8` holds the
/// owning [`GlobalSlabPtr`], and offset `8..16` holds `*const BlockSideTable` for fast write
/// barriers without borrowing [`crate::Heap`].
pub const IMMIX_HEADER_BYTES: usize = 2 * CELL_ALIGN;
/// Low-bit marker (`bit 1`) placed in `LargeSpace` and `PermSpace` cell headers to indicate that
/// the owning [`GlobalSlab`] pointer is stored at `cell.addr() - CELL_ALIGN`.
pub const PREFIX_SLAB_BIT: usize = 0x2;
/// Bitmask of all low header flag bits (`FORWARDING_BIT | PREFIX_SLAB_BIT | HEAP_SHAPE_BIT`).
pub(crate) const HEADER_FLAGS_MASK: usize = FORWARDING_BIT | PREFIX_SLAB_BIT | HEAP_SHAPE_BIT;

const _: () = {
    assert!(BLOCK_SIZE.is_power_of_two() && LINE_SIZE.is_power_of_two() && CELL_ALIGN == 8);
    assert!(LINES_PER_BLOCK == 128 && BITMAP_WORDS == 64 && LARGE_THRESHOLD < BLOCK_SIZE);
    assert!(IMMIX_HEADER_BYTES == 16 && IMMIX_HEADER_BYTES < LINE_SIZE);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<*const BlockSideTable>() == CELL_ALIGN);
    assert!(size_of::<CellHeader>() == CELL_ALIGN && align_of::<CellHeader>() == CELL_ALIGN);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<CellHeader>() == size_of::<usize>());
    assert!(size_of::<Cell<RawValue>>() == CELL_ALIGN);
    assert!(align_of::<CellShape>() >= CELL_ALIGN);
    assert!((FORWARDING_BIT & PREFIX_SLAB_BIT) == 0);
    assert!((FORWARDING_BIT & HEAP_SHAPE_BIT) == 0);
    assert!((PREFIX_SLAB_BIT & HEAP_SHAPE_BIT) == 0);
    assert!(HEADER_FLAGS_MASK == 0x7);
    assert!((HEADER_FLAGS_MASK & !(CELL_ALIGN - 1)) == 0);
    assert!(SHAPE_INSTANCE_KIND_OFFSET == CELL_ALIGN);
};

/// Rounds `size` up to the next multiple of power-of-two `align`.
///
/// # Panics
///
/// Panics if rounding `size` up overflows `usize`.
#[must_use]
pub const fn align_up(size: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    match size.checked_add(align - 1) {
        Some(v) => v & !(align - 1),
        None => panic!("size overflow in align_up"),
    }
}

/// Leading 8-byte header stored at the start of every heap cell.
///
/// Live cells store an 8-byte-aligned `&'static CellShape` pointer (bit `0` clear; bit `1`
/// [`PREFIX_SLAB_BIT`] set for `LargeSpace` and `PermSpace` cells whose owning slab pointer lives
/// at `-CELL_ALIGN`). During J2b moving collection, evacuated source cells temporarily hold
/// `(new_ptr.addr() | FORWARDING_BIT)`.
#[cfg_attr(target_pointer_width = "64", repr(C))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellHeader(NonNull<CellShape>, #[cfg(target_pointer_width = "32")] u32);

impl CellHeader {
    #[inline]
    const fn from_non_null(ptr: NonNull<CellShape>) -> Self {
        #[cfg(target_pointer_width = "64")]
        {
            Self(ptr)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Self(ptr, 0)
        }
    }

    /// Creates a header pointing to a static [`CellShape`].
    #[must_use]
    pub const fn new(shape: &'static CellShape) -> Self {
        Self::from_non_null(NonNull::from_ref(shape))
    }

    /// Creates a header pointing to a heap `ShapeCell` tagged with [`HEAP_SHAPE_BIT`].
    #[must_use]
    pub fn from_heap_shape(shape: CellPtr) -> Self {
        let tagged = shape
            .0
            .as_ptr()
            .cast::<CellShape>()
            .map_addr(|addr| addr | HEAP_SHAPE_BIT);
        // SAFETY: `shape` is non-null and 8-byte aligned; bit 2 preserves non-null provenance.
        Self::from_non_null(unsafe { NonNull::new_unchecked(tagged) })
    }

    /// Returns a copy of this header with [`PREFIX_SLAB_BIT`] set.
    #[must_use]
    pub fn with_prefix_slab(self) -> Self {
        debug_assert!(!self.is_forwarded());
        let tagged = self.0.as_ptr().map_addr(|addr| addr | PREFIX_SLAB_BIT);
        // SAFETY: Setting `PREFIX_SLAB_BIT` keeps `self.0` non-null with intact provenance.
        Self::from_non_null(unsafe { NonNull::new_unchecked(tagged) })
    }

    /// Returns `true` if [`PREFIX_SLAB_BIT`] is set on this header word.
    #[must_use]
    pub fn has_prefix_slab(self) -> bool {
        ((self.0.as_ptr() as usize) & PREFIX_SLAB_BIT) != 0
    }

    /// Returns `true` if [`HEAP_SHAPE_BIT`] is set on a non-forwarded header word.
    #[must_use]
    pub fn has_heap_shape(self) -> bool {
        let word = self.0.as_ptr() as usize;
        (word & FORWARDING_BIT) == 0 && (word & HEAP_SHAPE_BIT) != 0
    }

    /// Returns the raw heap `ShapeCell` pointer if [`HEAP_SHAPE_BIT`] is set.
    #[must_use]
    pub fn heap_shape(self) -> Option<CellPtr> {
        self.has_heap_shape()
            .then(|| CellPtr::from_addr((self.0.as_ptr() as usize) & !HEADER_FLAGS_MASK))
            .flatten()
    }

    /// Returns `true` if this header currently stores a moving-GC forwarding pointer.
    #[must_use]
    pub fn is_forwarded(self) -> bool {
        ((self.0.as_ptr() as usize) & FORWARDING_BIT) != 0
    }

    /// Returns the destination [`CellPtr`] if this header is forwarded, or `None` otherwise.
    #[must_use]
    pub fn forwarding_target(self) -> Option<CellPtr> {
        let word = self.0.as_ptr() as usize;
        ((word & FORWARDING_BIT) != 0)
            .then(|| CellPtr::from_addr(word & !FORWARDING_BIT))
            .flatten()
    }

    /// Returns the static [`CellShape`] referenced by this header.
    ///
    /// # Panics
    ///
    /// Panics if this header holds a forwarding pointer or a heap shape ([`HEAP_SHAPE_BIT`]).
    #[must_use]
    pub fn shape(self) -> &'static CellShape {
        assert!(
            !self.is_forwarded() && !self.has_heap_shape(),
            "cannot read static CellShape from a forwarded or heap-shaped CellHeader"
        );
        let clean = self.0.as_ptr().map_addr(|addr| addr & !HEADER_FLAGS_MASK);
        // SAFETY: Non-forwarded, non-heap-shaped `CellHeader` values are constructed from
        // 8-byte-aligned `&'static CellShape` pointers, optionally tagged with `PREFIX_SLAB_BIT`.
        // Masking off `HEADER_FLAGS_MASK` with `map_addr` preserves provenance.
        unsafe { &*clean }
    }
}

/// Returns `true` when two static [`CellShape`] references describe the same cell type `T`.
///
/// Falls back to [`CellKind::type_id`] so promoted generic shapes (such as [`managed_shape`])
/// still match across codegen units and crates where static pointer addresses may differ.
#[inline]
#[must_use]
#[allow(clippy::trivially_copy_pass_by_ref)]
pub(crate) fn shapes_match<T: 'static>(
    actual: &'static CellShape,
    expected: &'static CellShape,
) -> bool {
    ptr::eq(actual, expected)
        || ((actual.kind.type_id)() == TypeId::of::<T>()
            && (expected.kind.type_id)() == TypeId::of::<T>())
}

/// Static descriptor referenced by every cell's leading [`CellHeader`].
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
pub struct CellShape {
    /// Sizing, tracing, and finalization rules shared by all cells with this shape.
    pub kind: &'static CellKind,
}

/// Rule describing how a cell's byte size is computed.
#[derive(Clone, Copy)]
pub enum SizeRule {
    /// Fixed unaligned byte size matching `size_of::<T>()`.
    Fixed(usize),
    /// Variable byte size computed from the initialized cell.
    Dynamic(fn(CellRef<'_>) -> usize),
}

impl fmt::Debug for SizeRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fixed(n) => write!(f, "Fixed({n})"),
            Self::Dynamic(_) => f.write_str("Dynamic(..)"),
        }
    }
}

struct UntypedCell;

/// Default [`CellKind::type_id`] callback for untyped or dynamic cells that do not wrap a single
/// [`ManagedCell<T>`] payload type.
#[must_use]
pub fn untyped_cell_type_id() -> TypeId {
    TypeId::of::<UntypedCell>()
}

/// Metadata defining sizing, tracing, and optional finalization for a family of cells.
#[derive(Clone, Copy)]
pub struct CellKind {
    /// Diagnostic name of this cell kind.
    pub name: &'static str,
    /// Size rule for cells of this kind.
    pub size: SizeRule,
    /// Outgoing reference tracer invoked during GC marking and verification.
    pub trace: fn(CellRef<'_>, &mut Visitor),
    /// Optional finalizer called once on cell death or when the heap is dropped.
    pub finalize: Option<fn(CellRef<'_>)>,
    /// Stable [`TypeId`] provider for cross-CGU type identity checks without borrowing [`crate::Heap`].
    ///
    /// For [`ManagedCell<T>`] shapes this returns `TypeId::of::<ManagedCell<T>>()`. Prefer
    /// [`CellPtr::is_managed`] when checking managed cells.
    pub type_id: fn() -> TypeId,
}

impl fmt::Debug for CellKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CellKind({}, {:?})", self.name, self.size)
    }
}

/// Opaque, copyable handle to an allocated heap cell; borrow via [`crate::Heap::cell_ref`].
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CellPtr(NonNull<CellHeader>);

impl CellPtr {
    /// Returns the raw byte address of the cell start.
    #[inline]
    #[must_use]
    pub fn addr(self) -> usize {
        self.0.as_ptr() as usize
    }

    /// Returns a provenance-preserving byte pointer to the start of this cell.
    #[inline]
    #[must_use]
    pub fn as_ptr(self) -> *mut u8 {
        self.0.as_ptr().cast::<u8>()
    }

    /// Encodes this cell address as a NaN-boxed [`RawValue`] object pointer.
    #[inline]
    #[must_use]
    pub fn to_raw_value(self) -> Option<RawValue> {
        RawValue::from_object_addr(self.addr())
    }

    /// Encodes this cell address as a NaN-boxed [`RawValue`] in-heap `StringCell` pointer.
    #[inline]
    #[must_use]
    pub fn to_heap_string_raw_value(self) -> Option<RawValue> {
        RawValue::from_heap_string_addr(self.addr())
    }

    /// Encodes this cell address as a NaN-boxed [`RawValue`] preserving the original GC tag
    /// (`OBJECT_TAG` or `HEAP_STRING_TAG`) of `original`.
    #[inline]
    #[must_use]
    pub(crate) fn to_relocated_raw_value(self, original: RawValue) -> Option<RawValue> {
        let tag_bits = original.to_bits() & boa_jit_abi::TAG_MASK;
        RawValue::from_gc_tagged_addr(tag_bits, self.addr())
    }

    /// Returns `true` if this live, non-forwarded cell is a [`ManagedCell<T>`].
    ///
    /// Uses [`CellKind::type_id`] as a cross-CGU fallback so type checks do not rely on static
    /// `&CellShape` pointer identity across crates or codegen units.
    #[inline]
    #[must_use]
    pub fn is_managed<T: Trace + 'static>(self) -> bool {
        if (self.read_header_word() & (FORWARDING_BIT | HEAP_SHAPE_BIT)) != 0 {
            return false;
        }
        let shape = self.as_cell_ref().shape();
        ptr::eq(shape, managed_shape::<T>())
            || (shape.kind.type_id)() == TypeId::of::<ManagedCell<T>>()
    }

    /// Reconstructs a `CellPtr` from an aligned non-zero cell address (e.g. from a JIT cache).
    #[inline]
    #[must_use]
    pub fn from_addr(addr: usize) -> Option<Self> {
        let ok = addr != 0 && addr.is_multiple_of(CELL_ALIGN);
        ok.then(|| NonNull::new(ptr::with_exposed_provenance_mut(addr)))?
            .map(Self)
    }

    #[inline]
    pub(crate) fn from_object_raw_value(raw: RawValue) -> Option<Self> {
        raw.is_object()
            .then(|| raw.as_pointer_addr())
            .flatten()
            .and_then(Self::from_addr)
    }

    #[inline]
    pub(crate) fn from_gc_raw_value(raw: RawValue) -> Option<Self> {
        raw.is_gc_cell()
            .then(|| raw.as_pointer_addr())
            .flatten()
            .and_then(Self::from_addr)
    }

    #[inline]
    pub(crate) fn from_heap_string_raw_value(raw: RawValue) -> Option<Self> {
        raw.is_heap_string()
            .then(|| raw.as_pointer_addr())
            .flatten()
            .and_then(Self::from_addr)
    }

    #[inline]
    pub(crate) fn read_header_word(self) -> usize {
        // SAFETY: Only invoked on verified live cell addresses aligned to `CELL_ALIGN`.
        unsafe { self.0.as_ptr().cast::<usize>().read() }
    }

    #[inline]
    pub(crate) fn as_cell_ref<'a>(self) -> CellRef<'a> {
        CellRef(self, PhantomData)
    }
}

/// Short-lived borrowed view of a live heap cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRef<'a>(CellPtr, PhantomData<&'a CellHeader>);

impl<'a> CellRef<'a> {
    /// Returns the [`CellPtr`] for this borrowed cell.
    #[must_use]
    pub const fn cell_ptr(self) -> CellPtr {
        self.0
    }

    /// Returns a provenance-preserving read-only byte pointer to the start of this cell.
    #[must_use]
    pub fn as_ptr(self) -> *const u8 {
        self.0.as_ptr()
    }

    /// Returns the static [`CellShape`] stored in this cell's leading header.
    ///
    /// # Panics
    /// Panics if this cell uses a heap-allocated shape ([`HEAP_SHAPE_BIT`]).
    #[must_use]
    pub fn shape(self) -> &'static CellShape {
        // SAFETY: `CellRef` is only built for live, initialized cells with valid headers.
        let header = unsafe { self.0.0.as_ref() };
        debug_assert!(((header.0.as_ptr() as usize) & FORWARDING_BIT) == 0);
        header.shape()
    }

    /// Returns this cell's heap `ShapeCell` if [`HEAP_SHAPE_BIT`] is set, following at most one
    /// moving-GC forwarding pointer if the shape was already evacuated in the current cycle.
    #[must_use]
    pub fn heap_shape(self) -> Option<CellPtr> {
        let word = self.0.read_header_word();
        debug_assert!((word & FORWARDING_BIT) == 0);
        if (word & HEAP_SHAPE_BIT) == 0 {
            return None;
        }
        let shape_ptr = CellPtr::from_addr(word & !HEADER_FLAGS_MASK)?;
        Some(read_forwarding(shape_ptr).unwrap_or(shape_ptr))
    }

    /// Returns the [`CellKind`] for this cell, resolving [`HEAP_SHAPE_BIT`] via `instance_kind`.
    #[must_use]
    pub fn kind(self) -> &'static CellKind {
        self.heap_shape()
            .map_or_else(|| self.shape().kind, read_shape_instance_kind)
    }

    pub(crate) fn raw_byte_size(self) -> usize {
        match self.kind().size {
            SizeRule::Fixed(size) => size,
            SizeRule::Dynamic(compute) => compute(self),
        }
    }

    /// Returns the 8-byte aligned heap footprint of this cell.
    #[must_use]
    pub fn byte_size(self) -> usize {
        align_up(self.raw_byte_size(), CELL_ALIGN)
    }

    /// Downcasts this cell to `&'a T` after checking shape identity, alignment, and size.
    #[must_use]
    pub fn downcast_ref<T: 'static>(self, expected_shape: &'static CellShape) -> Option<&'a T> {
        if self.heap_shape().is_some() {
            return None;
        }
        let shape = self.shape();
        let same_type = shapes_match::<T>(shape, expected_shape);
        let ok = same_type && align_of::<T>() <= CELL_ALIGN && size_of::<T>() <= self.byte_size();
        // SAFETY: Shape or `TypeId` identity, alignment <= `CELL_ALIGN`, and bounds were verified.
        ok.then(|| unsafe { &*self.0.0.as_ptr().cast::<T>() })
    }

    /// Reads the leading `u64` word right after [`CellHeader`] without calling [`SizeRule::Dynamic`].
    #[must_use]
    pub fn read_dynamic_len_word(self) -> u64 {
        // SAFETY: Dynamic cells calling this store an initialized `u64` at byte offset 8.
        unsafe { self.0.0.as_ptr().cast::<u64>().add(1).read() }
    }

    /// Views the payload immediately following [`CellHeader`] as mutable [`Cell<RawValue>`] slots.
    #[must_use]
    pub fn payload_values(self) -> &'a [Cell<RawValue>] {
        let count = self.byte_size().saturating_sub(CELL_ALIGN) / CELL_ALIGN;
        // SAFETY: `CellHeader` and `Cell<RawValue>` are 8-byte aligned and any 8 bytes form a `RawValue`.
        unsafe { core::slice::from_raw_parts(self.0.0.as_ptr().add(1).cast(), count) }
    }

    /// Creates a validated [`WeakSlotRef`] for a [`WeakSlot`] residing inside this cell's payload.
    ///
    /// # Panics
    ///
    /// Panics if `slot` lies outside this cell's payload byte range.
    #[must_use]
    pub fn weak_slot_ref(self, slot: &WeakSlot) -> WeakSlotRef {
        let (start, addr) = (self.0.addr(), ptr::from_ref(slot) as usize);
        assert!(
            addr >= start + CELL_ALIGN && addr + size_of::<WeakSlot>() <= start + self.byte_size()
        );
        WeakSlotRef(NonNull::from_ref(slot))
    }
}

/// Weak reference slot inside a heap cell, cleared automatically by GC when its target dies.
#[cfg_attr(target_pointer_width = "64", repr(transparent))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Debug, Default)]
pub struct WeakSlot(
    Cell<Option<CellPtr>>,
    #[cfg(target_pointer_width = "32")] u32,
);

impl WeakSlot {
    /// Creates a weak slot initialized with `target`.
    #[inline]
    #[must_use]
    pub const fn new(target: Option<CellPtr>) -> Self {
        #[cfg(target_pointer_width = "64")]
        {
            Self(Cell::new(target))
        }
        #[cfg(target_pointer_width = "32")]
        {
            Self(Cell::new(target), 0)
        }
    }

    /// Returns the referenced cell, or `None` if empty or cleared by GC.
    #[inline]
    #[must_use]
    pub fn get(&self) -> Option<CellPtr> {
        self.0.get()
    }

    /// Updates the target of this weak slot.
    #[inline]
    pub fn set(&self, target: Option<CellPtr>) {
        self.0.set(target);
    }
}

/// Validated handle to a [`WeakSlot`] inside a live cell, scoped to one GC or verification pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WeakSlotRef(NonNull<WeakSlot>);

impl WeakSlotRef {
    pub(crate) fn get(self) -> Option<CellPtr> {
        // SAFETY: Only dereferenced during internal GC/verify passes while live cells and their
        // owned weak slots remain immobile and valid prior to finalization and sweep.
        unsafe { self.0.as_ref().get() }
    }

    pub(crate) fn clear(self) {
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(None) }
    }

    pub(crate) fn update(self, new_ptr: CellPtr) {
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(Some(new_ptr)) }
    }
}

/// Creates a [`WeakSlotRef`] for a [`WeakSlot`] traced inside a live cell or its owned storage.
#[must_use]
pub fn weak_slot_ref(slot: &WeakSlot) -> WeakSlotRef {
    WeakSlotRef(NonNull::from_ref(slot))
}

/// Validated handle to a [`Cell<RawValue>`] slot inside a live cell, scoped to one GC or
/// verification pass so moving GC can update relocated pointers in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawValueSlotRef(NonNull<Cell<RawValue>>);

impl RawValueSlotRef {
    /// Reads the [`RawValue`] currently stored in this slot.
    #[must_use]
    pub fn get(&self) -> RawValue {
        // SAFETY: Only dereferenced during internal GC/verify passes while the owning cell (or
        // its owned heap buffer) remains live and stationary until the pass completes.
        unsafe { self.0.as_ref().get() }
    }

    /// Overwrites the [`RawValue`] stored in this slot during moving-GC relocation.
    pub fn set(&self, val: RawValue) {
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(val) }
    }
}

/// Creates a [`RawValueSlotRef`] for a [`Cell<RawValue>`] traced inside a live cell or its owned storage.
#[must_use]
pub fn raw_value_slot_ref(slot: &Cell<RawValue>) -> RawValueSlotRef {
    RawValueSlotRef(NonNull::from_ref(slot))
}

/// Ephemeron value slot storing a [`RawValue`] that GC resets to [`RawValue::HOLE`] if its key dies.
#[repr(transparent)]
#[derive(Debug)]
pub struct EphemeronValueSlot(Cell<RawValue>);

impl EphemeronValueSlot {
    /// Creates a slot initialized with `value`.
    #[must_use]
    pub const fn new(value: RawValue) -> Self {
        Self(Cell::new(value))
    }

    /// Reads the stored [`RawValue`].
    #[must_use]
    pub fn get(&self) -> RawValue {
        self.0.get()
    }

    /// Replaces the stored [`RawValue`].
    pub fn set(&self, value: RawValue) {
        self.0.set(value);
    }
}

/// Validated handle to an [`EphemeronValueSlot`] scoped to one GC or verification pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EphemeronValueSlotRef(NonNull<EphemeronValueSlot>);

impl EphemeronValueSlotRef {
    pub(crate) fn get(self) -> RawValue {
        // SAFETY: Only dereferenced during internal GC/verify passes while live cells and their
        // owned entry storage remain immobile and valid prior to finalization and sweep.
        unsafe { self.0.as_ref().get() }
    }

    pub(crate) fn clear(self) {
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(RawValue::HOLE) }
    }

    pub(crate) fn update_gc_cell(self, new_ptr: CellPtr) {
        let old_raw = self.get();
        let raw = new_ptr
            .to_relocated_raw_value(old_raw)
            .expect("relocated cell fits in 48-bit aligned RawValue");
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(raw) }
    }
}

/// Creates an [`EphemeronValueSlotRef`] for a slot traced inside a live cell or its owned storage.
pub(crate) fn ephemeron_value_slot_ref(slot: &EphemeronValueSlot) -> EphemeronValueSlotRef {
    EphemeronValueSlotRef(NonNull::from_ref(slot))
}

/// Reads `&'static CellKind` at [`SHAPE_INSTANCE_KIND_OFFSET`] inside a live heap `ShapeCell`.
pub(crate) fn read_shape_instance_kind(shape: CellPtr) -> &'static CellKind {
    debug_assert!((shape.read_header_word() & (FORWARDING_BIT | HEAP_SHAPE_BIT)) == 0);
    debug_assert!(shape.as_cell_ref().byte_size() >= SHAPE_INSTANCE_KIND_OFFSET + CELL_ALIGN);
    // SAFETY: Every live `ShapeCell` stores an initialized `&'static CellKind` at offset `+8`.
    unsafe {
        shape
            .0
            .as_ptr()
            .add(SHAPE_INSTANCE_KIND_OFFSET / CELL_ALIGN)
            .cast::<&'static CellKind>()
            .read()
    }
}

fn write_heap_shape_word(cell: CellPtr, shape: CellPtr, flags: usize) {
    let tagged = shape
        .0
        .as_ptr()
        .cast::<CellShape>()
        .map_addr(|addr| addr | flags);
    // SAFETY: `cell` is a live, 8-byte aligned cell on the single mutator thread; `tagged`
    // preserves `shape`'s pointer provenance and `cell`'s low header flags.
    unsafe {
        cell.0
            .as_ptr()
            .write(CellHeader::from_non_null(NonNull::new_unchecked(tagged)));
    }
}

/// Replaces `owner`'s heap shape pointer, preserving low header flags, and fires the write barrier.
///
/// # Panics
/// Panics if `owner` lacks [`HEAP_SHAPE_BIT`] or either cell is forwarded.
pub fn set_heap_shape(owner: CellPtr, new_shape: CellPtr) {
    let old_word = owner.read_header_word();
    assert!((old_word & FORWARDING_BIT) == 0 && (old_word & HEAP_SHAPE_BIT) != 0);
    assert!((new_shape.read_header_word() & (FORWARDING_BIT | HEAP_SHAPE_BIT)) == 0);
    write_heap_shape_word(owner, new_shape, old_word & HEADER_FLAGS_MASK);
    mark_dirty_cell(owner);
}

/// Relocates `cell`'s `+0` heap shape pointer in place if its shape was forwarded during GC.
pub(crate) fn relocate_heap_shape_header(cell: CellPtr) {
    let word = cell.read_header_word();
    if (word & FORWARDING_BIT) != 0 || (word & HEAP_SHAPE_BIT) == 0 {
        return;
    }
    if let Some(old_shape) = CellPtr::from_addr(word & !HEADER_FLAGS_MASK)
        && let Some(new_shape) = read_forwarding(old_shape)
    {
        write_heap_shape_word(cell, new_shape, word & HEADER_FLAGS_MASK);
    }
}

/// Overwrites `old`'s leading header word with a low-bit-tagged forwarding pointer to `new_ptr`.
///
/// # Panics
///
/// Panics if `old == new_ptr` or `new_ptr` is not aligned to [`CELL_ALIGN`].
pub(crate) fn install_forwarding(old: CellPtr, new_ptr: CellPtr) {
    assert!(old != new_ptr, "cannot install self-forwarding pointer");
    let dst_addr = new_ptr.0.as_ptr().expose_provenance();
    assert!(
        dst_addr != 0 && dst_addr.is_multiple_of(CELL_ALIGN),
        "forwarding target must be CELL_ALIGN-aligned"
    );
    let tagged = dst_addr | FORWARDING_BIT;
    // SAFETY: Caller holds `&mut Heap` during GC evacuation and has just relocated `old`'s bytes
    // to `new_ptr`, so no Rust references to `old` exist and the leading header word is aligned.
    unsafe {
        old.0.as_ptr().cast::<usize>().write(tagged);
    }
}

/// Reads the forwarding destination stored in `cell`'s header word, or `None` if not forwarded.
#[must_use]
pub(crate) fn read_forwarding(cell: CellPtr) -> Option<CellPtr> {
    let word = cell.read_header_word();
    if (word & FORWARDING_BIT) == 0 {
        return None;
    }
    CellPtr::from_addr(word & !FORWARDING_BIT)
}

/// Bitwise-copies `size` bytes of a live cell from `old` into `dst` at `dst_off` and installs a
/// forwarding pointer at `old` without running `Drop` on the source copy.
///
/// # Panics
///
/// Panics if `size` or `dst_off` violates alignment/bounds, `old` is already forwarded, or
/// source and destination byte ranges overlap.
pub(crate) fn relocate_cell_bytes(
    old: CellPtr,
    dst: &mut RawRegion,
    dst_off: usize,
    size: usize,
) -> CellPtr {
    assert!(
        size >= CELL_ALIGN
            && size.is_multiple_of(CELL_ALIGN)
            && dst_off >= IMMIX_HEADER_BYTES
            && dst_off.is_multiple_of(CELL_ALIGN)
            && dst_off
                .checked_add(size)
                .is_some_and(|end| end <= dst.layout.size()),
        "relocate_cell_bytes alignment or bounds violation"
    );
    assert!(
        read_forwarding(old).is_none() && (old.read_header_word() & PREFIX_SLAB_BIT) == 0,
        "cannot relocate an already-forwarded or prefix-slab cell"
    );
    let old_addr = old.addr();
    let new_addr = dst.base_addr() + dst_off;
    assert!(
        old_addr + size <= new_addr || new_addr + size <= old_addr,
        "relocate_cell_bytes source and destination overlap"
    );
    // SAFETY:
    // 1. Caller holds `&mut Heap` during moving-GC evacuation, so no Rust references to `old`
    //    or `dst[dst_off..dst_off + size]` exist.
    // 2. Both source and destination are `CELL_ALIGN`-aligned, valid for `size` bytes, and
    //    verified non-overlapping above.
    // 3. Unpinned movable Rust cells (including `ManagedCell<T>`) are bitwise-relocatable;
    //    ownership of all fields transfers to `new_ptr` while `old` only receives a forwarding
    //    word and never executes a finalizer or `Drop`.
    let new_ptr = unsafe {
        let src_ptr = old.0.as_ptr().cast::<u8>();
        let dst_word = dst.ptr.as_ptr().add(dst_off / CELL_ALIGN);
        ptr::copy_nonoverlapping(src_ptr, dst_word.cast::<u8>(), size);
        let _ = dst_word.expose_provenance();
        CellPtr(NonNull::new_unchecked(dst_word.cast::<CellHeader>()))
    };
    debug_assert!(read_forwarding(new_ptr).is_none());
    install_forwarding(old, new_ptr);
    new_ptr
}

/// Borrows the payload `T` stored at `value_offset` inside a `ManagedCell<T>` during tracing.
pub(crate) fn ref_managed_payload<T: 'static>(cell: CellRef<'_>, value_offset: usize) -> &T {
    assert!(
        align_of::<T>() <= CELL_ALIGN
            && value_offset >= CELL_ALIGN
            && value_offset
                .checked_add(size_of::<T>())
                .is_some_and(|end| end <= cell.byte_size()),
        "managed cell layout incompatible for tracing"
    );
    // SAFETY: Invoked exclusively by `ManagedCell<T>`'s private monomorphized `CellKind::trace`
    // while the cell is live and initialized as `ManagedCell<T>` with `align_of::<T>() <= 8`.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell.0.0.as_ptr().cast::<u8>().add(value_offset).cast::<T>()
    }
}

/// Runs `T`'s destructor in place at `value_offset` inside a dead or tearing-down `ManagedCell<T>`.
pub(crate) fn drop_managed_payload<T: 'static>(cell: CellRef<'_>, value_offset: usize) {
    assert!(
        align_of::<T>() <= CELL_ALIGN
            && value_offset >= CELL_ALIGN
            && value_offset
                .checked_add(size_of::<T>())
                .is_some_and(|end| end <= cell.byte_size()),
        "managed cell layout incompatible for finalization"
    );
    // SAFETY: Invoked at most once by `ManagedCell<T>`'s private monomorphized `CellKind::finalize`
    // under `&mut Heap` right before sweep or heap drop, so no references to `T` exist.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        let ptr = cell.0.0.as_ptr().cast::<u8>().add(value_offset).cast::<T>();
        ptr::drop_in_place(ptr);
    }
}

/// Traces the value inside `cell` in place during STW GC marking, relocation, or verification.
///
/// Reading `cell` by value (`Cell::get`) would move inner relocatable slots (`HeapValue`,
/// `Member`, `WeakSlot`, etc.) onto the stack and hand [`Visitor`] dangling stack addresses
/// instead of the live heap slots.
#[inline]
pub(crate) fn trace_cell_in_place<T: Trace + ?Sized>(cell: &Cell<T>, visitor: &mut Visitor) {
    // SAFETY: `Trace::trace` runs exclusively during STW GC marking, relocation, or heap
    // verification while no mutator holds a concurrent mutable borrow or mutates `cell`.
    // `cell.as_ptr()` points to the live, initialized `T` in place, so borrowing it immutably for
    // the duration of `T::trace` avoids copying onto the stack and preserves the real heap
    // addresses of any nested relocatable slots.
    unsafe {
        (*cell.as_ptr()).trace(visitor);
    }
}

/// Dereferences a verified live heap cell as `&'g T` within a `NoGc<'g>` window.
///
/// Callers must have verified that `cell` is live in the heap borrowed for `'g` and that its
/// [`CellShape`] is registered for `TypeId::of::<T>()`.
pub(crate) fn deref_cell<'g, T: 'static>(cell: CellPtr) -> &'g T {
    let cell_ref = cell.as_cell_ref();
    assert!(
        align_of::<T>() <= CELL_ALIGN && size_of::<T>() <= cell_ref.byte_size(),
        "cell layout incompatible with requested HeapCell type"
    );
    // SAFETY: The caller (`Gc<'g, T>`) guarantees `cell` is live in the heap borrowed for `'g`
    // (blocking GC and deallocation) and was initialized as `T` (checked via shape `TypeId`).
    unsafe { &*cell.0.as_ptr().cast::<T>() }
}

/// Reads the owning [`GlobalSlabPtr`] associated with a live, non-forwarded cell.
///
/// Returns `None` if `cell` is forwarded or the stored slab pointer is null.
#[inline]
pub(crate) fn read_owner_slab_checked(cell: CellPtr) -> Option<GlobalSlabPtr> {
    let header_word = cell.read_header_word();
    if (header_word & FORWARDING_BIT) != 0 {
        return None;
    }
    // SAFETY:
    // 1. Live `ImmixSpace` cells live in 32 KiB-aligned `RawRegion` blocks with `owner_slab`
    //    initialized at offset `0..CELL_ALIGN` (`addr & BLOCK_MASK`), inside the same allocation.
    // 2. Live `LargeSpace` and `PermSpace` cells set `PREFIX_SLAB_BIT` and store `owner_slab`
    //    at `cell - CELL_ALIGN`, inside the same `RawRegion` allocation.
    // 3. `sub(1)` / `map_addr` preserve `cell`'s allocation provenance without integer casts.
    let raw = unsafe {
        if (header_word & PREFIX_SLAB_BIT) != 0 {
            cell.0.as_ptr().sub(1).cast::<*mut GlobalSlab>().read()
        } else {
            cell.0
                .as_ptr()
                .map_addr(|addr| addr & BLOCK_MASK)
                .cast::<*mut GlobalSlab>()
                .read()
        }
    };
    GlobalSlabPtr::from_raw(raw)
}

/// Allocates a new persistent [`RawGlobalSlot`] for `cell` in the [`crate::Heap`] that owns it,
/// without requiring `&Heap` or thread-local storage.
///
/// Reads `cell`'s leading [`CellHeader`] word: if [`PREFIX_SLAB_BIT`] is set (`LargeSpace` or
/// `PermSpace`), reads the owning `GlobalSlab` pointer from `cell.addr() - CELL_ALIGN`; otherwise
/// (`ImmixSpace`), reads it from the 32 `KiB` block base `cell.addr() & BLOCK_MASK`.
///
/// # Panics
///
/// Panics if `cell` is forwarded, lacks an owning slab pointer, or exceeds the 48-bit NaN-boxed
/// object address range.
#[inline]
#[must_use]
pub fn raw_global_from_cell(cell: CellPtr) -> RawGlobalSlot {
    let slab_ptr =
        read_owner_slab_checked(cell).expect("live non-forwarded cell must have an owning slab");
    let raw = cell
        .to_raw_value()
        .expect("live cell fits in 48-bit aligned RawValue");
    // SAFETY: `slab_ptr` points to `Heap.global_slab: Box<GlobalSlab>`, which is `!Unpin` and
    // declared after all spaces in `Heap` so it outlives every live cell and finalizer.
    let slab = unsafe { slab_ptr.as_ref() };
    slab.alloc(raw)
}

/// Allocates a new persistent [`RawGlobalSlot`] whose target is pinned against moving GC for as
/// long as the slot is alive.
///
/// This backs engine-side `RootedBox` handles that expose `&T` references beyond a single
/// allocation point; those references would dangle if a moving collection relocated the cell.
#[inline]
#[must_use]
pub fn raw_global_from_cell_immobile(cell: CellPtr) -> RawGlobalSlot {
    let slab_ptr =
        read_owner_slab_checked(cell).expect("live non-forwarded cell must have an owning slab");
    let raw = cell
        .to_raw_value()
        .expect("live cell fits in 48-bit aligned RawValue");
    // SAFETY: `slab_ptr` points to `Heap.global_slab: Box<GlobalSlab>`, which is `!Unpin` and
    // declared after all spaces in `Heap` so it outlives every live cell and finalizer.
    let slab = unsafe { slab_ptr.as_ref() };
    slab.alloc_immobile(raw)
}

/// Allocates a new persistent weak [`RawWeakSlot`] for `cell` in the [`crate::Heap`] that owns it,
/// without requiring `&Heap` or thread-local storage.
///
/// # Panics
///
/// Panics if `cell` is forwarded, lacks an owning slab pointer, or exceeds the 48-bit NaN-boxed
/// object address range.
#[must_use]
pub fn raw_weak_from_cell(cell: CellPtr) -> RawWeakSlot {
    let slab_ptr =
        read_owner_slab_checked(cell).expect("live non-forwarded cell must have an owning slab");
    let raw = cell
        .to_raw_value()
        .expect("live cell fits in 48-bit aligned RawValue");
    // SAFETY: `slab_ptr` points to `Heap.global_slab: Box<GlobalSlab>`, which is `!Unpin` and
    // declared after all spaces in `Heap` so it outlives every live cell and finalizer.
    let slab = unsafe { slab_ptr.as_ref() };
    slab.alloc_weak(raw)
}

/// Fast-path generational write barrier that logs `cell` into its owning heap without requiring
/// `&Heap` or thread-local storage.
///
/// For `ImmixSpace` cells (the 99.9% fast path), reads `*const BlockSideTable` from block offset
/// `8..16` and returns immediately after a single bitmap test when `cell` is young or already
/// logged; only previously unlogged old cells set their logged bit and enqueue into the owning
/// [`GlobalSlab`]. `LargeSpace` and `PermSpace` cells enqueue via their `-CELL_ALIGN` slab prefix
/// and are filtered on flush.
#[inline]
pub fn mark_dirty_cell(cell: CellPtr) {
    let header_word = cell.read_header_word();
    if (header_word & FORWARDING_BIT) != 0 {
        return;
    }
    if (header_word & PREFIX_SLAB_BIT) != 0 {
        // SAFETY: Live `LargeSpace` and `PermSpace` cells store their owning `GlobalSlabPtr` at
        // `cell - CELL_ALIGN`, inside the same allocation, and `Heap.global_slab` outlives them.
        let raw = unsafe { cell.0.as_ptr().sub(1).cast::<*mut GlobalSlab>().read() };
        if let Some(slab_ptr) = GlobalSlabPtr::from_raw(raw) {
            // SAFETY: `slab_ptr` points to the live heap's `!Unpin` `Box<GlobalSlab>`.
            unsafe { slab_ptr.as_ref() }.push_dirty(cell);
        }
        return;
    }
    let block_base = cell.0.as_ptr().map_addr(|addr| addr & BLOCK_MASK);
    let off = cell.addr() & (BLOCK_SIZE - 1);
    // SAFETY: Every live `ImmixSpace` block stores its `!Unpin` boxed `*const BlockSideTable` at
    // offset `8..16`, which outlives all cells in the block and mutates only via `Cell`/`RefCell`.
    let side_ptr = unsafe { block_base.add(1).cast::<*const BlockSideTable>().read() };
    // SAFETY: Non-null `side_ptr` references the live `BlockSideTable` for this block.
    let Some(side) = (unsafe { side_ptr.as_ref() }) else {
        return;
    };
    if !side.is_marked(off) || !side.try_log(off) {
        return;
    }
    // SAFETY: Offset `0..8` of the same Immix block holds the owning `GlobalSlabPtr`.
    let slab_raw = unsafe { block_base.cast::<*mut GlobalSlab>().read() };
    if let Some(slab_ptr) = GlobalSlabPtr::from_raw(slab_raw) {
        // SAFETY: `slab_ptr` points to the live heap's `!Unpin` `Box<GlobalSlab>`.
        unsafe { slab_ptr.as_ref() }.push_dirty(cell);
    }
}

/// Generational write barrier for storing `target` into `owner`: skips scalar values and edges
/// pointing to already-marked old-generation `ImmixSpace` cells (old->old edges need not enter
/// the minor-GC remembered set).
#[inline]
pub fn mark_dirty_edge(owner: CellPtr, target: RawValue) {
    let Some(target_cell) = gc_cell_ptr_from_raw_value(target) else {
        return;
    };
    let target_hdr = target_cell.read_header_word();
    if (target_hdr & FORWARDING_BIT) != 0 {
        return;
    }
    if (target_hdr & PREFIX_SLAB_BIT) == 0 {
        let block_base = target_cell.0.as_ptr().map_addr(|addr| addr & BLOCK_MASK);
        let off = target_cell.addr() & (BLOCK_SIZE - 1);
        // SAFETY: Every live `ImmixSpace` block stores its `*const BlockSideTable` at `+8`.
        let side_ptr = unsafe { block_base.add(1).cast::<*const BlockSideTable>().read() };
        // SAFETY: Non-null `side_ptr` points to the live `BlockSideTable` for this block.
        if let Some(side) = unsafe { side_ptr.as_ref() }
            && side.is_marked(off)
        {
            return;
        }
    }
    mark_dirty_cell(owner);
}

/// Idempotently registers a live `ImmixSpace` cell for GC finalization on death.
///
/// Used by lazy-finalizer cell families (such as `OrdinaryObjectCell` and `ElementsCell`) that
/// skip finalizer registration at allocation time and register only when an external refcounted
/// leaf (`String`/`Symbol`/`BigInt`) is first stored into them. `LargeSpace` and `PermSpace`
/// cells already register finalizers on allocation and return immediately.
#[inline]
pub fn register_cell_finalizer(cell: CellPtr) {
    let header_word = cell.read_header_word();
    if (header_word & (FORWARDING_BIT | PREFIX_SLAB_BIT)) != 0 {
        return;
    }
    let block_base = cell.0.as_ptr().map_addr(|addr| addr & BLOCK_MASK);
    let off = cell.addr() & (BLOCK_SIZE - 1);
    // SAFETY: Every live `ImmixSpace` block stores its `!Unpin` boxed `*const BlockSideTable` at
    // offset `8..16`, which outlives all cells in the block and mutates only via `Cell`/`RefCell`.
    let side_ptr = unsafe { block_base.add(1).cast::<*const BlockSideTable>().read() };
    // SAFETY: Non-null `side_ptr` references the live `BlockSideTable` for this block.
    if let Some(side) = unsafe { side_ptr.as_ref() } {
        side.register_finalizer(off);
    }
}

/// Decodes a NaN-boxed object [`RawValue`] into a [`CellPtr`], returning `None` for non-object
/// values or null/misaligned addresses.
#[inline]
#[must_use]
pub fn cell_ptr_from_raw_value(raw: RawValue) -> Option<CellPtr> {
    CellPtr::from_object_raw_value(raw)
}

/// Decodes a NaN-boxed in-heap `StringCell` [`RawValue`] (`HEAP_STRING_TAG`) into a [`CellPtr`].
#[inline]
#[must_use]
pub fn heap_string_ptr_from_raw_value(raw: RawValue) -> Option<CellPtr> {
    CellPtr::from_heap_string_raw_value(raw)
}

/// Decodes any GC-managed [`RawValue`] (`OBJECT_TAG` or `HEAP_STRING_TAG`) into a [`CellPtr`].
#[inline]
#[must_use]
pub fn gc_cell_ptr_from_raw_value(raw: RawValue) -> Option<CellPtr> {
    CellPtr::from_gc_raw_value(raw)
}

/// Extracts the [`CellPtr`] stored inside `slot` if it holds a valid object [`RawValue`].
#[inline]
#[must_use]
pub fn raw_global_cell_ptr(slot: RawGlobalSlot) -> Option<CellPtr> {
    cell_ptr_from_raw_value(slot.get_raw())
}

/// Borrows the `T` payload inside a live [`ManagedCell<T>`] without borrowing [`crate::Heap`].
///
/// # Safety
///
/// Callers must uphold all of the following for the entire returned lifetime `'a`:
/// 1. `cell` refers to a currently live, initialized, non-forwarded [`ManagedCell<T>`].
/// 2. No garbage collection that could reclaim or relocate `cell` occurs while `&'a T` is alive
///    (for example, the caller prevents GC or pins `cell`).
/// 3. No mutable reference (`&mut T`) aliases `cell`'s payload during `'a`.
///
/// # Panics
///
/// In debug builds, panics if `cell` is forwarded, is not a [`ManagedCell<T>`] per
/// [`CellPtr::is_managed`], or has an incompatible alignment or payload size.
#[inline]
#[must_use]
pub unsafe fn managed_payload_ref<'a, T: Trace + 'static>(cell: CellPtr) -> &'a T {
    debug_assert!(
        cell.is_managed::<T>(),
        "managed_payload_ref target is not a live ManagedCell<T>"
    );
    let value_offset = ManagedCell::<T>::value_offset();
    debug_assert!(
        align_of::<T>() <= CELL_ALIGN
            && value_offset >= CELL_ALIGN
            && value_offset
                .checked_add(size_of::<T>())
                .is_some_and(|end| end <= cell.as_cell_ref().byte_size()),
        "managed cell layout incompatible for payload access"
    );
    // SAFETY: Caller upholds liveness, immobility for `'a`, type identity, and aliasing
    // invariants; debug builds additionally verify `is_managed::<T>()` and payload bounds.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell.0.as_ptr().cast::<u8>().add(value_offset).cast::<T>()
    }
}

/// Returns the byte offset of `T` from the leading [`CellHeader`] inside [`ManagedCell<T>`].
#[inline]
#[must_use]
pub const fn cell_header_payload_offset<T: Trace + 'static>() -> usize {
    ManagedCell::<T>::value_offset()
}

/// Borrows a `#[repr(C)]` prefix `T` starting at byte offset `0` of a live, non-forwarded cell.
///
/// # Safety
/// Caller guarantees `cell` is live, initialized with `#[repr(C)]` prefix `T`, immobile for `'a`,
/// and unaliased by `&mut`.
///
/// # Panics
/// In debug builds, panics if `cell` is forwarded, `align_of::<T>() > CELL_ALIGN`, or
/// `size_of::<T>()` exceeds bounds.
#[inline]
#[must_use]
pub unsafe fn cell_prefix_ref<'a, T: 'static>(cell: CellPtr) -> &'a T {
    debug_assert!((cell.read_header_word() & FORWARDING_BIT) == 0);
    debug_assert!(
        align_of::<T>() <= CELL_ALIGN && size_of::<T>() <= cell.as_cell_ref().byte_size()
    );
    // SAFETY: Caller upholds liveness, immobility, and initialization; debug builds check bounds.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell.0.as_ptr().cast::<T>()
    }
}

/// Borrows a `#[repr(C)]` prefix `T` starting at byte offset [`CELL_ALIGN`] inside a live,
/// non-forwarded heap cell without checking concrete [`TypeId`] or borrowing [`crate::Heap`].
///
/// Intended for type-erased handles (such as `JsObject<ErasedObjectData>`) backed by a concrete
/// `ManagedCell<Big>` whose payload shares a `#[repr(C)]` leading prefix of type `T`.
///
/// # Safety
///
/// Callers must uphold all of the following for the entire returned lifetime `'a`:
/// 1. `cell` refers to a currently live, initialized, non-forwarded heap cell.
/// 2. The payload bytes beginning at `cell.addr() + CELL_ALIGN` store a valid, initialized
///    `#[repr(C)]` prefix of type `T`.
/// 3. No garbage collection that could reclaim or relocate `cell` occurs while `&'a T` is alive.
/// 4. No mutable reference aliases the borrowed prefix bytes during `'a`.
///
/// # Panics
///
/// In debug builds, panics if `cell` is forwarded, `align_of::<T>() > CELL_ALIGN`, or
/// `CELL_ALIGN + size_of::<T>()` exceeds `cell`'s aligned byte size.
#[inline]
#[must_use]
pub unsafe fn cell_payload_prefix_ref<'a, T: 'static>(cell: CellPtr) -> &'a T {
    debug_assert!(
        (cell.read_header_word() & FORWARDING_BIT) == 0,
        "cell_payload_prefix_ref target must not be forwarded"
    );
    debug_assert!(
        align_of::<T>() <= CELL_ALIGN
            && CELL_ALIGN
                .checked_add(size_of::<T>())
                .is_some_and(|end| end <= cell.as_cell_ref().byte_size()),
        "cell layout incompatible for payload prefix access"
    );
    // SAFETY: Caller guarantees `cell` is live, immobile for `'a`, unaliased by `&mut`, and
    // stores a valid `#[repr(C)]` prefix `T` at byte offset `CELL_ALIGN`; debug builds verify
    // non-forwarded header, alignment <= `CELL_ALIGN`, and bounds.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        &*cell.0.as_ptr().cast::<u8>().add(CELL_ALIGN).cast::<T>()
    }
}

pub(crate) fn visit_unused_immix_pages(
    space: &mut crate::immix::ImmixSpace,
    page_size: usize,
    mut visit: impl FnMut(&mut [core::mem::MaybeUninit<u8>]),
) {
    if !page_size.is_power_of_two() || !(LINE_SIZE..BLOCK_SIZE).contains(&page_size) {
        return;
    }
    let active = space.bump;
    for block in space.blocks.values_mut() {
        let base = block.mem.base_addr();
        // 仍可被 JIT 用作快速分配的区域可能尚未登记到位图，跳过整个所在块。
        if block.in_free_pool
            || (active.cursor < active.limit && (active.cursor & BLOCK_MASK) == base)
        {
            continue;
        }
        // 首个页面存放 slab 与 side table 指针。分配器对跨行对象的每一行
        // 都做标记，不能只查对象起点所在的页。末尾用哨兵结束最后一个区间。
        let mut start = page_size;
        for off in (page_size..=BLOCK_SIZE).step_by(page_size) {
            if off < BLOCK_SIZE
                && (off / LINE_SIZE..(off + page_size) / LINE_SIZE)
                    .all(|line| block.side.line_mark(line) == 0)
            {
                continue;
            }
            if off > start {
                let ptr = block.mem.slot_ptr(start, off - start);
                // SAFETY: 独占 ImmixSpace，且完整页均在同一对齐块的空闲行中，
                // 不触及元数据或任何活对象。新对象在使用前由分配路径初始化。
                let pages = unsafe { core::slice::from_raw_parts_mut(ptr.cast(), off - start) };
                visit(pages);
            }
            start = off + page_size;
        }
    }
}

/// Owned, aligned, zero-initialized memory region backing all three heap spaces.
#[derive(Debug)]
pub(crate) struct RawRegion {
    ptr: NonNull<u64>,
    pub(crate) layout: Layout,
    immix_lease: Option<ImmixSlotLease>,
}

impl RawRegion {
    pub(crate) fn new_aligned(byte_len: usize, align: usize) -> Self {
        let aligned = align_up(byte_len.max(CELL_ALIGN), CELL_ALIGN);
        assert!(align >= CELL_ALIGN);
        let layout = Layout::from_size_align(aligned, align).expect("valid RawRegion layout");
        // SAFETY: `aligned >= CELL_ALIGN > 0` and `align >= 8` is validated by `Layout`.
        #[allow(clippy::cast_ptr_alignment)]
        let raw = unsafe { alloc_zeroed(layout) }.cast::<u64>();
        let ptr = NonNull::new(raw).unwrap_or_else(|| handle_alloc_error(layout));
        let _ = ptr.as_ptr().expose_provenance();
        debug_assert!((ptr.as_ptr() as usize).is_multiple_of(align));
        Self {
            ptr,
            layout,
            immix_lease: None,
        }
    }

    fn from_immix_slot(ptr: NonNull<u8>, lease: ImmixSlotLease) -> Self {
        let layout =
            Layout::from_size_align(BLOCK_SIZE, BLOCK_SIZE).expect("valid Immix block layout");
        debug_assert!((ptr.as_ptr() as usize).is_multiple_of(BLOCK_SIZE));
        Self {
            ptr: ptr.cast::<u64>(),
            layout,
            immix_lease: Some(lease),
        }
    }

    pub(crate) fn base_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    pub(crate) fn write_slab_ptr(&mut self, offset: usize, slab: GlobalSlabPtr) {
        assert!(
            offset.is_multiple_of(CELL_ALIGN)
                && offset
                    .checked_add(CELL_ALIGN)
                    .is_some_and(|end| end <= self.layout.size()),
            "write_slab_ptr alignment or bounds violation"
        );
        // SAFETY: `offset` is `CELL_ALIGN`-aligned and `[offset..offset + CELL_ALIGN)` is in bounds;
        // `size_of::<GlobalSlabPtr>() == CELL_ALIGN` is statically verified.
        unsafe {
            self.ptr
                .as_ptr()
                .add(offset / CELL_ALIGN)
                .cast::<*mut GlobalSlab>()
                .write(slab.as_raw());
        }
    }

    pub(crate) fn read_slab_ptr(&self, offset: usize) -> Option<GlobalSlabPtr> {
        assert!(
            offset.is_multiple_of(CELL_ALIGN)
                && offset
                    .checked_add(CELL_ALIGN)
                    .is_some_and(|end| end <= self.layout.size()),
            "read_slab_ptr alignment or bounds violation"
        );
        // SAFETY: `offset` is `CELL_ALIGN`-aligned and `[offset..offset + CELL_ALIGN)` lies within
        // this zero-initialized `RawRegion`.
        let raw = unsafe {
            self.ptr
                .as_ptr()
                .add(offset / CELL_ALIGN)
                .cast::<*mut GlobalSlab>()
                .read()
        };
        GlobalSlabPtr::from_raw(raw)
    }

    pub(crate) fn write_side_table_ptr(&mut self, offset: usize, side: *const BlockSideTable) {
        assert!(
            offset.is_multiple_of(CELL_ALIGN)
                && offset
                    .checked_add(CELL_ALIGN)
                    .is_some_and(|end| end <= self.layout.size()),
            "write_side_table_ptr alignment or bounds violation"
        );
        let _ = side.expose_provenance();
        // SAFETY: `offset` is `CELL_ALIGN`-aligned and `[offset..offset + CELL_ALIGN)` is in bounds;
        // `size_of::<*const BlockSideTable>() == CELL_ALIGN` is statically verified.
        unsafe {
            self.ptr
                .as_ptr()
                .add(offset / CELL_ALIGN)
                .cast::<*const BlockSideTable>()
                .write(side);
        }
    }

    pub(crate) fn read_side_table_ptr(&self, offset: usize) -> Option<*const BlockSideTable> {
        assert!(
            offset.is_multiple_of(CELL_ALIGN)
                && offset
                    .checked_add(CELL_ALIGN)
                    .is_some_and(|end| end <= self.layout.size()),
            "read_side_table_ptr alignment or bounds violation"
        );
        // SAFETY: `offset` is `CELL_ALIGN`-aligned and `[offset..offset + CELL_ALIGN)` lies within
        // this zero-initialized `RawRegion`.
        let raw = unsafe {
            self.ptr
                .as_ptr()
                .add(offset / CELL_ALIGN)
                .cast::<*const BlockSideTable>()
                .read()
        };
        (!raw.is_null()).then_some(raw)
    }

    pub(crate) fn set_prefix_slab(&mut self, offset: usize) {
        assert!(
            offset.is_multiple_of(CELL_ALIGN)
                && offset
                    .checked_add(CELL_ALIGN)
                    .is_some_and(|end| end <= self.layout.size()),
            "set_prefix_slab alignment or bounds violation"
        );
        // SAFETY: `offset` points to a newly initialized `CellHeader` within `self`.
        unsafe {
            let hdr_ptr = self
                .ptr
                .as_ptr()
                .add(offset / CELL_ALIGN)
                .cast::<CellHeader>();
            let hdr = hdr_ptr.read();
            hdr_ptr.write(hdr.with_prefix_slab());
        }
    }

    pub(crate) fn cell_at(&self, offset: usize) -> CellPtr {
        assert!(offset < self.layout.size() && offset.is_multiple_of(CELL_ALIGN));
        // SAFETY: `offset` is 8-byte aligned and within `self.layout.size()`.
        let hdr = unsafe { self.ptr.as_ptr().add(offset / CELL_ALIGN).cast() };
        CellPtr(NonNull::new(hdr).expect("non-null"))
    }

    fn slot_ptr(&mut self, offset: usize, aligned: usize) -> *mut u64 {
        assert!(offset.is_multiple_of(CELL_ALIGN) && aligned.is_multiple_of(CELL_ALIGN));
        assert!(
            offset
                .checked_add(aligned)
                .is_some_and(|e| e <= self.layout.size())
        );
        // SAFETY: `[offset..offset + aligned)` lies in bounds and is 8-byte word-aligned.
        unsafe { self.ptr.as_ptr().add(offset / CELL_ALIGN) }
    }

    fn zero_slot(&mut self, offset: usize, aligned: usize) -> *mut u64 {
        let dst = self.slot_ptr(offset, aligned);
        // SAFETY: `[offset..offset + aligned)` lies in bounds and is 8-byte word-aligned.
        unsafe {
            dst.write_bytes(0, aligned / CELL_ALIGN);
        }
        dst
    }

    pub(crate) fn write_fixed<T: 'static>(
        &mut self,
        off: usize,
        shape: &'static CellShape,
        val: T,
    ) -> CellPtr {
        assert!(size_of::<T>() >= CELL_ALIGN && align_of::<T>() <= CELL_ALIGN);
        let head_ptr = ptr::from_ref(&val).cast::<*const CellShape>();
        // SAFETY: `size_of::<T>() >= size_of::<*const CellShape>()`; raw read preserves provenance.
        let raw_shape = unsafe { head_ptr.read_unaligned() };
        let same_shape = if ptr::eq(raw_shape, shape) {
            true
        } else {
            let addr = raw_shape as usize;
            let valid_static_ptr = addr != 0 && (addr & HEADER_FLAGS_MASK) == 0;
            // SAFETY: When non-null and flag-free, `val`'s leading `CellHeader` holds a static
            // `&'static CellShape` created via `CellHeader::new`.
            valid_static_ptr && shapes_match::<T>(unsafe { &*raw_shape }, shape)
        };
        assert!(same_shape, "mismatched CellHeader");
        let dst = self.zero_slot(off, align_up(size_of::<T>(), CELL_ALIGN));
        // SAFETY: `dst` is 8-byte aligned, zeroed, and sized for `T`.
        unsafe {
            dst.cast::<T>().write(val);
            CellPtr(NonNull::new_unchecked(dst.cast()))
        }
    }

    pub(crate) fn write_dynamic<F: FnOnce(&mut [u8])>(
        &mut self,
        off: usize,
        shape: &'static CellShape,
        total: usize,
        init: F,
    ) -> CellPtr {
        self.write_raw_cell(off, CellHeader::new(shape), total, |base| {
            // SAFETY: `base` is valid for `total >= CELL_ALIGN` zeroed bytes.
            init(unsafe {
                core::slice::from_raw_parts_mut(base.add(CELL_ALIGN), total - CELL_ALIGN)
            });
        })
    }

    pub(crate) fn write_raw_cell<F: FnOnce(*mut u8)>(
        &mut self,
        off: usize,
        header: CellHeader,
        total: usize,
        init: F,
    ) -> CellPtr {
        assert!(total >= CELL_ALIGN);
        let dst = self.zero_slot(off, align_up(total, CELL_ALIGN));
        // SAFETY: `dst` is 8-byte aligned, zeroed, and sized for `total`; `init` receives the
        // cell base pointer with bytes `0..CELL_ALIGN` already initialized to `header`.
        let cell = unsafe {
            dst.cast::<CellHeader>().write(header);
            init(dst.cast::<u8>());
            CellPtr(NonNull::new_unchecked(dst.cast()))
        };
        debug_assert_eq!(cell.read_header_word(), header.0.as_ptr() as usize);
        cell
    }

    /// Writes `header` at `off` and invokes `init` without pre-zeroing `[CELL_ALIGN..total)`.
    ///
    /// Backing memory originates from `alloc_zeroed` and therefore holds initialized bytes (either
    /// zeros or previous recycled cell bytes); `init` must overwrite every readable payload byte.
    pub(crate) fn write_raw_cell_dirty<F: FnOnce(*mut u8)>(
        &mut self,
        off: usize,
        header: CellHeader,
        total: usize,
        init: F,
    ) -> CellPtr {
        assert!(total >= CELL_ALIGN);
        let dst = self.slot_ptr(off, align_up(total, CELL_ALIGN));
        // SAFETY: `dst` is 8-byte aligned, backed by initialized `RawRegion` memory, and sized for
        // `total`; `init` receives the cell base pointer with `+0..8` set to `header`.
        let cell = unsafe {
            dst.cast::<CellHeader>().write(header);
            init(dst.cast::<u8>());
            CellPtr(NonNull::new_unchecked(dst.cast()))
        };
        debug_assert_eq!(cell.read_header_word(), header.0.as_ptr() as usize);
        cell
    }
}

impl Drop for RawRegion {
    fn drop(&mut self) {
        if let Some(lease) = self.immix_lease.take() {
            drop(lease);
        } else {
            // SAFETY: `self.ptr` was allocated with `self.layout` in `RawRegion::new_aligned`.
            unsafe { dealloc(self.ptr.as_ptr().cast::<u8>(), self.layout) }
        }
    }
}

#[cfg(test)]
#[allow(clippy::large_stack_arrays)]
mod tests {
    use core::mem::size_of;

    use super::*;
    use crate::{Heap, LARGE_THRESHOLD, collection_epoch, collection_epoch_ptr};

    #[derive(Debug, PartialEq, Eq)]
    struct PayloadA {
        tag: u64,
        value: i64,
    }

    impl Trace for PayloadA {
        fn trace(&self, _visitor: &mut Visitor) {}
    }

    #[derive(Debug, PartialEq, Eq)]
    struct PayloadB {
        code: u32,
    }

    impl Trace for PayloadB {
        fn trace(&self, _visitor: &mut Visitor) {}
    }

    struct LargePayload {
        id: u64,
        bytes: [u8; LARGE_THRESHOLD + 64],
    }

    impl Trace for LargePayload {
        fn trace(&self, _visitor: &mut Visitor) {}
    }

    #[test]
    fn managed_payload_ref_reads_immix_large_and_perm_cells_accurately() {
        assert!(size_of::<ManagedCell<LargePayload>>() > LARGE_THRESHOLD);
        assert_eq!(cell_header_payload_offset::<PayloadA>(), CELL_ALIGN);
        assert_eq!(cell_header_payload_offset::<PayloadB>(), CELL_ALIGN);

        let mut heap = Heap::new();
        let immix_a = heap.alloc_managed_raw(PayloadA {
            tag: 0xAA,
            value: -42,
        });
        let immix_b = heap.alloc_managed_raw(PayloadB { code: 7 });
        let large_cell = heap.alloc_managed_raw(LargePayload {
            id: 999,
            bytes: [0x5C; LARGE_THRESHOLD + 64],
        });
        let perm_a = heap.alloc_perm(
            managed_shape::<PayloadA>(),
            ManagedCell::new(PayloadA {
                tag: 0xBB,
                value: 1234,
            }),
        );

        assert!(immix_a.is_managed::<PayloadA>());
        assert!(!immix_a.is_managed::<PayloadB>());
        assert!(immix_b.is_managed::<PayloadB>());
        assert!(!immix_b.is_managed::<PayloadA>());
        assert!(large_cell.is_managed::<LargePayload>());
        assert!(!large_cell.is_managed::<PayloadA>());
        assert!(perm_a.is_managed::<PayloadA>());
        assert!(!perm_a.is_managed::<PayloadB>());

        // SAFETY: All four cells are live in `heap`, immobile while `heap` is not mutated, and
        // have verified `ManagedCell<T>` shapes above.
        unsafe {
            let a = managed_payload_ref::<PayloadA>(immix_a);
            assert_eq!(
                a,
                &PayloadA {
                    tag: 0xAA,
                    value: -42
                }
            );
            let b = managed_payload_ref::<PayloadB>(immix_b);
            assert_eq!(b, &PayloadB { code: 7 });
            let lg = managed_payload_ref::<LargePayload>(large_cell);
            assert_eq!(lg.id, 999);
            assert!(lg.bytes.iter().all(|&byte| byte == 0x5C));
            let pa = managed_payload_ref::<PayloadA>(perm_a);
            assert_eq!(
                pa,
                &PayloadA {
                    tag: 0xBB,
                    value: 1234
                }
            );
        }
        assert!(heap.verify(&[immix_a, immix_b, large_cell]).is_ok());
    }

    #[test]
    #[should_panic(expected = "managed_payload_ref target is not a live ManagedCell<T>")]
    fn managed_payload_ref_rejects_mismatched_type() {
        let mut heap = Heap::new();
        let cell = heap.alloc_managed_raw(PayloadA { tag: 1, value: 2 });
        // SAFETY: `cell` is live and immobile; this test verifies the runtime type-mismatch panic.
        let _ = unsafe { managed_payload_ref::<PayloadB>(cell) };
    }

    #[test]
    fn collection_epoch_ptr_tracks_minor_and_full_collections_live() {
        let ptr_first = collection_epoch_ptr();
        let ptr_second = collection_epoch_ptr();
        assert_eq!(ptr_first, ptr_second);

        let mut heap_a = Heap::new();
        let mut heap_b = Heap::new();
        let before = collection_epoch();
        // SAFETY: `ptr_first` points to the current thread's `GLOBAL_COLLECTION_EPOCH` TLS cell.
        assert_eq!(unsafe { (*ptr_first).get() }, before);

        heap_a.collect_minor_auto();
        assert_eq!(collection_epoch(), before + 1);
        // SAFETY: Same thread-local cell as above.
        assert_eq!(unsafe { (*ptr_first).get() }, before + 1);

        heap_b.collect_auto();
        assert_eq!(collection_epoch(), before + 2);
        // SAFETY: Same thread-local cell as above.
        assert_eq!(unsafe { (*ptr_first).get() }, before + 2);
    }

    #[repr(C)]
    #[derive(Debug, PartialEq, Eq)]
    struct Prefix {
        tag: u64,
        flags: u32,
    }

    #[repr(C)]
    struct BigCell {
        prefix: Prefix,
        extra: u64,
    }

    impl Trace for BigCell {
        fn trace(&self, _visitor: &mut Visitor) {}
    }

    #[repr(C)]
    struct LargeBigCell {
        prefix: Prefix,
        blob: [u8; LARGE_THRESHOLD + 64],
    }

    impl Trace for LargeBigCell {
        fn trace(&self, _visitor: &mut Visitor) {}
    }

    #[test]
    fn cell_payload_prefix_ref_reads_erased_prefix_across_all_spaces() {
        assert!(size_of::<ManagedCell<LargeBigCell>>() > LARGE_THRESHOLD);
        let mut heap = Heap::new();
        let immix = heap.alloc_managed_raw(BigCell {
            prefix: Prefix {
                tag: 0x1111,
                flags: 1,
            },
            extra: 42,
        });
        let large = heap.alloc_managed_raw(LargeBigCell {
            prefix: Prefix {
                tag: 0x2222,
                flags: 2,
            },
            blob: [0xEE; LARGE_THRESHOLD + 64],
        });
        let perm = heap.alloc_perm(
            managed_shape::<BigCell>(),
            ManagedCell::new(BigCell {
                prefix: Prefix {
                    tag: 0x3333,
                    flags: 3,
                },
                extra: 99,
            }),
        );

        assert!(immix.is_managed::<BigCell>());
        assert!(large.is_managed::<LargeBigCell>());
        assert!(perm.is_managed::<BigCell>());

        // SAFETY: All three cells are live, immobile while `heap` is not mutated, and wrap
        // `#[repr(C)]` payloads whose leading field at offset `CELL_ALIGN` is `Prefix`.
        unsafe {
            assert_eq!(
                cell_payload_prefix_ref::<Prefix>(immix),
                &Prefix {
                    tag: 0x1111,
                    flags: 1
                }
            );
            assert_eq!(
                cell_payload_prefix_ref::<Prefix>(large),
                &Prefix {
                    tag: 0x2222,
                    flags: 2
                }
            );
            assert_eq!(
                cell_payload_prefix_ref::<Prefix>(perm),
                &Prefix {
                    tag: 0x3333,
                    flags: 3
                }
            );
            assert_eq!(managed_payload_ref::<BigCell>(immix).extra, 42);
            assert_eq!(managed_payload_ref::<LargeBigCell>(large).blob[0], 0xEE);
            assert_eq!(managed_payload_ref::<BigCell>(perm).extra, 99);
        }
        assert!(heap.verify(&[immix, large]).is_ok());
    }

    #[repr(C)]
    struct RawDynamicHeader {
        header: CellHeader,
        cap: u32,
        used: u32,
    }
    fn raw_dyn_size(cell: CellRef<'_>) -> usize {
        // SAFETY: `cap` (`u32`) is initialized at 4-byte-aligned offset `8`; avoids `byte_size` recursion.
        #[allow(clippy::cast_ptr_alignment)]
        let cap = unsafe { cell.as_ptr().cast::<u32>().add(2).read() };
        16 + (cap as usize) * CELL_ALIGN
    }
    static RAW_DYN_KIND: CellKind = CellKind {
        name: "RawDynTest",
        size: SizeRule::Dynamic(raw_dyn_size),
        trace: |_, _| {},
        finalize: None,
        type_id: untyped_cell_type_id,
    };
    static RAW_DYN_SHAPE: CellShape = CellShape {
        kind: &RAW_DYN_KIND,
    };

    #[repr(C)]
    struct RawShapeCell {
        header: CellHeader,
        instance_kind: &'static CellKind,
    }
    static RAW_SHAPE_KIND: CellKind = CellKind {
        name: "RawShapeCell",
        size: SizeRule::Fixed(size_of::<RawShapeCell>()),
        trace: |_, _| {},
        finalize: None,
        type_id: TypeId::of::<RawShapeCell>,
    };
    static RAW_SHAPE_STATIC: CellShape = CellShape {
        kind: &RAW_SHAPE_KIND,
    };
    static RAW_SHAPED_OBJ_KIND: CellKind = CellKind {
        name: "RawShapedObj",
        size: SizeRule::Fixed(32),
        trace: |_, _| {},
        finalize: None,
        type_id: untyped_cell_type_id,
    };

    #[test]
    fn raw_dynamic_and_heap_shaped_missing_write_barrier_verified() {
        let mut heap = Heap::new();
        heap.set_generational(true);
        let perm_empty = heap.alloc_perm_dynamic_raw(&RAW_DYN_SHAPE, 16, |_| {});
        let dyn_cell = heap.alloc_dynamic_raw(&RAW_DYN_SHAPE, 40, |base| {
            // SAFETY: `base` is 8-byte aligned and writable for 40 bytes (`+8..40`).
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                base.add(8).cast::<u32>().write(3);
                base.add(12).cast::<u32>().write(1);
            }
        });
        assert_eq!(heap.cell_ref(perm_empty).expect("perm").byte_size(), 16);
        assert_eq!(heap.cell_ref(dyn_cell).expect("dyn").byte_size(), 40);
        // SAFETY: `dyn_cell` is live and initialized with `RawDynamicHeader`.
        let hdr = unsafe { cell_prefix_ref::<RawDynamicHeader>(dyn_cell) };
        assert_eq!(
            (hdr.cap, hdr.used, hdr.header.is_forwarded()),
            (3, 1, false)
        );

        let mk = |h: &mut Heap| {
            h.alloc_fixed(
                &RAW_SHAPE_STATIC,
                RawShapeCell {
                    header: CellHeader::new(&RAW_SHAPE_STATIC),
                    instance_kind: &RAW_SHAPED_OBJ_KIND,
                },
            )
        };
        let old_shape = mk(&mut heap);
        let obj = heap.alloc_heap_shaped_raw(old_shape, 32, |_| {});
        heap.collect_full(&[obj]);
        assert!(heap.is_old(obj));

        let young_shape = mk(&mut heap);
        // SAFETY: Test intentionally skips write barrier to prove `verify()` catches it.
        unsafe {
            obj.0
                .as_ptr()
                .write(CellHeader::from_heap_shape(young_shape));
        }
        let errs = heap.verify(&[obj]).expect_err("missing write barrier");
        assert!(errs.contains(&crate::VerifyError::MissingWriteBarrier {
            owner: obj,
            target: young_shape,
        }));
        set_heap_shape(obj, young_shape);
        assert!(heap.verify(&[obj]).is_ok());
    }
}

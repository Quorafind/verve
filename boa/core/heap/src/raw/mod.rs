//! Unsafe memory primitives, cell headers, and aligned backing regions.
//!
//! All `unsafe` code in `boa_heap` lives in this module; every other module is
//! `#![forbid(unsafe_code)]`.

use core::alloc::Layout;
use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::mem::{align_of, size_of};
use core::ptr::{self, NonNull};
use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error};

use boa_jit_abi::{CELL_ALIGN, FORWARDING_BIT, RawValue};

use crate::gc::Visitor;

mod global_slab;
mod scope_arena;
pub(crate) use global_slab::GlobalSlab;
pub use global_slab::{
    GlobalSlot, GlobalSlotHeader, RawGlobalSlot, clone_raw_global, drop_raw_global,
    raw_global_value,
};
pub(crate) use scope_arena::{RawScopeSlot, ScopeArena, ScopeArenaInner};

/// Size and alignment in bytes of every `ImmixSpace` block (32 `KiB`).
pub const BLOCK_SIZE: usize = 32 * 1024;
/// Size in bytes of every `ImmixSpace` line (256 B).
pub const LINE_SIZE: usize = 256;
/// Number of lines in one `ImmixSpace` block (128).
pub const LINES_PER_BLOCK: usize = BLOCK_SIZE / LINE_SIZE;
/// Bitmask aligning any address inside an `ImmixSpace` block down to its block base.
pub const BLOCK_MASK: usize = !(BLOCK_SIZE - 1);
/// Maximum byte size routed to `ImmixSpace`; larger cells go to `LargeSpace` (8 `KiB`).
pub const LARGE_THRESHOLD: usize = 8 * 1024;
/// Number of `u64` words in a per-block bitmap with 1 bit per 8 bytes (64).
pub const BITMAP_WORDS: usize = BLOCK_SIZE / CELL_ALIGN / 64;

const _: () = {
    assert!(BLOCK_SIZE.is_power_of_two() && LINE_SIZE.is_power_of_two() && CELL_ALIGN == 8);
    assert!(LINES_PER_BLOCK == 128 && BITMAP_WORDS == 64 && LARGE_THRESHOLD < BLOCK_SIZE);
    assert!(size_of::<CellHeader>() == CELL_ALIGN && align_of::<CellHeader>() == CELL_ALIGN);
    assert!(size_of::<CellHeader>() == size_of::<usize>());
    assert!(size_of::<Cell<RawValue>>() == CELL_ALIGN);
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
/// Live cells store an 8-byte-aligned `&'static CellShape` pointer (low bit `0`); during J2b
/// moving collection, evacuated source cells temporarily hold `(new_ptr.addr() | FORWARDING_BIT)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellHeader(NonNull<CellShape>);

impl CellHeader {
    /// Creates a header pointing to a static [`CellShape`].
    #[must_use]
    pub const fn new(shape: &'static CellShape) -> Self {
        Self(NonNull::from_ref(shape))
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
    /// Panics if this header currently holds a forwarding pointer.
    #[must_use]
    pub fn shape(self) -> &'static CellShape {
        assert!(
            !self.is_forwarded(),
            "cannot read CellShape from a forwarded CellHeader"
        );
        // SAFETY: Non-forwarded `CellHeader` values are constructed exclusively from
        // `&'static CellShape` pointers whose low bit is `0`.
        unsafe { self.0.as_ref() }
    }
}

/// Static descriptor referenced by every cell's leading [`CellHeader`].
#[repr(C)]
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
    #[must_use]
    pub fn addr(self) -> usize {
        self.0.as_ptr() as usize
    }

    /// Encodes this cell address as a NaN-boxed [`RawValue`] object pointer.
    #[must_use]
    pub fn to_raw_value(self) -> Option<RawValue> {
        RawValue::from_object_addr(self.addr())
    }

    pub(crate) fn from_addr(addr: usize) -> Option<Self> {
        let ok = addr != 0 && addr.is_multiple_of(CELL_ALIGN);
        ok.then(|| NonNull::new(ptr::with_exposed_provenance_mut(addr)))?
            .map(Self)
    }

    pub(crate) fn from_object_raw_value(raw: RawValue) -> Option<Self> {
        raw.is_object()
            .then(|| raw.as_pointer_addr())
            .flatten()
            .and_then(Self::from_addr)
    }

    pub(crate) fn read_header_word(self) -> usize {
        // SAFETY: Only invoked on verified live cell addresses aligned to `CELL_ALIGN`.
        unsafe { self.0.as_ptr().cast::<usize>().read() }
    }

    pub(crate) fn as_cell_ref<'a>(self) -> CellRef<'a> {
        CellRef(self, PhantomData)
    }
}

/// Short-lived borrowed view of a live heap cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRef<'a>(CellPtr, PhantomData<&'a CellHeader>);

impl<'a> CellRef<'a> {
    /// Returns the [`CellShape`] stored in this cell's leading header.
    #[must_use]
    pub fn shape(self) -> &'static CellShape {
        // SAFETY: `CellRef` is only built for live, initialized cells with valid headers.
        let header = unsafe { self.0.0.as_ref() };
        debug_assert!(((header.0.as_ptr() as usize) & FORWARDING_BIT) == 0);
        header.shape()
    }

    /// Returns the [`CellKind`] for this cell.
    #[must_use]
    pub fn kind(self) -> &'static CellKind {
        self.shape().kind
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
        let ok = ptr::eq(self.shape(), expected_shape)
            && align_of::<T>() <= CELL_ALIGN
            && size_of::<T>() <= self.byte_size();
        // SAFETY: Shape identity, alignment <= `CELL_ALIGN`, and bounds were verified above.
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
#[repr(transparent)]
#[derive(Debug, Default)]
pub struct WeakSlot(Cell<Option<CellPtr>>);

impl WeakSlot {
    /// Creates a weak slot initialized with `target`.
    #[must_use]
    pub const fn new(target: Option<CellPtr>) -> Self {
        Self(Cell::new(target))
    }

    /// Returns the referenced cell, or `None` if empty or cleared by GC.
    #[must_use]
    pub fn get(&self) -> Option<CellPtr> {
        self.0.get()
    }

    /// Updates the target of this weak slot.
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
pub(crate) fn weak_slot_ref(slot: &WeakSlot) -> WeakSlotRef {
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

    pub(crate) fn update_object(self, new_ptr: CellPtr) {
        let raw = new_ptr
            .to_raw_value()
            .expect("relocated cell fits in 48-bit aligned RawValue");
        // SAFETY: Same validity invariant as `get`; single-threaded interior mutability via `Cell`.
        unsafe { self.0.as_ref().set(raw) }
    }
}

/// Creates an [`EphemeronValueSlotRef`] for a slot traced inside a live cell or its owned storage.
pub(crate) fn ephemeron_value_slot_ref(slot: &EphemeronValueSlot) -> EphemeronValueSlotRef {
    EphemeronValueSlotRef(NonNull::from_ref(slot))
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
            && dst_off.is_multiple_of(CELL_ALIGN)
            && dst_off
                .checked_add(size)
                .is_some_and(|end| end <= dst.layout.size()),
        "relocate_cell_bytes alignment or bounds violation"
    );
    assert!(
        read_forwarding(old).is_none(),
        "cannot relocate an already-forwarded cell"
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

/// Owned, aligned, zero-initialized memory region backing all three heap spaces.
#[derive(Debug)]
pub(crate) struct RawRegion {
    ptr: NonNull<u64>,
    pub(crate) layout: Layout,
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
        Self { ptr, layout }
    }

    pub(crate) fn base_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    pub(crate) fn cell_at(&self, offset: usize) -> CellPtr {
        assert!(offset < self.layout.size() && offset.is_multiple_of(CELL_ALIGN));
        // SAFETY: `offset` is 8-byte aligned and within `self.layout.size()`.
        let hdr = unsafe { self.ptr.as_ptr().add(offset / CELL_ALIGN).cast() };
        CellPtr(NonNull::new(hdr).expect("non-null"))
    }

    fn zero_slot(&mut self, offset: usize, aligned: usize) -> *mut u64 {
        assert!(offset.is_multiple_of(CELL_ALIGN) && aligned.is_multiple_of(CELL_ALIGN));
        assert!(
            offset
                .checked_add(aligned)
                .is_some_and(|e| e <= self.layout.size())
        );
        // SAFETY: `[offset..offset + aligned)` lies in bounds and is 8-byte word-aligned.
        unsafe {
            let dst = self.ptr.as_ptr().add(offset / CELL_ALIGN);
            dst.write_bytes(0, aligned / CELL_ALIGN);
            dst
        }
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
        assert!(
            ptr::eq(unsafe { head_ptr.read_unaligned() }, shape),
            "mismatched CellHeader"
        );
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
        assert!(total >= CELL_ALIGN);
        let dst = self.zero_slot(off, align_up(total, CELL_ALIGN));
        // SAFETY: `dst` is 8-byte aligned, zeroed, and sized for `total`.
        unsafe {
            dst.cast::<CellHeader>().write(CellHeader::new(shape));
            let body = core::slice::from_raw_parts_mut(
                dst.cast::<u8>().add(CELL_ALIGN),
                total - CELL_ALIGN,
            );
            init(body);
            CellPtr(NonNull::new_unchecked(dst.cast()))
        }
    }
}

impl Drop for RawRegion {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `self.layout` in `RawRegion::new_aligned`.
        unsafe { dealloc(self.ptr.as_ptr().cast::<u8>(), self.layout) }
    }
}

//! Chunked immobile 8-byte-aligned global root slab for 8-byte NaN-boxed facade values.
//!
//! Each [`GlobalSlot`] lives at a permanent address inside a fixed-size chunk so a
//! [`RawGlobalSlot`] (8 bytes, 48-bit aligned pointer) can be packed directly into an
//! `OBJECT_TAG`-tagged 64-bit facade value and reference-counted without borrowing [`crate::Heap`].

use core::cell::{Cell, RefCell};
use core::fmt;
use core::marker::PhantomPinned;
use core::mem::{align_of, offset_of, size_of};
use core::ptr::{self, NonNull};
use std::rc::Rc;

use boa_jit_abi::{CELL_ALIGN, RawValue};

use super::CellPtr;

const CHUNK_ALIGN: usize = 4096;
const CHUNK_HEADER_BYTES: usize = 16;
const GLOBAL_CHUNK_LEN: usize = (CHUNK_ALIGN - CHUNK_HEADER_BYTES) / size_of::<GlobalSlot>();
const FLAG_FREE: u32 = 0;
const FLAG_LIVE: u32 = 1;
/// Marks a slot whose target must not be relocated while the slot is alive.
///
/// `RootedBox` hands out `&T` references that may cross arbitrary allocations, so its
/// target has to stay at a stable address for as long as the slot is rooted.
const FLAG_IMMOBILE: u32 = 2;

#[inline]
const fn is_valid_live_flags(flags: u32) -> bool {
    flags == FLAG_LIVE || flags == (FLAG_LIVE | FLAG_IMMOBILE)
}

/// Immobile, 8-byte-aligned root slot stored inside [`GlobalSlab`].
#[repr(C)]
#[derive(Debug)]
pub struct GlobalSlot {
    /// Reference count for active facade handles pointing to this slot (`0` when freed).
    pub count: Cell<u32>,
    flags: Cell<u32>,
    value: Cell<RawValue>,
}

/// Alias for [`GlobalSlot`] matching the J1-3 facade header specification.
pub type GlobalSlotHeader = GlobalSlot;

impl GlobalSlot {
    const fn new_free() -> Self {
        Self {
            count: Cell::new(0),
            flags: Cell::new(FLAG_FREE),
            value: Cell::new(RawValue::HOLE),
        }
    }
}

/// Stable 8-byte handle to an immobile [`GlobalSlot`] suitable for NaN-boxed facade packing.
#[cfg_attr(target_pointer_width = "64", repr(transparent))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RawGlobalSlot(NonNull<GlobalSlot>, #[cfg(target_pointer_width = "32")] u32);

const _: () = {
    assert!(size_of::<GlobalSlot>() == 16);
    assert!(align_of::<GlobalSlot>() == CELL_ALIGN);
    assert!(offset_of!(GlobalSlot, count) == 0);
    assert!(offset_of!(GlobalSlot, flags) == 4);
    assert!(offset_of!(GlobalSlot, value) == 8);
    assert!(size_of::<RawGlobalSlot>() == CELL_ALIGN);
    assert!(align_of::<RawGlobalSlot>() == CELL_ALIGN);
};

impl RawGlobalSlot {
    /// Returns the underlying non-null pointer to the immobile [`GlobalSlot`], preserving provenance.
    #[inline]
    #[must_use]
    pub const fn as_non_null(self) -> NonNull<GlobalSlot> {
        self.0
    }

    /// Reconstructs a [`RawGlobalSlot`] from a non-null pointer previously obtained from
    /// [`Self::as_non_null`].
    #[inline]
    #[must_use]
    pub const fn from_non_null(ptr: NonNull<GlobalSlot>) -> Self {
        #[cfg(target_pointer_width = "64")]
        {
            Self(ptr)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Self(ptr, 0)
        }
    }

    /// Returns the raw 8-byte aligned address of the underlying [`GlobalSlot`].
    #[inline]
    #[must_use]
    pub fn addr(self) -> usize {
        self.0.as_ptr().expose_provenance()
    }

    /// Encodes this slot pointer into `OBJECT_TAG | addr` bits for an 8-byte NaN-boxed facade.
    #[inline]
    #[must_use]
    pub fn to_tagged_object_bits(self) -> Option<u64> {
        RawValue::from_object_addr(self.addr()).map(RawValue::to_bits)
    }

    /// Decodes a `RawGlobalSlot` from `OBJECT_TAG | addr` bits produced by [`Self::to_tagged_object_bits`].
    #[inline]
    #[must_use]
    pub fn from_tagged_object_bits(bits: u64) -> Option<Self> {
        let raw = RawValue::from_bits(bits);
        let addr = raw.is_object().then(|| raw.as_pointer_addr()).flatten()?;
        if addr == 0 || !addr.is_multiple_of(CELL_ALIGN) {
            return None;
        }
        NonNull::new(ptr::with_exposed_provenance_mut(addr)).map(Self::from_non_null)
    }

    /// Increments the reference count of this live slot.
    ///
    /// # Panics
    ///
    /// Panics if the slot has already been released (`count == 0`) or the count overflows `u32`.
    #[inline]
    pub fn inc_ref(self) {
        // SAFETY: `self` points to an immobile `GlobalSlot` owned by a live `GlobalSlab` chunk;
        // single-threaded interior mutability is mediated solely through `Cell`.
        let slot = unsafe { self.0.as_ref() };
        let cur = slot.count.get();
        assert!(cur > 0, "cannot retain a freed RawGlobalSlot");
        slot.count
            .set(cur.checked_add(1).expect("RawGlobalSlot refcount overflow"));
    }

    /// Decrements the reference count, clearing the stored value to [`RawValue::HOLE`] on zero.
    ///
    /// Returns the updated reference count.
    ///
    /// # Panics
    ///
    /// Panics if the slot's reference count is already `0`.
    #[inline]
    #[must_use]
    pub fn dec_ref(self) -> u32 {
        release_slot(self.0, "RawGlobalSlot")
    }

    /// Returns the current reference count of this slot.
    #[inline]
    #[must_use]
    pub fn ref_count(self) -> u32 {
        // SAFETY: `self` points to an immobile `GlobalSlot` inside an active `GlobalSlab` chunk.
        unsafe { self.0.as_ref().count.get() }
    }

    /// Reads the [`RawValue`] currently stored in this slot.
    #[inline]
    #[must_use]
    pub fn get_raw(self) -> RawValue {
        // SAFETY: `self` points to an immobile `GlobalSlot` inside an active `GlobalSlab` chunk.
        unsafe { self.0.as_ref().value.get() }
    }

    /// Replaces the [`RawValue`] stored in this live slot.
    ///
    /// # Panics
    ///
    /// Panics if the slot has already been released (`count == 0`).
    #[inline]
    pub fn set_raw(self, value: RawValue) {
        // SAFETY: `self` points to an immobile `GlobalSlot` inside an active `GlobalSlab` chunk.
        let slot = unsafe { self.0.as_ref() };
        assert!(
            slot.count.get() > 0,
            "cannot write to a freed RawGlobalSlot"
        );
        slot.value.set(value);
    }
}

/// Retains `slot` by incrementing its reference count and returns a copy of the handle.
///
/// # Panics
///
/// Panics if `slot` is freed or overflows `u32`.
#[inline]
#[must_use]
pub fn clone_raw_global(slot: RawGlobalSlot) -> RawGlobalSlot {
    slot.inc_ref();
    slot
}

/// Releases one reference to `slot`, clearing its value to [`RawValue::HOLE`] at zero.
///
/// # Panics
///
/// Panics if `slot` already has reference count `0`.
#[inline]
#[must_use]
pub fn drop_raw_global(slot: RawGlobalSlot) -> u32 {
    slot.dec_ref()
}

/// Reads the underlying [`RawValue`] currently stored inside `slot`.
#[inline]
#[must_use]
pub fn raw_global_value(slot: RawGlobalSlot) -> RawValue {
    slot.get_raw()
}

/// Returns `true` if `a` and `b` refer to the same slot or currently store equal [`RawValue`]s.
#[inline]
#[must_use]
pub fn raw_global_equals(a: RawGlobalSlot, b: RawGlobalSlot) -> bool {
    a == b || a.get_raw() == b.get_raw()
}

/// Stable 8-byte weak handle to an immobile weak slot inside [`GlobalSlab`].
///
/// Unlike [`RawGlobalSlot`], a `RawWeakSlot` does not root its target cell. When its target dies
/// in a GC cycle, the slot is automatically cleared to [`RawValue::HOLE`]; when its target is
/// relocated by a moving GC, the slot is automatically updated to the new [`CellPtr`].
#[cfg_attr(target_pointer_width = "64", repr(transparent))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RawWeakSlot(NonNull<GlobalSlot>, #[cfg(target_pointer_width = "32")] u32);

impl RawWeakSlot {
    #[inline]
    const fn from_non_null(ptr: NonNull<GlobalSlot>) -> Self {
        #[cfg(target_pointer_width = "64")]
        {
            Self(ptr)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Self(ptr, 0)
        }
    }
}

const _: () = {
    assert!(size_of::<RawWeakSlot>() == CELL_ALIGN);
    assert!(align_of::<RawWeakSlot>() == CELL_ALIGN);
};

impl RawWeakSlot {
    /// Increments the reference count of this live weak slot.
    ///
    /// # Panics
    ///
    /// Panics if the slot has already been released (`count == 0`) or the count overflows `u32`.
    pub fn inc_ref(self) {
        // SAFETY: `self` points to an immobile weak slot owned by a live `GlobalSlab` chunk;
        // single-threaded interior mutability is mediated solely through `Cell`.
        let slot = unsafe { self.0.as_ref() };
        let cur = slot.count.get();
        assert!(cur > 0, "cannot retain a freed RawWeakSlot");
        slot.count
            .set(cur.checked_add(1).expect("RawWeakSlot refcount overflow"));
    }

    /// Decrements the reference count, clearing the stored value to [`RawValue::HOLE`] on zero.
    ///
    /// # Panics
    ///
    /// Panics if the slot's reference count is already `0`.
    #[must_use]
    pub fn dec_ref(self) -> u32 {
        release_slot(self.0, "RawWeakSlot")
    }

    /// Returns the current reference count of this weak slot.
    #[must_use]
    pub fn ref_count(self) -> u32 {
        // SAFETY: `self` points to an immobile weak slot inside an active `GlobalSlab` chunk.
        unsafe { self.0.as_ref().count.get() }
    }

    /// Reads the [`RawValue`] currently stored in this weak slot (`HOLE` once target died).
    #[must_use]
    pub fn get_raw(self) -> RawValue {
        // SAFETY: `self` points to an immobile weak slot inside an active `GlobalSlab` chunk.
        unsafe { self.0.as_ref().value.get() }
    }
}

/// Retains `slot` by incrementing its reference count and returns a copy of the weak handle.
///
/// # Panics
///
/// Panics if `slot` is freed or overflows `u32`.
#[must_use]
pub fn clone_raw_weak(slot: RawWeakSlot) -> RawWeakSlot {
    slot.inc_ref();
    slot
}

/// Releases one reference to `slot`, clearing its value to [`RawValue::HOLE`] at zero.
///
/// # Panics
///
/// Panics if `slot` already has reference count `0`.
#[must_use]
pub fn drop_raw_weak(slot: RawWeakSlot) -> u32 {
    slot.dec_ref()
}

/// Returns the live target [`CellPtr`] stored inside `slot`, or `None` if cleared.
#[must_use]
pub fn raw_weak_cell_ptr(slot: RawWeakSlot) -> Option<CellPtr> {
    CellPtr::from_object_raw_value(slot.get_raw())
}

/// Shared O(1) free-slot queue kept alive by `Rc` inside each [`SlotChunk`] so out-of-order
/// leaked handles dropping after [`GlobalSlab`] teardown safely observe `alive == false`.
struct FreedQueue {
    alive: Cell<bool>,
    slots: RefCell<Vec<NonNull<GlobalSlot>>>,
}

impl Default for FreedQueue {
    fn default() -> Self {
        Self {
            alive: Cell::new(true),
            slots: RefCell::new(Vec::new()),
        }
    }
}

/// 4 KiB-aligned immobile chunk storing a leading [`FreedQueue`] handle and 255 [`GlobalSlot`]s.
#[repr(C, align(4096))]
struct SlotChunk {
    queue: Rc<FreedQueue>,
    #[cfg(target_pointer_width = "64")]
    _pad: usize,
    #[cfg(target_pointer_width = "32")]
    _pad: [u32; 3],
    slots: [GlobalSlot; GLOBAL_CHUNK_LEN],
    _pinned: PhantomPinned,
}

const _: () = {
    assert!(CHUNK_ALIGN.is_power_of_two());
    assert!(size_of::<SlotChunk>() == CHUNK_ALIGN);
    assert!(align_of::<SlotChunk>() == CHUNK_ALIGN);
    assert!(offset_of!(SlotChunk, slots) == CHUNK_HEADER_BYTES);
    assert!(GLOBAL_CHUNK_LEN == 255);
};

impl SlotChunk {
    fn new(queue: Rc<FreedQueue>) -> Self {
        Self {
            queue,
            #[cfg(target_pointer_width = "64")]
            _pad: 0,
            #[cfg(target_pointer_width = "32")]
            _pad: [0; 3],
            slots: [const { GlobalSlot::new_free() }; GLOBAL_CHUNK_LEN],
            _pinned: PhantomPinned,
        }
    }
}

#[inline]
fn release_slot(ptr: NonNull<GlobalSlot>, kind: &str) -> u32 {
    // SAFETY: `ptr` points to an immobile `GlobalSlot` owned by a live `SlotChunk`;
    // single-threaded interior mutability is mediated solely through `Cell`.
    let slot = unsafe { ptr.as_ref() };
    let cur = slot.count.get();
    assert!(cur > 0, "cannot release a freed {kind}");
    let next = cur - 1;
    slot.count.set(next);
    if next == 0 {
        release_slot_zero(ptr, slot);
    }
    next
}

#[cold]
fn release_slot_zero(ptr: NonNull<GlobalSlot>, slot: &GlobalSlot) {
    slot.value.set(RawValue::HOLE);
    let flags = slot.flags.get();
    debug_assert!(
        is_valid_live_flags(flags),
        "releasing GlobalSlot with unexpected flags: {flags:#x}"
    );
    if is_valid_live_flags(flags) {
        slot.flags.set(FLAG_FREE);
        // SAFETY: `ptr` lies inside a 4096-byte-aligned `SlotChunk` allocation; masking down
        // to `CHUNK_ALIGN` aligns to `align_of::<SlotChunk>()` while preserving provenance, and
        // `chunk.queue` stays valid even after `SlotTable` drops (leaked chunks retain their
        // `Rc<FreedQueue>` with `alive == false`).
        #[allow(clippy::cast_ptr_alignment)]
        let chunk_ptr = ptr
            .as_ptr()
            .map_addr(|addr| addr & !(CHUNK_ALIGN - 1))
            .cast::<SlotChunk>();
        let queue = unsafe { &(*chunk_ptr).queue };
        if queue.alive.get() {
            queue.slots.borrow_mut().push(ptr);
        }
    }
}

/// Chunked immobile pool of [`GlobalSlot`] entries (used independently for strong and weak slots).
#[derive(Default)]
struct SlotTable {
    chunks: Vec<NonNull<SlotChunk>>,
    allocated: usize,
    freed_queue: Rc<FreedQueue>,
}

impl SlotTable {
    fn slot_ptr(&self, idx: usize) -> NonNull<GlobalSlot> {
        let chunk = self.chunks[idx / GLOBAL_CHUNK_LEN];
        // SAFETY: `idx % GLOBAL_CHUNK_LEN < GLOBAL_CHUNK_LEN` inside an active immobile `SlotChunk`.
        let ptr = unsafe {
            ptr::addr_of!((*chunk.as_ptr()).slots)
                .cast::<GlobalSlot>()
                .add(idx % GLOBAL_CHUNK_LEN)
                .cast_mut()
        };
        NonNull::new(ptr).expect("non-null GlobalSlot")
    }

    #[inline]
    fn alloc(&mut self, value: RawValue, immobile: bool) -> NonNull<GlobalSlot> {
        let reused = self.freed_queue.slots.borrow_mut().pop();
        let slot = if let Some(reused) = reused {
            reused
        } else {
            let idx = self.allocated;
            self.allocated = idx
                .checked_add(1)
                .expect("GlobalSlab slot capacity overflow");
            if idx / GLOBAL_CHUNK_LEN >= self.chunks.len() {
                let boxed = Box::new(SlotChunk::new(Rc::clone(&self.freed_queue)));
                let raw = Box::into_raw(boxed);
                let _ = raw.expose_provenance();
                self.chunks
                    .push(NonNull::new(raw).expect("non-null GlobalSlab chunk"));
            }
            self.slot_ptr(idx)
        };
        // SAFETY: `slot` refers to an immobile, unshared-free `GlobalSlot` owned by `self.chunks`.
        unsafe {
            let s = slot.as_ref();
            s.count.set(1);
            s.flags.set(if immobile {
                FLAG_LIVE | FLAG_IMMOBILE
            } else {
                FLAG_LIVE
            });
            s.value.set(value);
        }
        slot
    }

    fn visit_live_slots(&self, mut f: impl FnMut(&Cell<RawValue>)) {
        let mut remaining = self.allocated;
        for &chunk in &self.chunks {
            let count = remaining.min(GLOBAL_CHUNK_LEN);
            // SAFETY: `chunk` is an active immobile `SlotChunk` owned by `self`.
            let slots = unsafe { &chunk.as_ref().slots[..count] };
            for s in slots {
                if s.count.get() > 0 {
                    let flags = s.flags.get();
                    debug_assert!(
                        is_valid_live_flags(flags),
                        "live GlobalSlot has unexpected flags: {flags:#x}"
                    );
                    f(&s.value);
                }
            }
            remaining -= count;
        }
    }

    fn visit_live_slots_with_flags(&self, mut f: impl FnMut(&Cell<RawValue>, bool)) {
        let mut remaining = self.allocated;
        for &chunk in &self.chunks {
            let count = remaining.min(GLOBAL_CHUNK_LEN);
            // SAFETY: `chunk` is an active immobile `SlotChunk` owned by `self`.
            let slots = unsafe { &chunk.as_ref().slots[..count] };
            for s in slots {
                if s.count.get() > 0 {
                    let flags = s.flags.get();
                    debug_assert!(
                        is_valid_live_flags(flags),
                        "live GlobalSlot has unexpected flags: {flags:#x}"
                    );
                    f(&s.value, flags == (FLAG_LIVE | FLAG_IMMOBILE));
                }
            }
            remaining -= count;
        }
    }

    fn live_count(&self) -> usize {
        let mut live = 0;
        let mut remaining = self.allocated;
        for &chunk in &self.chunks {
            let count = remaining.min(GLOBAL_CHUNK_LEN);
            // SAFETY: `chunk` is an active immobile `SlotChunk` owned by `self`.
            let slots = unsafe { &chunk.as_ref().slots[..count] };
            for s in slots {
                if s.count.get() > 0 {
                    live += 1;
                }
            }
            remaining -= count;
        }
        live
    }
}

impl Drop for SlotTable {
    fn drop(&mut self) {
        self.freed_queue.alive.set(false);
        self.freed_queue.slots.borrow_mut().clear();
        for chunk in self.chunks.drain(..) {
            // SAFETY: Each chunk came from `Box::into_raw` in `SlotTable::alloc`. Only free
            // chunks whose slots have all dropped to zero so leaked out-of-order handles cannot UAF.
            let any_live = unsafe { chunk.as_ref().slots.iter().any(|slot| slot.count.get() > 0) };
            if !any_live {
                // SAFETY: No external handle retains any slot inside this chunk.
                drop(unsafe { Box::from_raw(chunk.as_ptr()) });
            }
        }
    }
}

/// Chunked immobile slab storing strong [`RawGlobalSlot`] and weak [`RawWeakSlot`] entries.
#[derive(Default)]
struct GlobalSlabState {
    strong: SlotTable,
    weak: SlotTable,
}

impl GlobalSlabState {
    fn alloc(&mut self, value: RawValue, immobile: bool) -> RawGlobalSlot {
        RawGlobalSlot::from_non_null(self.strong.alloc(value, immobile))
    }

    fn alloc_weak(&mut self, value: RawValue) -> RawWeakSlot {
        RawWeakSlot::from_non_null(self.weak.alloc(value, false))
    }

    fn clear_dead_weak_slots(&self, is_alive: impl Fn(usize) -> bool) {
        self.weak.visit_live_slots(|cell| {
            if let Some(target) = CellPtr::from_object_raw_value(cell.get())
                && !is_alive(target.addr())
            {
                cell.set(RawValue::HOLE);
            }
        });
    }

    fn relocate_weak_slots(&self, read_forwarding: impl Fn(CellPtr) -> Option<CellPtr>) {
        self.weak.visit_live_slots(|cell| {
            if let Some(old) = CellPtr::from_object_raw_value(cell.get())
                && let Some(new_ptr) = read_forwarding(old)
            {
                cell.set(
                    new_ptr
                        .to_raw_value()
                        .expect("relocated weak target fits in 48-bit aligned RawValue"),
                );
            }
        });
    }
}

/// Interior-mutable wrapper around [`GlobalSlabState`] allowing no-GC slot allocation via `&Heap`.
///
/// Marked `!Unpin` via [`PhantomPinned`] so `Box<GlobalSlab>` never claims unique aliasing across
/// `Heap` moves while Immix block headers and Large/Perm cell prefixes hold pointers to it.
#[derive(Default)]
pub(crate) struct GlobalSlab {
    state: RefCell<GlobalSlabState>,
    dirty_owners: RefCell<Vec<CellPtr>>,
    _pinned: PhantomPinned,
}

/// Non-null pointer to a heap's immobile `Box<GlobalSlab>`, embedded in Immix block offset `0`
/// and in the `CELL_ALIGN`-byte prefix of `LargeSpace` / `PermSpace` cells.
#[cfg_attr(target_pointer_width = "64", repr(transparent))]
#[cfg_attr(target_pointer_width = "32", repr(C, align(8)))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GlobalSlabPtr(NonNull<GlobalSlab>, #[cfg(target_pointer_width = "32")] u32);

const _: () = {
    assert!(size_of::<GlobalSlabPtr>() == CELL_ALIGN);
    assert!(align_of::<GlobalSlabPtr>() == CELL_ALIGN);
};

impl GlobalSlabPtr {
    const fn from_non_null(ptr: NonNull<GlobalSlab>) -> Self {
        #[cfg(target_pointer_width = "64")]
        {
            Self(ptr)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Self(ptr, 0)
        }
    }

    pub(crate) fn from_raw(ptr: *mut GlobalSlab) -> Option<Self> {
        NonNull::new(ptr).map(Self::from_non_null)
    }

    pub(crate) const fn as_raw(self) -> *mut GlobalSlab {
        self.0.as_ptr()
    }

    /// Borrows the owning [`GlobalSlab`].
    ///
    /// # Safety
    ///
    /// The owning [`crate::Heap`] must still be alive so its `Box<GlobalSlab>` has not been
    /// dropped.
    pub(crate) unsafe fn as_ref<'a>(self) -> &'a GlobalSlab {
        // SAFETY: Caller guarantees the owning `Heap` (and its `Box<GlobalSlab>`) is alive;
        // `GlobalSlab` is `!Unpin` and mediates mutation strictly through `RefCell`.
        unsafe { self.0.as_ref() }
    }
}

impl GlobalSlab {
    pub(crate) fn owner_ptr(&self) -> GlobalSlabPtr {
        let ptr = ptr::from_ref(self).cast_mut();
        let _ = ptr.expose_provenance();
        GlobalSlabPtr::from_non_null(NonNull::new(ptr).expect("non-null GlobalSlab"))
    }

    #[inline]
    pub(crate) fn alloc(&self, value: RawValue) -> RawGlobalSlot {
        self.state.borrow_mut().alloc(value, false)
    }

    /// Allocates a slot whose target is pinned against moving GC while the slot is alive.
    #[inline]
    pub(crate) fn alloc_immobile(&self, value: RawValue) -> RawGlobalSlot {
        self.state.borrow_mut().alloc(value, true)
    }

    pub(crate) fn alloc_weak(&self, value: RawValue) -> RawWeakSlot {
        self.state.borrow_mut().alloc_weak(value)
    }

    pub(crate) fn push_dirty(&self, cell: CellPtr) {
        let mut dirty = self.dirty_owners.borrow_mut();
        if dirty.last() != Some(&cell) {
            dirty.push(cell);
        }
    }

    pub(crate) fn drain_dirty(&self, out: &mut Vec<CellPtr>) {
        let mut dirty = self.dirty_owners.borrow_mut();
        if !dirty.is_empty() {
            out.extend(dirty.drain(..));
        }
    }

    pub(crate) fn clear_dirty(&self) {
        self.dirty_owners.borrow_mut().clear();
    }

    pub(crate) fn visit_live_slots(&self, f: impl FnMut(&Cell<RawValue>)) {
        self.state.borrow().strong.visit_live_slots(f);
    }

    /// Visits live strong slots together with their "target is immobile" flag.
    pub(crate) fn visit_live_slots_with_flags(&self, f: impl FnMut(&Cell<RawValue>, bool)) {
        self.state.borrow().strong.visit_live_slots_with_flags(f);
    }

    pub(crate) fn visit_live_weak_slots(&self, f: impl FnMut(&Cell<RawValue>)) {
        self.state.borrow().weak.visit_live_slots(f);
    }

    pub(crate) fn clear_dead_weak_slots(&self, is_alive: impl Fn(usize) -> bool) {
        self.state.borrow().clear_dead_weak_slots(is_alive);
    }

    pub(crate) fn relocate_weak_slots(&self, read_forwarding: impl Fn(CellPtr) -> Option<CellPtr>) {
        self.state.borrow().relocate_weak_slots(read_forwarding);
    }

    pub(crate) fn live_count(&self) -> usize {
        self.state.borrow().strong.live_count()
    }

    pub(crate) fn live_weak_count(&self) -> usize {
        self.state.borrow().weak.live_count()
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.state.borrow().strong.allocated
    }
}

impl fmt::Debug for GlobalSlab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.state.borrow();
        write!(
            f,
            "GlobalSlab(live={}, allocated={}, chunks={}, weak_live={}, weak_allocated={})",
            s.strong.live_count(),
            s.strong.allocated,
            s.strong.chunks.len(),
            s.weak.live_count(),
            s.weak.allocated
        )
    }
}

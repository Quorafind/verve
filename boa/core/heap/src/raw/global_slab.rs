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

use boa_jit_abi::{CELL_ALIGN, RawValue};

const GLOBAL_CHUNK_LEN: usize = 256;
const FLAG_FREE: u32 = 0;
const FLAG_LIVE: u32 = 1;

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
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RawGlobalSlot(NonNull<GlobalSlot>);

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
    /// Returns the raw 8-byte aligned address of the underlying [`GlobalSlot`].
    #[must_use]
    pub fn addr(self) -> usize {
        self.0.as_ptr().expose_provenance()
    }

    /// Encodes this slot pointer into `OBJECT_TAG | addr` bits for an 8-byte NaN-boxed facade.
    #[must_use]
    pub fn to_tagged_object_bits(self) -> Option<u64> {
        RawValue::from_object_addr(self.addr()).map(RawValue::to_bits)
    }

    /// Decodes a `RawGlobalSlot` from `OBJECT_TAG | addr` bits produced by [`Self::to_tagged_object_bits`].
    #[must_use]
    pub fn from_tagged_object_bits(bits: u64) -> Option<Self> {
        let raw = RawValue::from_bits(bits);
        let addr = raw.is_object().then(|| raw.as_pointer_addr()).flatten()?;
        if addr == 0 || !addr.is_multiple_of(CELL_ALIGN) {
            return None;
        }
        NonNull::new(ptr::with_exposed_provenance_mut(addr)).map(Self)
    }

    /// Increments the reference count of this live slot.
    ///
    /// # Panics
    ///
    /// Panics if the slot has already been released (`count == 0`) or the count overflows `u32`.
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
    #[must_use]
    pub fn dec_ref(self) -> u32 {
        // SAFETY: `self` points to an immobile `GlobalSlot` owned by a live `GlobalSlab` chunk;
        // single-threaded interior mutability is mediated solely through `Cell`.
        let slot = unsafe { self.0.as_ref() };
        let cur = slot.count.get();
        assert!(cur > 0, "cannot release a freed RawGlobalSlot");
        let next = cur - 1;
        slot.count.set(next);
        if next == 0 {
            slot.value.set(RawValue::HOLE);
        }
        next
    }

    /// Returns the current reference count of this slot.
    #[must_use]
    pub fn ref_count(self) -> u32 {
        // SAFETY: `self` points to an immobile `GlobalSlot` inside an active `GlobalSlab` chunk.
        unsafe { self.0.as_ref().count.get() }
    }

    /// Reads the [`RawValue`] currently stored in this slot.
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
#[must_use]
pub fn drop_raw_global(slot: RawGlobalSlot) -> u32 {
    slot.dec_ref()
}

/// Reads the underlying [`RawValue`] currently stored inside `slot`.
#[must_use]
pub fn raw_global_value(slot: RawGlobalSlot) -> RawValue {
    slot.get_raw()
}

/// Returns `true` if `a` and `b` refer to the same slot or currently store equal [`RawValue`]s.
#[must_use]
pub fn raw_global_equals(a: RawGlobalSlot, b: RawGlobalSlot) -> bool {
    a == b || a.get_raw() == b.get_raw()
}

/// Chunked immobile slab storing [`GlobalSlot`] entries for one [`crate::Heap`].
#[derive(Default)]
struct GlobalSlabState {
    chunks: Vec<NonNull<[GlobalSlot; GLOBAL_CHUNK_LEN]>>,
    allocated: usize,
    free_list: Vec<RawGlobalSlot>,
}

impl GlobalSlabState {
    fn slot_ptr(&self, idx: usize) -> RawGlobalSlot {
        let base = self.chunks[idx / GLOBAL_CHUNK_LEN]
            .as_ptr()
            .cast::<GlobalSlot>();
        // SAFETY: `idx % GLOBAL_CHUNK_LEN < GLOBAL_CHUNK_LEN` inside an immobile owned chunk.
        let ptr = unsafe { base.add(idx % GLOBAL_CHUNK_LEN) };
        RawGlobalSlot(NonNull::new(ptr).expect("non-null GlobalSlot"))
    }

    fn alloc(&mut self, value: RawValue) -> RawGlobalSlot {
        if self.free_list.is_empty() {
            self.reclaim_freed();
        }
        let slot = if let Some(reused) = self.free_list.pop() {
            reused
        } else {
            let idx = self.allocated;
            self.allocated = idx
                .checked_add(1)
                .expect("GlobalSlab slot capacity overflow");
            if idx / GLOBAL_CHUNK_LEN >= self.chunks.len() {
                let boxed = Box::new([const { GlobalSlot::new_free() }; GLOBAL_CHUNK_LEN]);
                let raw = Box::into_raw(boxed);
                let _ = raw.expose_provenance();
                self.chunks
                    .push(NonNull::new(raw).expect("non-null GlobalSlab chunk"));
            }
            self.slot_ptr(idx)
        };
        // SAFETY: `slot` refers to an immobile, unshared-free `GlobalSlot` owned by `self.chunks`.
        unsafe {
            let s = slot.0.as_ref();
            s.count.set(1);
            s.flags.set(FLAG_LIVE);
            s.value.set(value);
        }
        slot
    }

    fn reclaim_freed(&mut self) {
        for idx in 0..self.allocated {
            let slot = self.slot_ptr(idx);
            // SAFETY: `idx < self.allocated` lies inside an active immobile chunk owned by `self`.
            let s = unsafe { slot.0.as_ref() };
            if s.flags.get() == FLAG_LIVE && s.count.get() == 0 {
                s.flags.set(FLAG_FREE);
                s.value.set(RawValue::HOLE);
                self.free_list.push(slot);
            }
        }
    }

    fn visit_live_slots(&self, mut f: impl FnMut(&Cell<RawValue>)) {
        for idx in 0..self.allocated {
            let slot = self.slot_ptr(idx);
            // SAFETY: `idx < self.allocated` lies inside an active immobile chunk while `self` is borrowed.
            let s = unsafe { slot.0.as_ref() };
            if s.count.get() > 0 {
                f(&s.value);
            }
        }
    }

    fn live_count(&self) -> usize {
        let mut live = 0;
        for idx in 0..self.allocated {
            let slot = self.slot_ptr(idx);
            // SAFETY: `idx < self.allocated` lies inside an active immobile chunk while `self` is borrowed.
            if unsafe { slot.0.as_ref().count.get() } > 0 {
                live += 1;
            }
        }
        live
    }
}

impl Drop for GlobalSlabState {
    fn drop(&mut self) {
        for chunk in self.chunks.drain(..) {
            // SAFETY: Each chunk came from `Box::into_raw` in `GlobalSlabState::alloc`. Only free
            // chunks whose slots have all dropped to zero so leaked out-of-order handles cannot UAF.
            let any_live = unsafe { chunk.as_ref().iter().any(|slot| slot.count.get() > 0) };
            if !any_live {
                // SAFETY: No external handle retains any slot inside this chunk.
                drop(unsafe { Box::from_raw(chunk.as_ptr()) });
            }
        }
    }
}

/// Interior-mutable wrapper around [`GlobalSlabState`] allowing no-GC slot allocation via `&Heap`.
///
/// Marked `!Unpin` via [`PhantomPinned`] so `Box<GlobalSlab>` never claims unique aliasing across
/// `Heap` moves while Immix block headers and Large/Perm cell prefixes hold pointers to it.
#[derive(Default)]
pub(crate) struct GlobalSlab {
    state: RefCell<GlobalSlabState>,
    _pinned: PhantomPinned,
}

/// Non-null pointer to a heap's immobile `Box<GlobalSlab>`, embedded in Immix block offset `0`
/// and in the `CELL_ALIGN`-byte prefix of `LargeSpace` / `PermSpace` cells.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GlobalSlabPtr(NonNull<GlobalSlab>);

const _: () = {
    assert!(size_of::<GlobalSlabPtr>() == CELL_ALIGN);
    assert!(align_of::<GlobalSlabPtr>() == CELL_ALIGN);
};

impl GlobalSlabPtr {
    pub(crate) fn from_raw(ptr: *mut GlobalSlab) -> Option<Self> {
        NonNull::new(ptr).map(Self)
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
        GlobalSlabPtr(NonNull::new(ptr).expect("non-null GlobalSlab"))
    }

    pub(crate) fn alloc(&self, value: RawValue) -> RawGlobalSlot {
        self.state.borrow_mut().alloc(value)
    }

    pub(crate) fn reclaim_freed(&self) {
        self.state.borrow_mut().reclaim_freed();
    }

    pub(crate) fn visit_live_slots(&self, f: impl FnMut(&Cell<RawValue>)) {
        self.state.borrow().visit_live_slots(f);
    }

    pub(crate) fn live_count(&self) -> usize {
        self.state.borrow().live_count()
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.state.borrow().allocated
    }
}

impl fmt::Debug for GlobalSlab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.state.borrow();
        write!(
            f,
            "GlobalSlab(live={}, allocated={}, chunks={})",
            s.live_count(),
            s.allocated,
            s.chunks.len()
        )
    }
}

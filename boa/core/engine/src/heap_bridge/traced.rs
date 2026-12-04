//! 8-byte in-heap [`TracedValue`] prototype with exact GC tracing and external RC leaf `Drop`.
//!
//! [`TracedValue`] models the final J1-12 in-heap value slot layout (`8` bytes, `8`-byte aligned):
//! - Scalars (`Int32`, `Float64`, `Bool`, `Null`, `Undefined`, `Hole`) are stored inline with zero
//!   drop work and zero heap allocation.
//! - `OBJECT_TAG` stores a bare 48-bit [`boa_heap::CellPtr`] (not a [`boa_heap::RawGlobalSlot`]), traced by
//!   [`boa_heap::Trace`] so self-referential object graphs are reclaimed without cycle leaks.
//! - External RC leaves (`JsString`, `JsSymbol`, `JsBigInt`, remaining off-heap until J9a) maintain
//!   exact reference counts on `Clone`, overwrite (`set` / `replace` / `clear`), `Drop`, and GC
//!   finalization of any owning [`boa_heap::ManagedCell`].
//!
//! ## J1-12 Cutover Contract
//!
//! While `heap_bridge` remains `#![forbid(unsafe_code)]` during J1-6..J1-11, external RC leaf
//! payloads are stored in a thread-local table keyed by aligned 48-bit slot addresses packed under
//! `STRING_TAG` / `SYMBOL_TAG` / `BIGINT_TAG`. At the J1-12 atomic cutover, only the three private
//! bridge helpers (`pack_external_leaf`, `retain_external_leaf`, `release_external_leaf`) switch to
//! direct `NanBoxedValue` raw-pointer operations inside `value/inner/nan_boxed.rs`; the 8-byte
//! layout, public API, GC tracing, and write-barrier contract stay unchanged.

#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use core::fmt;
use core::mem::{ManuallyDrop, align_of, size_of};

use boa_heap::{CELL_ALIGN, Gc, Heap, HeapCell, NoGc, RawValue, Trace, Value, ValueTag, Visitor};

use crate::{JsBigInt, JsString, JsSymbol};

/// 8-byte NaN-boxed in-heap value slot traced directly by [`boa_heap`].
#[repr(transparent)]
pub struct TracedValue(Cell<RawValue>);

const _: () = {
    assert!(size_of::<TracedValue>() == 8);
    assert!(align_of::<TracedValue>() == 8);
    assert!(size_of::<TracedValue>() == size_of::<RawValue>());
    assert!(align_of::<TracedValue>() == align_of::<RawValue>());
};

enum ExternalLeaf {
    String {
        value: JsString,
        #[cfg(test)]
        _drop_guard: Option<Box<dyn core::any::Any>>,
    },
    Symbol(JsSymbol),
    BigInt(JsBigInt),
}

struct ExternalLeafSlot {
    leaf: Option<ExternalLeaf>,
    ref_count: u32,
}

#[derive(Default)]
struct ExternalLeafTable {
    slots: Vec<ExternalLeafSlot>,
    free: Vec<usize>,
    live_count: usize,
}

impl ExternalLeafTable {
    fn alloc(&mut self, leaf: ExternalLeaf) -> usize {
        let index = if let Some(idx) = self.free.pop() {
            let slot = &mut self.slots[idx];
            debug_assert!(slot.leaf.is_none() && slot.ref_count == 0);
            slot.leaf = Some(leaf);
            slot.ref_count = 1;
            idx
        } else {
            let idx = self.slots.len();
            self.slots.push(ExternalLeafSlot {
                leaf: Some(leaf),
                ref_count: 1,
            });
            idx
        };
        self.live_count += 1;
        index
    }

    fn retain(&mut self, index: usize) {
        let slot = self
            .slots
            .get_mut(index)
            .expect("TracedValue external leaf index must be valid");
        assert!(slot.ref_count > 0, "TracedValue retain on dead leaf slot");
        slot.ref_count = slot
            .ref_count
            .checked_add(1)
            .expect("TracedValue external leaf refcount overflow");
    }

    fn release(&mut self, index: usize) -> Option<ExternalLeaf> {
        let slot = self.slots.get_mut(index)?;
        assert!(
            slot.ref_count > 0,
            "TracedValue double-free on external leaf slot"
        );
        slot.ref_count -= 1;
        if slot.ref_count == 0 {
            self.live_count -= 1;
            self.free.push(index);
            slot.leaf.take()
        } else {
            None
        }
    }

    fn ref_count(&self, index: usize) -> Option<u32> {
        let slot = self.slots.get(index)?;
        (slot.ref_count > 0).then_some(slot.ref_count)
    }
}

thread_local! {
    static EXTERNAL_LEAVES: RefCell<ExternalLeafTable> = RefCell::new(ExternalLeafTable::default());
}

const fn is_external_leaf_tag(tag: ValueTag) -> bool {
    matches!(tag, ValueTag::String | ValueTag::Symbol | ValueTag::BigInt)
}

fn encode_leaf_addr(index: usize) -> usize {
    index
        .checked_add(1)
        .and_then(|n| n.checked_mul(CELL_ALIGN))
        .expect("external leaf index fits in 48-bit aligned address")
}

fn decode_leaf_index(raw: RawValue) -> Option<usize> {
    if !is_external_leaf_tag(raw.tag()) {
        return None;
    }
    let addr = raw.as_pointer_addr()?;
    (addr >= CELL_ALIGN && addr.is_multiple_of(CELL_ALIGN)).then_some(addr / CELL_ALIGN - 1)
}

fn pack_external_leaf(leaf: ExternalLeaf) -> RawValue {
    let tag = match &leaf {
        ExternalLeaf::String { .. } => ValueTag::String,
        ExternalLeaf::Symbol(_) => ValueTag::Symbol,
        ExternalLeaf::BigInt(_) => ValueTag::BigInt,
    };
    let index = EXTERNAL_LEAVES.with(|table| table.borrow_mut().alloc(leaf));
    let addr = encode_leaf_addr(index);
    let raw = match tag {
        ValueTag::String => RawValue::from_string_addr(addr),
        ValueTag::Symbol => RawValue::from_symbol_addr(addr),
        ValueTag::BigInt => RawValue::from_bigint_addr(addr),
        _ => unreachable!("only external leaf tags are packed"),
    };
    raw.expect("encoded external leaf address fits in 48-bit tagged RawValue")
}

fn retain_external_leaf(raw: RawValue) {
    if let Some(index) = decode_leaf_index(raw) {
        let _ = EXTERNAL_LEAVES.try_with(|table| table.borrow_mut().retain(index));
    }
}

fn release_external_leaf(raw: RawValue) {
    if let Some(index) = decode_leaf_index(raw) {
        // Drop any final leaf outside the `RefCell` borrow so nested drops cannot re-enter mutably.
        let dropped = EXTERNAL_LEAVES
            .try_with(|table| table.borrow_mut().release(index))
            .ok()
            .flatten();
        drop(dropped);
    }
}

impl TracedValue {
    /// Creates a `TracedValue` holding JavaScript `undefined`.
    #[must_use]
    pub const fn undefined() -> Self {
        Self(Cell::new(RawValue::UNDEFINED))
    }

    /// Creates a `TracedValue` holding JavaScript `null`.
    #[must_use]
    pub const fn null() -> Self {
        Self(Cell::new(RawValue::NULL))
    }

    /// Creates a `TracedValue` holding the internal `HOLE` sentinel.
    #[must_use]
    pub const fn hole() -> Self {
        Self(Cell::new(RawValue::HOLE))
    }

    /// Creates a `TracedValue` holding an inline signed 32-bit integer.
    #[must_use]
    pub const fn from_i32(value: i32) -> Self {
        Self(Cell::new(RawValue::from_i32(value)))
    }

    /// Creates a `TracedValue` holding a canonicalized IEEE-754 double.
    #[must_use]
    pub const fn from_f64(value: f64) -> Self {
        Self(Cell::new(RawValue::from_f64(value)))
    }

    /// Creates a `TracedValue` holding an inline boolean.
    #[must_use]
    pub const fn from_bool(value: bool) -> Self {
        Self(Cell::new(RawValue::from_bool(value)))
    }

    /// Creates a `TracedValue` holding a bare untracked [`boa_heap::CellPtr`] under `OBJECT_TAG`.
    ///
    /// Unlike [`crate::heap::FacadeValue`], this allocates no [`boa_heap::RawGlobalSlot`]; the
    /// object stays alive only while reachable from GC roots through [`Trace`].
    #[must_use]
    pub fn from_gc<T: HeapCell>(gc: Gc<'_, T>) -> Self {
        Self(Cell::new(gc.to_raw_value()))
    }

    /// Creates a `TracedValue` from an unrooted [`Value<'_>`] (scalar or bare heap object).
    ///
    /// # Panics
    /// Panics if `value` carries an external RC leaf tag without going through the typed leaf
    /// constructors (`from_string`, `from_symbol`, `from_bigint`).
    #[must_use]
    pub fn from_heap_value(value: Value<'_>) -> Self {
        let raw = value.raw();
        assert!(
            !is_external_leaf_tag(raw.tag()),
            "external RC leaves must be constructed via typed TracedValue constructors"
        );
        Self(Cell::new(raw))
    }

    /// Creates a `TracedValue` owning an external reference-counted [`JsString`] leaf.
    #[must_use]
    pub fn from_string(value: JsString) -> Self {
        Self(Cell::new(pack_external_leaf(ExternalLeaf::String {
            value,
            #[cfg(test)]
            _drop_guard: None,
        })))
    }

    /// Test-only constructor attaching a drop probe to an external [`JsString`] leaf.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_string_with_drop_guard(
        value: JsString,
        guard: Box<dyn core::any::Any>,
    ) -> Self {
        Self(Cell::new(pack_external_leaf(ExternalLeaf::String {
            value,
            _drop_guard: Some(guard),
        })))
    }

    /// Creates a `TracedValue` owning an external reference-counted [`JsSymbol`] leaf.
    #[must_use]
    pub fn from_symbol(value: JsSymbol) -> Self {
        Self(Cell::new(pack_external_leaf(ExternalLeaf::Symbol(value))))
    }

    /// Creates a `TracedValue` owning an external reference-counted [`JsBigInt`] leaf.
    #[must_use]
    pub fn from_bigint(value: JsBigInt) -> Self {
        Self(Cell::new(pack_external_leaf(ExternalLeaf::BigInt(value))))
    }

    /// Returns the raw 64-bit NaN-boxed representation currently stored in this slot.
    #[must_use]
    pub fn raw(&self) -> RawValue {
        self.0.get()
    }

    /// Returns the raw 64-bit integer bits currently stored in this slot.
    #[must_use]
    pub fn to_bits(&self) -> u64 {
        self.0.get().to_bits()
    }

    /// Classifies the stored value into its [`ValueTag`].
    #[must_use]
    pub fn tag(&self) -> ValueTag {
        self.0.get().tag()
    }

    /// Returns `true` if this slot currently holds `undefined`.
    #[must_use]
    pub fn is_undefined(&self) -> bool {
        self.0.get().to_bits() == RawValue::UNDEFINED.to_bits()
    }

    /// Returns `true` if this slot currently holds `null`.
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.0.get().to_bits() == RawValue::NULL.to_bits()
    }

    /// Returns `true` if this slot currently holds the internal `HOLE` sentinel.
    #[must_use]
    pub fn is_hole(&self) -> bool {
        self.0.get().is_hole()
    }

    /// Returns `true` if this slot holds a bare `OBJECT_TAG` heap cell pointer.
    #[must_use]
    pub fn is_object(&self) -> bool {
        self.0.get().is_object()
    }

    /// Returns `true` if this slot holds an external RC leaf (`String`, `Symbol`, or `BigInt`).
    #[must_use]
    pub fn is_external_leaf(&self) -> bool {
        is_external_leaf_tag(self.tag())
    }

    /// Extracts an inline `i32` if present.
    #[must_use]
    pub fn as_i32(&self) -> Option<i32> {
        self.0.get().as_i32()
    }

    /// Extracts an `f64` if present.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        self.0.get().as_f64()
    }

    /// Extracts a `bool` if present.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        self.0.get().as_bool()
    }

    /// Clones out the stored [`JsString`] if this slot holds a string leaf.
    #[must_use]
    pub fn as_string(&self) -> Option<JsString> {
        let raw = self.0.get();
        if raw.tag() != ValueTag::String {
            return None;
        }
        let index = decode_leaf_index(raw)?;
        EXTERNAL_LEAVES.with(|table| {
            let table = table.borrow();
            match table.slots.get(index)?.leaf.as_ref()? {
                ExternalLeaf::String { value, .. } => Some(value.clone()),
                _ => None,
            }
        })
    }

    /// Clones out the stored [`JsSymbol`] if this slot holds a symbol leaf.
    #[must_use]
    pub fn as_symbol(&self) -> Option<JsSymbol> {
        let raw = self.0.get();
        if raw.tag() != ValueTag::Symbol {
            return None;
        }
        let index = decode_leaf_index(raw)?;
        EXTERNAL_LEAVES.with(|table| {
            let table = table.borrow();
            match table.slots.get(index)?.leaf.as_ref()? {
                ExternalLeaf::Symbol(value) => Some(value.clone()),
                _ => None,
            }
        })
    }

    /// Clones out the stored [`JsBigInt`] if this slot holds a `BigInt` leaf.
    #[must_use]
    pub fn as_bigint(&self) -> Option<JsBigInt> {
        let raw = self.0.get();
        if raw.tag() != ValueTag::BigInt {
            return None;
        }
        let index = decode_leaf_index(raw)?;
        EXTERNAL_LEAVES.with(|table| {
            let table = table.borrow();
            match table.slots.get(index)?.leaf.as_ref()? {
                ExternalLeaf::BigInt(value) => Some(value.clone()),
                _ => None,
            }
        })
    }

    /// Returns the current reference count of an external RC leaf, or `None` for scalars/objects.
    #[must_use]
    pub fn external_ref_count(&self) -> Option<u32> {
        let index = decode_leaf_index(self.0.get())?;
        EXTERNAL_LEAVES.with(|table| table.borrow().ref_count(index))
    }

    /// Returns the number of live external RC leaf slots on the current thread.
    #[must_use]
    pub fn live_external_leaf_count() -> usize {
        EXTERNAL_LEAVES.with(|table| table.borrow().live_count)
    }

    /// Reads a scalar or live object slot as an unrooted [`Value<'g>`] bound to `no_gc`.
    #[must_use]
    pub fn get_heap_value<'g>(&self, no_gc: NoGc<'g>) -> Option<Value<'g>> {
        let raw = self.0.get();
        if is_external_leaf_tag(raw.tag()) {
            return None;
        }
        Value::from_raw_checked(raw, no_gc)
    }

    /// Downcasts an object slot directly to [`Gc<'g, T>`] within `no_gc`.
    #[must_use]
    pub fn as_gc<'g, T: HeapCell>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        self.get_heap_value(no_gc)?.as_gc::<T>(no_gc)
    }

    /// Overwrites this slot inside `owner`, releasing any previous external RC leaf and firing the
    /// heap write barrier.
    ///
    /// # Panics
    /// Panics if `owner`, or an object pointer in `value`, does not belong to `heap`.
    pub fn set(&self, owner: Gc<'_, impl HeapCell>, value: Self, heap: &Heap) {
        assert!(
            heap.is_live(owner.cell_ptr()),
            "TracedValue owner wrong Heap"
        );
        let new_raw = value.0.get();
        if new_raw.is_object() {
            let target = Value::from_raw_checked(new_raw, heap.no_gc())
                .and_then(Value::as_cell_ptr)
                .expect("TracedValue object target must be live in Heap");
            assert!(heap.is_live(target), "TracedValue target wrong Heap");
        }
        // Transfer ownership of `value`'s raw bits into `self` without running `value`'s Drop.
        let _ = ManuallyDrop::new(value);
        let old_raw = self.0.replace(new_raw);
        release_external_leaf(old_raw);
        heap.write_barrier(owner.cell_ptr(), new_raw);
    }

    /// Replaces the stored value and returns the previous [`TracedValue`] (preserving ownership).
    #[must_use]
    pub fn replace(&self, value: Self) -> Self {
        let new_raw = value.0.get();
        let _ = ManuallyDrop::new(value);
        let old_raw = self.0.replace(new_raw);
        Self(Cell::new(old_raw))
    }

    /// Clears this slot to `undefined`, releasing any held external RC leaf.
    pub fn clear(&self) {
        let old_raw = self.0.replace(RawValue::UNDEFINED);
        release_external_leaf(old_raw);
    }
}

impl Default for TracedValue {
    #[inline]
    fn default() -> Self {
        Self::undefined()
    }
}

impl Clone for TracedValue {
    fn clone(&self) -> Self {
        let raw = self.0.get();
        retain_external_leaf(raw);
        Self(Cell::new(raw))
    }
}

impl Drop for TracedValue {
    fn drop(&mut self) {
        let old_raw = self.0.replace(RawValue::UNDEFINED);
        release_external_leaf(old_raw);
    }
}

impl Trace for TracedValue {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value(self.0.get());
    }
}

impl PartialEq for TracedValue {
    fn eq(&self, other: &Self) -> bool {
        let lhs = self.0.get();
        let rhs = other.0.get();
        if lhs == rhs {
            return true;
        }
        match (lhs.tag(), rhs.tag()) {
            (ValueTag::String, ValueTag::String) => self.as_string() == other.as_string(),
            (ValueTag::Symbol, ValueTag::Symbol) => self.as_symbol() == other.as_symbol(),
            (ValueTag::BigInt, ValueTag::BigInt) => self.as_bigint() == other.as_bigint(),
            _ => false,
        }
    }
}

impl Eq for TracedValue {}

impl fmt::Debug for TracedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.tag() {
            ValueTag::String => f
                .debug_tuple("TracedValue::String")
                .field(&self.as_string())
                .finish(),
            ValueTag::Symbol => f
                .debug_tuple("TracedValue::Symbol")
                .field(&self.as_symbol())
                .finish(),
            ValueTag::BigInt => f
                .debug_tuple("TracedValue::BigInt")
                .field(&self.as_bigint())
                .finish(),
            _ => f.debug_tuple("TracedValue").field(&self.0.get()).finish(),
        }
    }
}

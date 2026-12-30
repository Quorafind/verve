//! 8-byte in-heap [`TracedValue`] with exact GC tracing and direct external RC leaf `Drop`.
//!
//! Layout (`8` bytes, `8`-byte aligned):
//! - Scalars (`Int32`, `Float64`, `Bool`, `Null`, `Undefined`, `Hole`) are stored inline.
//! - `OBJECT_TAG` stores a bare 48-bit [`boa_heap::CellPtr`] traced via
//!   [`boa_heap::Visitor::visit_raw_value_slot`] so self-referential object graphs are reclaimed
//!   and relocated cleanly by moving GC without allocating `RawGlobalSlot`s.
//! - External RC leaves (`JsString`, `JsSymbol`, `JsBigInt`) pack their raw pointers directly
//!   through `value/inner` helpers and maintain exact reference counts on `Clone`, overwrite,
//!   `Drop`, and GC finalization.

#![forbid(unsafe_code)]

use core::cell::Cell;
use core::fmt;
use core::mem::{ManuallyDrop, align_of, size_of};

use boa_heap::{
    CellPtr, Gc, Heap, HeapCell, NoGc, RawValue, Trace, Value, ValueTag, Visitor,
    cell_ptr_from_raw_value, heap_string_ptr_from_raw_value, raw_value_slot_ref,
};

use crate::object::string_cell::{
    raw_string_needs_drop, raw_strings_equal, raw_to_js_string, string_cell_len,
    string_cell_to_js_string,
};
use crate::object::{ErasedObjectData, cell_to_js_object};
use crate::value::inner::{
    clone_bigint_leaf, clone_string_leaf, clone_symbol_leaf, pack_bigint_leaf, pack_string_leaf,
    pack_symbol_leaf, release_external_leaf, retain_external_leaf, unpack_bigint_leaf,
    unpack_string_leaf, unpack_symbol_leaf,
};
use crate::{JsBigInt, JsObject, JsString, JsSymbol, JsValue, JsVariant};

/// 8-byte NaN-boxed in-heap value slot traced directly by [`boa_heap`].
#[repr(transparent)]
pub struct TracedValue(Cell<RawValue>);

const _: () = {
    assert!(size_of::<TracedValue>() == 8);
    assert!(align_of::<TracedValue>() == 8);
    assert!(size_of::<TracedValue>() == size_of::<RawValue>());
    assert!(align_of::<TracedValue>() == align_of::<RawValue>());
};

const fn is_external_leaf_tag(tag: ValueTag) -> bool {
    matches!(tag, ValueTag::String | ValueTag::Symbol | ValueTag::BigInt)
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

    /// Creates a `TracedValue` from raw NaN-boxed bits guaranteed NOT to be an external RC leaf.
    #[doc(hidden)]
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub const fn from_non_rc_bits(bits: u64) -> Self {
        let raw = RawValue::from_bits(bits);
        debug_assert!(!is_external_leaf_tag(raw.tag()));
        Self(Cell::new(raw))
    }

    /// Creates a `TracedValue` holding a bare untracked [`boa_heap::CellPtr`] under `OBJECT_TAG`.
    #[must_use]
    pub fn from_gc<T: HeapCell>(gc: Gc<'_, T>) -> Self {
        Self(Cell::new(gc.to_raw_value()))
    }

    /// Creates a `TracedValue` holding a bare heap [`CellPtr`] under `OBJECT_TAG`.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn from_cell_ptr(cell: CellPtr) -> Self {
        Self(Cell::new(
            cell.to_raw_value()
                .expect("live heap cell fits in 48-bit aligned RawValue"),
        ))
    }

    /// Creates a `TracedValue` holding a bare in-heap `StringCell` under `HEAP_STRING_TAG`.
    #[inline]
    #[must_use]
    pub(crate) fn from_heap_string(cell: CellPtr) -> Self {
        Self(Cell::new(
            cell.to_heap_string_raw_value()
                .expect("live StringCell fits in 48-bit aligned RawValue"),
        ))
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
        Self(Cell::new(pack_string_leaf(value)))
    }

    /// Creates a `TracedValue` owning an external reference-counted [`JsSymbol`] leaf.
    #[must_use]
    pub fn from_symbol(value: JsSymbol) -> Self {
        Self(Cell::new(pack_symbol_leaf(value)))
    }

    /// Creates a `TracedValue` owning an external reference-counted [`JsBigInt`] leaf.
    #[must_use]
    pub fn from_bigint(value: JsBigInt) -> Self {
        Self(Cell::new(pack_bigint_leaf(value)))
    }

    /// Converts a rooted [`JsValue`] into an untracked in-heap [`TracedValue`].
    #[inline]
    #[must_use]
    #[expect(clippy::needless_pass_by_value)]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_js_value(value: JsValue) -> Self {
        Self::from_js_value_ref(&value)
    }

    /// 输入仍持有对象根，读取单元地址时不再克隆根。字符串、符号和大整数
    /// 仍由 variant() 为目标槽保留独立的引用计数。
    #[inline]
    pub(crate) fn from_js_value_ref(value: &JsValue) -> Self {
        if let Some(cell) = value.with_object(|object| object.cell_ptr()) {
            return Self::from_cell_ptr(cell);
        }
        match value.variant() {
            JsVariant::Undefined => Self::undefined(),
            JsVariant::Null => Self::null(),
            JsVariant::Boolean(b) => Self::from_bool(b),
            JsVariant::Integer32(i) => Self::from_i32(i),
            JsVariant::Float64(f) => Self::from_f64(f),
            JsVariant::String(s) => Self::from_string(s),
            JsVariant::Symbol(s) => Self::from_symbol(s),
            JsVariant::BigInt(b) => Self::from_bigint(b),
            JsVariant::Object(o) => Self::from_cell_ptr(o.cell_ptr()),
        }
    }

    /// Materializes this in-heap slot as a rooted [`JsValue`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn to_js_value(&self) -> JsValue {
        let raw = self.0.get();
        match raw.tag() {
            ValueTag::Undefined | ValueTag::Hole => JsValue::undefined(),
            ValueTag::Null => JsValue::null(),
            ValueTag::Bool => JsValue::new(raw.as_bool().unwrap_or(false)),
            ValueTag::Int32 => JsValue::new(raw.as_i32().unwrap_or(0)),
            ValueTag::Float64 => JsValue::new(raw.as_f64().unwrap_or(f64::NAN)),
            ValueTag::String => {
                clone_string_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::HeapString => heap_string_ptr_from_raw_value(raw)
                .map_or_else(JsValue::undefined, |cell| {
                    JsValue::new(string_cell_to_js_string(cell))
                }),
            ValueTag::Symbol => {
                clone_symbol_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::BigInt => {
                clone_bigint_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::Object => cell_ptr_from_raw_value(raw)
                .map_or_else(JsValue::undefined, |cell| {
                    JsValue::from(cell_to_js_object::<ErasedObjectData>(cell))
                }),
        }
    }

    /// Consumes this [`TracedValue`] and converts it into a rooted [`JsValue`], moving external RC
    /// leaves without touching their reference counts.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_js_value(self) -> JsValue {
        let raw = self.into_raw_forget();
        match raw.tag() {
            ValueTag::Undefined | ValueTag::Hole => JsValue::undefined(),
            ValueTag::Null => JsValue::null(),
            ValueTag::Bool => JsValue::new(raw.as_bool().unwrap_or(false)),
            ValueTag::Int32 => JsValue::new(raw.as_i32().unwrap_or(0)),
            ValueTag::Float64 => JsValue::new(raw.as_f64().unwrap_or(f64::NAN)),
            ValueTag::String => {
                unpack_string_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::HeapString => heap_string_ptr_from_raw_value(raw)
                .map_or_else(JsValue::undefined, |cell| {
                    JsValue::new(string_cell_to_js_string(cell))
                }),
            ValueTag::Symbol => {
                unpack_symbol_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::BigInt => {
                unpack_bigint_leaf(raw).map_or_else(JsValue::undefined, JsValue::new)
            }
            ValueTag::Object => cell_ptr_from_raw_value(raw)
                .map_or_else(JsValue::undefined, |cell| {
                    JsValue::from(cell_to_js_object::<ErasedObjectData>(cell))
                }),
        }
    }

    /// Consumes `self` and returns its raw bits without releasing any owned external RC leaf.
    ///
    /// Callers storing the returned [`RawValue`] in an untyped container (such as `HeapWeakMap`)
    /// must eventually pass it to [`TracedValue::release_raw`].
    #[inline]
    #[must_use]
    pub(crate) fn into_raw_forget(self) -> RawValue {
        let raw = self.0.get();
        let _ = ManuallyDrop::new(self);
        raw
    }

    /// Clones a [`TracedValue`] out of a raw value stored in an untyped slot (e.g. `HeapWeakMap`),
    /// retaining one reference count if `raw` holds an external RC leaf.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn clone_from_raw(raw: RawValue) -> Self {
        retain_external_leaf(raw);
        Self(Cell::new(raw))
    }

    /// Releases one reference count on `raw` if it holds an external RC leaf (`fn(RawValue)` hook
    /// suitable for [`boa_heap::HeapWeakMap::with_value_drop`]).
    #[inline]
    pub(crate) fn release_raw(raw: RawValue) {
        release_external_leaf(raw);
    }

    /// Returns the raw 64-bit NaN-boxed representation currently stored in this slot.
    #[inline]
    #[must_use]
    pub fn raw(&self) -> RawValue {
        self.0.get()
    }

    /// Returns the raw 64-bit integer bits currently stored in this slot.
    #[inline]
    #[must_use]
    pub fn to_bits(&self) -> u64 {
        self.0.get().to_bits()
    }

    /// Classifies the stored value into its [`ValueTag`].
    #[inline]
    #[must_use]
    pub fn tag(&self) -> ValueTag {
        self.0.get().tag()
    }

    /// Returns `true` if this slot currently holds `undefined`.
    #[inline]
    #[must_use]
    pub fn is_undefined(&self) -> bool {
        self.0.get().to_bits() == RawValue::UNDEFINED.to_bits()
    }

    /// Returns `true` if this slot currently holds `null`.
    #[inline]
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.0.get().to_bits() == RawValue::NULL.to_bits()
    }

    /// Returns `true` if this slot currently holds `null` or `undefined`.
    #[inline]
    #[must_use]
    pub fn is_null_or_undefined(&self) -> bool {
        let bits = self.0.get().to_bits();
        bits == RawValue::NULL.to_bits() || bits == RawValue::UNDEFINED.to_bits()
    }

    /// Evaluates ECMAScript `ToBoolean` directly on this slot without allocating a `RawGlobalSlot`.
    #[inline]
    #[must_use]
    pub(crate) fn to_boolean(&self) -> bool {
        let raw = self.0.get();
        match raw.tag() {
            ValueTag::Null | ValueTag::Undefined | ValueTag::Hole => false,
            ValueTag::Bool => raw.as_bool().unwrap_or(false),
            ValueTag::Int32 => raw.as_i32().unwrap_or(0) != 0,
            ValueTag::Float64 => {
                let n = raw.as_f64().unwrap_or(f64::NAN);
                n != 0.0 && !n.is_nan()
            }
            ValueTag::Symbol => true,
            ValueTag::String => self.as_string().is_some_and(|s| !s.is_empty()),
            ValueTag::HeapString => {
                heap_string_ptr_from_raw_value(raw).is_some_and(|cell| string_cell_len(cell) != 0)
            }
            ValueTag::BigInt => self.as_bigint().is_some_and(|b| !b.is_zero()),
            ValueTag::Object => {
                #[cfg(feature = "annex-b")]
                if let Some(obj) = self.as_object()
                    && obj.is::<crate::builtins::is_html_dda::IsHTMLDDA>()
                {
                    return false;
                }
                true
            }
        }
    }

    /// Evaluates ECMAScript `===` directly on two slots without allocating `RawGlobalSlot`s.
    #[allow(clippy::float_cmp)]
    #[inline]
    #[must_use]
    pub(crate) fn strict_equals(&self, other: &Self) -> bool {
        let lhs = self.0.get();
        let rhs = other.0.get();
        match (lhs.tag(), rhs.tag()) {
            (ValueTag::Int32, ValueTag::Float64) => {
                f64::from(lhs.as_i32().unwrap_or(0)) == rhs.as_f64().unwrap_or(f64::NAN)
            }
            (ValueTag::Float64, ValueTag::Int32) => {
                lhs.as_f64().unwrap_or(f64::NAN) == f64::from(rhs.as_i32().unwrap_or(0))
            }
            (ValueTag::Float64, ValueTag::Float64) => {
                lhs.as_f64().unwrap_or(f64::NAN) == rhs.as_f64().unwrap_or(f64::NAN)
            }
            (ValueTag::Int32, ValueTag::Int32)
            | (ValueTag::Bool, ValueTag::Bool)
            | (ValueTag::Object, ValueTag::Object)
            | (ValueTag::Symbol, ValueTag::Symbol) => lhs.to_bits() == rhs.to_bits(),
            (ValueTag::Null, ValueTag::Null) | (ValueTag::Undefined, ValueTag::Undefined) => true,
            (ValueTag::String | ValueTag::HeapString, ValueTag::String | ValueTag::HeapString) => {
                raw_strings_equal(lhs, rhs)
            }
            (ValueTag::BigInt, ValueTag::BigInt) => {
                lhs.to_bits() == rhs.to_bits() || self.as_bigint() == other.as_bigint()
            }
            _ => false,
        }
    }

    /// Returns `true` if this slot holds the exact same heap object cell as `object`.
    #[inline]
    #[must_use]
    pub(crate) fn equals_object(&self, object: &JsObject) -> bool {
        self.as_cell_ptr() == Some(object.cell_ptr())
    }

    /// Returns `true` if this slot currently holds the internal `HOLE` sentinel.
    #[inline]
    #[must_use]
    pub fn is_hole(&self) -> bool {
        self.0.get().is_hole()
    }

    /// Returns `true` if this slot holds a bare `OBJECT_TAG` heap cell pointer.
    #[inline]
    #[must_use]
    pub fn is_object(&self) -> bool {
        self.0.get().is_object()
    }

    /// Returns `true` if this slot holds any GC-managed cell pointer (`OBJECT_TAG` or
    /// `HEAP_STRING_TAG`) that requires generational write barriers on container stores.
    #[inline]
    #[must_use]
    pub fn is_gc_cell(&self) -> bool {
        self.0.get().is_gc_cell()
    }

    /// Returns `true` if this slot holds an external RC leaf (`String`, `Symbol`, or `BigInt`).
    #[inline]
    #[must_use]
    pub fn is_external_leaf(&self) -> bool {
        is_external_leaf_tag(self.tag())
    }

    /// Returns `true` if dropping this slot requires running external RC cleanup (non-static
    /// `JsString`, `JsSymbol`, or `JsBigInt`). Static `JsString`s have a no-op `Drop`, so cells
    /// storing only scalars, GC pointers, `StringCell`s, and static `JsString`s skip GC finalizer
    /// registration.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn needs_rc_finalizer(&self) -> bool {
        let raw = self.0.get();
        match raw.tag() {
            ValueTag::String => raw_string_needs_drop(raw),
            ValueTag::Symbol | ValueTag::BigInt => true,
            _ => false,
        }
    }

    /// Returns the bare [`CellPtr`] if this slot holds an object.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn as_cell_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.0.get())
    }

    /// Extracts an inline `i32` if present.
    #[inline]
    #[must_use]
    pub fn as_i32(&self) -> Option<i32> {
        self.0.get().as_i32()
    }

    /// Extracts an `f64` if present.
    #[inline]
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        self.0.get().as_f64()
    }

    /// Extracts a `bool` if present.
    #[inline]
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        self.0.get().as_bool()
    }

    /// Clones/materializes the stored [`JsString`] if this slot holds a string (`STRING_TAG` or
    /// `HEAP_STRING_TAG`).
    #[inline]
    #[must_use]
    pub fn as_string(&self) -> Option<JsString> {
        raw_to_js_string(self.0.get())
    }

    /// Clones out the stored [`JsSymbol`] if this slot holds a symbol leaf.
    #[inline]
    #[must_use]
    pub fn as_symbol(&self) -> Option<JsSymbol> {
        clone_symbol_leaf(self.0.get())
    }

    /// Clones out the stored [`JsBigInt`] if this slot holds a `BigInt` leaf.
    #[inline]
    #[must_use]
    pub fn as_bigint(&self) -> Option<JsBigInt> {
        clone_bigint_leaf(self.0.get())
    }

    /// Returns a rooted [`JsObject`] if this slot holds an object.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn as_object(&self) -> Option<JsObject> {
        self.as_cell_ptr().map(cell_to_js_object)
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
        if new_raw.is_gc_cell() {
            let target = boa_heap::gc_cell_ptr_from_raw_value(new_raw)
                .expect("TracedValue GC cell target must be valid");
            assert!(heap.is_live(target), "TracedValue target wrong Heap");
        }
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

    /// Takes the value out of this slot, replacing it with `undefined`.
    #[inline]
    #[must_use]
    pub(crate) fn take(&self) -> Self {
        let old_raw = self.0.replace(RawValue::UNDEFINED);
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
    #[inline]
    fn clone(&self) -> Self {
        let raw = self.0.get();
        retain_external_leaf(raw);
        Self(Cell::new(raw))
    }
}

impl Drop for TracedValue {
    #[inline]
    fn drop(&mut self) {
        let old_raw = self.0.replace(RawValue::UNDEFINED);
        release_external_leaf(old_raw);
    }
}

impl Trace for TracedValue {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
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
            (ValueTag::String | ValueTag::HeapString, ValueTag::String | ValueTag::HeapString) => {
                raw_strings_equal(lhs, rhs)
            }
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
            ValueTag::String | ValueTag::HeapString => f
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

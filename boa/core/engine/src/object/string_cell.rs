//! Compact Immix GC-managed immutable string cells (`HEAP_STRING_TAG = 0x7FF7`).
//!
//! Short and medium dynamically constructed strings (`<= MAX_HEAP_STRING_BYTES`) are allocated
//! directly in the nursery TLAB with zero external reference counting, zero `malloc`/`free`,
//! zero `t2_rc_pin_pool` pinning, and zero GC finalizers:
//!
//! Layout (`#[repr(C)]`, `align_up(16 + byte_len, 8)` bytes):
//! - `+0`: [`CellHeader`] pointing to static `STRING_CELL_SHAPE` (`trace: noop`, `finalize: None`).
//! - `+8`: `len: u32` (ECMAScript UTF-16 code-unit length; equals byte length for Latin-1).
//! - `+12`: `flags_and_hash: Cell<u32>` (bit 0 = [`STRING_CELL_FLAG_UTF16`]; high 31 bits = cached
//!   non-zero hash or `0` if not yet computed).
//! - `+16..`: inline `[u8; len]` (Latin-1) or `[u16; len]` (UTF-16) code units.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::mem::{ManuallyDrop, align_of, offset_of, size_of};
use core::ptr::{self, NonNull};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule,
    ValueTag, Visitor, align_up, cell_prefix_ref, heap_string_ptr_from_raw_value,
    untyped_cell_type_id,
};
#[cfg(feature = "jit")]
use boa_jit_abi::Bump;
use boa_jit_abi::{
    STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET,
    STRING_CELL_LEN_OFFSET,
};
use boa_string::{JsStr, JsString, StaticJsStrings};

/// Maximum payload byte length stored inside a nursery `StringCell`.
/// Longer strings and lazy ropes stay on external `JsString` (`STRING_TAG`).
pub(crate) const MAX_HEAP_STRING_BYTES: usize = 256;

#[repr(C)]
struct StringCellHeader {
    header: CellHeader,
    len: u32,
    flags_and_hash: Cell<u32>,
}

const _: () = {
    assert!(size_of::<StringCellHeader>() == STRING_CELL_DATA_OFFSET);
    assert!(align_of::<StringCellHeader>() == CELL_ALIGN);
    assert!(offset_of!(StringCellHeader, len) == STRING_CELL_LEN_OFFSET);
    assert!(offset_of!(StringCellHeader, flags_and_hash) == STRING_CELL_FLAGS_OFFSET);
};

fn string_cell_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `len` and `flags_and_hash` are initialized 4-byte-aligned `u32` fields at +8/+12.
    #[allow(clippy::cast_ptr_alignment)]
    let (len, flags) = unsafe {
        let base = cell.as_ptr().cast::<u32>();
        let len = base.add(STRING_CELL_LEN_OFFSET / size_of::<u32>()).read() as usize;
        let flags = base.add(STRING_CELL_FLAGS_OFFSET / size_of::<u32>()).read();
        (len, flags)
    };
    let byte_len = if (flags & STRING_CELL_FLAG_UTF16) != 0 {
        len * size_of::<u16>()
    } else {
        len
    };
    align_up(STRING_CELL_DATA_OFFSET + byte_len, CELL_ALIGN)
}

fn trace_string_cell(_cell: CellRef<'_>, _visitor: &mut Visitor) {}

static STRING_CELL_KIND: CellKind = CellKind {
    name: "StringCell",
    size: SizeRule::Dynamic(string_cell_size),
    trace: trace_string_cell,
    finalize: None,
    type_id: untyped_cell_type_id,
};

static STRING_CELL_SHAPE: CellShape = CellShape {
    kind: &STRING_CELL_KIND,
};

/// Registers `STRING_CELL_SHAPE` on `heap` so inline JIT TLAB bump allocations pass `Heap::verify`.
#[inline]
pub(crate) fn register_string_cell_shape(heap: &mut Heap) {
    heap.register_shape(&STRING_CELL_SHAPE);
}

/// Allocates a Latin-1 `StringCell` of length `len` via `heap` and populates its `len` bytes
/// inside `write`.
#[inline]
pub(crate) fn alloc_latin1_string_cell_in<F: FnOnce(&mut [u8])>(
    len: usize,
    heap: &mut Heap,
    write: F,
) -> CellPtr {
    debug_assert!(u32::try_from(len).is_ok());
    let total = align_up(STRING_CELL_DATA_OFFSET + len, CELL_ALIGN);
    heap.alloc_dynamic_raw_dirty_lazy_fin(&STRING_CELL_SHAPE, total, |base| {
        // SAFETY: `base` is an 8-byte-aligned fresh allocation of `total` bytes with header
        // already written at `+0`; `len`, `flags`, and `bytes[..len]` are all overwritten here.
        #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
        unsafe {
            base.add(STRING_CELL_LEN_OFFSET)
                .cast::<u32>()
                .write(len as u32);
            base.add(STRING_CELL_FLAGS_OFFSET).cast::<u32>().write(0);
            let dst = slice::from_raw_parts_mut(base.add(STRING_CELL_DATA_OFFSET), len);
            write(dst);
        }
    })
}

/// Allocates an immortal, non-moving Latin-1 `StringCell` in `PermSpace` for T2 string constants.
#[cfg(feature = "jit")]
#[inline]
pub(crate) fn alloc_perm_latin1_string_cell_in(bytes: &[u8], heap: &mut Heap) -> CellPtr {
    debug_assert!(u32::try_from(bytes.len()).is_ok());
    let len = bytes.len();
    let total = align_up(STRING_CELL_DATA_OFFSET + len, CELL_ALIGN);
    heap.alloc_perm_dynamic_raw(&STRING_CELL_SHAPE, total, |base| {
        // SAFETY: `base` is 8-byte aligned and writable for `total` bytes with header at `+0`.
        #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
        unsafe {
            base.add(STRING_CELL_LEN_OFFSET)
                .cast::<u32>()
                .write(len as u32);
            base.add(STRING_CELL_FLAGS_OFFSET).cast::<u32>().write(0);
            if !bytes.is_empty() {
                ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(STRING_CELL_DATA_OFFSET), len);
            }
        }
    })
}

/// Fast-path nursery TLAB bump allocation of a Latin-1 `StringCell` directly from a live JIT
/// [`Bump`] window without syncing back to `Heap` or pushing a safepoint.
///
/// Returns `Some(HEAP_STRING_TAG | cell)` when the bump window has enough room, or `None` when
/// the caller must fall back to [`alloc_latin1_string_cell_in`].
#[cfg(feature = "jit")]
#[inline]
pub(crate) fn try_bump_alloc_latin1_string_cell<F: FnOnce(&mut [u8])>(
    bump: &mut Bump,
    len: usize,
    write: F,
) -> Option<RawValue> {
    if bump.cursor == 0 || len > MAX_HEAP_STRING_BYTES {
        return None;
    }
    let total = align_up(STRING_CELL_DATA_OFFSET + len, CELL_ALIGN);
    let next = bump.cursor.checked_add(total)?;
    if next > bump.limit {
        return None;
    }
    let addr = bump.cursor;
    bump.cursor = next;
    let base = ptr::with_exposed_provenance_mut::<u8>(addr);
    // SAFETY: `[addr, addr + total)` is freshly reserved 8-byte-aligned Immix nursery memory;
    // `STRING_CELL_SHAPE` was registered on the heap at `Context` creation.
    #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
    unsafe {
        base.cast::<CellHeader>()
            .write(CellHeader::new(&STRING_CELL_SHAPE));
        base.add(STRING_CELL_LEN_OFFSET)
            .cast::<u32>()
            .write(len as u32);
        base.add(STRING_CELL_FLAGS_OFFSET).cast::<u32>().write(0);
        let dst = slice::from_raw_parts_mut(base.add(STRING_CELL_DATA_OFFSET), len);
        write(dst);
    }
    RawValue::from_heap_string_addr(addr)
}

/// Borrows a live Latin-1 `StringCell`'s bytes directly without `JsStrVariant` dispatch.
/// Returns `None` if the cell is UTF-16 encoded.
///
/// # Safety
/// Caller guarantees `cell` is a live, non-forwarded `StringCell` and no GC runs for `'a`.
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub(crate) unsafe fn string_cell_as_latin1<'a>(cell: CellPtr) -> Option<&'a [u8]> {
    // SAFETY: Caller upholds liveness and immobility for `'a`.
    let hdr = unsafe { cell_prefix_ref::<StringCellHeader>(cell) };
    if (hdr.flags_and_hash.get() & STRING_CELL_FLAG_UTF16) != 0 {
        return None;
    }
    // SAFETY: Inline data at `+16` holds `hdr.len` Latin-1 bytes.
    Some(unsafe {
        slice::from_raw_parts(cell.as_ptr().add(STRING_CELL_DATA_OFFSET), hdr.len as usize)
    })
}

/// Attempts to write a variable-length Latin-1 string directly into the active JIT nursery TLAB
/// without an intermediate stack buffer copy.
///
/// Invokes `fill` with a `MAX_HEAP_STRING_BYTES` uninitialized destination buffer inside the TLAB
/// when at least `align_up(16 + MAX_HEAP_STRING_BYTES, 8)` bytes remain. Returns:
/// - `Some(raw)` if `fill` returned `Some(len)` (committing the TLAB cursor only when `len >= 2`),
/// - `None` if the TLAB has insufficient headroom or `fill` returned `None` (cursor untouched).
#[cfg(feature = "jit")]
#[inline]
pub(crate) fn try_bump_write_latin1_string_cell_direct<F>(
    bump: &mut Bump,
    fill: F,
) -> Option<RawValue>
where
    F: FnOnce(&mut [core::mem::MaybeUninit<u8>; MAX_HEAP_STRING_BYTES]) -> Option<usize>,
{
    const MAX_CELL_BYTES: usize =
        align_up(STRING_CELL_DATA_OFFSET + MAX_HEAP_STRING_BYTES, CELL_ALIGN);
    if bump.cursor == 0 || bump.limit.saturating_sub(bump.cursor) < MAX_CELL_BYTES {
        return None;
    }
    let addr = bump.cursor;
    let base = ptr::with_exposed_provenance_mut::<u8>(addr);
    // SAFETY: `[addr + 16, addr + 16 + MAX_HEAP_STRING_BYTES)` is writable uninitialized nursery
    // memory within `[bump.cursor, bump.limit)`.
    let dst_buf = unsafe {
        &mut *base
            .add(STRING_CELL_DATA_OFFSET)
            .cast::<[core::mem::MaybeUninit<u8>; MAX_HEAP_STRING_BYTES]>()
    };
    let written = fill(dst_buf)?;
    if written == 0 {
        return Some(crate::value::inner::pack_string_leaf(
            StaticJsStrings::EMPTY_STRING,
        ));
    }
    if written == 1 {
        // SAFETY: `fill` initialized `dst_buf[0]`.
        let b = unsafe { dst_buf[0].assume_init() };
        return Some(crate::value::inner::pack_string_leaf(
            StaticJsStrings::latin1_char(b),
        ));
    }
    let total = align_up(STRING_CELL_DATA_OFFSET + written, CELL_ALIGN);
    bump.cursor = addr + total;
    // SAFETY: `[addr, addr + total)` is now committed 8-byte-aligned Immix nursery memory.
    #[allow(clippy::cast_possible_truncation, clippy::cast_ptr_alignment)]
    unsafe {
        base.cast::<CellHeader>()
            .write(CellHeader::new(&STRING_CELL_SHAPE));
        base.add(STRING_CELL_LEN_OFFSET)
            .cast::<u32>()
            .write(written as u32);
        base.add(STRING_CELL_FLAGS_OFFSET).cast::<u32>().write(0);
    }
    RawValue::from_heap_string_addr(addr)
}

/// Returns the UTF-16 code-unit length of a live `StringCell`.
#[inline]
#[must_use]
pub(crate) fn string_cell_len(cell: CellPtr) -> usize {
    // SAFETY: Caller guarantees `cell` is a live `StringCell`.
    unsafe { cell_prefix_ref::<StringCellHeader>(cell) }.len as usize
}

/// Borrows the contents of a live `StringCell` as a zero-copy [`JsStr<'a>`].
///
/// # Safety
/// Caller guarantees `cell` is a live, non-forwarded `StringCell` and no GC runs for `'a`.
#[inline]
#[must_use]
pub(crate) unsafe fn string_cell_as_js_str<'a>(cell: CellPtr) -> JsStr<'a> {
    // SAFETY: Caller upholds liveness and immobility for `'a`.
    let hdr = unsafe { cell_prefix_ref::<StringCellHeader>(cell) };
    let len = hdr.len as usize;
    let is_utf16 = (hdr.flags_and_hash.get() & STRING_CELL_FLAG_UTF16) != 0;
    // SAFETY: Inline data at `+16` holds `len` Latin-1 bytes or UTF-16 code units.
    unsafe {
        let data = cell.as_ptr().add(STRING_CELL_DATA_OFFSET);
        if is_utf16 {
            #[allow(clippy::cast_ptr_alignment)]
            JsStr::utf16(slice::from_raw_parts(data.cast::<u16>(), len))
        } else {
            JsStr::latin1(slice::from_raw_parts(data, len))
        }
    }
}

/// Materializes a `StringCell` into an owned external [`JsString`] (crossing out to `JsValue`
/// or host API boundaries). Empty and 1-byte Latin-1 cells return static strings with zero alloc.
#[inline]
#[must_use]
pub(crate) fn string_cell_to_js_string(cell: CellPtr) -> JsString {
    // SAFETY: No GC runs while reading the slice and copying into a `JsString`.
    let s = unsafe { string_cell_as_js_str(cell) };
    if s.is_empty() {
        return StaticJsStrings::EMPTY_STRING;
    }
    if let Some(bytes) = s.as_latin1()
        && bytes.len() == 1
    {
        return StaticJsStrings::latin1_char(bytes[0]);
    }
    JsString::from(s)
}

/// Returns `true` if a `ValueTag::String` [`RawValue`] holds a non-static `JsString` whose
/// `Drop` releases reference-counted external memory (and thus requires a GC finalizer when
/// stored in a lazy-finalizer heap cell). Static `JsString`s have a no-op `Drop`.
#[inline]
#[must_use]
pub(crate) fn raw_string_needs_drop(raw: RawValue) -> bool {
    let Some(addr) = raw.as_pointer_addr() else {
        return false;
    };
    let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr)) else {
        return false;
    };
    // SAFETY: `raw` is a live `STRING_TAG` `JsString`; `is_static()` reads only the vtable kind.
    let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
    !s.is_static()
}

/// Returns the UTF-16 code-unit length of any string [`RawValue`] (`String` or `HeapString`)
/// in `O(1)` without flattening `RopeString`s.
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub(crate) fn raw_string_len(raw: RawValue) -> Option<usize> {
    match raw.tag() {
        ValueTag::String => {
            let addr = raw.as_pointer_addr()?;
            let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
            // SAFETY: `raw` is a live `STRING_TAG` `JsString`; `len()` reads only the vtable field.
            let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
            Some(s.len())
        }
        ValueTag::HeapString => heap_string_ptr_from_raw_value(raw).map(string_cell_len),
        _ => None,
    }
}

/// Borrows any string [`RawValue`] (`ValueTag::String` or `ValueTag::HeapString`) as a zero-copy
/// [`JsStr<'_>`] for the duration of `f`. Returns `None` if `raw` is not a string.
///
/// # Safety
/// No GC may run inside `f` (for `HeapString`) and `raw` must point to a live string.
#[inline]
pub(crate) unsafe fn with_raw_js_str<R>(
    raw: RawValue,
    f: impl FnOnce(JsStr<'_>) -> R,
) -> Option<R> {
    match raw.tag() {
        ValueTag::String => {
            let addr = raw.as_pointer_addr()?;
            let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
            // SAFETY: `raw` is a live `STRING_TAG` `JsString`.
            let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
            Some(f(s.as_str()))
        }
        ValueTag::HeapString => {
            let cell = heap_string_ptr_from_raw_value(raw)?;
            // SAFETY: Caller guarantees `cell` is live and immobile during `f`.
            Some(f(unsafe { string_cell_as_js_str(cell) }))
        }
        _ => None,
    }
}

/// Materializes either `ValueTag::String` (by RC clone) or `ValueTag::HeapString` (by copy) into
/// an owned [`JsString`].
#[inline]
#[must_use]
pub(crate) fn raw_to_js_string(raw: RawValue) -> Option<JsString> {
    match raw.tag() {
        ValueTag::String => crate::value::inner::clone_string_leaf(raw),
        ValueTag::HeapString => heap_string_ptr_from_raw_value(raw).map(string_cell_to_js_string),
        _ => None,
    }
}

/// Compares a string [`RawValue`] (`String` or `HeapString`) against a borrowed [`JsStr`]
/// without cloning any `JsString`.
#[inline]
#[must_use]
pub(crate) fn raw_eq_js_str(raw: RawValue, other: JsStr<'_>) -> bool {
    // SAFETY: No GC runs inside the comparison closure.
    unsafe { with_raw_js_str(raw, |s| s == other).unwrap_or(false) }
}

/// Returns the cached non-zero 31-bit content hash of a live `StringCell`, computing and
/// storing it in the high 31 bits of `flags_and_hash` on first access.
#[inline]
#[must_use]
pub(crate) fn string_cell_hash31(cell: CellPtr) -> u32 {
    // SAFETY: Caller guarantees `cell` is a live, immobile `StringCell`.
    let hdr = unsafe { cell_prefix_ref::<StringCellHeader>(cell) };
    let fh = hdr.flags_and_hash.get();
    let cached = fh >> 1;
    if cached != 0 {
        return cached;
    }
    // SAFETY: No GC runs during `fast_hash31`.
    let h31 = unsafe { string_cell_as_js_str(cell) }.fast_hash31();
    hdr.flags_and_hash.set((fh & 1) | (h31 << 1));
    h31
}

/// Hashes a string [`RawValue`] (`String` or `HeapString`) using [`JsStr`]'s canonical `Hash`
/// without cloning any `JsString`, using the cached 31-bit hash on `StringCell`s in `O(1)`.
#[inline]
pub(crate) fn raw_hash_js_str<H: core::hash::Hasher>(raw: RawValue, state: &mut H) {
    use core::hash::Hash;
    if raw.tag() == ValueTag::HeapString
        && let Some(cell) = heap_string_ptr_from_raw_value(raw)
    {
        state.write_usize(string_cell_len(cell));
        state.write_u32(string_cell_hash31(cell));
        return;
    }
    // SAFETY: No GC runs inside the hash closure.
    unsafe {
        let _ = with_raw_js_str(raw, |s| s.hash(state));
    }
}

/// Compares two string [`RawValue`]s (`String` or `HeapString`) for ECMAScript code-unit equality
/// without cloning any `JsString`, fast-rejecting on length and cached `StringCell` hashes.
#[inline]
#[must_use]
pub(crate) fn raw_strings_equal(lhs: RawValue, rhs: RawValue) -> bool {
    if lhs.to_bits() == rhs.to_bits() {
        return true;
    }
    if lhs.tag() == ValueTag::HeapString
        && rhs.tag() == ValueTag::HeapString
        && let (Some(lc), Some(rc)) = (
            heap_string_ptr_from_raw_value(lhs),
            heap_string_ptr_from_raw_value(rhs),
        )
    {
        // SAFETY: Both cells are live and immobile while no GC runs.
        let (lh, rh) = unsafe {
            (
                cell_prefix_ref::<StringCellHeader>(lc),
                cell_prefix_ref::<StringCellHeader>(rc),
            )
        };
        if lh.len != rh.len {
            return false;
        }
        let lhash = lh.flags_and_hash.get() >> 1;
        let rhash = rh.flags_and_hash.get() >> 1;
        if lhash != 0 && rhash != 0 && lhash != rhash {
            return false;
        }
        // SAFETY: No GC runs during comparison.
        return unsafe { string_cell_as_js_str(lc) == string_cell_as_js_str(rc) };
    }
    // SAFETY: No GC runs inside the comparison closure.
    unsafe {
        with_raw_js_str(lhs, |ls| {
            with_raw_js_str(rhs, |rs| ls == rs).unwrap_or(false)
        })
        .unwrap_or(false)
    }
}

/// Allocates a [`crate::heap::TracedValue`] holding `bytes`: static `JsString` for `len <= 1`,
/// zero-finalizer nursery `StringCell` for `2..=MAX_HEAP_STRING_BYTES`, or external `JsString`.
#[inline]
pub(crate) fn alloc_traced_latin1_in(bytes: &[u8], heap: &mut Heap) -> crate::heap::TracedValue {
    match bytes.len() {
        0 => crate::heap::TracedValue::from_string(StaticJsStrings::EMPTY_STRING),
        1 => crate::heap::TracedValue::from_string(StaticJsStrings::latin1_char(bytes[0])),
        len if len <= MAX_HEAP_STRING_BYTES => {
            let cell = alloc_latin1_string_cell_in(len, heap, |dst| dst.copy_from_slice(bytes));
            crate::heap::TracedValue::from_heap_string(cell)
        }
        _ => crate::heap::TracedValue::from_string(JsString::from(JsStr::latin1(bytes))),
    }
}

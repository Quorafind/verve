//! C ABI slow-path runtime helpers invoked by compiled T2 machine code.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::{self, NonNull};

use boa_heap::{CellPtr, RawValue, ValueTag, align_up};
use boa_jit_abi::{
    Bump, CELL_ALIGN, HOLE_BITS, JitContext, NULL_BITS, OTHER_TAG, ObjectFlags,
    STRING_CELL_DATA_OFFSET, UNDEFINED_BITS,
};
use boa_string::{JsStr, JsStrVariant, JsString, StaticJsStrings};

use crate::builtins::iterable::{Stepper, entry_destructuring_is_unobservable};
use crate::builtins::map::map_iterator::{MapIterator, RawMapStep};
use crate::builtins::map::ordered_map::OrderedMap;
use crate::builtins::number::format_i32_bytes;
use crate::builtins::set::ordered_set::OrderedSet;
use crate::builtins::{Array, RegExp};
use crate::error::JsNativeError;
use crate::heap::TracedValue;
use crate::object::cell::{
    alloc_map_cell_in, alloc_native_cell_in, cell_downcast_ref, cell_is_array, cell_map_delete_raw,
    cell_map_get_raw, cell_map_has_raw, cell_map_set_raw, cell_set_add_raw, cell_set_delete_raw,
    cell_set_inobject,
};
use crate::object::internal_methods::ORDINARY_INTERNAL_METHODS;
use crate::object::protectors::ProtectorKind;
use crate::object::shape::v2::ShapeCell;
use crate::object::string_cell::{
    MAX_HEAP_STRING_BYTES, alloc_latin1_string_cell_in, raw_string_len, raw_strings_equal,
    raw_to_js_string, string_cell_as_latin1, try_bump_alloc_latin1_string_cell,
    try_bump_write_latin1_string_cell_direct, with_raw_js_str,
};
use crate::object::{ErasedObjectData, cell_to_js_object};
use crate::value::JsValue;

use super::code::OptCode;
use super::runtime::{
    ActiveT2Safepoint, T2BumpRefreshGuard, T2ExecCtx, T2SafepointGuard, is_external_rc_bits,
    pin_rc_return, sync_jit_bump,
};

pub(super) extern "C" fn rt_t2_deoptimize(jcx: *mut JitContext, deopt_id: u32) {
    // SAFETY: `jcx` points to offset `0` of the live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    exec.last_deopt_id = deopt_id;
}

pub(super) extern "C" fn rt_t2_write_barrier(
    _jcx: *mut JitContext,
    owner_bits: u64,
    val_bits: u64,
) {
    let val = RawValue::from_bits(val_bits);
    if !val.is_gc_cell() {
        return;
    }
    if let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(owner_bits)) {
        boa_heap::mark_dirty_edge(cell, val);
    }
}

/// Zero-GC helper reading a declarative global (`env_bits == UNDEFINED_BITS`) or ES module
/// (`env_bits` pointing to a `HeapBox<DeclarativeEnvironment>` cell) binding slot.
pub(super) extern "C" fn rt_t2_get_global_decl(
    jcx: *mut JitContext,
    env_bits: u64,
    idx_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx`; read-only access never triggers GC.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    let Some(idx_i32) = RawValue::from_bits(idx_bits).as_i32() else {
        return HOLE_BITS;
    };
    let Ok(idx) = u32::try_from(idx_i32) else {
        return HOLE_BITS;
    };
    let val_opt = if env_bits == UNDEFINED_BITS {
        let env = context.vm.frame().realm.environment();
        if env.poisoned() {
            return HOLE_BITS;
        }
        env.get(idx)
    } else {
        let Some(env_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(env_bits))
        else {
            return HOLE_BITS;
        };
        let decl =
            crate::object::managed_box_ref::<crate::environments::DeclarativeEnvironment>(env_cell);
        if decl.poisoned() {
            return HOLE_BITS;
        }
        decl.get(idx)
    };
    let Some(v) = val_opt else {
        return HOLE_BITS;
    };
    let traced = TracedValue::from_js_value(v);
    let bits = traced.to_bits();
    if is_external_rc_bits(bits) {
        pin_rc_return(exec, context, traced);
    }
    bits
}

/// Zero-GC helper writing a possibly refcounted [`RawValue`] into an object's fixed in-object slot,
/// or (`obj_bits == UNDEFINED_BITS`) into an initialized mutable `GlobalDeclarative` slot.
pub(super) extern "C" fn rt_t2_store_inobject_rc(
    jcx: *mut JitContext,
    obj_bits: u64,
    slot_idx_bits: u64,
    val_bits: u64,
) -> u64 {
    if obj_bits == UNDEFINED_BITS {
        let Some(slot_i32) = RawValue::from_bits(slot_idx_bits).as_i32() else {
            return HOLE_BITS;
        };
        let Ok(slot_idx) = u32::try_from(slot_i32) else {
            return HOLE_BITS;
        };
        // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx`; `DeclarativeEnvironment::set` never GCs.
        let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
        // SAFETY: `exec.context` points to the live active `Context`.
        let context = unsafe { &mut *exec.context };
        let env = context.vm.frame().realm.environment().clone();
        if env.poisoned() || env.get(slot_idx).is_none() {
            return HOLE_BITS;
        }
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        crate::environments::DeclarativeEnvironment::set(&env, slot_idx, val);
        return UNDEFINED_BITS;
    }
    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && let Some(slot_i32) = RawValue::from_bits(slot_idx_bits).as_i32()
        && let Ok(slot_idx) = usize::try_from(slot_i32)
    {
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits));
        cell_set_inobject(obj_cell, slot_idx, val);
    }
    UNDEFINED_BITS
}

#[inline]
fn bump_can_fit_latin1_string(bump: &Bump, len: usize) -> bool {
    let total = align_up(STRING_CELL_DATA_OFFSET + len, CELL_ALIGN);
    bump.cursor != 0
        && len <= MAX_HEAP_STRING_BYTES
        && bump
            .cursor
            .checked_add(total)
            .is_some_and(|n| n <= bump.limit)
}

/// Allocates a Latin-1 string result into the active T2 nursery TLAB when `total_len <= 256`,
/// writing directly into TLAB without intermediate stack zeroing/copying on the fast path, and
/// falling back to a safepoint-protected `alloc_latin1_string_cell_in` on TLAB overflow.
#[inline]
fn finish_latin1_heap_string(
    exec: &mut T2ExecCtx,
    context: &mut crate::Context,
    bytes_len: usize,
    write: impl FnOnce(&mut [u8]),
) -> Option<u64> {
    if bytes_len == 0 {
        return Some(
            crate::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits(),
        );
    }
    if bytes_len == 1 {
        let mut single = [0u8; 1];
        write(&mut single);
        return Some(
            crate::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(single[0]))
                .to_bits(),
        );
    }
    if bytes_len > MAX_HEAP_STRING_BYTES {
        return None;
    }
    if bump_can_fit_latin1_string(&exec.jcx.bump, bytes_len) {
        return try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, bytes_len, write)
            .map(RawValue::to_bits);
    }
    // Cold path: TLAB full -> materialize bytes into an uninitialized stack buffer before
    // syncing bump / triggering potential Moving GC so young source `HeapString`s stay safe.
    let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
    // SAFETY: `write` writes all `bytes_len` bytes before we read them; `u8` has no drop glue.
    let initialized: &[u8] = unsafe {
        let dst = core::slice::from_raw_parts_mut(stack_buf.as_mut_ptr().cast::<u8>(), bytes_len);
        write(dst);
        core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), bytes_len)
    };
    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let opt_cell = CellPtr::from_addr(exec.opt_cell)?;
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    let cell = alloc_latin1_string_cell_in(bytes_len, &mut context.heap, |dst| {
        dst.copy_from_slice(initialized);
    });
    cell.to_heap_string_raw_value().map(RawValue::to_bits)
}

/// Encodes `raws` into `stack_buf` without pre-zeroing unused tail bytes.
///
/// Returns `(Some(written), true)` when all operands are primitive/Latin-1 and fit within
/// `MAX_HEAP_STRING_BYTES`, `(None, true)` when all operands are primitive/string but overflow
/// `MAX_HEAP_STRING_BYTES` or contain UTF-16, and `(None, false)` if any operand requires JS
/// `ToPrimitive`/`ToString` coercion.
#[inline]
fn pack_latin1_parts(
    raws: &[u64],
    stack_buf: &mut [MaybeUninit<u8>; MAX_HEAP_STRING_BYTES],
) -> (Option<usize>, bool) {
    let mut written = 0usize;
    let mut ibuf = [0u8; 12];
    let mut rbuf = ryu_js::Buffer::new();
    let mut all_fast_latin1 = true;
    let dst_base = stack_buf.as_mut_ptr().cast::<u8>();
    for &bits in raws {
        let raw = RawValue::from_bits(bits);
        if raw.is_any_string() {
            if all_fast_latin1 {
                if raw_string_len(raw).is_none_or(|n| written + n > MAX_HEAP_STRING_BYTES) {
                    all_fast_latin1 = false;
                } else {
                    // SAFETY: No GC runs while reading string slices; `written + b.len() <= MAX_HEAP_STRING_BYTES`.
                    let ok = unsafe {
                        with_raw_js_str(raw, |s| match s.variant() {
                            JsStrVariant::Latin1(b) => {
                                ptr::copy_nonoverlapping(
                                    b.as_ptr(),
                                    dst_base.add(written),
                                    b.len(),
                                );
                                written += b.len();
                                true
                            }
                            JsStrVariant::Utf16(_) => false,
                        })
                        .unwrap_or(false)
                    };
                    if !ok {
                        all_fast_latin1 = false;
                    }
                }
            }
        } else if let Some(b) = primitive_to_ascii(raw, &mut ibuf, &mut rbuf) {
            if all_fast_latin1 {
                if written + b.len() <= MAX_HEAP_STRING_BYTES {
                    // SAFETY: `written + b.len() <= MAX_HEAP_STRING_BYTES`.
                    unsafe {
                        ptr::copy_nonoverlapping(b.as_ptr(), dst_base.add(written), b.len());
                    }
                    written += b.len();
                } else {
                    all_fast_latin1 = false;
                }
            }
        } else {
            return (None, false);
        }
    }
    (all_fast_latin1.then_some(written), true)
}

/// Formats a primitive non-string operand (`Int32`/`Float64`/`Bool`/`Null`/`Undefined`) into an
/// ASCII slice using caller-owned stack buffers. Returns `None` for strings, objects, symbols,
/// or `BigInt`.
#[inline]
fn primitive_to_ascii<'a>(
    raw: RawValue,
    int_buf: &'a mut [u8; 12],
    ryu_buf: &'a mut ryu_js::Buffer,
) -> Option<&'a [u8]> {
    match raw.tag() {
        ValueTag::Int32 => Some(format_i32_bytes(raw.as_i32()?, int_buf)),
        ValueTag::Float64 => Some(ryu_buf.format(raw.as_f64()?).as_bytes()),
        ValueTag::Bool => Some(if raw.as_bool().unwrap_or(false) {
            b"true"
        } else {
            b"false"
        }),
        ValueTag::Null => Some(b"null"),
        ValueTag::Undefined => Some(b"undefined"),
        _ => None,
    }
}

/// Ultra-fast zero-safepoint path for `HeapString(Latin1) + HeapString(Latin1)`
/// (e.g. `curNumber += c` in character-by-character parsers).
#[inline]
fn try_bump_heap_latin1_plus_heap_latin1(
    bump: &mut Bump,
    lhs_raw: RawValue,
    rhs_raw: RawValue,
) -> Option<u64> {
    if lhs_raw.tag() != ValueTag::HeapString || rhs_raw.tag() != ValueTag::HeapString {
        return None;
    }
    let lhs_cell = boa_heap::heap_string_ptr_from_raw_value(lhs_raw)?;
    let rhs_cell = boa_heap::heap_string_ptr_from_raw_value(rhs_raw)?;
    // SAFETY: No GC runs before TLAB bump completes; both cells are live `StringCell`s.
    let (lb, rb) = unsafe {
        (
            string_cell_as_latin1(lhs_cell)?,
            string_cell_as_latin1(rhs_cell)?,
        )
    };
    if lb.is_empty() {
        return Some(rhs_raw.to_bits());
    }
    if rb.is_empty() {
        return Some(lhs_raw.to_bits());
    }
    let total = lb.len() + rb.len();
    if total > MAX_HEAP_STRING_BYTES {
        return None;
    }
    try_bump_alloc_latin1_string_cell(bump, total, |dst| {
        // SAFETY: `dst.len() == lb.len() + rb.len()`.
        unsafe {
            ptr::copy_nonoverlapping(lb.as_ptr(), dst.as_mut_ptr(), lb.len());
            ptr::copy_nonoverlapping(rb.as_ptr(), dst.as_mut_ptr().add(lb.len()), rb.len());
        }
    })
    .map(RawValue::to_bits)
}

/// Ultra-fast zero-safepoint path for `HeapString(Latin1) + Int32` (e.g. `'k' + i`, `'ab' + i`):
/// skips `ryu_js::Buffer` setup, double tag decoding, and closure indirection.
#[inline]
fn try_bump_heap_latin1_plus_i32(
    bump: &mut Bump,
    lhs_raw: RawValue,
    rhs_raw: RawValue,
) -> Option<u64> {
    if lhs_raw.tag() != ValueTag::HeapString {
        return None;
    }
    let n = rhs_raw.as_i32()?;
    let lhs_cell = boa_heap::heap_string_ptr_from_raw_value(lhs_raw)?;
    // SAFETY: No GC runs before TLAB bump completes; `lhs_cell` is a live `StringCell`.
    let lb = unsafe { string_cell_as_latin1(lhs_cell) }?;
    let mut ibuf = [0u8; 12];
    let rb = format_i32_bytes(n, &mut ibuf);
    let total = lb.len() + rb.len();
    if total > MAX_HEAP_STRING_BYTES {
        return None;
    }
    try_bump_alloc_latin1_string_cell(bump, total, |dst| {
        // SAFETY: `dst.len() == lb.len() + rb.len()`.
        unsafe {
            ptr::copy_nonoverlapping(lb.as_ptr(), dst.as_mut_ptr(), lb.len());
            ptr::copy_nonoverlapping(rb.as_ptr(), dst.as_mut_ptr().add(lb.len()), rb.len());
        }
    })
    .map(RawValue::to_bits)
}

/// Pure TLAB-only bump helper for `DirectT2Batch` binary `+` (`String + primitive` / `String + String`).
/// Returns `UNDEFINED_BITS` and sets `jcx.code_invalidated = 1` on TLAB exhaustion or non-fast types
/// so `DirectT2Batch` safely deopts and falls back to `JsObject::call`.
pub(super) extern "C" fn rt_direct_add_generic(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);
    if let Some(bits) = try_bump_heap_latin1_plus_heap_latin1(&mut exec.jcx.bump, lhs_raw, rhs_raw)
    {
        return bits;
    }
    if let Some(bits) = try_bump_heap_latin1_plus_i32(&mut exec.jcx.bump, lhs_raw, rhs_raw) {
        return bits;
    }
    let mut ibuf = [0u8; 12];
    let mut rbuf = ryu_js::Buffer::new();
    let res = if lhs_raw.is_any_string() && rhs_raw.is_any_string() {
        let short_total = raw_string_len(lhs_raw)
            .zip(raw_string_len(rhs_raw))
            .and_then(|(l, r)| l.checked_add(r))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        // SAFETY: No GC runs inside this direct bump closure; lengths are bounded so no long rope flattens.
        short_total.and_then(|total| unsafe {
            with_raw_js_str(lhs_raw, |ls| {
                with_raw_js_str(rhs_raw, |rs| {
                    let (JsStrVariant::Latin1(lb), JsStrVariant::Latin1(rb)) =
                        (ls.variant(), rs.variant())
                    else {
                        return None;
                    };
                    if total == 0 {
                        return Some(
                            crate::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING)
                                .to_bits(),
                        );
                    }
                    if total == 1 {
                        let b = if lb.len() == 1 { lb[0] } else { rb[0] };
                        return Some(
                            crate::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(b))
                                .to_bits(),
                        );
                    }
                    try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, total, |dst| {
                        dst[..lb.len()].copy_from_slice(lb);
                        dst[lb.len()..].copy_from_slice(rb);
                    })
                    .map(RawValue::to_bits)
                })
                .flatten()
            })
            .flatten()
        })
    } else if lhs_raw.is_any_string()
        && let Some(rb) = primitive_to_ascii(rhs_raw, &mut ibuf, &mut rbuf)
    {
        let short_total = raw_string_len(lhs_raw)
            .and_then(|l| l.checked_add(rb.len()))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        // SAFETY: No GC runs inside this direct bump closure.
        short_total.and_then(|total| unsafe {
            with_raw_js_str(lhs_raw, |ls| {
                let JsStrVariant::Latin1(lb) = ls.variant() else {
                    return None;
                };
                try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, total, |dst| {
                    dst[..lb.len()].copy_from_slice(lb);
                    dst[lb.len()..].copy_from_slice(rb);
                })
                .map(RawValue::to_bits)
            })
            .flatten()
        })
    } else if rhs_raw.is_any_string()
        && let Some(lb) = primitive_to_ascii(lhs_raw, &mut ibuf, &mut rbuf)
    {
        let short_total = raw_string_len(rhs_raw)
            .and_then(|r| lb.len().checked_add(r))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        // SAFETY: No GC runs inside this direct bump closure.
        short_total.and_then(|total| unsafe {
            with_raw_js_str(rhs_raw, |rs| {
                let JsStrVariant::Latin1(rb) = rs.variant() else {
                    return None;
                };
                try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, total, |dst| {
                    dst[..lb.len()].copy_from_slice(lb);
                    dst[lb.len()..].copy_from_slice(rb);
                })
                .map(RawValue::to_bits)
            })
            .flatten()
        })
    } else {
        None
    };
    if let Some(bits) = res {
        return bits;
    }
    // Signal direct batch deopt via `exec.jcx.pending_exception`? No — use `code_invalidated`
    // local scratch byte owned by `DirectT2Batch` so `OptCode::invalidated` stays untouched!
    if exec.jcx.code_invalidated != 0 {
        // SAFETY: `DirectT2Batch` points `code_invalidated` to its own local deopt trigger byte.
        unsafe { *(exec.jcx.code_invalidated as *mut u8) = 1 };
    }
    UNDEFINED_BITS
}

/// Pure TLAB-only bump helper for `DirectT2Batch` `ConcatSlice` (template literals & fused `+`).
pub(super) extern "C" fn rt_direct_concat_slice(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    if count == 0 {
        return crate::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();
    }
    // SAFETY: Caller packed `count` valid `u64` raw values onto its stack slot.
    let raws = unsafe { core::slice::from_raw_parts(raws_ptr, count) };
    let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
    if let (Some(written), true) = pack_latin1_parts(raws, &mut stack_buf) {
        // SAFETY: `pack_latin1_parts` initialized `stack_buf[..written]`.
        let slice =
            unsafe { core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), written) };
        if written == 0 {
            return crate::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();
        }
        if written == 1 {
            return crate::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(slice[0]))
                .to_bits();
        }
        if let Some(raw) = try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, written, |dst| {
            dst.copy_from_slice(slice);
        }) {
            return raw.to_bits();
        }
    }
    if exec.jcx.code_invalidated != 0 {
        // SAFETY: `DirectT2Batch` points `code_invalidated` to its own local deopt trigger byte.
        unsafe { *(exec.jcx.code_invalidated as *mut u8) = 1 };
    }
    UNDEFINED_BITS
}

/// Safepoint-protected generic `+` helper with nursery `StringCell` TLAB bump fast paths for
/// `AnyString + (Int32 | Float64 | Bool | Null | Undefined | AnyString)`.
pub(super) extern "C" fn rt_t2_add_generic(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);
    if let Some(bits) = try_bump_heap_latin1_plus_heap_latin1(&mut exec.jcx.bump, lhs_raw, rhs_raw)
    {
        return bits;
    }
    if let Some(bits) = try_bump_heap_latin1_plus_i32(&mut exec.jcx.bump, lhs_raw, rhs_raw) {
        return bits;
    }
    let mut ibuf = [0u8; 12];
    let mut rbuf = ryu_js::Buffer::new();

    if lhs_raw.is_any_string() && rhs_raw.is_any_string() {
        // Check O(1) total length BEFORE calling `with_raw_js_str` so long `RopeString`s are never flattened!
        let short_total = raw_string_len(lhs_raw)
            .zip(raw_string_len(rhs_raw))
            .and_then(|(l, r)| l.checked_add(r))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        let latin1_len = short_total.and_then(|total| unsafe {
            with_raw_js_str(lhs_raw, |ls| {
                with_raw_js_str(rhs_raw, |rs| {
                    (ls.is_latin1() && rs.is_latin1()).then_some(total)
                })
                .flatten()
            })
            .flatten()
        });
        if let Some(total) = latin1_len
            && let Some(bits) = finish_latin1_heap_string(exec, context, total, |dst| unsafe {
                let _ = with_raw_js_str(lhs_raw, |ls| {
                    let _ = with_raw_js_str(rhs_raw, |rs| {
                        if let (JsStrVariant::Latin1(lb), JsStrVariant::Latin1(rb)) =
                            (ls.variant(), rs.variant())
                        {
                            dst[..lb.len()].copy_from_slice(lb);
                            dst[lb.len()..].copy_from_slice(rb);
                        }
                    });
                });
            })
        {
            return bits;
        }
        if let (Some(ls), Some(rs)) = (raw_to_js_string(lhs_raw), raw_to_js_string(rhs_raw)) {
            let s = JsString::concat_lazy(&ls, &rs);
            let traced = TracedValue::from_string(s);
            let bits = traced.to_bits();
            pin_rc_return(exec, context, traced);
            return bits;
        }
    } else if lhs_raw.is_any_string()
        && let Some(rb) = primitive_to_ascii(rhs_raw, &mut ibuf, &mut rbuf)
    {
        let short_total = raw_string_len(lhs_raw)
            .and_then(|l| l.checked_add(rb.len()))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        let latin1_len = short_total.and_then(|total| unsafe {
            with_raw_js_str(lhs_raw, |ls| ls.is_latin1().then_some(total)).flatten()
        });
        if let Some(total) = latin1_len
            && let Some(bits) = finish_latin1_heap_string(exec, context, total, |dst| unsafe {
                let _ = with_raw_js_str(lhs_raw, |ls| {
                    if let JsStrVariant::Latin1(lb) = ls.variant() {
                        dst[..lb.len()].copy_from_slice(lb);
                        dst[lb.len()..].copy_from_slice(rb);
                    }
                });
            })
        {
            return bits;
        }
        if let Some(ls) = raw_to_js_string(lhs_raw) {
            let s = if let Some(n) = rhs_raw.as_i32() {
                JsString::concat_i32(&ls, n)
            } else {
                JsString::concat_lazy(&ls, &JsString::from(JsStr::latin1(rb)))
            };
            let traced = TracedValue::from_string(s);
            let bits = traced.to_bits();
            pin_rc_return(exec, context, traced);
            return bits;
        }
    } else if rhs_raw.is_any_string()
        && let Some(lb) = primitive_to_ascii(lhs_raw, &mut ibuf, &mut rbuf)
    {
        let short_total = raw_string_len(rhs_raw)
            .and_then(|r| lb.len().checked_add(r))
            .filter(|&n| n <= MAX_HEAP_STRING_BYTES);
        let latin1_len = short_total.and_then(|total| unsafe {
            with_raw_js_str(rhs_raw, |rs| rs.is_latin1().then_some(total)).flatten()
        });
        if let Some(total) = latin1_len
            && let Some(bits) = finish_latin1_heap_string(exec, context, total, |dst| unsafe {
                let _ = with_raw_js_str(rhs_raw, |rs| {
                    if let JsStrVariant::Latin1(rb) = rs.variant() {
                        dst[..lb.len()].copy_from_slice(lb);
                        dst[lb.len()..].copy_from_slice(rb);
                    }
                });
            })
        {
            return bits;
        }
        if let Some(rs) = raw_to_js_string(rhs_raw) {
            let s = if let Some(n) = lhs_raw.as_i32() {
                JsString::concat_i32_before(n, &rs)
            } else {
                JsString::concat_lazy(&JsString::from(JsStr::latin1(lb)), &rs)
            };
            let traced = TracedValue::from_string(s);
            let bits = traced.to_bits();
            pin_rc_return(exec, context, traced);
            return bits;
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: lhs_bits,
            this_bits: rhs_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let lhs = TracedValue::clone_from_raw(lhs_raw).into_js_value();
    let rhs = TracedValue::clone_from_raw(rhs_raw).into_js_value();
    match lhs.add(&rhs, context) {
        Ok(val) => {
            let traced = TracedValue::from_js_value(val);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Safepoint-protected multi-part string concatenation (`ConcatToString` template literals).
pub(super) extern "C" fn rt_t2_concat_slice(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
) -> u64 {
    concat_slice_impl(jcx, raws_ptr, count, false)
}

/// Safepoint-protected multi-part fused `+` chain concatenation (`a + b + c + ...`).
///
/// Shares the zero-alloc Latin-1 TLAB fast path with `rt_t2_concat_slice` for primitives/strings,
/// and falls back to strict left-associative JS `add()` (`ToPrimitive(default)`) for objects.
pub(super) extern "C" fn rt_t2_add_chain(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
) -> u64 {
    concat_slice_impl(jcx, raws_ptr, count, true)
}

#[inline]
fn concat_slice_impl(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
    is_add_chain: bool,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    if count == 0 {
        return crate::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();
    }
    // SAFETY: Caller packed `count` valid `u64` raw values onto its stack slot.
    let raws = unsafe { core::slice::from_raw_parts(raws_ptr, count) };

    // Fast path: pack Latin-1 parts directly into the active JIT nursery TLAB with zero
    // intermediate stack buffer copy when >= 272 bytes remain in the bump window.
    let mut all_prim_or_str = true;
    if let Some(raw) = try_bump_write_latin1_string_cell_direct(&mut exec.jcx.bump, |dst| {
        let (written, prim_ok) = pack_latin1_parts(raws, dst);
        all_prim_or_str = prim_ok;
        written
    }) {
        return raw.to_bits();
    }

    if all_prim_or_str {
        let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
        let (fast_len, prim_ok) = pack_latin1_parts(raws, &mut stack_buf);
        all_prim_or_str = prim_ok;
        if let Some(written) = fast_len {
            // SAFETY: `pack_latin1_parts` initialized `stack_buf[..written]`.
            let slice =
                unsafe { core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), written) };
            if let Some(bits) = finish_latin1_heap_string(exec, context, written, |dst| {
                dst.copy_from_slice(slice);
            }) {
                return bits;
            }
        }
    }

    if all_prim_or_str {
        // Long Latin-1 (>256B) or UTF-16: single-buffer external `JsString`, zero GC.
        let mut ibuf = [0u8; 12];
        let mut rbuf = ryu_js::Buffer::new();
        let mut is_utf16 = false;
        let mut total_len = 0usize;
        for &bits in raws {
            let raw = RawValue::from_bits(bits);
            if raw.is_any_string() {
                // SAFETY: No GC runs here.
                unsafe {
                    let _ = with_raw_js_str(raw, |s| {
                        total_len = total_len.saturating_add(s.len());
                        if !s.is_latin1() {
                            is_utf16 = true;
                        }
                    });
                }
            } else if let Some(b) = primitive_to_ascii(raw, &mut ibuf, &mut rbuf) {
                total_len = total_len.saturating_add(b.len());
            }
        }
        let result = if is_utf16 {
            let mut out = Vec::<u16>::with_capacity(total_len);
            for &bits in raws {
                let raw = RawValue::from_bits(bits);
                if raw.is_any_string() {
                    // SAFETY: No GC runs here.
                    unsafe {
                        let _ = with_raw_js_str(raw, |s| match s.variant() {
                            JsStrVariant::Latin1(b) => out.extend(b.iter().map(|&c| u16::from(c))),
                            JsStrVariant::Utf16(u) => out.extend_from_slice(u),
                        });
                    }
                } else if let Some(b) = primitive_to_ascii(raw, &mut ibuf, &mut rbuf) {
                    out.extend(b.iter().map(|&c| u16::from(c)));
                }
            }
            JsString::from(JsStr::utf16(&out))
        } else {
            let mut out = Vec::<u8>::with_capacity(total_len);
            for &bits in raws {
                let raw = RawValue::from_bits(bits);
                if raw.is_any_string() {
                    // SAFETY: No GC runs here.
                    unsafe {
                        let _ = with_raw_js_str(raw, |s| {
                            if let JsStrVariant::Latin1(b) = s.variant() {
                                out.extend_from_slice(b);
                            }
                        });
                    }
                } else if let Some(b) = primitive_to_ascii(raw, &mut ibuf, &mut rbuf) {
                    out.extend_from_slice(b);
                }
            }
            JsString::from(JsStr::latin1(&out))
        };
        let traced = TracedValue::from_string(result);
        let bits = traced.to_bits();
        pin_rc_return(exec, context, traced);
        return bits;
    }

    // Slow path: root all inputs as `JsValue` before syncing bump / invoking JS coercions.
    let rooted: Vec<JsValue> = raws
        .iter()
        .map(|&bits| TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value())
        .collect();
    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if is_add_chain {
        let mut iter = rooted.into_iter();
        let mut acc = iter.next().unwrap_or_else(JsValue::undefined);
        for v in iter {
            match acc.add(&v, context) {
                Ok(next) => acc = next,
                Err(err) => {
                    context.vm.pending_exception = Some(err);
                    exec.jcx.pending_exception = 1;
                    return UNDEFINED_BITS;
                }
            }
        }
        let traced = TracedValue::from_js_value(acc);
        let bits = traced.to_bits();
        if is_external_rc_bits(bits) {
            pin_rc_return(exec, context, traced);
        }
        return bits;
    }
    let mut parts = Vec::with_capacity(rooted.len());
    for v in rooted {
        match v.to_string(context) {
            Ok(s) => parts.push(s),
            Err(err) => {
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                return UNDEFINED_BITS;
            }
        }
    }
    let refs: Vec<JsStr<'_>> = parts.iter().map(JsString::as_str).collect();
    let out = JsString::concat_array(&refs);
    let traced = TracedValue::from_string(out);
    let bits = traced.to_bits();
    pin_rc_return(exec, context, traced);
    bits
}

/// Safepoint-protected helper for SSA-proven uniquely-owned string accumulators (`s += rhs`).
///
/// When `lhs` is a uniquely-owned `RopeString` (`refcount == 1`), appends `rhs` directly into
/// `lhs`'s tail buffer in place and returns the exact same `lhs_bits` with zero `RopeString`
/// allocation and zero `t2_rc_pin_pool` growth.
pub(super) extern "C" fn rt_t2_string_append_owned(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);
    let mut ibuf = [0u8; 12];
    let mut rbuf = ryu_js::Buffer::new();

    if lhs_raw.tag() == ValueTag::String
        && let Some(addr) = lhs_raw.as_pointer_addr()
        && let Some(lhs_ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
    {
        // Try zero-alloc in-place append on uniquely-owned `RopeString` owned by `t2_rc_pin_pool`.
        let try_in_place = |rhs_str: JsStr<'_>| -> Result<u64, ()> {
            // SAFETY: `lhs_raw` is owned by `t2_rc_pin_pool` and SSA-proven unaliased in this T2
            // frame; we either return the exact same pointer (leaving `t2_rc_pin_pool` owning its
            // sole refcount) or wrap it back in `ManuallyDrop` untouched.
            let lhs_owned = unsafe { JsString::from_raw(lhs_ptr) };
            match lhs_owned.try_append_str_in_place(rhs_str) {
                Ok(same) => {
                    let out = crate::value::inner::pack_string_leaf(same).to_bits();
                    Ok(out)
                }
                Err(untouched) => {
                    let _keep = ManuallyDrop::new(untouched);
                    Err(())
                }
            }
        };
        let in_place_res = if rhs_raw.is_any_string() {
            if raw_string_len(rhs_raw).is_some_and(|n| n <= MAX_HEAP_STRING_BYTES) {
                // SAFETY: No GC runs during in-place append; `rhs` is bounded so no long rope flattens.
                unsafe { with_raw_js_str(rhs_raw, try_in_place).unwrap_or(Err(())) }
            } else {
                Err(())
            }
        } else if let Some(rb) = primitive_to_ascii(rhs_raw, &mut ibuf, &mut rbuf) {
            try_in_place(JsStr::latin1(rb))
        } else {
            Err(())
        };
        if let Ok(same_bits) = in_place_res {
            return same_bits;
        }
        // Promote external `JsString` (or shared `Rope` after OSR entry) directly into a uniquely-owned
        // buffered `Rope` so the very next iteration hits the zero-alloc in-place path.
        let lhs_ref = unsafe { ManuallyDrop::new(JsString::from_raw(lhs_ptr)) };
        if rhs_raw.is_any_string()
            && raw_string_len(rhs_raw).is_some_and(|n| n <= MAX_HEAP_STRING_BYTES)
        {
            let promoted = unsafe {
                with_raw_js_str(rhs_raw, |rs| {
                    if rs.is_empty() {
                        Some(lhs_bits)
                    } else if lhs_ref.len() + rs.len() >= 64 {
                        let rope = JsString::new_appended_rope((*lhs_ref).clone(), rs);
                        let traced = TracedValue::from_string(rope);
                        let bits = traced.to_bits();
                        pin_rc_return(exec, context, traced);
                        Some(bits)
                    } else {
                        None
                    }
                })
                .flatten()
            };
            if let Some(bits) = promoted {
                return bits;
            }
        } else if let Some(rb) = primitive_to_ascii(rhs_raw, &mut ibuf, &mut rbuf)
            && lhs_ref.len() + rb.len() >= 64
        {
            let rope = JsString::new_appended_rope((*lhs_ref).clone(), JsStr::latin1(rb));
            let traced = TracedValue::from_string(rope);
            let bits = traced.to_bits();
            pin_rc_return(exec, context, traced);
            return bits;
        }
    } else if lhs_raw.tag() == ValueTag::HeapString {
        // Once a nursery `StringCell` accumulator crosses 64 bytes, promote it into a buffered
        // `Rope` so all subsequent appends mutate in place with zero allocations.
        if rhs_raw.is_any_string()
            && raw_string_len(rhs_raw).is_some_and(|n| n <= MAX_HEAP_STRING_BYTES)
        {
            let promoted = unsafe {
                with_raw_js_str(lhs_raw, |ls| {
                    with_raw_js_str(rhs_raw, |rs| {
                        if ls.len() + rs.len() >= 64 {
                            let left = JsString::from(ls);
                            let rope = JsString::new_appended_rope(left, rs);
                            let traced = TracedValue::from_string(rope);
                            let bits = traced.to_bits();
                            pin_rc_return(exec, context, traced);
                            Some(bits)
                        } else {
                            None
                        }
                    })
                    .flatten()
                })
                .flatten()
            };
            if let Some(bits) = promoted {
                return bits;
            }
        } else if let Some(rb) = primitive_to_ascii(rhs_raw, &mut ibuf, &mut rbuf) {
            let promoted = unsafe {
                with_raw_js_str(lhs_raw, |ls| {
                    if ls.len() + rb.len() >= 64 {
                        let left = JsString::from(ls);
                        let rope = JsString::new_appended_rope(left, JsStr::latin1(rb));
                        let traced = TracedValue::from_string(rope);
                        let bits = traced.to_bits();
                        pin_rc_return(exec, context, traced);
                        Some(bits)
                    } else {
                        None
                    }
                })
                .flatten()
            };
            if let Some(bits) = promoted {
                return bits;
            }
        }
    }

    rt_t2_add_generic(jcx, lhs_bits, rhs_bits)
}

/// Safepoint-protected helper for fused `s += (p1 + p2 + ...)` where `raws[0]` is an SSA-proven
/// uniquely-owned string accumulator and `raws[1..]` are the concatenated RHS parts.
///
/// Packs all Latin-1 primitive/string RHS parts directly into an uninitialized stack buffer and
/// appends them in place into `raws[0]`'s buffered `Rope` with zero intermediate `StringCell`s.
pub(super) extern "C" fn rt_t2_string_append_chain(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
) -> u64 {
    if count < 2 {
        return if count == 1 {
            // SAFETY: Caller packed `count` valid `u64` raw values.
            unsafe { *raws_ptr }
        } else {
            UNDEFINED_BITS
        };
    }
    // SAFETY: Caller packed `count` valid `u64` raw values onto its stack slot.
    let raws = unsafe { core::slice::from_raw_parts(raws_ptr, count) };
    let lhs_bits = raws[0];
    let rhs_parts = &raws[1..];
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
    if let (Some(written), true) = pack_latin1_parts(rhs_parts, &mut stack_buf) {
        if written == 0 && RawValue::from_bits(lhs_bits).is_any_string() {
            return lhs_bits;
        }
        // SAFETY: `pack_latin1_parts` initialized `stack_buf[..written]`.
        let rhs_bytes =
            unsafe { core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), written) };
        let lhs_raw = RawValue::from_bits(lhs_bits);
        if lhs_raw.tag() == ValueTag::String
            && let Some(addr) = lhs_raw.as_pointer_addr()
            && let Some(lhs_ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
        {
            // SAFETY: `lhs_raw` is owned by `t2_rc_pin_pool` and SSA-proven unaliased.
            let lhs_owned = unsafe { JsString::from_raw(lhs_ptr) };
            match lhs_owned.try_append_str_in_place(JsStr::latin1(rhs_bytes)) {
                Ok(same) => return crate::value::inner::pack_string_leaf(same).to_bits(),
                Err(untouched) => {
                    let lhs_ref = ManuallyDrop::new(untouched);
                    if lhs_ref.len() + written >= 64 {
                        let rope = JsString::new_appended_rope(
                            (*lhs_ref).clone(),
                            JsStr::latin1(rhs_bytes),
                        );
                        let traced = TracedValue::from_string(rope);
                        let bits = traced.to_bits();
                        pin_rc_return(exec, context, traced);
                        return bits;
                    }
                    if let Some(total) = lhs_ref
                        .len()
                        .checked_add(written)
                        .filter(|&n| n <= MAX_HEAP_STRING_BYTES)
                        && let Some(lb) = lhs_ref.as_str().as_latin1()
                        && let Some(bits) = finish_latin1_heap_string(exec, context, total, |dst| {
                            dst[..lb.len()].copy_from_slice(lb);
                            dst[lb.len()..].copy_from_slice(rhs_bytes);
                        })
                    {
                        return bits;
                    }
                }
            }
        } else if lhs_raw.tag() == ValueTag::HeapString {
            // SAFETY: No GC runs while reading `lhs_raw` before `finish_latin1_heap_string` / `new_appended_rope`.
            let res = unsafe {
                with_raw_js_str(lhs_raw, |ls| {
                    if ls.len() + written >= 64 {
                        let rope = JsString::new_appended_rope(
                            JsString::from(ls),
                            JsStr::latin1(rhs_bytes),
                        );
                        let traced = TracedValue::from_string(rope);
                        let bits = traced.to_bits();
                        pin_rc_return(exec, context, traced);
                        return Some(bits);
                    }
                    let lb = ls.as_latin1()?;
                    let total = lb.len() + written;
                    finish_latin1_heap_string(exec, context, total, |dst| {
                        dst[..lb.len()].copy_from_slice(lb);
                        dst[lb.len()..].copy_from_slice(rhs_bytes);
                    })
                })
                .flatten()
            };
            if let Some(bits) = res {
                return bits;
            }
        }
    }

    // Fallback: compute fused RHS with full JS `+` semantics, then append to `lhs`.
    // SAFETY: `raws_ptr.add(1)` points to `count - 1` valid `u64` raw values.
    let rhs_bits = concat_slice_impl(jcx, unsafe { raws_ptr.add(1) }, count - 1, true);
    if exec.jcx.pending_exception != 0 {
        return UNDEFINED_BITS;
    }
    rt_t2_string_append_owned(jcx, lhs_bits, rhs_bits)
}

/// Zero-GC, zero-`RefCell` lookup of an own named data property on a plain ordinary object.
#[inline]
fn fast_ordinary_get_own_data_raw(
    obj_cell: CellPtr,
    pkey: &crate::property::PropertyKey,
) -> Option<RawValue> {
    if !matches!(pkey, crate::property::PropertyKey::String(_))
        || !crate::object::cell::cell_is_ordinary(obj_cell)
    {
        return None;
    }
    let shape = crate::object::cell::cell_shape(obj_cell);
    if shape.is_dictionary() {
        return None;
    }
    let details = shape.lookup(pkey)?;
    if details.attributes.is_accessor_descriptor() {
        return None;
    }
    let raw = match details.location {
        crate::object::shape::v2::SlotLocation::InObject(idx) => {
            crate::object::cell::cell_get_inobject_raw(obj_cell, idx as usize)?
        }
        crate::object::shape::v2::SlotLocation::OutOfObject(idx) => {
            let slots = crate::object::slots::SlotArray::from_raw_value(
                crate::object::cell::cell_header(obj_cell).slots_raw(),
            )?;
            if idx >= slots.capacity() {
                return None;
            }
            slots.get_raw(idx)
        }
    };
    (!raw.is_hole()).then_some(raw)
}

/// Zero-GC, zero-`RefCell` keyed write (`obj[str_key] = val`) on a plain extensible ordinary object:
/// handles both overwriting an existing writable own data slot and adding a new property along an
/// already-cached `ShapeCell` transition into an available in-object or dynamic slot.
#[inline]
fn fast_ordinary_set_keyed_raw(
    obj_cell: CellPtr,
    key_raw: RawValue,
    val_raw: RawValue,
    context: &crate::Context,
) -> bool {
    if !matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
        || !crate::object::cell::cell_is_ordinary(obj_cell)
    {
        return false;
    }
    let hdr = crate::object::cell::cell_header(obj_cell);
    let flags = hdr.flags.get();
    let blocked = ObjectFlags::NOT_EXTENSIBLE
        | ObjectFlags::SEALED
        | ObjectFlags::FROZEN
        | ObjectFlags::IS_PROTOTYPE
        | ObjectFlags::WATCHED;
    if !(flags & blocked).is_empty() {
        return false;
    }
    let shape = crate::object::cell::cell_shape(obj_cell);
    if shape.is_dictionary() {
        return false;
    }
    let Some(key_str) = TracedValue::clone_from_raw(key_raw)
        .into_js_value()
        .as_string()
    else {
        return false;
    };
    let pkey = crate::property::PropertyKey::from(key_str);
    if !matches!(pkey, crate::property::PropertyKey::String(_)) {
        return false;
    }

    // Case A: overwrite existing writable own data property in place.
    if let Some(details) = shape.lookup(&pkey) {
        if details.attributes.is_accessor_descriptor()
            || !details
                .attributes
                .contains(crate::object::shape::slot::SlotAttributes::WRITABLE)
        {
            return false;
        }
        match details.location {
            crate::object::shape::v2::SlotLocation::InObject(idx) => {
                if (idx as usize) >= usize::from(shape.inobject_capacity.get()) {
                    return false;
                }
                cell_set_inobject(obj_cell, idx as usize, TracedValue::clone_from_raw(val_raw));
                return true;
            }
            crate::object::shape::v2::SlotLocation::OutOfObject(idx) => {
                let Some(slots) = crate::object::slots::SlotArray::from_raw_value(hdr.slots_raw())
                else {
                    return false;
                };
                if idx >= slots.capacity() {
                    return false;
                }
                let tv = TracedValue::clone_from_raw(val_raw);
                if tv.needs_rc_finalizer() {
                    boa_heap::register_cell_finalizer(slots.cell_ptr());
                }
                slots.set(idx, tv);
                return true;
            }
        }
    }

    // Case B: add a new enumerable/writable/configurable property via a cached shape transition.
    let obj_proto = context
        .intrinsics()
        .constructors()
        .object()
        .prototype()
        .cell_ptr();
    if shape.prototype_ptr() != Some(obj_proto) {
        return false;
    }
    let proto_shape = crate::object::cell::cell_shape(obj_proto);
    if proto_shape.prototype_ptr().is_some() || proto_shape.lookup_slot(&pkey).is_some() {
        return false;
    }
    let attrs = crate::object::shape::slot::SlotAttributes::WRITABLE
        | crate::object::shape::slot::SlotAttributes::ENUMERABLE
        | crate::object::shape::slot::SlotAttributes::CONFIGURABLE;
    let Some(next_shape_cell) = shape.lookup_add_property_transition(pkey.clone(), attrs) else {
        return false;
    };
    // SAFETY: `next_shape_cell` is a live `ShapeCell` reachable from `shape`'s transition table.
    let next_shape = unsafe { ShapeCell::from_cell(next_shape_cell) };
    if next_shape.is_dictionary() {
        return false;
    }
    let Some(details) = next_shape.lookup(&pkey) else {
        return false;
    };
    match details.location {
        crate::object::shape::v2::SlotLocation::InObject(idx) => {
            if (idx as usize) >= usize::from(next_shape.inobject_capacity.get()) {
                return false;
            }
            hdr.set_shape(obj_cell, next_shape_cell);
            cell_set_inobject(obj_cell, idx as usize, TracedValue::clone_from_raw(val_raw));
            true
        }
        crate::object::shape::v2::SlotLocation::OutOfObject(idx) => {
            let Some(slots) = crate::object::slots::SlotArray::from_raw_value(hdr.slots_raw())
            else {
                return false;
            };
            if idx >= slots.capacity() {
                return false;
            }
            hdr.set_shape(obj_cell, next_shape_cell);
            let tv = TracedValue::clone_from_raw(val_raw);
            if tv.needs_rc_finalizer() {
                boa_heap::register_cell_finalizer(slots.cell_ptr());
            }
            slots.set(idx, tv);
            true
        }
    }
}

/// Safepoint-protected slow path for `Array.prototype.push(v)` (`mode = 0`) and
/// `PushValueToArray` (`mode = 1`, `CreateDataPropertyOrThrow` semantics).
pub(super) extern "C" fn rt_t2_array_push_slow(
    jcx: *mut JitContext,
    arr_bits: u64,
    val_bits: u64,
    mode_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let mode = RawValue::from_bits(mode_bits).as_i32().unwrap_or(0);
    if mode == 3 {
        // Zero-GC fast path for generic keyed property read `obj[key]` on ordinary objects with
        // string or non-negative int32 keys (avoids TLAB bump sync and safepoint push).
        let key_raw = RawValue::from_bits(val_bits);
        if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits))
            && crate::object::cell::cell_is_ordinary(obj_cell)
        {
            let fast_key = if let Some(idx_i32) = key_raw.as_i32()
                && let Ok(idx) = u32::try_from(idx_i32)
            {
                Some(crate::property::PropertyKey::from(idx))
            } else if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString) {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_string()
                    .map(crate::property::PropertyKey::from)
            } else {
                None
            };
            if let Some(pkey) = fast_key {
                if let Some(raw) = fast_ordinary_get_own_data_raw(obj_cell, &pkey) {
                    let bits = raw.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                    }
                    return bits;
                }
                let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
                if ptr::eq(obj.vtable(), &ORDINARY_INTERNAL_METHODS) {
                    let fast_val = {
                        let guard = obj.borrow();
                        guard
                            .properties()
                            .get(&pkey)
                            .and_then(|desc| desc.value().cloned())
                    };
                    if let Some(val) = fast_val {
                        let traced = TracedValue::from_js_value(val);
                        let bits = traced.to_bits();
                        if is_external_rc_bits(bits) {
                            pin_rc_return(exec, context, traced);
                        }
                        return bits;
                    }
                }
            }
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: arr_bits,
            this_bits: val_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if mode == 3 {
        // Generic keyed property read `obj[key]` slow path (missing property, prototype chain,
        // getters, proxies, or non-string/int32 keys).
        let key_raw = RawValue::from_bits(val_bits);
        let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
        let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
        if context.heap.should_collect() {
            let _ = context.collect_heap_auto();
        }
        let res = (|| -> crate::JsResult<JsValue> {
            let key = key_val.to_property_key(context)?;
            let obj = obj_val.to_object(context)?;
            obj.get(key, context)
        })();
        return match res {
            Ok(val) => {
                let traced = TracedValue::from_js_value(val);
                let bits = traced.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, traced);
                }
                bits
            }
            Err(err) => {
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                UNDEFINED_BITS
            }
        };
    }
    if mode == 2 {
        // `StoreRegexp` literal construction: extract immutable `JsString` handles before any GC.
        let pat_js = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
        let flg_js = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        if context.heap.should_collect() {
            let _ = context.collect_heap_auto();
        }
        let (Some(pat), Some(flg)) = (pat_js.as_string(), flg_js.as_string()) else {
            return UNDEFINED_BITS;
        };
        return match crate::object::JsRegExp::new(pat.clone(), flg.clone(), context) {
            Ok(re) => {
                let obj: crate::JsObject = re.into();
                obj.cell_ptr()
                    .to_raw_value()
                    .map_or(UNDEFINED_BITS, RawValue::to_bits)
            }
            Err(err) => {
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                UNDEFINED_BITS
            }
        };
    }
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }

    let is_literal_push = mode == 1;
    let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
    if is_literal_push {
        if let Some(arr_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits)) {
            let arr_obj = cell_to_js_object::<ErasedObjectData>(arr_cell);
            let pushed = arr_obj
                .borrow_mut()
                .properties_mut()
                .push_dense_array_in(&val, &mut context.heap);
            if !pushed {
                let len = u64::from(arr_obj.array_length());
                if let Err(err) = arr_obj.create_data_property_or_throw(len, val, context) {
                    context.vm.pending_exception = Some(err);
                    exec.jcx.pending_exception = 1;
                }
            }
        }
        return UNDEFINED_BITS;
    }

    // `Array.prototype.push(val)` slow path.
    if let Some(arr_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits))
        && cell_is_array(arr_cell)
    {
        let arr_obj = cell_to_js_object::<ErasedObjectData>(arr_cell);
        if let Some((mut guard, len)) = Array::plain_dense_array(&arr_obj, context) {
            let kind = guard.properties().elements_kind();
            if (kind == boa_jit_abi::ElementsKind::Empty || kind.is_packed())
                && len < u32::MAX - 1
                && guard
                    .properties_mut()
                    .push_dense_array_in(&val, &mut context.heap)
            {
                let new_len = len + 1;
                return i32::try_from(new_len)
                    .map_or_else(
                        |_| RawValue::from_f64(f64::from(new_len)),
                        RawValue::from_i32,
                    )
                    .to_bits();
            }
        }
    }

    let arr_val = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
    match Array::push(&arr_val, &[val], context) {
        Ok(res) => {
            let traced = TracedValue::from_js_value(res);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Safepoint-protected cold path for keyed element stores (`obj[key] = val`): handles dense
/// `Holey` fill, backing growth, COW cloning, `ElementsKind` widening, and RC stores without
/// triggering deoptimization.
pub(super) extern "C" fn rt_t2_set_keyed_generic(
    jcx: *mut JitContext,
    obj_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    // Zero-GC fast path for ordinary object named property store / cached shape transition.
    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && fast_ordinary_set_keyed_raw(
            obj_cell,
            RawValue::from_bits(key_bits),
            RawValue::from_bits(val_bits),
            context,
        )
    {
        return UNDEFINED_BITS;
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let extra_arg = [val_bits];
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: obj_bits,
            this_bits: key_bits,
            args_ptr: extra_arg.as_ptr(),
            argc: 1,
        },
    );
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }

    // SAFETY: `opt_cell` is pinned by `_sp_guard`.
    let is_strict = unsafe { OptCode::from_cell(opt_cell).is_strict };
    let key_raw = RawValue::from_bits(key_bits);
    if let Some(idx_i32) = key_raw.as_i32()
        && let Ok(idx) = u32::try_from(idx_i32)
        && let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && cell_is_array(obj_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        let default_proto_clean = context.protectors().is_intact(ProtectorKind::NoElements)
            && !obj.is_prototype_or_watched()
            && obj.array_length_writable()
            && {
                let expected_proto = context.intrinsics().constructors().array().prototype();
                let guard = obj.borrow();
                guard.extensible()
                    && guard.shape().prototype_ptr() == Some(expected_proto.cell_ptr())
            };
        let wrote = if default_proto_clean {
            let len = obj.array_length();
            let mut guard = obj.borrow_mut();
            match idx.cmp(&len) {
                std::cmp::Ordering::Less => guard.properties_mut().set_dense_array_element_in(
                    idx,
                    &val,
                    true,
                    &mut context.heap,
                ),
                std::cmp::Ordering::Equal => guard
                    .properties_mut()
                    .push_dense_array_in(&val, &mut context.heap),
                std::cmp::Ordering::Greater => false,
            }
        } else {
            false
        };
        if wrote {
            return UNDEFINED_BITS;
        }
        if let Err(err) = obj.set(idx, val, is_strict, context) {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
        }
        return UNDEFINED_BITS;
    }

    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
        && let Some(key_str) = TracedValue::clone_from_raw(key_raw)
            .into_js_value()
            .as_string()
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        let pkey = crate::property::PropertyKey::from(key_str);
        if let Err(err) = obj.set(pkey, val, is_strict, context) {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
        }
        return UNDEFINED_BITS;
    }

    let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(obj_bits)).into_js_value();
    let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
    let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
    let res = (|| -> crate::JsResult<()> {
        let key = key_val.to_property_key(context)?;
        let obj = obj_val.to_object(context)?;
        obj.set(key, val, is_strict, context)?;
        Ok(())
    })();
    if let Err(err) = res {
        context.vm.pending_exception = Some(err);
        exec.jcx.pending_exception = 1;
    }
    UNDEFINED_BITS
}

/// Safepoint-protected `array.length = val` helper with zero-GC dense truncation fast path.
pub(super) extern "C" fn rt_t2_set_array_length(
    jcx: *mut JitContext,
    obj_bits: u64,
    val_bits: u64,
) -> u64 {
    // Zero-GC fast path: dense, extensible, non-prototype array with writable length truncated in place.
    let val_raw = RawValue::from_bits(val_bits);
    if let Some(new_len_i32) = val_raw.as_i32()
        && let Ok(new_len) = u32::try_from(new_len_i32)
        && let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && cell_is_array(obj_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        if !obj.is_prototype_or_watched() && obj.array_length_writable() {
            let old_len = obj.array_length();
            if new_len == old_len {
                return UNDEFINED_BITS;
            }
            if new_len < old_len {
                let fast_done = {
                    let guard = obj.borrow();
                    if guard.extensible() && !guard.properties().is_dictionary_elements() {
                        match guard.properties().dense_elements() {
                            None => true,
                            Some(handle) if !handle.is_cow() => {
                                handle.truncate(new_len);
                                true
                            }
                            Some(_) => false,
                        }
                    } else {
                        false
                    }
                };
                if fast_done {
                    obj.set_array_length(new_len);
                    return UNDEFINED_BITS;
                }
            }
        }
    }

    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: obj_bits,
            this_bits: val_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }

    // SAFETY: `opt_cell` is pinned by `_sp_guard`.
    let is_strict = unsafe { OptCode::from_cell(opt_cell).is_strict };
    let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(obj_bits)).into_js_value();
    let val = TracedValue::clone_from_raw(val_raw).into_js_value();
    let res = (|| -> crate::JsResult<()> {
        let obj = obj_val.to_object(context)?;
        obj.set(StaticJsStrings::LENGTH, val, is_strict, context)?;
        Ok(())
    })();
    if let Err(err) = res {
        context.vm.pending_exception = Some(err);
        exec.jcx.pending_exception = 1;
    }
    UNDEFINED_BITS
}

/// Safepoint-protected allocation-free `RegExp.prototype.exec` for sites whose result is only
/// compared against `null` / tested for truthiness: returns `TRUE_BITS` on match or `NULL_BITS`.
pub(super) extern "C" fn rt_t2_regexp_exec_bool(
    jcx: *mut JitContext,
    rx_bits: u64,
    arg_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    // Fast path: zero GC, zero `T2SafepointGuard`, zero `sync_jit_bump`, zero `RawGlobalSlot`,
    // and zero TLS borrow when `rx` is an unmodified template `RegExp` on `boa_regex` R2 JIT and
    // `arg` is a `JsString`.
    let arg_raw = RawValue::from_bits(arg_bits);
    if arg_raw.is_any_string()
        && let Some(rx_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits))
    {
        let matched_opt = if arg_raw.tag() == ValueTag::String
            && let Some(addr) = arg_raw.as_pointer_addr()
            && let Some(str_ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
        {
            // SAFETY: `arg_raw` is a live `STRING_TAG` value kept alive by the caller T2 frame.
            let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
            RegExp::try_exec_bool_cell_fast(rx_cell, &input, context)
        } else if let Some(owned) = raw_to_js_string(arg_raw) {
            RegExp::try_exec_bool_cell_fast(rx_cell, &owned, context)
        } else {
            None
        };
        if let Some(matched) = matched_opt {
            return if matched {
                RawValue::TRUE.to_bits()
            } else {
                NULL_BITS
            };
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: rx_bits,
            this_bits: arg_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let rx_obj = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits)).and_then(|c| {
        cell_to_js_object::<ErasedObjectData>(c)
            .downcast::<RegExp>()
            .ok()
    });
    let Some(rx_obj) = rx_obj else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("RegExp.prototype.exec called with invalid value")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };

    let arg_raw = RawValue::from_bits(arg_bits);
    let matched = if arg_raw.tag() == ValueTag::String
        && let Some(addr) = arg_raw.as_pointer_addr()
        && let Some(str_ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
    {
        // SAFETY: `arg_raw` is a live `STRING_TAG` value kept alive by the caller T2 frame.
        let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
        RegExp::abstract_builtin_exec_bool(rx_obj, &input, context)
    } else {
        let arg_val = TracedValue::clone_from_raw(arg_raw).into_js_value();
        match arg_val.to_string(context) {
            Ok(owned) => RegExp::abstract_builtin_exec_bool(rx_obj, &owned, context),
            Err(err) => Err(err),
        }
    };

    match matched {
        Ok(true) => RawValue::TRUE.to_bits(),
        Ok(false) => NULL_BITS,
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Allocation-free strict equality (`===`) supporting strings, `HeapString`s, and all JS values.
/// Never triggers GC and never throws.
pub(super) extern "C" fn rt_t2_strict_eq(
    _jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    let lhs = RawValue::from_bits(lhs_bits);
    let rhs = RawValue::from_bits(rhs_bits);
    let eq = if lhs.is_any_string() && rhs.is_any_string() {
        raw_strings_equal(lhs, rhs)
    } else if lhs_bits == rhs_bits {
        // Equal bit patterns are strictly equal except IEEE-754 NaN.
        !(lhs.tag() == ValueTag::Float64 && lhs.as_f64().is_some_and(f64::is_nan))
    } else {
        match (lhs.tag(), rhs.tag()) {
            (ValueTag::Int32, ValueTag::Float64) => lhs
                .as_i32()
                .zip(rhs.as_f64())
                .is_some_and(|(a, b)| f64::from(a) == b),
            (ValueTag::Float64, ValueTag::Int32) => lhs
                .as_f64()
                .zip(rhs.as_i32())
                .is_some_and(|(a, b)| a == f64::from(b)),
            (ValueTag::Float64, ValueTag::Float64) => {
                lhs.as_f64().zip(rhs.as_f64()).is_some_and(|(a, b)| a == b)
            }
            (ValueTag::BigInt, ValueTag::BigInt) => {
                crate::value::inner::clone_bigint_leaf(lhs)
                    == crate::value::inner::clone_bigint_leaf(rhs)
            }
            _ => false,
        }
    };
    if eq {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Safepoint-protected zero-argument `new Map()` allocation helper (zero `CallFrame`, zero
/// `GlobalSlot`, zero empty-table heap allocation).
pub(super) extern "C" fn rt_t2_new_map(jcx: *mut JitContext) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let proto = context
        .intrinsics()
        .constructors()
        .map()
        .prototype()
        .cell_ptr();
    let base_shape = context
        .root_shape
        .for_type::<OrderedMap<JsValue>>()
        .cell_ptr();
    let shape =
        ShapeCell::transition_change_prototype_in(base_shape, Some(proto), &mut context.heap);
    let cell = alloc_map_cell_in(shape, ObjectFlags::EMPTY, None, &mut context.heap);
    cell.to_raw_value()
        .map_or(UNDEFINED_BITS, RawValue::to_bits)
}

/// Safepoint-protected zero-argument `new Set()` allocation helper (zero `CallFrame`, zero
/// `GlobalSlot`, zero empty-table heap allocation).
pub(super) extern "C" fn rt_t2_new_set(jcx: *mut JitContext) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let proto = context
        .intrinsics()
        .constructors()
        .set()
        .prototype()
        .cell_ptr();
    let base_shape = context.root_shape.for_type::<OrderedSet>().cell_ptr();
    let shape =
        ShapeCell::transition_change_prototype_in(base_shape, Some(proto), &mut context.heap);
    let cell = alloc_native_cell_in(
        shape,
        ObjectFlags::EMPTY,
        &ORDINARY_INTERNAL_METHODS,
        OrderedSet::new(),
        &mut context.heap,
    );
    cell.to_raw_value()
        .map_or(UNDEFINED_BITS, RawValue::to_bits)
}

#[inline]
fn set_collection_type_error(
    exec: &mut T2ExecCtx,
    context: &mut crate::Context,
    msg: &'static str,
) -> u64 {
    context.vm.pending_exception = Some(JsNativeError::typ().with_message(msg).into());
    exec.jcx.pending_exception = 1;
    UNDEFINED_BITS
}

/// Zero-copy `Map.prototype.get(key)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_map_get(jcx: *mut JitContext, map_bits: u64, key_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.get` called on incompatible receiver",
        );
    };
    let Ok(opt_val) = cell_map_get_raw(cell, RawValue::from_bits(key_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.get` called on incompatible receiver",
        );
    };
    let Some(val) = opt_val else {
        return UNDEFINED_BITS;
    };
    let bits = val.to_bits();
    if is_external_rc_bits(bits) {
        pin_rc_return(exec, context, TracedValue::clone_from_raw(val));
    }
    bits
}

/// Zero-copy `Map.prototype.set(key, val)` helper (never triggers GC; `cell_downcast_mut` marks
/// owner dirty for generational write barrier).
pub(super) extern "C" fn rt_t2_map_set(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.set` called on incompatible receiver",
        );
    };
    if !cell_map_set_raw(
        cell,
        RawValue::from_bits(key_bits),
        RawValue::from_bits(val_bits),
    ) {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.set` called on incompatible receiver",
        );
    }
    map_bits
}

/// Zero-copy `Map.prototype.has(key)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_map_has(jcx: *mut JitContext, map_bits: u64, key_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.has` called on incompatible receiver",
        );
    };
    let Some(found) = cell_map_has_raw(cell, RawValue::from_bits(key_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.has` called on incompatible receiver",
        );
    };
    if found {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Zero-copy `Map.prototype.delete(key)` helper (single hash probe, never triggers GC).
pub(super) extern "C" fn rt_t2_map_delete(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.delete` called on incompatible receiver",
        );
    };
    let Some(removed) = cell_map_delete_raw(cell, RawValue::from_bits(key_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Map.prototype.delete` called on incompatible receiver",
        );
    };
    if removed {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Zero-copy `WeakMap.prototype.get(key)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_weak_map_get(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.get: expected 'this' to be a WeakMap object",
        );
    };
    let Some(map) = crate::object::cell::cell_try_downcast_ref::<
        crate::builtins::weak_map::NativeWeakMap,
    >(cell) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.get: expected 'this' to be a WeakMap object",
        );
    };
    let Some(key_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(key_bits)) else {
        return UNDEFINED_BITS;
    };
    let hash = crate::object::cell::cell_header(key_cell).identity_hash();
    let Some(val) = map.get_raw(key_cell, hash) else {
        return UNDEFINED_BITS;
    };
    let bits = val.to_bits();
    if is_external_rc_bits(bits) {
        pin_rc_return(exec, context, TracedValue::clone_from_raw(val));
    }
    bits
}

/// Zero-copy `WeakMap.prototype.set(key, val)` helper (never triggers GC; `cell_downcast_mut`
/// marks the owner dirty for the generational write barrier).
pub(super) extern "C" fn rt_t2_weak_map_set(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.set: expected 'this' to be a WeakMap object",
        );
    };
    let Some(mut map) = crate::object::cell::cell_try_downcast_mut::<
        crate::builtins::weak_map::NativeWeakMap,
    >(cell) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.set: expected 'this' to be a WeakMap object",
        );
    };
    let Some(key_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(key_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.set: expected 'key' to be an object",
        );
    };
    let hash = crate::object::cell::cell_header(key_cell).identity_hash();
    map.insert_raw(key_cell, hash, RawValue::from_bits(val_bits));
    map_bits
}

/// Zero-copy `WeakMap.prototype.has(key)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_weak_map_has(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.has: expected 'this' to be a WeakMap object",
        );
    };
    let Some(map) = crate::object::cell::cell_try_downcast_ref::<
        crate::builtins::weak_map::NativeWeakMap,
    >(cell) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.has: expected 'this' to be a WeakMap object",
        );
    };
    let Some(key_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(key_bits)) else {
        return RawValue::FALSE.to_bits();
    };
    let hash = crate::object::cell::cell_header(key_cell).identity_hash();
    if map.contains_key_raw(key_cell, hash) {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Zero-copy `WeakMap.prototype.delete(key)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_weak_map_delete(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.delete: expected 'this' to be a WeakMap object",
        );
    };
    let Some(mut map) = crate::object::cell::cell_try_downcast_mut::<
        crate::builtins::weak_map::NativeWeakMap,
    >(cell) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.delete: expected 'this' to be a WeakMap object",
        );
    };
    let Some(key_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(key_bits)) else {
        return RawValue::FALSE.to_bits();
    };
    let hash = crate::object::cell::cell_header(key_cell).identity_hash();
    if map.remove_raw(key_cell, hash) {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Safepoint-backed `Reflect.get(target, key, receiver)` fast path.
///
/// Fast-paths own data properties on ordinary objects (the dominant case inside Vue 3 Proxy
/// `get` traps) without constructing a `JsValue` argument slice or `InternalMethodPropertyContext`.
pub(super) extern "C" fn rt_t2_reflect_get(
    jcx: *mut JitContext,
    target_bits: u64,
    key_bits: u64,
    receiver_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let target_raw = RawValue::from_bits(target_bits);
    let key_raw = RawValue::from_bits(key_bits);

    // Fast path: own data property on an ordinary object with string or non-negative int32 key.
    if let Some(target_cell) = boa_heap::cell_ptr_from_raw_value(target_raw)
        && crate::object::cell::cell_is_ordinary(target_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(target_cell);
        if ptr::eq(obj.vtable(), &ORDINARY_INTERNAL_METHODS) {
            let fast_key = if let Some(idx_i32) = key_raw.as_i32()
                && let Ok(idx) = u32::try_from(idx_i32)
            {
                Some(crate::property::PropertyKey::from(idx))
            } else if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString) {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_string()
                    .map(crate::property::PropertyKey::from)
            } else {
                None
            };
            if let Some(pkey) = fast_key {
                if let Some(raw) = fast_ordinary_get_own_data_raw(target_cell, &pkey) {
                    let bits = raw.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                    }
                    return bits;
                }
                let fast_val = {
                    let guard = obj.borrow();
                    guard
                        .properties()
                        .get(&pkey)
                        .and_then(|desc| desc.value().cloned())
                };
                if let Some(val) = fast_val {
                    let traced = TracedValue::from_js_value(val);
                    let bits = traced.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, traced);
                    }
                    return bits;
                }
            }
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: target_bits,
            this_bits: receiver_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let target_val = TracedValue::clone_from_raw(target_raw).into_js_value();
    let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
    let receiver_val =
        TracedValue::clone_from_raw(RawValue::from_bits(receiver_bits)).into_js_value();
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    let res = (|| -> crate::JsResult<JsValue> {
        let target = target_val
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("target must be an object"))?;
        let key = key_val.to_property_key(context)?;
        target.__get__(
            &key,
            receiver_val,
            &mut crate::object::internal_methods::InternalMethodPropertyContext::new(context),
        )
    })();
    match res {
        Ok(val) => {
            let traced = TracedValue::from_js_value(val);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Zero-copy `Set.prototype.add(val)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_set_add(jcx: *mut JitContext, set_bits: u64, val_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(set_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.add` called on incompatible receiver",
        );
    };
    let Some(_) = cell_set_add_raw(cell, RawValue::from_bits(val_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.add` called on incompatible receiver",
        );
    };
    set_bits
}

/// Zero-copy `Set.prototype.has(val)` helper (never triggers GC).
pub(super) extern "C" fn rt_t2_set_has(jcx: *mut JitContext, set_bits: u64, val_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(set_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.has` called on incompatible receiver",
        );
    };
    let Some(set) = cell_downcast_ref::<OrderedSet>(cell) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.has` called on incompatible receiver",
        );
    };
    if set.contains_raw(RawValue::from_bits(val_bits)) {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Zero-copy `Set.prototype.delete(val)` helper (single hash probe, never triggers GC).
pub(super) extern "C" fn rt_t2_set_delete(
    jcx: *mut JitContext,
    set_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(set_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.delete` called on incompatible receiver",
        );
    };
    let Some(removed) = cell_set_delete_raw(cell, RawValue::from_bits(val_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "method `Set.prototype.delete` called on incompatible receiver",
        );
    };
    if removed {
        RawValue::TRUE.to_bits()
    } else {
        RawValue::FALSE.to_bits()
    }
}

/// Safepoint-protected synchronous `GetIterator(src)` for non-array `for-of` loops in T2.
///
/// Pushes the resulting `StoredIteratorRecord` onto the active VM frame's GC-traced `iterators`
/// stack and returns a negative `Int32` sentinel `-(slot + 1)` so array loops (`>= 0`) and
/// generic synchronous iterators (`< 0`) share the same virtual `idx` slot.
pub(super) extern "C" fn rt_t2_get_sync_iter(jcx: *mut JitContext, src_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: src_bits,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let src = TracedValue::clone_from_raw(RawValue::from_bits(src_bits)).into_js_value();
    let rec = match src.get_iterator(crate::builtins::iterable::IteratorHint::Sync, context) {
        Ok(r) => r.into_stored(),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            return UNDEFINED_BITS;
        }
    };
    let iters = &mut context.vm.frame_mut().iterators;
    let slot = iters.len();
    iters.push(rec);
    exec.active_generic_iters = exec.active_generic_iters.saturating_add(1);
    let neg_id = i32::try_from(slot)
        .ok()
        .and_then(|s| s.checked_add(1))
        .and_then(i32::checked_neg)
        .unwrap_or(-1);
    RawValue::from_i32(neg_id).to_bits()
}

/// `RuntimeFn::IterStep` mode: normal value step.
pub(super) const ITER_STEP_MODE_NORMAL: i32 = 0;
/// `RuntimeFn::IterStep` mode: yielded value register is dead (skip allocating match arrays).
pub(super) const ITER_STEP_MODE_DISCARD: i32 = 1;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with dead `k`, returning `v`.
pub(super) const ITER_STEP_MODE_ENTRY_VALUE: i32 = 2;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with dead `v`, returning `k`.
pub(super) const ITER_STEP_MODE_ENTRY_KEY: i32 = 3;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with both `k` and `v` live,
/// returning `k` and stashing `v` into `T2ExecCtx::iter_entry_val`.
pub(super) const ITER_STEP_MODE_ENTRY_BOTH: i32 = 4;
/// `RuntimeFn::IterStep` mode: reads and clears `T2ExecCtx::iter_entry_val` right after
/// `ITER_STEP_MODE_ENTRY_BOTH`.
pub(super) const ITER_STEP_MODE_TAKE_VAL: i32 = 5;
/// Internal sentinel returned by `rt_t2_iter_step` (never escapes to JS) instructing T2 to
/// deoptimize back to `IteratorNext` without advancing the iterator.
pub(super) const ITER_STEP_DEOPT_BITS: u64 = OTHER_TAG | 3;

#[inline]
const fn is_entry_step_mode(mode: i32) -> bool {
    matches!(
        mode,
        ITER_STEP_MODE_ENTRY_VALUE | ITER_STEP_MODE_ENTRY_KEY | ITER_STEP_MODE_ENTRY_BOTH
    )
}

#[inline]
fn pop_generic_iter_slot(exec: &mut T2ExecCtx, context: &mut crate::Context, slot: usize) {
    let iters = &mut context.vm.frame_mut().iterators;
    if slot + 1 == iters.len() {
        drop(iters.pop());
    } else if slot < iters.len() {
        drop(iters.remove(slot));
    }
    exec.active_generic_iters = exec.active_generic_iters.saturating_sub(1);
}

/// Safepoint-protected synchronous `IteratorStep + IteratorValue` for non-array `for-of` loops.
///
/// Uses zero-GC fast paths for `MapIterator` raw stepping and dead-value `RegExpStringIterator`
/// stepping before entering the safepoint/bump-sync wrapper for general iterators.
/// Returns `HOLE_BITS` when exhausted, `ITER_STEP_DEOPT_BITS` to deopt safely at `IteratorNext`
/// (entry-mode fallback), or the next yielded raw value otherwise.
pub(super) extern "C" fn rt_t2_iter_step(
    jcx: *mut JitContext,
    neg_slot_bits: u64,
    mode_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let mode = RawValue::from_bits(mode_bits)
        .as_i32()
        .unwrap_or(ITER_STEP_MODE_NORMAL);
    if mode == ITER_STEP_MODE_TAKE_VAL {
        let val_raw = exec.iter_entry_val.replace(RawValue::UNDEFINED);
        let bits = val_raw.to_bits();
        if is_external_rc_bits(bits) {
            pin_rc_return(exec, context, TracedValue::clone_from_raw(val_raw));
        }
        return bits;
    }

    let slot = RawValue::from_bits(neg_slot_bits)
        .as_i32()
        .filter(|&n| n < 0)
        .and_then(|n| usize::try_from(-i64::from(n) - 1).ok());
    let Some(slot) = slot else {
        return HOLE_BITS;
    };

    // Zero-GC fast paths (no heap allocation, no JS execution, no safepoint/bump-sync overhead).
    if let Some((stepper, iter_cell)) = context
        .vm
        .frame()
        .iterators
        .get(slot)
        .and_then(|r| r.stepper().map(|s| (s, r.iterator_cell_ptr())))
    {
        if is_entry_step_mode(mode) {
            if matches!(stepper, Stepper::Map) && entry_destructuring_is_unobservable(context) {
                match MapIterator::advance_entry_raw_cell(iter_cell) {
                    RawMapStep::Next(k_raw, Some(v_raw)) => {
                        if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                            rec_mut.finish_unboxed_raw_step(Some((k_raw, Some(v_raw))));
                        }
                        if mode == ITER_STEP_MODE_ENTRY_BOTH {
                            exec.iter_entry_val.set(v_raw);
                        }
                        let out = if mode == ITER_STEP_MODE_ENTRY_VALUE {
                            v_raw
                        } else {
                            k_raw
                        };
                        let bits = out.to_bits();
                        if is_external_rc_bits(bits) {
                            pin_rc_return(exec, context, TracedValue::clone_from_raw(out));
                        }
                        return bits;
                    }
                    RawMapStep::Done => {
                        pop_generic_iter_slot(exec, context, slot);
                        return HOLE_BITS;
                    }
                    RawMapStep::Next(_, None) | RawMapStep::NotApplicable => {}
                }
            }
            return ITER_STEP_DEOPT_BITS;
        }

        if mode == ITER_STEP_MODE_DISCARD {
            if matches!(stepper, Stepper::RegExpString) {
                match RegExp::try_fast_iterator_step_discard_cell(iter_cell, context) {
                    crate::builtins::regexp::FastIterStep::Next(_) => {
                        if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                            rec_mut.finish_unboxed_raw_step(Some((RawValue::UNDEFINED, None)));
                        }
                        return UNDEFINED_BITS;
                    }
                    crate::builtins::regexp::FastIterStep::Done => {
                        pop_generic_iter_slot(exec, context, slot);
                        return HOLE_BITS;
                    }
                    crate::builtins::regexp::FastIterStep::Fallback => {}
                }
            } else if matches!(stepper, Stepper::Map) {
                match MapIterator::advance_raw_cell(iter_cell) {
                    RawMapStep::Next(first, second) => {
                        if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                            rec_mut.finish_unboxed_raw_step(Some((first, second)));
                        }
                        return UNDEFINED_BITS;
                    }
                    RawMapStep::Done => {
                        pop_generic_iter_slot(exec, context, slot);
                        return HOLE_BITS;
                    }
                    RawMapStep::NotApplicable => {}
                }
            }
        } else if matches!(stepper, Stepper::Map) {
            match MapIterator::advance_raw_cell(iter_cell) {
                RawMapStep::Next(val_raw, None) => {
                    if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                        rec_mut.finish_unboxed_raw_step(Some((val_raw, None)));
                    }
                    let bits = val_raw.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, TracedValue::clone_from_raw(val_raw));
                    }
                    return bits;
                }
                RawMapStep::Done => {
                    pop_generic_iter_slot(exec, context, slot);
                    return HOLE_BITS;
                }
                RawMapStep::Next(k_raw, Some(v_raw)) => {
                    // `Map` entry yielded as an Array (`for (const e of m)`): record raw step and
                    // materialize the 2-element Array below under safepoint protection.
                    if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                        rec_mut.finish_unboxed_raw_step(Some((k_raw, Some(v_raw))));
                    }
                    let had_bump = exec.bump_start != 0;
                    let _bump_guard = if had_bump {
                        sync_jit_bump(exec, &mut context.heap);
                        Some(T2BumpRefreshGuard::new(exec))
                    } else {
                        None
                    };
                    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
                        return HOLE_BITS;
                    };
                    let _sp_guard = T2SafepointGuard::push(
                        context,
                        ActiveT2Safepoint {
                            opt_cell,
                            ret_pc: exec.safepoint_ret_pc,
                            caller_sp: exec.safepoint_caller_sp,
                            callee_bits: k_raw.to_bits(),
                            this_bits: v_raw.to_bits(),
                            args_ptr: ptr::null(),
                            argc: 0,
                        },
                    );
                    let k = TracedValue::clone_from_raw(k_raw).into_js_value();
                    let v = TracedValue::clone_from_raw(v_raw).into_js_value();
                    let arr = Array::create_array_from_list([k, v], context);
                    return TracedValue::from_js_value(arr.into()).to_bits();
                }
                RawMapStep::NotApplicable => {}
            }
        }
    } else if is_entry_step_mode(mode) {
        return ITER_STEP_DEOPT_BITS;
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return HOLE_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let iter_len = context.vm.frame().iterators.len();
    if slot >= iter_len {
        return HOLE_BITS;
    }

    // Ultra-fast path: `RegExpStringIterator` (e.g. `str.matchAll(re)`) under intact `RegExpExec`
    // protector — zero `{value, done}` object, zero `JsObject` root wrapper, direct match cell.
    if let Some(rec) = context.vm.frame().iterators.get(slot)
        && matches!(rec.stepper(), Some(Stepper::RegExpString))
    {
        let iter_cell = rec.iterator_cell_ptr();
        match RegExp::try_fast_iterator_step_cell(iter_cell, context) {
            crate::builtins::regexp::FastIterStep::Next(cell) => {
                if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                    rec_mut.finish_unboxed_cell_step(Some(cell));
                }
                return cell
                    .to_raw_value()
                    .map_or(UNDEFINED_BITS, RawValue::to_bits);
            }
            crate::builtins::regexp::FastIterStep::Done => {
                pop_generic_iter_slot(exec, context, slot);
                return HOLE_BITS;
            }
            crate::builtins::regexp::FastIterStep::Fallback => {}
        }
    }

    // General path: any other built-in stepper or user-defined `.next()` iterator.
    let stored = if slot + 1 == context.vm.frame().iterators.len() {
        context.vm.frame_mut().iterators.pop()
    } else {
        Some(context.vm.frame_mut().iterators.remove(slot))
    };
    let Some(stored) = stored else {
        return HOLE_BITS;
    };
    let mut iter = stored.into_rooted_with_context(context);

    match iter.step(context) {
        Err(err) => {
            // Spec: abrupt completion from `IteratorStep` does NOT call `IteratorClose`.
            exec.active_generic_iters = exec.active_generic_iters.saturating_sub(1);
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
        Ok(true) => {
            // If user `.next()` invalidated this T2 code, keep the completed record on the frame
            // stack so deopt at `IteratorDone` sees `done = true` cleanly; otherwise pop now.
            // SAFETY: `code_invalidated` points to `OptCode::invalidated` while `exec` is live.
            let invalidated = exec.jcx.code_invalidated != 0
                && unsafe { *(exec.jcx.code_invalidated as *const u8) != 0 };
            if invalidated {
                let iters = &mut context.vm.frame_mut().iterators;
                if slot <= iters.len() {
                    iters.insert(slot, iter.into_stored());
                } else {
                    iters.push(iter.into_stored());
                }
            } else {
                exec.active_generic_iters = exec.active_generic_iters.saturating_sub(1);
            }
            HOLE_BITS
        }
        Ok(false) => match iter.value(context) {
            Err(err) => {
                exec.active_generic_iters = exec.active_generic_iters.saturating_sub(1);
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                UNDEFINED_BITS
            }
            Ok(val) => {
                let iters = &mut context.vm.frame_mut().iterators;
                if slot <= iters.len() {
                    iters.insert(slot, iter.into_stored());
                } else {
                    iters.push(iter.into_stored());
                }
                let traced = TracedValue::from_js_value(val);
                let bits = traced.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, traced);
                }
                bits
            }
        },
    }
}

/// Zero-GC fallback for `IntrinsicOp::StringChar(str, idx)` handling `Static`, `Slice`, `Rope`,
/// and UTF-16 strings whose code unit at `idx` fits in Latin-1 (`<= 0xFF`).
///
/// Returns the canonical immortal 1-byte Latin-1 `StringCell` (`HEAP_STRING_TAG`) or `HOLE_BITS`
/// when `idx` is out of bounds or the code unit is non-Latin-1 (`> 0xFF`), signaling cold deopt.
pub(super) extern "C" fn rt_t2_string_char(jcx: *mut JitContext, str_bits: u64, idx: u64) -> u64 {
    let raw = RawValue::from_bits(str_bits);
    if !raw.is_any_string() {
        return HOLE_BITS;
    }
    let Ok(i) = usize::try_from(idx) else {
        return HOLE_BITS;
    };
    // SAFETY: No GC runs during read-only inspection of the live string argument.
    let byte_opt = unsafe {
        with_raw_js_str(raw, |s| match s.variant() {
            JsStrVariant::Latin1(b) => b.get(i).copied(),
            JsStrVariant::Utf16(u) => u.get(i).copied().and_then(|cu| u8::try_from(cu).ok()),
        })
        .flatten()
    };
    let Some(byte) = byte_opt else {
        return HOLE_BITS;
    };
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    let table_ptr = if exec.jcx.perm_latin1_chars != 0 {
        exec.jcx.perm_latin1_chars as *const u64
    } else if !exec.context.is_null() {
        // SAFETY: `exec.context` points to the live active `Context`; `PermSpace` alloc never GCs.
        let context = unsafe { &mut *exec.context };
        let ptr = context.perm_latin1_char_table();
        exec.jcx.perm_latin1_chars = ptr as usize;
        ptr
    } else {
        return HOLE_BITS;
    };
    // SAFETY: `table_ptr` points to 256 initialized `u64` raw values owned by `Context`.
    let bits = unsafe { *table_ptr.add(usize::from(byte)) };
    if bits != 0 { bits } else { HOLE_BITS }
}

/// Zero-GC lexicographic UTF-16 code-unit comparison for two guarded strings.
/// Returns NaN-boxed `Int32(-1 | 0 | 1)`.
pub(super) extern "C" fn rt_t2_string_cmp(
    _jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    if lhs_bits == rhs_bits {
        return RawValue::from_i32(0).to_bits();
    }
    let lhs = RawValue::from_bits(lhs_bits);
    let rhs = RawValue::from_bits(rhs_bits);
    // SAFETY: No GC runs while comparing two live string operands.
    let ord = unsafe {
        with_raw_js_str(lhs, |ls| with_raw_js_str(rhs, |rs| ls.cmp(&rs)))
            .flatten()
            .unwrap_or(core::cmp::Ordering::Equal)
    };
    let code = match ord {
        core::cmp::Ordering::Less => -1i32,
        core::cmp::Ordering::Equal => 0i32,
        core::cmp::Ordering::Greater => 1i32,
    };
    RawValue::from_i32(code).to_bits()
}

/// Zero-GC `parseFloat(arg)` fast path for string and numeric operands.
/// Returns NaN-boxed `Int32`/`Float64`, or `HOLE_BITS` for non-string/non-numeric arguments so
/// the caller deoptimizes to full `ToString(arg)` coercion.
pub(super) extern "C" fn rt_t2_parse_float(_jcx: *mut JitContext, arg_bits: u64) -> u64 {
    let raw = RawValue::from_bits(arg_bits);
    match raw.tag() {
        ValueTag::Int32 => arg_bits,
        ValueTag::Float64 => {
            if let Some(f) = raw.as_f64()
                && f == 0.0
                && f.is_sign_negative()
            {
                return RawValue::from_i32(0).to_bits();
            }
            arg_bits
        }
        ValueTag::HeapString | ValueTag::String => {
            // SAFETY: No GC runs while parsing bytes directly out of the live string operand.
            let f = unsafe {
                with_raw_js_str(raw, crate::builtins::number::parse_float_js_str)
                    .unwrap_or(f64::NAN)
            };
            #[allow(clippy::cast_possible_truncation)]
            let as_i32 = f as i32;
            if f.is_finite() && f64::from(as_i32) == f && !(f == 0.0 && f.is_sign_negative()) {
                RawValue::from_i32(as_i32).to_bits()
            } else {
                RawValue::from_f64(f).to_bits()
            }
        }
        _ => HOLE_BITS,
    }
}

/// Zero-GC `Number(arg)` fast path for primitives and strings.
/// Returns NaN-boxed `Int32`/`Float64`, or `HOLE_BITS` for objects/symbols/bigints so the caller
/// deoptimizes to full `ToNumeric` / `ToPrimitive` coercion.
pub(super) extern "C" fn rt_t2_to_number(_jcx: *mut JitContext, arg_bits: u64) -> u64 {
    let raw = RawValue::from_bits(arg_bits);
    match raw.tag() {
        ValueTag::Int32 | ValueTag::Float64 => arg_bits,
        ValueTag::Bool => RawValue::from_i32(i32::from(raw.as_bool() == Some(true))).to_bits(),
        ValueTag::Null => RawValue::from_i32(0).to_bits(),
        ValueTag::Undefined => RawValue::from_f64(f64::NAN).to_bits(),
        ValueTag::HeapString | ValueTag::String => {
            // SAFETY: No GC runs while parsing bytes directly out of the live string operand.
            let f = unsafe { with_raw_js_str(raw, |s| s.to_number()).unwrap_or(f64::NAN) };
            #[allow(clippy::cast_possible_truncation)]
            let as_i32 = f as i32;
            if f.is_finite() && f64::from(as_i32) == f && !(f == 0.0 && f.is_sign_negative()) {
                RawValue::from_i32(as_i32).to_bits()
            } else {
                RawValue::from_f64(f).to_bits()
            }
        }
        _ => HOLE_BITS,
    }
}

/// Zero-GC JS `typeof` helper returning a static canonical `JsString` (`STRING_TAG`).
/// Never allocates, never triggers GC, and never throws.
pub(super) extern "C" fn rt_t2_typeof(_jcx: *mut JitContext, val_bits: u64) -> u64 {
    let raw = RawValue::from_bits(val_bits);
    let s = match raw.tag() {
        ValueTag::Int32 | ValueTag::Float64 => crate::js_string!("number"),
        ValueTag::String | ValueTag::HeapString => crate::js_string!("string"),
        ValueTag::Bool => crate::js_string!("boolean"),
        ValueTag::Symbol => crate::js_string!("symbol"),
        ValueTag::Null => crate::js_string!("object"),
        ValueTag::Undefined | ValueTag::Hole => crate::js_string!("undefined"),
        ValueTag::BigInt => crate::js_string!("bigint"),
        ValueTag::Object => {
            if let Some(cell) = boa_heap::cell_ptr_from_raw_value(raw) {
                let obj = cell_to_js_object::<ErasedObjectData>(cell);
                #[cfg(feature = "annex-b")]
                if obj.is::<crate::builtins::is_html_dda::IsHTMLDDA>() {
                    return crate::value::inner::pack_string_leaf(crate::js_string!("undefined"))
                        .to_bits();
                }
                if obj.is_callable() {
                    crate::js_string!("function")
                } else {
                    crate::js_string!("object")
                }
            } else {
                crate::js_string!("object")
            }
        }
    };
    crate::value::inner::pack_string_leaf(s).to_bits()
}

/// Safepoint-protected JS `lhs in rhs` operator with a zero-GC prototype-chain fast path for
/// ordinary objects and string/int32 keys.
pub(super) extern "C" fn rt_t2_in(jcx: *mut JitContext, lhs_bits: u64, rhs_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);

    // Zero-GC fast path: ordinary object prototype chain + string or non-negative int32 key.
    if let Some(rhs_cell) = boa_heap::cell_ptr_from_raw_value(rhs_raw) {
        let fast_key = if let Some(idx_i32) = lhs_raw.as_i32()
            && let Ok(idx) = u32::try_from(idx_i32)
        {
            Some(crate::property::PropertyKey::from(idx))
        } else if matches!(lhs_raw.tag(), ValueTag::String | ValueTag::HeapString) {
            TracedValue::clone_from_raw(lhs_raw)
                .into_js_value()
                .as_string()
                .map(crate::property::PropertyKey::from)
        } else {
            None
        };
        if let Some(pkey) = fast_key {
            if matches!(pkey, crate::property::PropertyKey::String(_)) {
                let mut cur = Some(rhs_cell);
                let mut hops = 0u32;
                let mut resolved = None;
                while let Some(cell) = cur {
                    if hops >= 16 || !crate::object::cell::cell_is_ordinary(cell) {
                        break;
                    }
                    let shape = crate::object::cell::cell_shape(cell);
                    if shape.lookup_slot(&pkey).is_some() {
                        resolved = Some(true);
                        break;
                    }
                    cur = shape.prototype_ptr();
                    if cur.is_none() {
                        resolved = Some(false);
                        break;
                    }
                    hops += 1;
                }
                if let Some(hit) = resolved {
                    return if hit {
                        RawValue::TRUE.to_bits()
                    } else {
                        RawValue::FALSE.to_bits()
                    };
                }
            }
            let mut cur = Some(cell_to_js_object::<ErasedObjectData>(rhs_cell));
            let mut hops = 0u32;
            let mut resolved = None;
            while let Some(obj) = cur {
                if hops >= 16 || !ptr::eq(obj.vtable(), &ORDINARY_INTERNAL_METHODS) {
                    break;
                }
                let found = obj.borrow().properties().contains_key(&pkey);
                if found {
                    resolved = Some(true);
                    break;
                }
                cur = obj.prototype();
                if cur.is_none() {
                    resolved = Some(false);
                    break;
                }
                hops += 1;
            }
            if let Some(hit) = resolved {
                return if hit {
                    RawValue::TRUE.to_bits()
                } else {
                    RawValue::FALSE.to_bits()
                };
            }
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: lhs_bits,
            this_bits: rhs_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let lhs_val = TracedValue::clone_from_raw(lhs_raw).into_js_value();
    let rhs_val = TracedValue::clone_from_raw(rhs_raw).into_js_value();
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    let res = (|| -> crate::JsResult<bool> {
        let Some(rhs_obj) = rhs_val.as_object() else {
            return Err(JsNativeError::typ()
                .with_message(format!(
                    "right-hand side of 'in' should be an object, got `{}`",
                    rhs_val.type_of()
                ))
                .into());
        };
        let key = lhs_val.to_property_key(context)?;
        rhs_obj.has_property(key, context)
    })();
    match res {
        Ok(true) => RawValue::TRUE.to_bits(),
        Ok(false) => RawValue::FALSE.to_bits(),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Safepoint-protected JS `lhs instanceof rhs` operator.
pub(super) extern "C" fn rt_t2_instance_of(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: lhs_bits,
            this_bits: rhs_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let lhs_val = TracedValue::clone_from_raw(RawValue::from_bits(lhs_bits)).into_js_value();
    let rhs_val = TracedValue::clone_from_raw(RawValue::from_bits(rhs_bits)).into_js_value();
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    match lhs_val.instance_of(&rhs_val, context) {
        Ok(true) => RawValue::TRUE.to_bits(),
        Ok(false) => RawValue::FALSE.to_bits(),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

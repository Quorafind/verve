//! String concatenation, append, char lookup, and comparison T2 runtime helpers.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::{self, NonNull};

use boa_heap::{CellPtr, RawValue, ValueTag, align_up};
use boa_jit_abi::{
    Bump, CELL_ALIGN, HOLE_BITS, JitContext, STRING_CELL_DATA_OFFSET, UNDEFINED_BITS,
};
use boa_string::{JsStr, JsStrVariant, JsString, StaticJsStrings};

use boa_core::Context;
use boa_core::builtins::number::format_i32_bytes;
use boa_core::heap::TracedValue;
use boa_core::object::string_cell::{
    MAX_HEAP_STRING_BYTES, alloc_latin1_string_cell_in, raw_string_len, raw_to_js_string,
    string_cell_as_latin1, try_bump_alloc_latin1_string_cell,
    try_bump_write_latin1_string_cell_direct, with_raw_js_str,
};
use boa_core::value::JsValue;

use super::unpack_exec;
use crate::opt::runtime::{
    ActiveT2Safepoint, T2BumpRefreshGuard, T2ExecCtx, T2SafepointGuard, is_external_rc_bits,
    pin_rc_return, sync_jit_bump, t2_raw_to_js_value,
};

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
    context: &mut Context,
    bytes_len: usize,
    write: impl FnOnce(&mut [u8]),
) -> Option<u64> {
    if bytes_len == 0 {
        return Some(
            boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits(),
        );
    }
    if bytes_len == 1 {
        let mut single = [0u8; 1];
        write(&mut single);
        return Some(
            boa_core::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(single[0]))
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
pub(in crate::opt) extern "C" fn rt_direct_add_generic(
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
                            boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING)
                                .to_bits(),
                        );
                    }
                    if total == 1 {
                        let b = if lb.len() == 1 { lb[0] } else { rb[0] };
                        return Some(
                            boa_core::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(
                                b,
                            ))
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
pub(in crate::opt) extern "C" fn rt_direct_concat_slice(
    jcx: *mut JitContext,
    raws_ptr: *const u64,
    count: usize,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    if count == 0 {
        return boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();
    }
    // SAFETY: Caller packed `count` valid `u64` raw values onto its stack slot.
    let raws = unsafe { core::slice::from_raw_parts(raws_ptr, count) };
    let mut stack_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
    if let (Some(written), true) = pack_latin1_parts(raws, &mut stack_buf) {
        // SAFETY: `pack_latin1_parts` initialized `stack_buf[..written]`.
        let slice =
            unsafe { core::slice::from_raw_parts(stack_buf.as_ptr().cast::<u8>(), written) };
        if written == 0 {
            return boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING)
                .to_bits();
        }
        if written == 1 {
            return boa_core::value::inner::pack_string_leaf(StaticJsStrings::latin1_char(
                slice[0],
            ))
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
pub(in crate::opt) extern "C" fn rt_t2_add_generic(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
pub(in crate::opt) extern "C" fn rt_t2_concat_slice(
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
pub(in crate::opt) extern "C" fn rt_t2_add_chain(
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
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    if count == 0 {
        return boa_core::value::inner::pack_string_leaf(StaticJsStrings::EMPTY_STRING).to_bits();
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
        // When appending short Latin-1 tail parts onto an already-long external `JsString`/rope,
        // keep O(1) lazy rope concatenation instead of flattening and copying `raws[0]` each step.
        if count >= 2 {
            let head_raw = RawValue::from_bits(raws[0]);
            if head_raw.tag() == ValueTag::String
                && raw_string_len(head_raw).is_some_and(|l| l >= MAX_HEAP_STRING_BYTES)
            {
                let mut tail_buf = [MaybeUninit::<u8>::uninit(); MAX_HEAP_STRING_BYTES];
                if let (Some(tail_len), true) = pack_latin1_parts(&raws[1..], &mut tail_buf)
                    && let Some(lhs) = raw_to_js_string(head_raw)
                {
                    if tail_len == 0 {
                        return raws[0];
                    }
                    // SAFETY: `pack_latin1_parts` initialized `tail_buf[..tail_len]`.
                    let tail_bytes = unsafe {
                        core::slice::from_raw_parts(tail_buf.as_ptr().cast::<u8>(), tail_len)
                    };
                    let result =
                        JsString::concat_lazy(&lhs, &JsString::from(JsStr::latin1(tail_bytes)));
                    let traced = TracedValue::from_string(result);
                    let bits = traced.to_bits();
                    pin_rc_return(exec, context, traced);
                    return bits;
                }
            }
        }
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
pub(in crate::opt) extern "C" fn rt_t2_string_append_owned(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
                    let out = boa_core::value::inner::pack_string_leaf(same).to_bits();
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
pub(in crate::opt) extern "C" fn rt_t2_string_append_chain(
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
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
                Ok(same) => return boa_core::value::inner::pack_string_leaf(same).to_bits(),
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

/// Zero-GC fallback for `IntrinsicOp::StringChar(str, idx)` handling `Static`, `Slice`, `Rope`,
/// and UTF-16 strings whose code unit at `idx` fits in Latin-1 (`<= 0xFF`).
///
/// Returns the canonical immortal 1-byte Latin-1 `StringCell` (`HEAP_STRING_TAG`) or `HOLE_BITS`
/// when `idx` is out of bounds or the code unit is non-Latin-1 (`> 0xFF`), signaling cold deopt.
pub(in crate::opt) extern "C" fn rt_t2_string_char(
    jcx: *mut JitContext,
    str_bits: u64,
    idx: u64,
) -> u64 {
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
pub(in crate::opt) extern "C" fn rt_t2_string_cmp(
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

/// Zero-safepoint direct fast path for hot `String.prototype.{startsWith, endsWith, slice}` calls
/// invoked through `rt_t2_call_generic`, operating directly on `HeapString`/`JsString` slices
/// without `JsObject::call`, `RawGlobalSlot`, or `HeapString -> JsString` copies.
pub(in crate::opt) fn try_direct_string_builtin(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    callee_bits: u64,
    this_bits: u64,
    args_slice: &[u64],
) -> Option<u64> {
    let this_raw = RawValue::from_bits(this_bits);
    if !this_raw.is_any_string() {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    let fp = boa_core::object::cell::cell_try_downcast_ref::<
        boa_core::native_function::NativeFunctionObject,
    >(callee_cell)?
    .f
    .as_fn_ptr()?;
    let fast_fns = boa_core::builtins::hooks::hooks().fast_builtin_fns;

    if fast_fns
        .string_starts_with
        .is_some_and(|f| ptr::fn_addr_eq(fp, f))
    {
        return direct_string_starts_or_ends_with(this_raw, args_slice, true);
    }
    if fast_fns
        .string_ends_with
        .is_some_and(|f| ptr::fn_addr_eq(fp, f))
    {
        return direct_string_starts_or_ends_with(this_raw, args_slice, false);
    }
    if fast_fns
        .string_slice
        .is_some_and(|f| ptr::fn_addr_eq(fp, f))
    {
        return direct_string_slice(exec, context, this_raw, args_slice);
    }
    if fast_fns
        .string_index_of
        .is_some_and(|f| ptr::fn_addr_eq(fp, f))
    {
        return direct_string_index_of(this_raw, args_slice)
            .map(|idx| RawValue::from_i32(idx).to_bits());
    }
    if fast_fns
        .string_includes
        .is_some_and(|f| ptr::fn_addr_eq(fp, f))
    {
        return direct_string_index_of(this_raw, args_slice)
            .map(|idx| RawValue::from_bool(idx >= 0).to_bits());
    }
    None
}

/// Fast single-pass Latin-1 byte view over a live `HeapString` (`StringCell`) or external
/// `JsString` without refcount traffic. Returns `None` for UTF-16 or non-string values.
///
/// # Safety
/// Caller guarantees `raw` is live and no GC runs while the returned slice is used.
#[inline]
unsafe fn with_raw_latin1_bytes<R>(raw: RawValue, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    match raw.tag() {
        ValueTag::HeapString => {
            let cell = boa_heap::heap_string_ptr_from_raw_value(raw)?;
            // SAFETY: Caller upholds liveness and no-GC for the duration of `f`.
            let bytes = unsafe { string_cell_as_latin1(cell)? };
            Some(f(bytes))
        }
        ValueTag::String => {
            // SAFETY: Caller upholds liveness and no-GC for the duration of `f`.
            unsafe {
                with_raw_js_str(raw, |s| match s.variant() {
                    JsStrVariant::Latin1(bytes) => Some(f(bytes)),
                    JsStrVariant::Utf16(_) => None,
                })
                .flatten()
            }
        }
        _ => None,
    }
}

#[inline]
fn direct_string_starts_or_ends_with(
    this_raw: RawValue,
    args_slice: &[u64],
    is_starts: bool,
) -> Option<u64> {
    let arg0_raw = RawValue::from_bits(*args_slice.first()?);
    if !arg0_raw.is_any_string() {
        return None;
    }
    let pos_arg = match args_slice.get(1).copied().map(RawValue::from_bits) {
        None => None,
        Some(v) if v == RawValue::UNDEFINED => None,
        Some(v) => Some(v.as_i32()?),
    };
    // Fast single-pass Latin-1/Latin-1 slice match (covers ~99% of calls).
    // SAFETY: No GC runs during read-only inspection of live string operands.
    if let Some(matched) = unsafe {
        with_raw_latin1_bytes(this_raw, |hb| {
            with_raw_latin1_bytes(arg0_raw, |nb| {
                let (len, nlen) = (hb.len(), nb.len());
                if is_starts {
                    let start = pos_arg.map_or(0usize, |p| p.max(0) as usize).min(len);
                    start
                        .checked_add(nlen)
                        .is_some_and(|end| end <= len && &hb[start..end] == nb)
                } else {
                    let end = pos_arg.map_or(len, |p| p.max(0) as usize).min(len);
                    end.checked_sub(nlen)
                        .is_some_and(|start| &hb[start..end] == nb)
                }
            })
        })
        .flatten()
    } {
        return Some(RawValue::from_bool(matched).to_bits());
    }
    // Generic fallback for UTF-16 operands.
    // SAFETY: No GC runs during read-only inspection of live string operands.
    let matched = unsafe {
        with_raw_js_str(this_raw, |hay| {
            with_raw_js_str(arg0_raw, |needle| {
                let (len, nlen) = (hay.len(), needle.len());
                if is_starts {
                    let start = pos_arg.map_or(0usize, |p| p.max(0) as usize).min(len);
                    start
                        .checked_add(nlen)
                        .is_some_and(|end| end <= len && hay.get_expect(start..end) == needle)
                } else {
                    let end = pos_arg.map_or(len, |p| p.max(0) as usize).min(len);
                    end.checked_sub(nlen)
                        .is_some_and(|start| hay.get_expect(start..end) == needle)
                }
            })
        })
        .flatten()?
    };
    Some(RawValue::from_bool(matched).to_bits())
}

#[inline]
fn clamp_slice_index(idx: i32, len: usize) -> usize {
    if idx < 0 {
        (len as i64 + i64::from(idx)).max(0) as usize
    } else {
        (idx as usize).min(len)
    }
}

#[inline]
fn direct_string_slice(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    this_raw: RawValue,
    args_slice: &[u64],
) -> Option<u64> {
    let start_arg = match args_slice.first().copied().map(RawValue::from_bits) {
        None => None,
        Some(v) if v == RawValue::UNDEFINED => None,
        Some(v) => Some(v.as_i32()?),
    };
    let end_arg = match args_slice.get(1).copied().map(RawValue::from_bits) {
        None => None,
        Some(v) if v == RawValue::UNDEFINED => None,
        Some(v) => Some(v.as_i32()?),
    };
    // Single-pass Latin-1 decode + direct TLAB bump allocation (0 extra passes, 0 stack copies).
    // SAFETY: No GC runs inside the TLAB fast path; cold overflow copies bytes to stack first.
    let plan: Option<Result<u64, (usize, usize)>> = unsafe {
        with_raw_latin1_bytes(this_raw, |bytes| {
            let len = bytes.len();
            let start = start_arg.map_or(0, |i| clamp_slice_index(i, len));
            let end = end_arg.map_or(len, |i| clamp_slice_index(i, len));
            if start >= end {
                return Some(Ok(boa_core::value::inner::pack_string_leaf(
                    StaticJsStrings::EMPTY_STRING,
                )
                .to_bits()));
            }
            let slice_len = end - start;
            if start == 0 && slice_len == len {
                let bits = this_raw.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, TracedValue::clone_from_raw(this_raw));
                }
                return Some(Ok(bits));
            }
            if slice_len == 1 {
                let perm = exec.jcx.perm_latin1_chars as *const RawValue;
                if !perm.is_null() {
                    // SAFETY: `perm_latin1_chars` points to the realm's immortal 256-entry Latin-1 table.
                    return Some(Ok((*perm.add(usize::from(bytes[start]))).to_bits()));
                }
                return Some(Ok(boa_core::value::inner::pack_string_leaf(
                    StaticJsStrings::latin1_char(bytes[start]),
                )
                .to_bits()));
            }
            if slice_len > MAX_HEAP_STRING_BYTES {
                return None;
            }
            if let Some(raw) =
                try_bump_alloc_latin1_string_cell(&mut exec.jcx.bump, slice_len, |dst| {
                    dst.copy_from_slice(&bytes[start..end]);
                })
            {
                return Some(Ok(raw.to_bits()));
            }
            Some(Err((start, end)))
        })
        .flatten()
    };
    match plan? {
        Ok(bits) => Some(bits),
        Err((start, end)) => finish_latin1_heap_string(exec, context, end - start, |dst| {
            // SAFETY: `finish_latin1_heap_string` invokes `write` before any bump sync or GC.
            let _ = unsafe {
                with_raw_latin1_bytes(this_raw, |bytes| {
                    dst.copy_from_slice(&bytes[start..end]);
                })
            };
        }),
    }
}

/// Cold safepoint fallback for dedicated `String.prototype.{startsWith, endsWith, slice}` helpers.
#[cold]
fn string_builtin_fallback(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    fp: boa_core::native_function::NativeFunctionPointer,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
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
    let args_raw = [arg0_bits, arg1_bits];
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: UNDEFINED_BITS,
            this_bits,
            args_ptr: args_raw.as_ptr(),
            argc: 2,
        },
    );
    let this_val = t2_raw_to_js_value(context, this_bits);
    let a0 = t2_raw_to_js_value(context, arg0_bits);
    let a1 = t2_raw_to_js_value(context, arg1_bits);
    match fp(&this_val, &[a0, a1], context) {
        Ok(val) => {
            if let Some(s) = val.as_string()
                && s.len() <= MAX_HEAP_STRING_BYTES
                && let JsStrVariant::Latin1(bytes) = s.as_str().variant()
            {
                let cell = alloc_latin1_string_cell_in(bytes.len(), &mut context.heap, |dst| {
                    dst.copy_from_slice(bytes);
                });
                if let Some(raw) = cell.to_heap_string_raw_value() {
                    return raw.to_bits();
                }
            }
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

/// Dedicated zero-safepoint T2 helper for monomorphic `String.prototype.startsWith(s[, pos])`.
pub(in crate::opt) extern "C" fn rt_t2_string_starts_with(
    jcx: *mut JitContext,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
    let this_raw = RawValue::from_bits(this_bits);
    let args = [arg0_bits, arg1_bits];
    if this_raw.is_any_string()
        && let Some(bits) = direct_string_starts_or_ends_with(this_raw, &args, true)
    {
        return bits;
    }
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .string_starts_with
    else {
        return UNDEFINED_BITS;
    };
    string_builtin_fallback(exec, context, fp, this_bits, arg0_bits, arg1_bits)
}

/// Dedicated zero-safepoint T2 helper for monomorphic `String.prototype.endsWith(s[, pos])`.
pub(in crate::opt) extern "C" fn rt_t2_string_ends_with(
    jcx: *mut JitContext,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
    let this_raw = RawValue::from_bits(this_bits);
    let args = [arg0_bits, arg1_bits];
    if this_raw.is_any_string()
        && let Some(bits) = direct_string_starts_or_ends_with(this_raw, &args, false)
    {
        return bits;
    }
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .string_ends_with
    else {
        return UNDEFINED_BITS;
    };
    string_builtin_fallback(exec, context, fp, this_bits, arg0_bits, arg1_bits)
}

#[inline]
fn find_latin1_subslice(hay: &[u8], needle: &[u8], start: usize) -> i32 {
    let nlen = needle.len();
    if nlen == 0 {
        return i32::try_from(start).unwrap_or(-1);
    }
    if nlen == 1 {
        let b = needle[0];
        return hay[start..]
            .iter()
            .position(|&c| c == b)
            .and_then(|off| i32::try_from(start + off).ok())
            .unwrap_or(-1);
    }
    let Some(max_start) = hay.len().checked_sub(nlen) else {
        return -1;
    };
    let first = needle[0];
    let last = needle[nlen - 1];
    let mid = &needle[1..nlen - 1];
    let mut i = start;
    while i <= max_start {
        let Some(off) = hay[i..=max_start].iter().position(|&c| c == first) else {
            return -1;
        };
        let pos = i + off;
        if hay[pos + nlen - 1] == last && &hay[pos + 1..pos + nlen - 1] == mid {
            return i32::try_from(pos).unwrap_or(-1);
        }
        i = pos + 1;
    }
    -1
}

#[inline]
fn direct_string_index_of(this_raw: RawValue, args_slice: &[u64]) -> Option<i32> {
    let arg0_raw = RawValue::from_bits(*args_slice.first()?);
    if !arg0_raw.is_any_string() {
        return None;
    }
    let pos_arg = match args_slice.get(1).copied().map(RawValue::from_bits) {
        None => 0usize,
        Some(v) if v == RawValue::UNDEFINED => 0usize,
        Some(v) => v.as_i32()?.max(0) as usize,
    };
    // Fast single-pass Latin-1/Latin-1 search (covers ~99% of calls).
    // SAFETY: No GC runs during read-only inspection of live string operands.
    if let Some(idx) = unsafe {
        with_raw_latin1_bytes(this_raw, |hb| {
            with_raw_latin1_bytes(arg0_raw, |nb| {
                if hb.len() > i32::MAX as usize {
                    return None;
                }
                let start = pos_arg.min(hb.len());
                Some(find_latin1_subslice(hb, nb, start))
            })
            .flatten()
        })
        .flatten()
    } {
        return Some(idx);
    }
    // Generic fallback for UTF-16 operands.
    // SAFETY: No GC runs during read-only inspection of live string operands.
    unsafe {
        with_raw_js_str(this_raw, |hay| {
            with_raw_js_str(arg0_raw, |needle| {
                if hay.len() > i32::MAX as usize {
                    return None;
                }
                let start = pos_arg.min(hay.len());
                Some(
                    hay.index_of(needle, start)
                        .and_then(|i| i32::try_from(i).ok())
                        .unwrap_or(-1),
                )
            })
            .flatten()
        })
        .flatten()
    }
}

/// Dedicated zero-safepoint T2 helper for monomorphic `String.prototype.indexOf(s[, pos])`.
pub(in crate::opt) extern "C" fn rt_t2_string_index_of(
    jcx: *mut JitContext,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
    let this_raw = RawValue::from_bits(this_bits);
    let args = [arg0_bits, arg1_bits];
    if this_raw.is_any_string()
        && let Some(idx) = direct_string_index_of(this_raw, &args)
    {
        return RawValue::from_i32(idx).to_bits();
    }
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .string_index_of
    else {
        return UNDEFINED_BITS;
    };
    string_builtin_fallback(exec, context, fp, this_bits, arg0_bits, arg1_bits)
}

/// Dedicated zero-safepoint T2 helper for monomorphic `String.prototype.includes(s[, pos])`.
pub(in crate::opt) extern "C" fn rt_t2_string_includes(
    jcx: *mut JitContext,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
    let this_raw = RawValue::from_bits(this_bits);
    let args = [arg0_bits, arg1_bits];
    if this_raw.is_any_string()
        && let Some(idx) = direct_string_index_of(this_raw, &args)
    {
        return RawValue::from_bool(idx >= 0).to_bits();
    }
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .string_includes
    else {
        return UNDEFINED_BITS;
    };
    string_builtin_fallback(exec, context, fp, this_bits, arg0_bits, arg1_bits)
}

/// Dedicated TLAB-backed T2 helper for monomorphic `String.prototype.slice(start[, end])`.
pub(in crate::opt) extern "C" fn rt_t2_string_slice(
    jcx: *mut JitContext,
    this_bits: u64,
    arg0_bits: u64,
    arg1_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let this_raw = RawValue::from_bits(this_bits);
    let args = [arg0_bits, arg1_bits];
    if this_raw.is_any_string()
        && let Some(bits) = direct_string_slice(exec, context, this_raw, &args)
    {
        return bits;
    }
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .string_slice
    else {
        return UNDEFINED_BITS;
    };
    string_builtin_fallback(exec, context, fp, this_bits, arg0_bits, arg1_bits)
}

//! Iterator, RegExp, equality, `typeof`, `in`, `instanceof`, and numeric T2 runtime helpers.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::ManuallyDrop;
use std::ptr::{self, NonNull};

use boa_heap::{CellPtr, RawValue, ValueTag};
use boa_jit_abi::{HOLE_BITS, JitContext, NULL_BITS, OTHER_TAG, UNDEFINED_BITS};
use boa_string::JsString;

use boa_core::Context;
use boa_core::builtins::iterable::{Stepper, entry_destructuring_is_unobservable};
use boa_core::builtins::map::map_iterator::{MapIterator, RawMapStep};
use boa_core::builtins::regexp::FastExecRawMatch;
use boa_core::builtins::{Array, RegExp};
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::object::internal_methods::ORDINARY_INTERNAL_METHODS;
use boa_core::object::protectors::ProtectorKind;
use boa_core::object::string_cell::{raw_strings_equal, with_raw_js_str};
use boa_core::object::{ErasedObjectData, cell_to_js_object};

use super::unpack_exec;
use crate::opt::runtime::{
    ActiveT2Safepoint, T2BumpRefreshGuard, T2ExecCtx, T2SafepointGuard, is_external_rc_bits,
    pin_rc_return, sync_jit_bump, t2_raw_to_js_value,
};

/// Safepoint-protected allocation-free `RegExp.prototype.exec` for sites whose result is only
/// compared against `null` / tested for truthiness: returns `TRUE_BITS` on match or `NULL_BITS`.
pub(in crate::opt) extern "C" fn rt_t2_regexp_exec_bool(
    jcx: *mut JitContext,
    rx_bits: u64,
    arg_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (_, context) = unsafe { unpack_exec(jcx) };

    // Fast path: zero GC, zero `T2SafepointGuard`, zero `sync_jit_bump`, zero `RawGlobalSlot`,
    // zero `HeapString` copy when `rx` is an unmodified template `RegExp` on `boa_regex` R2 JIT.
    let arg_raw = RawValue::from_bits(arg_bits);
    if arg_raw.is_any_string()
        && let Some(rx_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits))
        && let Some(matched) = RegExp::try_exec_bool_raw_fast(rx_cell, arg_raw, context)
    {
        return if matched {
            RawValue::TRUE.to_bits()
        } else {
            NULL_BITS
        };
    }

    rt_t2_regexp_exec_bool_slow(jcx, rx_bits, arg_bits)
}

#[cold]
#[inline(never)]
fn rt_t2_regexp_exec_bool_slow(jcx: *mut JitContext, rx_bits: u64, arg_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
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

/// Safepoint-protected `RegExp.prototype.exec(str)` fast path using zero-safepoint TLAB batch bump
/// allocation for Latin-1 matches, falling back to `build_match_cell_from_raw` on TLAB miss/UTF-16
/// and to `RegExpBuiltin::exec` for non-fast receivers/patterns.
pub(in crate::opt) extern "C" fn rt_t2_regexp_exec(
    jcx: *mut JitContext,
    rx_bits: u64,
    arg_bits: u64,
    flags_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let arg_raw = RawValue::from_bits(arg_bits);
    let skip_group0 = (flags_bits & 1) != 0;
    let mut caps = [None; 16];
    let matched = if arg_raw.is_any_string()
        && let Some(rx_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits))
    {
        match RegExp::try_exec_raw_fast_match(rx_cell, arg_raw, context, &mut caps) {
            FastExecRawMatch::NoMatch => return NULL_BITS,
            FastExecRawMatch::Matched {
                start,
                end,
                cap_count,
            } => {
                if let Some(arr_cell) = RegExp::try_bump_match_cell_from_raw(
                    arg_raw,
                    start,
                    end,
                    &caps[..cap_count],
                    skip_group0,
                    context,
                    &mut exec.jcx.bump,
                ) {
                    return arr_cell
                        .to_raw_value()
                        .map_or(UNDEFINED_BITS, RawValue::to_bits);
                }
                Some((start, end, cap_count))
            }
            FastExecRawMatch::Fallback => None,
        }
    } else {
        None
    };

    rt_t2_regexp_exec_slow(jcx, rx_bits, arg_bits, matched, &caps)
}

#[cold]
#[inline(never)]
fn rt_t2_regexp_exec_slow(
    jcx: *mut JitContext,
    rx_bits: u64,
    arg_bits: u64,
    matched: Option<(usize, usize, usize)>,
    caps: &[Option<(usize, usize)>; 16],
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let arg_raw = RawValue::from_bits(arg_bits);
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

    if let Some((start, end, cap_count)) = matched {
        return RegExp::build_match_cell_from_raw(arg_raw, start, end, &caps[..cap_count], context)
            .and_then(|c| c.to_raw_value())
            .map_or(UNDEFINED_BITS, RawValue::to_bits);
    }

    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .regexp_exec
    else {
        return UNDEFINED_BITS;
    };
    let this_val = t2_raw_to_js_value(context, rx_bits);
    let arg_val = t2_raw_to_js_value(context, arg_bits);
    match fp(&this_val, &[arg_val], context) {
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

/// Safepoint-protected `RegExp.prototype.test(str)` fast path: when `ProtectorKind::RegExpExec` is
/// intact and `rx` is an unmodified template `RegExp` on R2 JIT, executes zero-allocation range
/// matching directly over borrowed string bytes without `sync_jit_bump` or `T2SafepointGuard`.
pub(in crate::opt) extern "C" fn rt_t2_regexp_test(
    jcx: *mut JitContext,
    rx_bits: u64,
    arg_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (_, context) = unsafe { unpack_exec(jcx) };
    let arg_raw = RawValue::from_bits(arg_bits);
    if context.protectors().is_intact(ProtectorKind::RegExpExec)
        && arg_raw.is_any_string()
        && let Some(rx_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits))
        && let Some(matched) = RegExp::try_exec_bool_raw_fast(rx_cell, arg_raw, context)
    {
        return RawValue::from_bool(matched).to_bits();
    }

    rt_t2_regexp_test_slow(jcx, rx_bits, arg_bits)
}

#[cold]
#[inline(never)]
fn rt_t2_regexp_test_slow(jcx: *mut JitContext, rx_bits: u64, arg_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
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
    let Some(fp) = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .regexp_test
    else {
        return UNDEFINED_BITS;
    };
    let this_val = t2_raw_to_js_value(context, rx_bits);
    let arg_val = t2_raw_to_js_value(context, arg_bits);
    match fp(&this_val, &[arg_val], context) {
        Ok(val) => RawValue::from_bool(val.to_boolean()).to_bits(),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Allocation-free strict equality (`===`) supporting strings, `HeapString`s, and all JS values.
/// Never triggers GC and never throws.
pub(in crate::opt) extern "C" fn rt_t2_strict_eq(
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
                boa_core::value::inner::clone_bigint_leaf(lhs)
                    == boa_core::value::inner::clone_bigint_leaf(rhs)
            }
            _ => false,
        }
    };
    RawValue::from_bool(eq).to_bits()
}

/// Safepoint-protected synchronous `GetIterator(src)` for non-array `for-of` loops in T2.
///
/// Pushes the resulting `StoredIteratorRecord` onto the active VM frame's GC-traced `iterators`
/// stack and returns a negative `Int32` sentinel `-(slot + 1)` so array loops (`>= 0`) and
/// generic synchronous iterators (`< 0`) share the same virtual `idx` slot.
pub(in crate::opt) extern "C" fn rt_t2_get_sync_iter(jcx: *mut JitContext, src_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    // Inside a native T2-to-T2 trampoline call, avoid attaching generic iterators to the outer
    // VM frame; deopt cleanly right before `GetIterator` so the child frame owns its own iterator.
    if !exec.native_sp_head.is_null() {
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
    let rec = match src.get_iterator(boa_core::builtins::iterable::IteratorHint::Sync, context) {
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
pub(in crate::opt) const ITER_STEP_MODE_NORMAL: i32 = 0;
/// `RuntimeFn::IterStep` mode: yielded value register is dead (skip allocating match arrays).
pub(in crate::opt) const ITER_STEP_MODE_DISCARD: i32 = 1;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with dead `k`, returning `v`.
pub(in crate::opt) const ITER_STEP_MODE_ENTRY_VALUE: i32 = 2;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with dead `v`, returning `k`.
pub(in crate::opt) const ITER_STEP_MODE_ENTRY_KEY: i32 = 3;
/// `RuntimeFn::IterStep` mode: `for (const [k, v] of expr)` with both `k` and `v` live,
/// returning `k` and stashing `v` into `T2ExecCtx::iter_entry_val`.
pub(in crate::opt) const ITER_STEP_MODE_ENTRY_BOTH: i32 = 4;
/// `RuntimeFn::IterStep` mode: reads and clears `T2ExecCtx::iter_entry_val` right after
/// `ITER_STEP_MODE_ENTRY_BOTH`.
pub(in crate::opt) const ITER_STEP_MODE_TAKE_VAL: i32 = 5;
/// Internal sentinel returned by `rt_t2_iter_step` (never escapes to JS) instructing T2 to
/// deoptimize back to `IteratorNext` without advancing the iterator.
pub(in crate::opt) const ITER_STEP_DEOPT_BITS: u64 = OTHER_TAG | 3;

#[inline]
const fn is_entry_step_mode(mode: i32) -> bool {
    matches!(
        mode,
        ITER_STEP_MODE_ENTRY_VALUE | ITER_STEP_MODE_ENTRY_KEY | ITER_STEP_MODE_ENTRY_BOTH
    )
}

#[inline]
fn pop_generic_iter_slot(exec: &mut T2ExecCtx, context: &mut Context, slot: usize) {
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
pub(in crate::opt) extern "C" fn rt_t2_iter_step(
    jcx: *mut JitContext,
    neg_slot_bits: u64,
    mode_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
                            let v_bits = v_raw.to_bits();
                            if is_external_rc_bits(v_bits) {
                                pin_rc_return(exec, context, TracedValue::clone_from_raw(v_raw));
                            }
                            exec.jcx.iter_second_val = v_bits;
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
                    boa_core::builtins::regexp::FastIterStep::Next(_) => {
                        if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                            rec_mut.finish_unboxed_raw_step(Some((RawValue::UNDEFINED, None)));
                        }
                        return UNDEFINED_BITS;
                    }
                    boa_core::builtins::regexp::FastIterStep::Done => {
                        pop_generic_iter_slot(exec, context, slot);
                        return HOLE_BITS;
                    }
                    boa_core::builtins::regexp::FastIterStep::Fallback => {}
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
            boa_core::builtins::regexp::FastIterStep::Next(cell) => {
                if let Some(rec_mut) = context.vm.frame_mut().iterators.get_mut(slot) {
                    rec_mut.finish_unboxed_cell_step(Some(cell));
                }
                return cell
                    .to_raw_value()
                    .map_or(UNDEFINED_BITS, RawValue::to_bits);
            }
            boa_core::builtins::regexp::FastIterStep::Done => {
                pop_generic_iter_slot(exec, context, slot);
                return HOLE_BITS;
            }
            boa_core::builtins::regexp::FastIterStep::Fallback => {}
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

/// Zero-GC `parseFloat(arg)` fast path for string and numeric operands.
/// Returns NaN-boxed `Int32`/`Float64`, or `HOLE_BITS` for non-string/non-numeric arguments so
/// the caller deoptimizes to full `ToString(arg)` coercion.
pub(in crate::opt) extern "C" fn rt_t2_parse_float(_jcx: *mut JitContext, arg_bits: u64) -> u64 {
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
                with_raw_js_str(raw, boa_core::builtins::number::parse_float_js_str)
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
pub(in crate::opt) extern "C" fn rt_t2_to_number(_jcx: *mut JitContext, arg_bits: u64) -> u64 {
    let raw = RawValue::from_bits(arg_bits);
    match raw.tag() {
        ValueTag::Int32 | ValueTag::Float64 => arg_bits,
        ValueTag::Bool => RawValue::from_i32(i32::from(raw.as_bool() == Some(true))).to_bits(),
        ValueTag::Null => RawValue::from_i32(0).to_bits(),
        ValueTag::Undefined => RawValue::from_f64(f64::NAN).to_bits(),
        ValueTag::HeapString | ValueTag::String => {
            // Fast path: 1..=9 ASCII decimal digits (e.g. `"0"`, `"42"`, `"34993"` from regex
            // capture groups / CSV fields) -> exact `Int32` without float parsing or trim scans.
            // SAFETY: No GC runs while reading string bytes directly out of the live operand.
            let fast_i32 = unsafe {
                with_raw_js_str(raw, |s| {
                    let bytes = s.as_latin1()?;
                    if bytes.is_empty() || bytes.len() > 9 {
                        return None;
                    }
                    let mut acc = 0i32;
                    for &b in bytes {
                        let d = b.wrapping_sub(b'0');
                        if d > 9 {
                            return None;
                        }
                        acc = acc * 10 + i32::from(d);
                    }
                    Some(acc)
                })
                .flatten()
            };
            if let Some(n) = fast_i32 {
                return RawValue::from_i32(n).to_bits();
            }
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
pub(in crate::opt) extern "C" fn rt_t2_typeof(_jcx: *mut JitContext, val_bits: u64) -> u64 {
    let raw = RawValue::from_bits(val_bits);
    let s = match raw.tag() {
        ValueTag::Int32 | ValueTag::Float64 => boa_core::js_string!("number"),
        ValueTag::String | ValueTag::HeapString => boa_core::js_string!("string"),
        ValueTag::Bool => boa_core::js_string!("boolean"),
        ValueTag::Symbol => boa_core::js_string!("symbol"),
        ValueTag::Null => boa_core::js_string!("object"),
        ValueTag::Undefined | ValueTag::Hole => boa_core::js_string!("undefined"),
        ValueTag::BigInt => boa_core::js_string!("bigint"),
        ValueTag::Object => {
            if let Some(cell) = boa_heap::cell_ptr_from_raw_value(raw) {
                let obj = cell_to_js_object::<ErasedObjectData>(cell);
                #[cfg(feature = "annex-b")]
                if obj.is::<boa_core::builtins::is_html_dda::IsHTMLDDA>() {
                    return boa_core::value::inner::pack_string_leaf(boa_core::js_string!(
                        "undefined"
                    ))
                    .to_bits();
                }
                if obj.is_callable() {
                    boa_core::js_string!("function")
                } else {
                    boa_core::js_string!("object")
                }
            } else {
                boa_core::js_string!("object")
            }
        }
    };
    boa_core::value::inner::pack_string_leaf(s).to_bits()
}

/// Safepoint-protected JS `lhs in rhs` operator with a zero-GC prototype-chain fast path for
/// ordinary objects and string/int32 keys.
pub(in crate::opt) extern "C" fn rt_t2_in(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);

    // Zero-GC fast path: ordinary object prototype chain + string or non-negative int32 key.
    if let Some(rhs_cell) = boa_heap::cell_ptr_from_raw_value(rhs_raw) {
        let fast_key = if let Some(idx_i32) = lhs_raw.as_i32()
            && let Ok(idx) = u32::try_from(idx_i32)
        {
            Some(boa_core::property::PropertyKey::from(idx))
        } else if matches!(lhs_raw.tag(), ValueTag::String | ValueTag::HeapString) {
            TracedValue::clone_from_raw(lhs_raw)
                .into_js_value()
                .as_string()
                .map(boa_core::property::PropertyKey::from)
        } else {
            None
        };
        if let Some(pkey) = fast_key {
            if matches!(pkey, boa_core::property::PropertyKey::String(_)) {
                let mut cur = Some(rhs_cell);
                let mut hops = 0u32;
                let mut resolved = None;
                while let Some(cell) = cur {
                    if hops >= 16 || !boa_core::object::cell::cell_is_ordinary(cell) {
                        break;
                    }
                    let shape = boa_core::object::cell::cell_shape(cell);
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
                    return RawValue::from_bool(hit).to_bits();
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
                return RawValue::from_bool(hit).to_bits();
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
    let res = (|| -> boa_core::JsResult<bool> {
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
pub(in crate::opt) extern "C" fn rt_t2_instance_of(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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

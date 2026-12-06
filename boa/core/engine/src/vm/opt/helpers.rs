//! C ABI slow-path runtime helpers invoked by compiled T2 machine code.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::ManuallyDrop;
use std::ptr::{self, NonNull};

use boa_heap::{CellPtr, RawValue, ValueTag};
use boa_jit_abi::{HOLE_BITS, JitContext, NULL_BITS, UNDEFINED_BITS};
use boa_string::JsString;

use crate::builtins::{Array, RegExp};
use crate::error::JsNativeError;
use crate::heap::TracedValue;
use crate::object::cell::{cell_is_array, cell_set_inobject};
use crate::object::protectors::ProtectorKind;
use crate::object::{ErasedObjectData, cell_to_js_object};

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
    if !val.is_object() {
        return;
    }
    if let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(owner_bits)) {
        boa_heap::mark_dirty_cell(cell);
    }
}

pub(super) extern "C" fn rt_t2_get_global_decl(jcx: *mut JitContext, idx_bits: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live `T2ExecCtx`; read-only access never triggers GC.
    let context = unsafe { &*(*jcx.cast::<T2ExecCtx>()).context };
    let Some(idx_i32) = RawValue::from_bits(idx_bits).as_i32() else {
        return HOLE_BITS;
    };
    let Ok(idx) = u32::try_from(idx_i32) else {
        return HOLE_BITS;
    };
    let env = context.vm.frame().realm.environment();
    if env.poisoned() {
        return HOLE_BITS;
    }
    env.get(idx)
        .map_or(HOLE_BITS, |v| TracedValue::from_js_value(v).to_bits())
}

/// Zero-GC helper writing a possibly refcounted [`RawValue`] into an object's fixed in-object slot.
pub(super) extern "C" fn rt_t2_store_inobject_rc(
    _jcx: *mut JitContext,
    obj_bits: u64,
    slot_idx_bits: u64,
    val_bits: u64,
) -> u64 {
    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && let Some(slot_i32) = RawValue::from_bits(slot_idx_bits).as_i32()
        && let Ok(slot_idx) = usize::try_from(slot_i32)
    {
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits));
        cell_set_inobject(obj_cell, slot_idx, val);
    }
    UNDEFINED_BITS
}

/// Safepoint-protected generic `+` helper with fast string concatenation paths.
pub(super) extern "C" fn rt_t2_add_generic(
    jcx: *mut JitContext,
    lhs_bits: u64,
    rhs_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    // Fast path: pure String+Int32 / Int32+String / String+String needs no GC allocation.
    let lhs_raw = RawValue::from_bits(lhs_bits);
    let rhs_raw = RawValue::from_bits(rhs_bits);
    let fast_str = match (lhs_raw.tag(), rhs_raw.tag()) {
        (ValueTag::String, ValueTag::Int32) => lhs_raw.as_pointer_addr().and_then(|addr| {
            let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
            // SAFETY: `lhs_raw` is a live `STRING_TAG` value in the caller frame.
            let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
            Some(JsString::concat_i32(&s, rhs_raw.as_i32()?))
        }),
        (ValueTag::Int32, ValueTag::String) => rhs_raw.as_pointer_addr().and_then(|addr| {
            let ptr = NonNull::new(ptr::with_exposed_provenance_mut(addr))?;
            // SAFETY: `rhs_raw` is a live `STRING_TAG` value in the caller frame.
            let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
            Some(JsString::concat_i32_before(lhs_raw.as_i32()?, &s))
        }),
        (ValueTag::String, ValueTag::String) => lhs_raw
            .as_pointer_addr()
            .zip(rhs_raw.as_pointer_addr())
            .and_then(|(la, ra)| {
                let lp = NonNull::new(ptr::with_exposed_provenance_mut(la))?;
                let rp = NonNull::new(ptr::with_exposed_provenance_mut(ra))?;
                // SAFETY: both raw values are live `STRING_TAG` strings in the caller frame.
                let ls = unsafe { ManuallyDrop::new(JsString::from_raw(lp)) };
                let rs = unsafe { ManuallyDrop::new(JsString::from_raw(rp)) };
                Some(JsString::concat_lazy(&ls, &rs))
            }),
        _ => None,
    };
    if let Some(s) = fast_str {
        let traced = TracedValue::from_js_value(s.into());
        let bits = traced.to_bits();
        pin_rc_return(exec, context, traced);
        return bits;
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
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }

    let is_literal_push = RawValue::from_bits(mode_bits).as_i32() == Some(1);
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
        obj.set(
            crate::string::StaticJsStrings::LENGTH,
            val,
            is_strict,
            context,
        )?;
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
    if arg_raw.tag() == ValueTag::String
        && let Some(rx_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(rx_bits))
        && let Some(addr) = arg_raw.as_pointer_addr()
        && let Some(str_ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
    {
        // SAFETY: `arg_raw` is a live `STRING_TAG` value kept alive by the caller T2 frame.
        let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
        if let Some(matched) = RegExp::try_exec_bool_cell_fast(rx_cell, &input, context) {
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

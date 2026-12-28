//! C ABI slow-path runtime helpers invoked by compiled T2 machine code.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod collections;
mod iter_ops;
mod property;
mod string;

use boa_heap::RawValue;
use boa_jit_abi::{HOLE_BITS, JitContext, UNDEFINED_BITS};

use boa_core::Context;
use boa_core::heap::TracedValue;
use boa_core::object::cell::cell_set_inobject;

use super::runtime::{T2ExecCtx, is_external_rc_bits, pin_rc_return};

pub(super) use collections::{
    rt_t2_map_delete, rt_t2_map_get, rt_t2_map_has, rt_t2_map_set, rt_t2_new_map, rt_t2_new_set,
    rt_t2_set_add, rt_t2_set_delete, rt_t2_set_has, rt_t2_weak_map_delete, rt_t2_weak_map_get,
    rt_t2_weak_map_has, rt_t2_weak_map_set,
};
pub(super) use iter_ops::{
    ITER_STEP_DEOPT_BITS, ITER_STEP_MODE_DISCARD, ITER_STEP_MODE_ENTRY_BOTH,
    ITER_STEP_MODE_ENTRY_KEY, ITER_STEP_MODE_ENTRY_VALUE, ITER_STEP_MODE_NORMAL,
    rt_t2_create_for_in_iter, rt_t2_get_actual_arg, rt_t2_get_actual_argc, rt_t2_get_sync_iter,
    rt_t2_in, rt_t2_instance_of, rt_t2_iter_step, rt_t2_parse_float, rt_t2_regexp_exec,
    rt_t2_regexp_exec_bool, rt_t2_regexp_test, rt_t2_strict_eq, rt_t2_to_number, rt_t2_typeof,
};
pub(super) use property::{
    rt_t2_array_push_slow, rt_t2_has_own_property, rt_t2_reflect_get, rt_t2_set_array_length,
    rt_t2_set_keyed_generic, try_has_own_property_fast,
};
pub(super) use string::{
    rt_direct_add_generic, rt_direct_concat_slice, rt_t2_add_chain, rt_t2_add_generic,
    rt_t2_concat_slice, rt_t2_string_append_chain, rt_t2_string_append_owned, rt_t2_string_char,
    rt_t2_string_cmp, rt_t2_string_ends_with, rt_t2_string_includes, rt_t2_string_index_of,
    rt_t2_string_slice, rt_t2_string_starts_with, try_direct_string_builtin,
};

/// Unpacks `(exec, context)` from `jcx` at the boundary of a T2 `extern "C"` helper.
///
/// # Safety
/// `jcx` must point to offset `0` of a live stack-allocated `T2ExecCtx` with a valid `context`.
#[inline]
pub(super) unsafe fn unpack_exec<'a>(jcx: *mut JitContext) -> (&'a mut T2ExecCtx, &'a mut Context) {
    // SAFETY: Caller upholds live `T2ExecCtx` + non-aliasing active `Context` invariants.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    let context = unsafe { &mut *exec.context };
    (exec, context)
}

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
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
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
        let decl = boa_core::object::managed_box_ref::<
            boa_core::environments::DeclarativeEnvironment,
        >(env_cell);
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
        // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
        let (_, context) = unsafe { unpack_exec(jcx) };
        let env = context.vm.frame().realm.environment().clone();
        if env.poisoned() || env.get(slot_idx).is_none() {
            return HOLE_BITS;
        }
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        boa_core::environments::DeclarativeEnvironment::set(&env, slot_idx, val);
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

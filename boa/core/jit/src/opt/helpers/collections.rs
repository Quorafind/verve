//! `Map`, `Set`, and `WeakMap` T2 runtime helpers.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ptr;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{JitContext, ObjectFlags, UNDEFINED_BITS};

use boa_core::Context;
use boa_core::builtins::map::ordered_map::OrderedMap;
use boa_core::builtins::set::ordered_set::OrderedSet;
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::object::cell::{
    alloc_map_cell_in, alloc_native_cell_in, cell_downcast_ref, cell_map_delete_raw,
    cell_map_get_raw, cell_map_has_raw, cell_map_set_raw, cell_set_add_raw, cell_set_delete_raw,
};
use boa_core::object::internal_methods::ORDINARY_INTERNAL_METHODS;
use boa_core::object::shape::v2::ShapeCell;
use boa_core::value::JsValue;

use super::unpack_exec;
use crate::opt::runtime::{
    ActiveT2Safepoint, T2BumpRefreshGuard, T2ExecCtx, T2SafepointGuard, is_external_rc_bits,
    pin_rc_return, sync_jit_bump,
};

/// Safepoint-protected zero-argument `new Map()` allocation helper (zero `CallFrame`, zero
/// `GlobalSlot`, zero empty-table heap allocation).
pub(in crate::opt) extern "C" fn rt_t2_new_map(jcx: *mut JitContext) -> u64 {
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
pub(in crate::opt) extern "C" fn rt_t2_new_set(jcx: *mut JitContext) -> u64 {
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

#[cold]
#[inline(never)]
fn set_collection_type_error(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    msg: &'static str,
) -> u64 {
    context.vm.pending_exception = Some(JsNativeError::typ().with_message(msg).into());
    exec.jcx.pending_exception = 1;
    UNDEFINED_BITS
}

/// Zero-copy `Map.prototype.get(key)` helper (never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_map_get(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
pub(in crate::opt) extern "C" fn rt_t2_map_set(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
pub(in crate::opt) extern "C" fn rt_t2_map_has(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
    RawValue::from_bool(found).to_bits()
}

/// Zero-copy `Map.prototype.delete(key)` helper (single hash probe, never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_map_delete(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
    RawValue::from_bool(removed).to_bits()
}

/// Zero-copy `WeakMap.prototype.get(key)` helper (never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_weak_map_get(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.get: expected 'this' to be a WeakMap object",
        );
    };
    let Some(map) = boa_core::object::cell::cell_try_downcast_ref::<
        boa_core::builtins::weak_map::NativeWeakMap,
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
    let hash = boa_core::object::cell::cell_header(key_cell).identity_hash();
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
pub(in crate::opt) extern "C" fn rt_t2_weak_map_set(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.set: expected 'this' to be a WeakMap object",
        );
    };
    let Some(mut map) = boa_core::object::cell::cell_try_downcast_mut::<
        boa_core::builtins::weak_map::NativeWeakMap,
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
    let hash = boa_core::object::cell::cell_header(key_cell).identity_hash();
    map.insert_raw(key_cell, hash, RawValue::from_bits(val_bits));
    map_bits
}

/// Zero-copy `WeakMap.prototype.has(key)` helper (never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_weak_map_has(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.has: expected 'this' to be a WeakMap object",
        );
    };
    let Some(map) = boa_core::object::cell::cell_try_downcast_ref::<
        boa_core::builtins::weak_map::NativeWeakMap,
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
    let hash = boa_core::object::cell::cell_header(key_cell).identity_hash();
    RawValue::from_bool(map.contains_key_raw(key_cell, hash)).to_bits()
}

/// Zero-copy `WeakMap.prototype.delete(key)` helper (never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_weak_map_delete(
    jcx: *mut JitContext,
    map_bits: u64,
    key_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(map_bits)) else {
        return set_collection_type_error(
            exec,
            context,
            "WeakMap.prototype.delete: expected 'this' to be a WeakMap object",
        );
    };
    let Some(mut map) = boa_core::object::cell::cell_try_downcast_mut::<
        boa_core::builtins::weak_map::NativeWeakMap,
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
    let hash = boa_core::object::cell::cell_header(key_cell).identity_hash();
    RawValue::from_bool(map.remove_raw(key_cell, hash)).to_bits()
}

/// Zero-copy `Set.prototype.add(val)` helper (never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_set_add(
    jcx: *mut JitContext,
    set_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
pub(in crate::opt) extern "C" fn rt_t2_set_has(
    jcx: *mut JitContext,
    set_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
    RawValue::from_bool(set.contains_raw(RawValue::from_bits(val_bits))).to_bits()
}

/// Zero-copy `Set.prototype.delete(val)` helper (single hash probe, never triggers GC).
pub(in crate::opt) extern "C" fn rt_t2_set_delete(
    jcx: *mut JitContext,
    set_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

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
    RawValue::from_bool(removed).to_bits()
}

//! T2 execution boundary, `RuntimeFn` dispatch table, and exact deoptimization materializer
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{ManuallyDrop, offset_of};
use std::ops::ControlFlow;
use std::ptr::{self, NonNull};

use boa_heap::{CellPtr, RawValue, ValueTag, Visitor};
use boa_jit_abi::{
    Bump, InstanceType, JitContext, MAX_T2_SELF_RECURSION, NULL_BITS, ObjectFlags, RuntimeFn,
    Status, UNDEFINED_BITS, ZERO_REQUEST_FLAG,
};
use boa_masm::Assembler;
#[cfg(target_arch = "aarch64")]
use boa_masm::aarch64::{AArch64, Gpr, Mem};
use boa_masm::exec::ExecError;
#[cfg(target_arch = "x86_64")]
use boa_masm::x64::{Gpr, Mem, X64};
use boa_mir::Dependency;
use boa_string::JsString;

use boa_core::Context;
use boa_core::builtins::RegExp;
use boa_core::builtins::regexp::FastExecRawMatch;
use boa_core::environments::Environment;
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::native_function::NativeFunctionObject;
use boa_core::object::cell::{
    alloc_array_cell_in, alloc_map_cell_in, alloc_ordinary_cell_in, cell_function_direct_info,
    cell_function_feedback_cell, cell_function_sfi, cell_is_function, cell_try_downcast_ref,
};
use boa_core::object::protectors::ProtectorKind;
use boa_core::object::shape::v2::{ShapeCell, TempRoot};
use boa_core::object::{ErasedObjectData, cell_to_js_object};
use boa_core::value::JsValue;
use boa_core::vm::DeoptStress;
use boa_core::vm::feedback::{FeedbackCell, FeedbackVector};
use boa_core::vm::sfi::SharedFunctionInfo;
use boa_core::vm::source_info::SourceInfo;
use boa_core::vm::{CompletionRecord, Lent};
use boa_jit_abi::feedback_flags;

use super::code::{OPT_FAST_TOP_CTX, OptCode};
use super::deopt::{handle_t2_deopt, handle_t2_try_exception, resume_deopted_direct_t2};
use super::direct::read_top_context_bits;
use super::graph::MAX_T2_ARGS;
use super::helpers::{
    rt_t2_add_chain, rt_t2_add_generic, rt_t2_array_push_slow, rt_t2_concat_slice,
    rt_t2_create_for_in_iter, rt_t2_deoptimize, rt_t2_get_actual_arg, rt_t2_get_actual_argc,
    rt_t2_get_global_decl, rt_t2_get_sync_iter, rt_t2_has_own_property, rt_t2_in,
    rt_t2_instance_of, rt_t2_iter_step, rt_t2_map_delete, rt_t2_map_get, rt_t2_map_has,
    rt_t2_map_set, rt_t2_new_map, rt_t2_new_set, rt_t2_parse_float, rt_t2_reflect_get,
    rt_t2_regexp_exec, rt_t2_regexp_exec_bool, rt_t2_regexp_test, rt_t2_set_add,
    rt_t2_set_array_length, rt_t2_set_delete, rt_t2_set_has, rt_t2_set_keyed_generic,
    rt_t2_store_inobject_rc, rt_t2_strict_eq, rt_t2_string_append_chain, rt_t2_string_append_owned,
    rt_t2_string_char, rt_t2_string_cmp, rt_t2_string_ends_with, rt_t2_string_includes,
    rt_t2_string_index_of, rt_t2_string_slice, rt_t2_string_starts_with, rt_t2_to_number,
    rt_t2_typeof, rt_t2_weak_map_delete, rt_t2_weak_map_get, rt_t2_weak_map_has,
    rt_t2_weak_map_set, rt_t2_write_barrier, try_direct_string_builtin, try_has_own_property_fast,
};
use super::native_call::{
    NativeShadowSyncGuard, NativeT2Link, T2ActiveExecGuard, emit_native_t2_call_trampoline_bytes,
};
use super::osr::OSR_BUF_LEN;
use super::snapshot::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};

/// Maximum number of deoptimization buffer slots supported per exit point.
pub(crate) const MAX_DEOPT_SLOTS: usize = 512;
/// Maximum nested T2 frames on the native stack (via `CallGeneric` / `host_call_depth`) before
/// yielding to the flat VM loop, preventing OS stack overflow on 1 `MiB` Windows threads.
pub(super) const MAX_T2_NATIVE_DEPTH: usize = 48;
/// Maximum external RC leaves pinned per active T2 frame before soft-deoptimizing to drain them.
const MAX_RC_PIN_POOL: usize = 16384;
/// Maximum cumulative bytes of pinned external RC strings per active T2 frame before triggering a
/// lightweight `rc_pin_spill` drain so large temporary buffers stay within L2 cache and low RSS.
const MAX_RC_PIN_BYTES: usize = 512 * 1024;

/// Uniform C ABI entry signature emitted by `boa_mir::lower`.
pub(super) type T2EntryFn = unsafe extern "C" fn(*mut JitContext, *const u64, *mut u64) -> u32;

/// Active T2 safepoint record pushed on the VM stack while a GC-capable helper is running.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveT2Safepoint {
    pub(crate) opt_cell: CellPtr,
    pub(crate) ret_pc: usize,
    pub(crate) caller_sp: usize,
    pub(crate) callee_bits: u64,
    pub(crate) this_bits: u64,
    pub(crate) args_ptr: *const u64,
    pub(crate) argc: usize,
}

/// Execution context passed via `jcx: *mut JitContext` (`offset 0`) into compiled T2 machine code.
#[repr(C)]
pub(crate) struct T2ExecCtx {
    pub(super) jcx: JitContext,
    pub(super) context: *mut Context,
    pub(super) opt_cell: usize,
    pub(super) bump_start: usize,
    pub(super) safepoint_ret_pc: usize,
    pub(super) safepoint_caller_sp: usize,
    pub(super) last_deopt_id: u32,
    pub(super) rc_pin_spill: bool,
    pub(super) rc_pin_base: usize,
    pub(super) active_generic_iters: u32,
    /// Head of the stack-allocated `NativeT2Link` chain for active native T2-to-T2 calls.
    pub(super) native_sp_head: *const NativeT2Link,
    /// Deepest `NativeT2Link` already mirrored into `Vm::shadow_stack` by a cold call transition.
    pub(super) shadow_synced_head: *const NativeT2Link,
    /// Active realm global object `RawValue` (traced and updated in place by Moving GC).
    pub(super) cur_global_bits: core::cell::Cell<RawValue>,
    /// Stable off-heap pointer to the active realm's `Protectors` intact bitmask (`u16`).
    pub(super) protectors_mask_ptr: *const u16,
    /// Stable off-heap pointer to the active realm's global environment poisoned byte (`u8`).
    pub(super) global_env_poisoned_ptr: *const u8,
    /// Current nested depth of native T2-to-T2 trampoline frames sharing this `T2ExecCtx`.
    pub(super) fast_call_depth: u32,
    /// Upper bound on `fast_call_depth` (`0` when stress/interrupt/limit checks force fallback).
    pub(super) fast_call_limit: u32,
    /// 可移动 GC 扫描的 Map 值根。`JitContext` 的 `iter_second_val` 仅供机器码立即读取。
    pub(super) iter_entry_val: core::cell::Cell<RawValue>,
    /// Cumulative byte estimate of external RC strings pinned in `t2_rc_pin_pool` by this frame.
    pub(super) rc_pin_bytes: usize,
    /// Caller argument slice pointer for `try_direct_t2_call` frames (`null` when entered from VM frame).
    pub(super) direct_args_ptr: *const u64,
    /// Actual argument count for `try_direct_t2_call` frames.
    pub(super) direct_argc: u32,
}

const T2_SF_PC_OFFSET: i32 = offset_of!(T2ExecCtx, safepoint_ret_pc) as i32;
const T2_SF_SP_OFFSET: i32 = offset_of!(T2ExecCtx, safepoint_caller_sp) as i32;
const _: () = {
    assert!(offset_of!(T2ExecCtx, jcx) == 0);
    assert!(T2_SF_PC_OFFSET >= 0 && T2_SF_PC_OFFSET % 8 == 0 && T2_SF_PC_OFFSET < 32760);
    assert!(T2_SF_SP_OFFSET >= 0 && T2_SF_SP_OFFSET % 8 == 0 && T2_SF_SP_OFFSET < 32760);
};

/// Emits the shared `CallGeneric` native T2-to-T2 dispatch + safepoint trampoline machine code.
pub(crate) fn emit_t2_call_generic_trampoline_bytes() -> Result<Vec<u8>, ExecError> {
    emit_native_t2_call_trampoline_bytes(rt_t2_call_generic as *const () as usize as u64)
}

/// Emits a native safepoint trampoline capturing the caller's return PC and stack pointer into
/// [`T2ExecCtx`] without altering stack alignment or argument registers.
pub(crate) fn emit_t2_safepoint_trampoline_bytes(target_addr: u64) -> Result<Vec<u8>, ExecError> {
    #[cfg(target_arch = "x86_64")]
    {
        let mut asm = Assembler::<X64>::with_capacity(48);
        let jcx_reg = if cfg!(windows) { Gpr::Rcx } else { Gpr::Rdi };
        // mov rax, [rsp] ; mov [jcx + T2_SF_PC_OFFSET], rax
        asm.mov_rm(Gpr::Rax, Mem::base(Gpr::Rsp));
        asm.mov_mr(Mem::disp(jcx_reg, T2_SF_PC_OFFSET), Gpr::Rax);
        // mov rax, rsp ; add rax, 8 ; mov [jcx + T2_SF_SP_OFFSET], rax
        asm.mov_rr(Gpr::Rax, Gpr::Rsp);
        asm.add_ri(Gpr::Rax, 8);
        asm.mov_mr(Mem::disp(jcx_reg, T2_SF_SP_OFFSET), Gpr::Rax);
        // mov rax, target_addr ; jmp rax
        asm.mov_ri64(Gpr::Rax, target_addr);
        asm.jmp_r(Gpr::Rax);
        asm.finish()
            .map_err(|_| ExecError::MapFailed("T2 safepoint trampoline assembly failed".into()))
    }
    #[cfg(target_arch = "aarch64")]
    {
        let mut asm = Assembler::<AArch64>::with_capacity(32);
        // AAPCS64 entry: x0 = jcx, x30 (LR) = unsigned ret_pc, sp = caller_sp (no +8).
        asm.str(Gpr::X30, Mem::disp(Gpr::X0, T2_SF_PC_OFFSET));
        asm.mov_rr(Gpr::X16, Gpr::Sp);
        asm.str(Gpr::X16, Mem::disp(Gpr::X0, T2_SF_SP_OFFSET));
        asm.mov_imm64(Gpr::X16, target_addr);
        asm.br(Gpr::X16);
        asm.finish()
            .map_err(|_| ExecError::MapFailed("T2 safepoint trampoline assembly failed".into()))
    }
}

/// Traces and pins an active `OptCode`'s constant pool entries during Moving GC.
pub(super) fn trace_opt_const_pool(opt_cell: CellPtr, visitor: &mut Visitor) {
    // SAFETY: `opt_cell` is a live `ManagedCell<OptCode>` pinned for this collection.
    let opt = unsafe { OptCode::from_cell(opt_cell) };
    for slot in &opt.const_pool {
        visitor.visit_raw_value(slot.get());
    }
}

/// Traces and pins an active `OptCode`, its constant pool, and any Cranelift `user_stack_maps`
/// tagged slots live at `(ret_pc, caller_sp)`.
pub(super) fn trace_opt_safepoint(
    opt_cell: CellPtr,
    ret_pc: usize,
    caller_sp: usize,
    visitor: &mut Visitor,
) {
    visitor.visit_cell(opt_cell);
    // SAFETY: `opt_cell` is a live `ManagedCell<OptCode>` pinned above for this collection.
    let opt = unsafe { OptCode::from_cell(opt_cell) };
    for slot in &opt.const_pool {
        visitor.visit_raw_value(slot.get());
    }
    if let Some(rel) = ret_pc.checked_sub(opt.entry_ptr() as usize)
        && let Ok(rel_u32) = u32::try_from(rel)
        && let Ok(idx) = opt.safepoints.binary_search_by_key(&rel_u32, |(pc, _)| *pc)
    {
        for &slot_off in &opt.safepoints[idx].1 {
            // SAFETY: Cranelift `user_stack_maps` guarantees `caller_sp + slot_off` is an
            // 8-byte aligned `Repr::Tagged` stack slot in the suspended T2 frame.
            let bits = unsafe { *((caller_sp + slot_off as usize) as *const u64) };
            visitor.visit_raw_value(RawValue::from_bits(bits));
        }
    }
}

/// Traces and pins all live heap objects across active T2 safepoint frames during Moving GC.
pub(crate) fn trace_active_t2_safepoints(active: &[ActiveT2Safepoint], visitor: &mut Visitor) {
    for sp in active {
        visitor.visit_raw_value(RawValue::from_bits(sp.callee_bits));
        visitor.visit_raw_value(RawValue::from_bits(sp.this_bits));
        if sp.argc > 0 && !sp.args_ptr.is_null() {
            // SAFETY: `sp.args_ptr` points to `sp.argc` live `u64` slots on the suspended T2 stack.
            let args = unsafe { core::slice::from_raw_parts(sp.args_ptr, sp.argc) };
            for &bits in args {
                visitor.visit_raw_value(RawValue::from_bits(bits));
            }
        }
        trace_opt_safepoint(sp.opt_cell, sp.ret_pc, sp.caller_sp, visitor);
    }
}

pub(super) struct T2SafepointGuard {
    context: *mut Context,
}

impl T2SafepointGuard {
    pub(super) fn push(context: &mut Context, sp: ActiveT2Safepoint) -> Self {
        crate::baseline::state::jit_state_mut(context)
            .active_t2_safepoints
            .push(sp);
        Self {
            context: ptr::from_mut(context),
        }
    }
}

impl Drop for T2SafepointGuard {
    fn drop(&mut self) {
        // SAFETY: `context` outlives the guard across the entire runtime call.
        unsafe {
            crate::baseline::state::jit_state_mut(&mut *self.context)
                .active_t2_safepoints
                .pop()
        };
    }
}

#[inline]
pub(super) const fn is_external_rc_bits(bits: u64) -> bool {
    matches!(
        RawValue::from_bits(bits).tag(),
        ValueTag::String | ValueTag::Symbol | ValueTag::BigInt
    )
}

#[inline]
fn external_rc_string_bytes(raw: RawValue) -> usize {
    if raw.tag() == ValueTag::String
        && let Some(addr) = raw.as_pointer_addr()
        && let Some(ptr) = NonNull::new(ptr::with_exposed_provenance_mut(addr))
    {
        // SAFETY: `raw` is a live `STRING_TAG` `JsString` owned by the `TracedValue` being pinned.
        let s = unsafe { ManuallyDrop::new(JsString::from_raw(ptr)) };
        return s.flat_heap_bytes();
    }
    0
}

pub(super) fn pin_rc_return(exec: &mut T2ExecCtx, context: &mut Context, traced: TracedValue) {
    let added_bytes = external_rc_string_bytes(RawValue::from_bits(traced.to_bits()));
    exec.rc_pin_bytes = exec.rc_pin_bytes.saturating_add(added_bytes);
    let rc_pool = &mut crate::baseline::state::jit_state_mut(context).t2_rc_pin_pool;
    rc_pool.push(traced);
    if rc_pool.len().saturating_sub(exec.rc_pin_base) >= MAX_RC_PIN_POOL
        || exec.rc_pin_bytes >= MAX_RC_PIN_BYTES
    {
        exec.rc_pin_spill = true;
        let inv_ptr = exec.jcx.code_invalidated as *mut u8;
        if !inv_ptr.is_null() {
            // SAFETY: `code_invalidated` points to live `OptCode::invalidated` byte.
            unsafe { *inv_ptr = 1 };
        }
    }
}

#[inline]
pub(super) fn refresh_jit_bump(exec: &mut T2ExecCtx, heap: &boa_heap::Heap) {
    let w = heap.jit_bump_window();
    exec.jcx.bump = w;
    exec.bump_start = w.cursor;
}

#[inline]
pub(super) fn sync_jit_bump(exec: &mut T2ExecCtx, heap: &mut boa_heap::Heap) {
    let end = exec.jcx.bump.cursor;
    if end > exec.bump_start {
        heap.commit_jit_bump(exec.bump_start, end);
    }
    exec.jcx.bump = Bump::default();
    exec.bump_start = 0;
}

pub(super) struct T2BumpRefreshGuard {
    exec: *mut T2ExecCtx,
}

impl T2BumpRefreshGuard {
    pub(super) fn new(exec: &mut T2ExecCtx) -> Self {
        Self {
            exec: ptr::from_mut(exec),
        }
    }
}

impl Drop for T2BumpRefreshGuard {
    fn drop(&mut self) {
        // SAFETY: `exec` and `exec.context` stay live for the full runtime helper call.
        unsafe {
            let exec = &mut *self.exec;
            let context = &*exec.context;
            refresh_jit_bump(exec, &context.heap);
        }
    }
}

/// Conservatively marks all live `Object` cells in the suspended T2 frame's `user_stack_maps`
/// dirty when a slow-path TLAB allocation triggers GC. This preserves generational write-barrier
/// soundness when `escape.rs` retains young-object sets across adjacent `Allocate`/`AllocElements`
/// instructions on the fast path.
#[cold]
fn dirty_live_t2_objects_after_gc(opt_cell: CellPtr, ret_pc: usize, caller_sp: usize) {
    // SAFETY: `opt_cell` is pinned for the duration of the active T2 execution frame.
    let opt = unsafe { OptCode::from_cell(opt_cell) };
    if let Some(rel) = ret_pc.checked_sub(opt.entry_ptr() as usize)
        && let Ok(rel_u32) = u32::try_from(rel)
        && let Ok(idx) = opt.safepoints.binary_search_by_key(&rel_u32, |(pc, _)| *pc)
    {
        for &slot_off in &opt.safepoints[idx].1 {
            // SAFETY: Cranelift `user_stack_maps` guarantees `caller_sp + slot_off` holds a live
            // 8-byte aligned `Repr::Tagged` value in the suspended T2 frame.
            let bits = unsafe { *((caller_sp + slot_off as usize) as *const u64) };
            if let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(bits)) {
                boa_heap::mark_dirty_cell(cell);
            }
        }
    }
}

extern "C" fn rt_t2_alloc_slow(jcx: *mut JitContext, shape_bits: u64, bytes_or_cap: u64) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };

    // Commit any prior inline-allocated nursery cells before touching the heap or triggering GC.
    sync_jit_bump(exec, &mut context.heap);
    let _bump_guard = T2BumpRefreshGuard::new(exec);

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let gc_before = context.heap.stats().collections;
    // Sentinel `shape_bits == 0` allocates a dense `ElementsCell` of `bytes_or_cap` slots.
    if shape_bits == 0 {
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
        if context.heap.should_collect() {
            let _ = context.collect_heap_auto();
        }
        context.enforce_heap_limit_at_gc_safepoint();
        let cap = u32::try_from(bytes_or_cap).unwrap_or(4);
        let out = boa_core::object::elements::Elements::alloc_in(cap, &mut context.heap)
            .cell_ptr()
            .to_raw_value()
            .map_or(UNDEFINED_BITS, RawValue::to_bits);
        if context.heap.stats().collections != gc_before {
            dirty_live_t2_objects_after_gc(
                opt_cell,
                exec.safepoint_ret_pc,
                exec.safepoint_caller_sp,
            );
        }
        return out;
    }
    let Some(shape_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(shape_bits))
    else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: shape_bits,
            this_bits: UNDEFINED_BITS,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    let shape_root = TempRoot::new(shape_cell);
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();
    let live_shape = shape_root.cell_ptr();
    // SAFETY: `live_shape` is rooted by `shape_root` and is a valid `ShapeCell`.
    let obj_cell = match unsafe { ShapeCell::from_cell(live_shape) }.instance_type {
        InstanceType::Array => {
            alloc_array_cell_in(live_shape, ObjectFlags::EMPTY, 0, &mut context.heap)
        }
        InstanceType::Map => {
            alloc_map_cell_in(live_shape, ObjectFlags::EMPTY, None, &mut context.heap)
        }
        _ => alloc_ordinary_cell_in(live_shape, ObjectFlags::EMPTY, &mut context.heap),
    };
    if context.heap.stats().collections != gc_before {
        dirty_live_t2_objects_after_gc(opt_cell, exec.safepoint_ret_pc, exec.safepoint_caller_sp);
    }
    obj_cell
        .to_raw_value()
        .map_or(UNDEFINED_BITS, RawValue::to_bits)
}

/// Returns a stable pointer to `Requests::flags` (`AtomicU8`), or [`ZERO_REQUEST_FLAG`] when no
/// interrupt/sampling handle is attached to `context`.
#[inline]
pub(super) fn requests_flags_ptr(context: &Context) -> usize {
    context.vm.requests.as_deref().map_or_else(
        || ptr::from_ref(&ZERO_REQUEST_FLAG) as usize,
        |r| r.flags.as_ptr() as usize,
    )
}

/// Cold zero-GC runtime helper invoked from T2 loop headers and self-recursion sites when
/// `*(jcx.requests_flags_ptr) != 0`.
///
/// Returns `0` when execution should continue (e.g. a profiler sample was taken) and `1` when an
/// uncatchable host interrupt has been stored in `context.vm.pending_exception`.
pub(super) extern "C" fn rt_t2_poll_requests(jcx: *mut JitContext) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    if exec.context.is_null() {
        return 0;
    }
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    let _native_shadow = NativeShadowSyncGuard::sync_from(exec, context, exec.native_sp_head);
    match context.serve_requests() {
        Ok(()) => 0,
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            1
        }
    }
}

#[inline]
pub(super) fn t2_raw_to_js_value(context: &Context, bits: u64) -> JsValue {
    let raw = RawValue::from_bits(bits);
    if raw.tag() == ValueTag::HeapString
        && let Some(cell) = boa_heap::heap_string_ptr_from_raw_value(raw)
    {
        if boa_core::object::string_cell::string_cell_len(cell) <= 1 {
            return JsValue::from(boa_core::object::string_cell::string_cell_to_js_string(
                cell,
            ));
        }
        if let Some(cached) = context.lookup_perm_string_raw(bits) {
            return JsValue::from(cached);
        }
    }
    TracedValue::clone_from_raw(raw).into_js_value()
}

extern "C" fn rt_t2_call_generic(
    jcx: *mut JitContext,
    callee_bits: u64,
    this_bits: u64,
    args_ptr: *const u64,
    argc_u64: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    if context
        .vm
        .requests
        .as_deref()
        .is_some_and(|r| r.flags.load(core::sync::atomic::Ordering::Relaxed) != 0)
    {
        let _native_shadow = NativeShadowSyncGuard::sync_from(exec, context, exec.native_sp_head);
        if let Err(err) = context.serve_requests() {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            return UNDEFINED_BITS;
        }
    }
    let argc = usize::try_from(argc_u64).unwrap_or(0);

    let args_slice: &[u64] = if argc == 0 || args_ptr.is_null() {
        &[]
    } else {
        // SAFETY: `args_ptr` points to `argc` contiguous stack `u64` words in the T2 caller frame.
        unsafe { core::slice::from_raw_parts(args_ptr, argc) }
    };

    let callee_raw = RawValue::from_bits(callee_bits);
    let callee_cell = boa_heap::cell_ptr_from_raw_value(callee_raw);
    let mut is_regexp_exec = false;
    let mut fast_native: Option<(boa_core::native_function::NativeFunctionPointer, JsString)> =
        None;

    if let Some(cell) = callee_cell {
        if cell_is_function(cell) {
            // Fast path 0 & 1: zero-CallFrame direct T2-to-T2 call for already-compiled JS targets.
            if let Some(res_bits) =
                try_direct_t2_call(exec, context, callee_bits, this_bits, args_ptr, args_slice)
            {
                return res_bits;
            }
        } else if let Some(nf) = cell_try_downcast_ref::<NativeFunctionObject>(cell)
            && let Some(fp) = nf.f.as_fn_ptr()
        {
            fast_native = nf.same_realm_fn_ptr(context.realm());
            drop(nf);
            let fast_fns = &boa_core::builtins::hooks::hooks().fast_builtin_fns;
            if fast_fns
                .string_starts_with
                .is_some_and(|f| ptr::fn_addr_eq(fp, f))
                || fast_fns
                    .string_ends_with
                    .is_some_and(|f| ptr::fn_addr_eq(fp, f))
                || fast_fns
                    .string_slice
                    .is_some_and(|f| ptr::fn_addr_eq(fp, f))
                || fast_fns
                    .string_index_of
                    .is_some_and(|f| ptr::fn_addr_eq(fp, f))
                || fast_fns
                    .string_includes
                    .is_some_and(|f| ptr::fn_addr_eq(fp, f))
            {
                // Fast path 1b: zero-safepoint `String.prototype.{startsWith, endsWith, slice, indexOf, includes}`.
                if let Some(res_bits) =
                    try_direct_string_builtin(exec, context, callee_bits, this_bits, args_slice)
                {
                    return res_bits;
                }
            } else if fast_fns
                .object_has_own_property
                .is_some_and(|f| ptr::fn_addr_eq(fp, f))
            {
                let key_bits = args_slice.first().copied().unwrap_or(UNDEFINED_BITS);
                if let Some(has) = try_has_own_property_fast(
                    RawValue::from_bits(this_bits),
                    RawValue::from_bits(key_bits),
                ) {
                    return RawValue::from_bool(has).to_bits();
                }
            } else if fast_fns
                .object_has_own
                .is_some_and(|f| ptr::fn_addr_eq(fp, f))
            {
                let obj_bits = args_slice.first().copied().unwrap_or(UNDEFINED_BITS);
                let key_bits = args_slice.get(1).copied().unwrap_or(UNDEFINED_BITS);
                if let Some(has) = try_has_own_property_fast(
                    RawValue::from_bits(obj_bits),
                    RawValue::from_bits(key_bits),
                ) {
                    return RawValue::from_bool(has).to_bits();
                }
            } else if fast_fns.regexp_exec.is_some_and(|f| ptr::fn_addr_eq(fp, f)) {
                is_regexp_exec = true;
                // Fast path 1c: zero-`Match`/zero-`RawGlobalSlot` `RegExp.prototype.exec(str)`.
                if let Some(res_bits) = try_direct_regexp_exec_fast(
                    exec,
                    context,
                    callee_bits,
                    this_bits,
                    args_ptr,
                    args_slice,
                ) {
                    return res_bits;
                }
            }
        }
    }

    // Commit inline-allocated nursery objects before entering any nested call or GC.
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
            callee_bits,
            this_bits,
            args_ptr,
            argc,
        },
    );
    let _native_shadow = NativeShadowSyncGuard::sync_from(exec, context, exec.native_sp_head);

    // Fast path 2: direct `RegExp.prototype.exec(string)` avoiding `JsObject::call` and string clone.
    if is_regexp_exec
        && let Some(res_bits) =
            try_direct_regexp_exec(exec, context, callee_bits, this_bits, args_slice)
    {
        return res_bits;
    }

    // Standard fallback: call any JS/native/bound/proxy callable through the VM.
    let Some(callee_cell) = callee_cell else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("not a callable function")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };
    let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
    let this_val = t2_raw_to_js_value(context, this_bits);
    let call_res = if args_slice.len() <= 4 {
        let mut stack_args = [
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
        ];
        for (dst, &bits) in stack_args.iter_mut().zip(args_slice) {
            *dst = t2_raw_to_js_value(context, bits);
        }
        let slice = &stack_args[..args_slice.len()];
        if let Some((fp, name)) = fast_native {
            boa_core::native_function::call_native_fn_ptr_direct(
                callee_obj,
                fp,
                name,
                &this_val,
                slice,
                boa_core::vm::NativeSourceInfo::caller(),
                context,
            )
        } else {
            callee_obj.call(&this_val, slice, context)
        }
    } else {
        let mut js_args = Vec::with_capacity(args_slice.len());
        for &bits in args_slice {
            js_args.push(t2_raw_to_js_value(context, bits));
        }
        if let Some((fp, name)) = fast_native {
            boa_core::native_function::call_native_fn_ptr_direct(
                callee_obj,
                fp,
                name,
                &this_val,
                &js_args,
                boa_core::vm::NativeSourceInfo::caller(),
                context,
            )
        } else {
            callee_obj.call(&this_val, &js_args, context)
        }
    };

    // Refresh in case the callee attached the first interrupt/sample handle or Latin-1 char table.
    exec.jcx.requests_flags_ptr = requests_flags_ptr(context);
    exec.jcx.perm_latin1_chars = context.perm_latin1_chars_ptr_or_null();

    match call_res {
        Ok(val) => {
            // Promote short Latin-1 native return strings into GC-managed nursery `StringCell`s
            // (`HEAP_STRING_TAG`) to avoid `t2_rc_pin_pool` growth and periodic `rc_pin_spill`
            // drains in tight loops (e.g. `path.resolve`, `URLSearchParams`, `URL.pathname`).
            if let Some(s) = val.as_string()
                && s.len() <= boa_core::object::string_cell::MAX_HEAP_STRING_BYTES
                && let boa_string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
            {
                if bytes.is_empty() {
                    return boa_core::value::inner::pack_string_leaf(
                        boa_string::StaticJsStrings::EMPTY_STRING,
                    )
                    .to_bits();
                }
                if bytes.len() == 1 {
                    let tbl = exec.jcx.perm_latin1_chars;
                    if tbl != 0 {
                        // SAFETY: `perm_latin1_chars` points to 256 immortal `PermSpace` raw bits.
                        return unsafe { *(tbl as *const u64).add(usize::from(bytes[0])) };
                    }
                    return boa_core::value::inner::pack_string_leaf(
                        boa_string::StaticJsStrings::latin1_char(bytes[0]),
                    )
                    .to_bits();
                }
                let cell = boa_core::object::string_cell::alloc_latin1_string_cell_in(
                    bytes.len(),
                    &mut context.heap,
                    |dst| dst.copy_from_slice(bytes),
                );
                if let Some(raw) = cell.to_raw_value() {
                    return boa_jit_abi::HEAP_STRING_TAG
                        | (raw.to_bits() & boa_jit_abi::POINTER_MASK);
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

extern "C" fn rt_t2_construct_generic(
    jcx: *mut JitContext,
    ctor_bits: u64,
    args_ptr: *const u64,
    argc_u64: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    // SAFETY: `exec.context` points to the live active `Context`.
    let context = unsafe { &mut *exec.context };
    let argc = usize::try_from(argc_u64).unwrap_or(0);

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
            callee_bits: ctor_bits,
            this_bits: UNDEFINED_BITS,
            args_ptr,
            argc,
        },
    );
    let _native_shadow = NativeShadowSyncGuard::sync_from(exec, context, exec.native_sp_head);
    if context
        .vm
        .requests
        .as_deref()
        .is_some_and(|r| r.flags.load(core::sync::atomic::Ordering::Relaxed) != 0)
        && let Err(err) = context.serve_requests()
    {
        context.vm.pending_exception = Some(err);
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    }

    let args_slice: &[u64] = if argc == 0 || args_ptr.is_null() {
        &[]
    } else {
        // SAFETY: `args_ptr` points to `argc` contiguous stack `u64` words in the T2 caller frame.
        unsafe { core::slice::from_raw_parts(args_ptr, argc) }
    };

    let Some(ctor_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(ctor_bits)) else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("not a constructor")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };
    let (fast_cell_ctor, fast_ctor) =
        if let Some(nf) = cell_try_downcast_ref::<NativeFunctionObject>(ctor_cell) {
            (
                nf.same_realm_fast_cell_ctor(context.realm()),
                nf.same_realm_ctor_fn_ptr(context.realm()),
            )
        } else {
            (None, None)
        };
    let ctor_res = if let Some((fp, name)) = fast_cell_ctor {
        if args_slice.len() <= 4 {
            let mut stack_args = [
                JsValue::undefined(),
                JsValue::undefined(),
                JsValue::undefined(),
                JsValue::undefined(),
            ];
            for (dst, &bits) in stack_args.iter_mut().zip(args_slice) {
                *dst = t2_raw_to_js_value(context, bits);
            }
            boa_core::native_function::construct_native_fast_cell_direct(
                ctor_cell,
                fp,
                name,
                &stack_args[..args_slice.len()],
                boa_core::vm::NativeSourceInfo::caller(),
                context,
            )
        } else {
            let mut js_args = Vec::with_capacity(args_slice.len());
            for &bits in args_slice {
                js_args.push(t2_raw_to_js_value(context, bits));
            }
            boa_core::native_function::construct_native_fast_cell_direct(
                ctor_cell,
                fp,
                name,
                &js_args,
                boa_core::vm::NativeSourceInfo::caller(),
                context,
            )
        }
    } else {
        let ctor_obj = cell_to_js_object::<ErasedObjectData>(ctor_cell);
        if args_slice.len() <= 4 {
            let mut stack_args = [
                JsValue::undefined(),
                JsValue::undefined(),
                JsValue::undefined(),
                JsValue::undefined(),
            ];
            for (dst, &bits) in stack_args.iter_mut().zip(args_slice) {
                *dst = t2_raw_to_js_value(context, bits);
            }
            let slice = &stack_args[..args_slice.len()];
            if let Some((fp, name, kind)) = fast_ctor {
                boa_core::native_function::construct_native_cell_ptr_direct(
                    ctor_obj,
                    fp,
                    name,
                    kind,
                    slice,
                    boa_core::vm::NativeSourceInfo::caller(),
                    context,
                )
            } else {
                ctor_obj
                    .construct(slice, None, context)
                    .map(|o| o.cell_ptr())
            }
        } else {
            let mut js_args = Vec::with_capacity(args_slice.len());
            for &bits in args_slice {
                js_args.push(t2_raw_to_js_value(context, bits));
            }
            if let Some((fp, name, kind)) = fast_ctor {
                boa_core::native_function::construct_native_cell_ptr_direct(
                    ctor_obj,
                    fp,
                    name,
                    kind,
                    &js_args,
                    boa_core::vm::NativeSourceInfo::caller(),
                    context,
                )
            } else {
                ctor_obj
                    .construct(&js_args, None, context)
                    .map(|o| o.cell_ptr())
            }
        }
    };

    // Refresh in case the constructor attached the first interrupt/sample handle or Latin-1 table.
    exec.jcx.requests_flags_ptr = requests_flags_ptr(context);
    exec.jcx.perm_latin1_chars = context.perm_latin1_chars_ptr_or_null();

    match ctor_res {
        Ok(cell) => cell
            .to_raw_value()
            .map_or(UNDEFINED_BITS, RawValue::to_bits),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Zero-`Match`, zero-`RawGlobalSlot`, `HeapString`-aware fast path for `RegExp.prototype.exec(s)`
/// using stack-allocated capture buffers and R2 JIT `find_into_fast_str`.
fn try_direct_regexp_exec_fast(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    callee_bits: u64,
    this_bits: u64,
    args_ptr: *const u64,
    args_slice: &[u64],
) -> Option<u64> {
    let arg0_bits = *args_slice.first()?;
    let arg0_raw = RawValue::from_bits(arg0_bits);
    if !arg0_raw.is_any_string() {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    let expected = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .regexp_exec?;
    let is_exec = cell_try_downcast_ref::<NativeFunctionObject>(callee_cell)
        .and_then(|nf| nf.f.as_fn_ptr())
        .is_some_and(|fp| ptr::fn_addr_eq(fp, expected));
    if !is_exec {
        return None;
    }
    let rx_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(this_bits))?;
    let mut caps = [None; 16];
    let (m_start, m_end, cap_count) =
        match RegExp::try_exec_raw_fast_match(rx_cell, arg0_raw, context, &mut caps) {
            FastExecRawMatch::NoMatch => return Some(NULL_BITS),
            FastExecRawMatch::Matched {
                start,
                end,
                cap_count,
            } => {
                if let Some(arr_cell) = RegExp::try_bump_match_cell_from_raw(
                    arg0_raw,
                    start,
                    end,
                    &caps[..cap_count],
                    false,
                    context,
                    &mut exec.jcx.bump,
                ) {
                    return Some(
                        arr_cell
                            .to_raw_value()
                            .map_or(UNDEFINED_BITS, RawValue::to_bits),
                    );
                }
                (start, end, cap_count)
            }
            FastExecRawMatch::Fallback => return None,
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
            callee_bits,
            this_bits,
            args_ptr,
            argc: args_slice.len(),
        },
    );

    let arr_cell =
        RegExp::build_match_cell_from_raw(arg0_raw, m_start, m_end, &caps[..cap_count], context)?;
    Some(
        arr_cell
            .to_raw_value()
            .map_or(UNDEFINED_BITS, RawValue::to_bits),
    )
}

fn try_direct_regexp_exec(
    exec: &mut T2ExecCtx,
    context: &mut Context,
    callee_bits: u64,
    this_bits: u64,
    args_slice: &[u64],
) -> Option<u64> {
    let arg0_bits = *args_slice.first()?;
    let arg0_raw = RawValue::from_bits(arg0_bits);
    if !arg0_raw.is_any_string() {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    let expected = boa_core::builtins::hooks::hooks()
        .fast_builtin_fns
        .regexp_exec?;
    let is_exec = cell_try_downcast_ref::<NativeFunctionObject>(callee_cell)
        .and_then(|nf| nf.f.as_fn_ptr())
        .is_some_and(|fp| ptr::fn_addr_eq(fp, expected));
    if !is_exec {
        return None;
    }
    let this_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(this_bits))?;
    let rx_obj = cell_to_js_object::<ErasedObjectData>(this_cell)
        .downcast::<RegExp>()
        .ok()?;
    let owned_input = if arg0_raw.tag() == ValueTag::HeapString {
        Some(boa_core::object::string_cell::raw_to_js_string(arg0_raw)?)
    } else {
        None
    };
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    let res = if let Some(ref owned) = owned_input {
        RegExp::abstract_builtin_exec(rx_obj, owned, context)
    } else {
        let str_ptr = NonNull::new(ptr::with_exposed_provenance_mut(
            arg0_raw.as_pointer_addr()?,
        ))?;
        // SAFETY: `arg0_raw` is a live `STRING_TAG` value kept alive by the caller's T2 frame;
        // wrapping in `ManuallyDrop` borrows `&JsString` without touching refcount.
        let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
        RegExp::abstract_builtin_exec(rx_obj, &input, context)
    };
    match res {
        Ok(Some(arr)) => Some(
            arr.cell_ptr()
                .to_raw_value()
                .map_or(UNDEFINED_BITS, RawValue::to_bits),
        ),
        Ok(None) => Some(NULL_BITS),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            Some(UNDEFINED_BITS)
        }
    }
}

pub(super) struct DirectShadowGuard {
    context: *mut Context,
}

impl DirectShadowGuard {
    #[inline]
    pub(super) fn push(context: &mut Context, source_info: *const SourceInfo) -> Self {
        // SAFETY: `source_info` points to heap-boxed `OptCode::source_info`, which stays live and
        // unmoved until this guard pops before returning from `try_direct_t2_call`.
        let lent = unsafe { Lent::lend(&*source_info) };
        context.vm.shadow_stack.push_bytecode(0, lent);
        Self {
            context: ptr::from_mut(context),
        }
    }
}

impl Drop for DirectShadowGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `context` outlives the guard across the direct T2 call.
        unsafe { (*self.context).vm.shadow_stack.pop() };
    }
}

pub(super) fn compute_fast_call_limit(context: &Context, parent_fast_depth: usize) -> u32 {
    let opts = context.vm.jit_options;
    if opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
    {
        return 0;
    }
    let active_sp = crate::baseline::state::jit_state(context)
        .active_t2_safepoints
        .len();
    let used_native = active_sp
        .max(context.vm.host_call_depth)
        .saturating_add(parent_fast_depth);
    let rem_native = MAX_T2_NATIVE_DEPTH.saturating_sub(used_native);
    let total_depth = context
        .vm
        .frames
        .len()
        .saturating_add(active_sp)
        .saturating_add(parent_fast_depth);
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(total_depth);
    let rem_rec = avail.saturating_sub(usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) + 1);
    u32::try_from(rem_native.min(rem_rec)).unwrap_or(u32::MAX)
}

fn try_direct_t2_call(
    parent_exec: &mut T2ExecCtx,
    context: &mut Context,
    callee_bits: u64,
    this_bits: u64,
    args_ptr: *const u64,
    args_slice: &[u64],
) -> Option<u64> {
    let parent_native_depth = parent_exec.fast_call_depth as usize;
    let opts = context.vm.jit_options;
    let active_sp = crate::baseline::state::jit_state(context)
        .active_t2_safepoints
        .len();
    if opts.deopt_stress != DeoptStress::Off
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
        || active_sp.saturating_add(parent_native_depth) >= MAX_T2_NATIVE_DEPTH
        || context
            .vm
            .host_call_depth
            .saturating_add(parent_native_depth)
            >= MAX_T2_NATIVE_DEPTH
    {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    if !cell_is_function(callee_cell) {
        return None;
    }
    let fc = cell_function_feedback_cell(callee_cell)?;
    let fb = FeedbackCell::from_cell(fc).vector()?;
    let opt_cell = match FeedbackVector::optimized_code(fb) {
        Some(opt) => opt,
        None => {
            if (FeedbackVector::flags(fb) & feedback_flags::NO_SPECULATION) != 0 {
                return None;
            }
            let sfi = cell_function_sfi(callee_cell)?;
            let base = SharedFunctionInfo::from_cell(sfi).baseline_code_cell()?;
            let cur_global = context.vm.frame().realm.global_object().cell_ptr();
            let shared = super::try_reuse_shared_opt_code(base, cur_global)?;
            FeedbackVector::set_optimized_code(fb, Some(shared));
            shared
        }
    };

    let total_depth = context
        .vm
        .frames
        .len()
        .saturating_add(active_sp)
        .saturating_add(parent_native_depth);
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(total_depth);
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) + 1 {
        return None;
    }

    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`; read-only checks never GC.
    let (
        entry_ptr,
        const_pool_ptr,
        inv_ptr,
        max_args,
        uses_this,
        is_strict,
        is_pure,
        has_alloc,
        may_gc,
        has_for_of_handlers,
        env_idx,
        uses_env_chain,
        global_env_len,
        fast_flags,
        realm_global_raw,
        cached_env_fn_raw,
        cached_env_ctx_raw,
        source_info_ptr,
    ) = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if !opt.direct_call_ok || opt.osr_pc.is_some() || opt.is_invalidated() {
            return None;
        }
        if let Some(exp_fn) = boa_heap::cell_ptr_from_raw_value(opt.expected_fn.get())
            && exp_fn != callee_cell
        {
            return None;
        }
        let dep_mask = opt.fast.dep_protector_mask;
        if dep_mask != 0 && (context.protectors().intact_mask() & dep_mask) != dep_mask {
            opt.invalidate();
            return None;
        }
        if !opt.dependencies.is_empty() && !dependencies_intact(context, &opt.dependencies) {
            opt.invalidate();
            return None;
        }
        (
            opt.entry_ptr(),
            opt.const_pool_ptr(),
            opt.invalidated_ptr(),
            opt.max_arg_count as usize,
            opt.uses_this,
            opt.is_strict,
            opt.is_pure_read_only,
            opt.has_alloc,
            opt.may_gc,
            opt.has_for_of_handlers,
            opt.env_stack_idx,
            opt.uses_env_chain,
            opt.global_env_len,
            opt.fast.flags,
            opt.fast.realm_global.get(),
            opt.fast.cached_env_fn.get(),
            opt.fast.cached_env_ctx.get(),
            ptr::from_ref(opt.source_info.as_ref()),
        )
    };

    if uses_this && !is_strict && !RawValue::from_bits(this_bits).is_object() {
        return None;
    }
    let cur_global = context.vm.frame().realm.global_object().cell_ptr();
    let env_bits = if env_idx.is_none() && !uses_env_chain && global_env_len.is_none() {
        if realm_global_raw.as_pointer_addr() != Some(cur_global.addr()) {
            return None;
        }
        UNDEFINED_BITS
    } else if global_env_len.is_none()
        && realm_global_raw.as_pointer_addr() == Some(cur_global.addr())
        && !context.vm.frame().realm.environment().poisoned()
        && cached_env_fn_raw.as_pointer_addr() == Some(callee_cell.addr())
    {
        cached_env_ctx_raw.to_bits()
    } else if global_env_len.is_none()
        && realm_global_raw.as_pointer_addr() == Some(cur_global.addr())
        && (fast_flags & OPT_FAST_TOP_CTX) != 0
        && !context.vm.frame().realm.environment().poisoned()
    {
        // Multi-closure fast path: load each closure's own top `ContextCell` directly without
        // overwriting `cached_env_fn` or triggering `mark_dirty_cell(opt_cell)` write barriers.
        read_top_context_bits(callee_cell)?
    } else {
        let (fn_global, env_clean, bits) = cell_function_direct_info(callee_cell, env_idx)?;
        if fn_global != cur_global || !env_clean {
            return None;
        }
        if let Some(expected_len) = global_env_len {
            let env = context.vm.frame().realm.environment();
            if env
                .kind()
                .as_global()
                .is_none_or(|g| g.bindings().borrow().len() != expected_len)
            {
                return None;
            }
        } else if realm_global_raw.as_pointer_addr() == Some(cur_global.addr())
            && let Some(fn_raw) = callee_cell.to_raw_value()
        {
            // SAFETY: `opt_cell` is live; both fields are traced by `OptCode::trace` with WB.
            unsafe {
                let opt = OptCode::from_cell(opt_cell);
                opt.fast.cached_env_fn.set(fn_raw);
                opt.fast.cached_env_ctx.set(RawValue::from_bits(bits));
            }
            boa_heap::mark_dirty_cell(opt_cell);
        }
        bits
    };

    let mut args_uninit = core::mem::MaybeUninit::<[u64; ARGS_BUF_LEN]>::uninit();
    let args_base = args_uninit.as_mut_ptr().cast::<u64>();
    let needed_args = max_args.min(MAX_T2_ARGS as usize);
    let copy_len = args_slice.len().min(needed_args);
    // SAFETY: `needed_args <= MAX_T2_ARGS < ENV_PARAM_IDX < THIS_PARAM_IDX < ARGS_BUF_LEN`, and
    // compiled T2 code only reads `0..max_args`, `THIS_PARAM_IDX`, and `ENV_PARAM_IDX`.
    unsafe {
        if copy_len > 0 {
            ptr::copy_nonoverlapping(args_slice.as_ptr(), args_base, copy_len);
        }
        for i in copy_len..needed_args {
            args_base.add(i).write(UNDEFINED_BITS);
        }
        args_base.add(usize::from(THIS_PARAM_IDX)).write(this_bits);
        args_base.add(usize::from(ENV_PARAM_IDX)).write(env_bits);
    }

    let is_gc_free_leaf = !has_alloc && !may_gc;
    let parent_had_bump = parent_exec.bump_start != 0;
    let sp_guard = if is_gc_free_leaf {
        None
    } else {
        let parent_opt_cell = CellPtr::from_addr(parent_exec.opt_cell)?;
        Some(T2SafepointGuard::push(
            context,
            ActiveT2Safepoint {
                opt_cell: parent_opt_cell,
                ret_pc: parent_exec.safepoint_ret_pc,
                caller_sp: parent_exec.safepoint_caller_sp,
                callee_bits,
                this_bits,
                args_ptr,
                argc: args_slice.len(),
            },
        ))
    };

    let init_self_depth =
        MAX_T2_SELF_RECURSION.saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
    let cur_global_raw = cur_global.to_raw_value().unwrap_or(RawValue::UNDEFINED);
    let prot_mask_ptr = context.protectors().intact_mask_ptr();
    let env_poison_ptr = context
        .vm
        .frame()
        .realm
        .environment()
        .global_poisoned_flag_ptr()
        .unwrap_or(ptr::null());
    let child_fast_limit = compute_fast_call_limit(context, parent_native_depth + 1);
    // Reuse parent's deopt buffer: only written on cold `Status::Deopt` and consumed before return.
    let child_rc_base = crate::baseline::state::jit_state(context)
        .t2_rc_pin_pool
        .len();
    let mut child_exec = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            runtime_table: parent_exec.jcx.runtime_table,
            deopt_buf: parent_exec.jcx.deopt_buf,
            const_pool: const_pool_ptr,
            code_invalidated: inv_ptr,
            self_depth: init_self_depth,
            self_entry: entry_ptr as usize,
            requests_flags_ptr: requests_flags_ptr(context),
            perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        opt_cell: opt_cell.addr(),
        bump_start: 0,
        safepoint_ret_pc: 0,
        safepoint_caller_sp: 0,
        last_deopt_id: u32::MAX,
        rc_pin_spill: false,
        rc_pin_base: child_rc_base,
        active_generic_iters: 0,
        native_sp_head: ptr::null(),
        shadow_synced_head: ptr::null(),
        cur_global_bits: core::cell::Cell::new(cur_global_raw),
        protectors_mask_ptr: prot_mask_ptr,
        global_env_poisoned_ptr: env_poison_ptr,
        fast_call_depth: 0,
        fast_call_limit: child_fast_limit,
        iter_entry_val: core::cell::Cell::new(RawValue::UNDEFINED),
        rc_pin_bytes: 0,
        direct_args_ptr: args_slice.as_ptr(),
        direct_argc: u32::try_from(args_slice.len()).unwrap_or(u32::MAX),
    };

    // Relay live TLAB bump window directly from caller to callee to avoid double sync/refresh on
    // every nested call; commit to `Heap` only when the callee cannot reuse it directly.
    let relayed_bump = has_alloc && parent_had_bump;
    if relayed_bump {
        child_exec.jcx.bump = parent_exec.jcx.bump;
        child_exec.bump_start = parent_exec.bump_start;
        parent_exec.jcx.bump = Bump::default();
        parent_exec.bump_start = 0;
    } else {
        if parent_had_bump && !is_gc_free_leaf {
            sync_jit_bump(parent_exec, &mut context.heap);
        }
        if has_alloc {
            refresh_jit_bump(&mut child_exec, &context.heap);
        }
    }
    let base_iter_len = context.vm.frame().iterators.len();
    let _native_shadow =
        NativeShadowSyncGuard::sync_from(parent_exec, context, parent_exec.native_sp_head);
    let shadow_guard = DirectShadowGuard::push(context, source_info_ptr);
    let exec_guard = T2ActiveExecGuard::push(context, &raw const child_exec);

    let mut out_ret = UNDEFINED_BITS;
    // SAFETY: `entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `child_exec`, `args_base`, and `out_ret` remain live, and nested GC safepoints pin `opt_cell`.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(entry_ptr);
        func(&raw mut child_exec.jcx, args_base, &raw mut out_ret)
    };
    drop(exec_guard);
    drop(shadow_guard);

    if status == Status::Ok as u32 {
        if relayed_bump {
            if child_exec.bump_start != 0 {
                parent_exec.jcx.bump = child_exec.jcx.bump;
                parent_exec.bump_start = child_exec.bump_start;
            } else {
                refresh_jit_bump(parent_exec, &context.heap);
            }
        } else {
            if has_alloc {
                sync_jit_bump(&mut child_exec, &mut context.heap);
            }
            if parent_had_bump && !is_gc_free_leaf {
                refresh_jit_bump(parent_exec, &context.heap);
            }
        }
        drop(sp_guard);
        if is_external_rc_bits(out_ret) {
            let retained = TracedValue::clone_from_raw(RawValue::from_bits(out_ret));
            crate::baseline::state::jit_state_mut(context)
                .t2_rc_pin_pool
                .truncate(child_rc_base);
            pin_rc_return(parent_exec, context, retained);
        } else if crate::baseline::state::jit_state(context)
            .t2_rc_pin_pool
            .len()
            != child_rc_base
        {
            crate::baseline::state::jit_state_mut(context)
                .t2_rc_pin_pool
                .truncate(child_rc_base);
        }
        return Some(out_ret);
    }

    // Cold `Exception` or `Deopt` path: ensure all TLAB bump progress is committed before VM/GC.
    if has_alloc || child_exec.bump_start != 0 {
        sync_jit_bump(&mut child_exec, &mut context.heap);
    }
    if parent_had_bump && is_gc_free_leaf {
        sync_jit_bump(parent_exec, &mut context.heap);
    }
    if status == Status::Exception as u32 {
        crate::baseline::state::jit_state_mut(context)
            .t2_rc_pin_pool
            .truncate(child_rc_base);
        let is_engine_err = context
            .vm
            .pending_exception
            .as_ref()
            .is_some_and(|e| e.as_engine().is_some());
        if !is_engine_err {
            if child_exec.active_generic_iters > 0 {
                close_active_generic_iters_on_throw(
                    context,
                    child_exec.active_generic_iters,
                    base_iter_len,
                );
            }
            if has_for_of_handlers && !context.protectors().is_intact(ProtectorKind::ArrayIterator)
            {
                close_invalidated_array_iter_on_throw(context);
            }
        }
        if parent_had_bump {
            refresh_jit_bump(parent_exec, &context.heap);
        }
        drop(sp_guard);
        parent_exec.jcx.pending_exception = 1;
        return Some(UNDEFINED_BITS);
    }

    // Re-read live `opt_cell` from `FeedbackVector` in case a nested GC relocated it while
    // `child_exec` was not on the safepoint stack (though active safepoints pin it).
    let live_opt_cell = FeedbackVector::optimized_code(fb).unwrap_or(opt_cell);
    let opt_root = TempRoot::new(live_opt_cell);
    // If the callee was a GC-free leaf that cold-deoptimized (e.g. shape mismatch), push a
    // safepoint for the parent before re-entering the VM interpreter (which can trigger GC).
    let _cold_sp_guard = if sp_guard.is_none()
        && let Some(parent_opt_cell) = CellPtr::from_addr(parent_exec.opt_cell)
    {
        Some(T2SafepointGuard::push(
            context,
            ActiveT2Safepoint {
                opt_cell: parent_opt_cell,
                ret_pc: parent_exec.safepoint_ret_pc,
                caller_sp: parent_exec.safepoint_caller_sp,
                callee_bits,
                this_bits,
                args_ptr,
                argc: args_slice.len(),
            },
        ))
    } else {
        None
    };
    // `Status::Deopt`: pure read-only callees safely fall back to standard `callee_obj.call`.
    if is_pure {
        if child_exec.rc_pin_spill {
            // SAFETY: `opt_root` roots the live `OptCode`.
            unsafe { OptCode::from_cell(opt_root.cell_ptr()).invalidated.set(0) };
        }
        crate::baseline::state::jit_state_mut(context)
            .t2_rc_pin_pool
            .truncate(child_rc_base);
        if parent_had_bump {
            refresh_jit_bump(parent_exec, &context.heap);
        }
        return None;
    }

    // SAFETY: `parent_exec.jcx.deopt_buf` points to the live `[u64; MAX_DEOPT_SLOTS]` buffer
    // populated by `child_exec`'s deopt exit up to `value_reprs.len() (+ 1 if after_call)`.
    let deopt_buf = unsafe { &*(parent_exec.jcx.deopt_buf as *const [u64; MAX_DEOPT_SLOTS]) };
    // Non-pure callee deoptimized mid-flight: materialize its JS frame and finish in T1/T0.
    let res = resume_deopted_direct_t2(
        context,
        callee_cell,
        this_bits,
        args_slice,
        &opt_root,
        child_exec.last_deopt_id,
        deopt_buf,
        child_exec.rc_pin_spill,
        base_iter_len,
        child_exec.active_generic_iters,
    );
    crate::baseline::state::jit_state_mut(context)
        .t2_rc_pin_pool
        .truncate(child_rc_base);
    if parent_had_bump {
        refresh_jit_bump(parent_exec, &context.heap);
    }
    match res {
        Ok(val) => {
            let traced = TracedValue::from_js_value(val);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(parent_exec, context, traced);
            }
            Some(bits)
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            parent_exec.jcx.pending_exception = 1;
            Some(UNDEFINED_BITS)
        }
    }
}

/// Direct (non-safepoint) `RuntimeFn` entries populated without native trampolines.
pub(crate) fn build_runtime_table_direct() -> [usize; RuntimeFn::COUNT] {
    let mut table = [0usize; RuntimeFn::COUNT];
    for &(rf, ptr) in &[
        (RuntimeFn::Deoptimize, rt_t2_deoptimize as *const u8),
        (RuntimeFn::TieringCheck, rt_t2_poll_requests as *const u8),
        (RuntimeFn::WriteBarrier, rt_t2_write_barrier as *const u8),
        (
            RuntimeFn::GetNamedGeneric,
            rt_t2_get_global_decl as *const u8,
        ),
        (
            RuntimeFn::SetNamedGeneric,
            rt_t2_store_inobject_rc as *const u8,
        ),
        (RuntimeFn::StrictEq, rt_t2_strict_eq as *const u8),
        (RuntimeFn::MapGet, rt_t2_map_get as *const u8),
        (RuntimeFn::MapSet, rt_t2_map_set as *const u8),
        (RuntimeFn::MapHas, rt_t2_map_has as *const u8),
        (RuntimeFn::MapDelete, rt_t2_map_delete as *const u8),
        (RuntimeFn::SetAdd, rt_t2_set_add as *const u8),
        (RuntimeFn::SetHas, rt_t2_set_has as *const u8),
        (RuntimeFn::SetDelete, rt_t2_set_delete as *const u8),
        (RuntimeFn::StringChar, rt_t2_string_char as *const u8),
        (RuntimeFn::StringCmp, rt_t2_string_cmp as *const u8),
        (RuntimeFn::ParseFloat, rt_t2_parse_float as *const u8),
        (RuntimeFn::ToNumber, rt_t2_to_number as *const u8),
        (RuntimeFn::WeakMapGet, rt_t2_weak_map_get as *const u8),
        (RuntimeFn::WeakMapSet, rt_t2_weak_map_set as *const u8),
        (RuntimeFn::WeakMapHas, rt_t2_weak_map_has as *const u8),
        (RuntimeFn::WeakMapDelete, rt_t2_weak_map_delete as *const u8),
        (RuntimeFn::TypeOf, rt_t2_typeof as *const u8),
        (RuntimeFn::GetActualArgc, rt_t2_get_actual_argc as *const u8),
        (RuntimeFn::GetActualArg, rt_t2_get_actual_arg as *const u8),
    ] {
        table[rf.index()] = ptr as usize;
    }
    table
}

/// Process-wide direct-only `RuntimeFn` fallback table pointer (used when executable memory is
/// unavailable).
pub(crate) fn direct_runtime_table_ptr() -> usize {
    static DIRECT_TABLE: std::sync::OnceLock<[usize; RuntimeFn::COUNT]> =
        std::sync::OnceLock::new();
    DIRECT_TABLE
        .get_or_init(build_runtime_table_direct)
        .as_ptr() as usize
}

/// Number of safepoint-wrapped T2 runtime helpers in [`t2_safepoint_targets`].
pub(crate) const T2_SAFEPOINT_TARGET_COUNT: usize = 27;

/// Canonical `(RuntimeFn, target_fn_ptr)` list of all T2 safepoint-wrapped helpers.
pub(crate) fn t2_safepoint_targets() -> [(RuntimeFn, usize); T2_SAFEPOINT_TARGET_COUNT] {
    [
        (RuntimeFn::AllocSlow, rt_t2_alloc_slow as *const u8 as usize),
        (
            RuntimeFn::ConstructGeneric,
            rt_t2_construct_generic as *const u8 as usize,
        ),
        (
            RuntimeFn::AddGeneric,
            rt_t2_add_generic as *const u8 as usize,
        ),
        (
            RuntimeFn::GetKeyedGeneric,
            rt_t2_array_push_slow as *const u8 as usize,
        ),
        (
            RuntimeFn::SetKeyedGeneric,
            rt_t2_set_keyed_generic as *const u8 as usize,
        ),
        (
            RuntimeFn::ToBoolean,
            rt_t2_regexp_exec_bool as *const u8 as usize,
        ),
        (
            RuntimeFn::SetArrayLength,
            rt_t2_set_array_length as *const u8 as usize,
        ),
        (
            RuntimeFn::ConcatSlice,
            rt_t2_concat_slice as *const u8 as usize,
        ),
        (RuntimeFn::AddChain, rt_t2_add_chain as *const u8 as usize),
        (
            RuntimeFn::StringAppendOwned,
            rt_t2_string_append_owned as *const u8 as usize,
        ),
        (
            RuntimeFn::StringAppendChain,
            rt_t2_string_append_chain as *const u8 as usize,
        ),
        (RuntimeFn::NewMap, rt_t2_new_map as *const u8 as usize),
        (RuntimeFn::NewSet, rt_t2_new_set as *const u8 as usize),
        (
            RuntimeFn::GetSyncIter,
            rt_t2_get_sync_iter as *const u8 as usize,
        ),
        (RuntimeFn::IterStep, rt_t2_iter_step as *const u8 as usize),
        (
            RuntimeFn::ReflectGet,
            rt_t2_reflect_get as *const u8 as usize,
        ),
        (RuntimeFn::In, rt_t2_in as *const u8 as usize),
        (
            RuntimeFn::InstanceOf,
            rt_t2_instance_of as *const u8 as usize,
        ),
        (
            RuntimeFn::RegExpExec,
            rt_t2_regexp_exec as *const u8 as usize,
        ),
        (
            RuntimeFn::RegExpTest,
            rt_t2_regexp_test as *const u8 as usize,
        ),
        (
            RuntimeFn::StringStartsWith,
            rt_t2_string_starts_with as *const u8 as usize,
        ),
        (
            RuntimeFn::StringEndsWith,
            rt_t2_string_ends_with as *const u8 as usize,
        ),
        (
            RuntimeFn::StringSlice,
            rt_t2_string_slice as *const u8 as usize,
        ),
        (
            RuntimeFn::StringIndexOf,
            rt_t2_string_index_of as *const u8 as usize,
        ),
        (
            RuntimeFn::StringIncludes,
            rt_t2_string_includes as *const u8 as usize,
        ),
        (
            RuntimeFn::HasOwnProperty,
            rt_t2_has_own_property as *const u8 as usize,
        ),
        (
            RuntimeFn::CreateForInIter,
            rt_t2_create_for_in_iter as *const u8 as usize,
        ),
    ]
}

pub(super) fn dependencies_intact(context: &Context, deps: &[Dependency]) -> bool {
    let protectors = context.protectors();
    for &dep in deps {
        if let Dependency::Protector(pid) = dep {
            let kind = match pid.raw() {
                0 => ProtectorKind::NoElements,
                1 => ProtectorKind::ArraySpecies,
                2 => ProtectorKind::ArrayIterator,
                3 => ProtectorKind::TypedArrayLength,
                4 => ProtectorKind::RegExpExec,
                5 => ProtectorKind::StringIterator,
                6 => ProtectorKind::MapIterator,
                7 => ProtectorKind::SetIterator,
                8 => ProtectorKind::PromiseThen,
                9 => ProtectorKind::PromiseResolve,
                _ => return false,
            };
            if !protectors.is_intact(kind) {
                return false;
            }
        }
    }
    true
}

fn should_force_stress_deopt(stress: DeoptStress, opt: &OptCode) -> bool {
    match stress {
        DeoptStress::Off => false,
        DeoptStress::First => {
            let n = opt.stress_hits.get();
            opt.stress_hits.set(n.saturating_add(1));
            n == 0
        }
        DeoptStress::Random { seed, probability } => {
            let n = opt.stress_hits.get();
            opt.stress_hits.set(n.saturating_add(1));
            let mut x = seed.wrapping_add(u64::from(n).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            #[allow(clippy::cast_precision_loss)]
            let unit = ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
            unit < probability
        }
    }
}

fn env_chain_intact(
    context: &Context,
    uses_env_chain: bool,
    global_env_len: Option<usize>,
) -> (bool, bool) {
    if uses_env_chain || global_env_len.is_some() {
        let global = context.vm.frame().realm.environment();
        let clean = !global.poisoned()
            && context
                .vm
                .frame()
                .environments
                .current_declarative_ref(global)
                .is_some_and(|env| !env.with() && !env.poisoned());
        if !clean {
            return (false, false);
        }
    }
    if let Some(expected_len) = global_env_len {
        let env = context.vm.frame().realm.environment();
        let intact = env
            .kind()
            .as_global()
            .is_some_and(|g| g.bindings().borrow().len() == expected_len);
        if !intact {
            return (false, true);
        }
    }
    (true, false)
}

struct OptLaunch {
    entry_ptr: *const u8,
    const_pool_ptr: usize,
    inv_ptr: usize,
    max_args: usize,
    uses_this: bool,
    has_alloc: bool,
    has_for_of_handlers: bool,
    osr_entry_for_of: bool,
    env_idx: Option<u32>,
    init_self_depth: u32,
}

fn validate_opt_launch(context: &Context, opt_cell: CellPtr) -> Option<OptLaunch> {
    if crate::baseline::state::jit_state(context)
        .active_t2_safepoints
        .len()
        >= MAX_T2_NATIVE_DEPTH
        || context.vm.host_call_depth >= MAX_T2_NATIVE_DEPTH
    {
        return None;
    }
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_TOTAL_INLINE_DEPTH) {
        return None;
    }
    // SAFETY: Caller roots `opt_cell` via `TempRoot`; read-only checks never trigger GC.
    unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if opt.is_invalidated() {
            return None;
        }
        if let Some(exp_fn) = boa_heap::cell_ptr_from_raw_value(opt.expected_fn.get()) {
            let cur_fn = context
                .vm
                .frames
                .last()
                .filter(|f| f.function_index() < context.vm.stack.len())
                .and_then(|f| context.vm.stack.get_function(f))
                .map(|o| o.cell_ptr());
            if cur_fn != Some(exp_fn) {
                return None;
            }
        }
        if !dependencies_intact(context, &opt.dependencies) {
            opt.invalidate();
            return None;
        }
        let (ok, invalidate) = env_chain_intact(context, opt.uses_env_chain, opt.global_env_len);
        if !ok {
            if invalidate {
                opt.invalidate();
            }
            return None;
        }
        if should_force_stress_deopt(context.jit_options().deopt_stress, opt) {
            return None;
        }
        let init_self_depth = MAX_T2_SELF_RECURSION
            .saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
        Some(OptLaunch {
            entry_ptr: opt.entry_ptr(),
            const_pool_ptr: opt.const_pool_ptr(),
            inv_ptr: opt.invalidated_ptr(),
            max_args: opt.max_arg_count as usize,
            uses_this: opt.uses_this,
            has_alloc: opt.has_alloc,
            has_for_of_handlers: opt.has_for_of_handlers,
            osr_entry_for_of: opt.osr_entry_for_of,
            env_idx: opt.env_stack_idx,
            init_self_depth,
        })
    }
}

/// Executes the active top JS frame in compiled T2 machine code.
///
/// Returns `Some(ControlFlow)` when the frame completed (`Status::Ok`) or threw
/// (`Status::Exception`), and `None` when it deoptimized (`Status::Deopt`) so the caller resumes
/// seamlessly in T1/T0 from the exact materialized `FrameState`.
pub(crate) fn execute_opt_frame(
    context: &mut Context,
    opt_cell: CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    let opt_root = TempRoot::new(opt_cell);
    let launch = validate_opt_launch(context, opt_root.cell_ptr())?;

    let mut args_buf = [RawValue::UNDEFINED.to_bits(); ARGS_BUF_LEN];
    if !populate_t2_args(
        context,
        &mut args_buf,
        launch.max_args,
        launch.uses_this,
        launch.env_idx,
    ) {
        return None;
    }
    invoke_opt_code(context, &opt_root, &launch, args_buf.as_ptr(), false)
}

/// Executes the active top JS frame starting from a compiled T2 OSR loop entry.
pub(crate) fn execute_osr_frame(
    context: &mut Context,
    opt_cell: CellPtr,
) -> Option<ControlFlow<CompletionRecord>> {
    let opt_root = TempRoot::new(opt_cell);
    let launch = validate_opt_launch(context, opt_root.cell_ptr())?;
    let mut osr_buf = [RawValue::UNDEFINED.to_bits(); OSR_BUF_LEN];
    if !populate_osr_args(
        context,
        &mut osr_buf,
        launch.max_args,
        launch.uses_this,
        launch.env_idx,
        launch.osr_entry_for_of,
    ) {
        return None;
    }
    invoke_opt_code(context, &opt_root, &launch, osr_buf.as_ptr(), true)
}

fn invoke_opt_code(
    context: &mut Context,
    opt_root: &TempRoot,
    launch: &OptLaunch,
    args_ptr: *const u64,
    is_osr: bool,
) -> Option<ControlFlow<CompletionRecord>> {
    let table_ptr = crate::baseline::state::jit_state_mut(context)
        .baseline
        .ensure_t2_runtime_table_ptr();
    let rc_base = crate::baseline::state::jit_state(context)
        .t2_rc_pin_pool
        .len();
    let (base_iter_len, init_active_generic_iters) = if is_osr && launch.osr_entry_for_of {
        let len = context.vm.frame().iterators.len();
        if len == 0 {
            return None;
        }
        (len - 1, 1u32)
    } else {
        (context.vm.frame().iterators.len(), 0u32)
    };
    let cur_global_raw = context
        .vm
        .frame()
        .realm
        .global_object()
        .cell_ptr()
        .to_raw_value()
        .unwrap_or(RawValue::UNDEFINED);
    let prot_mask_ptr = context.protectors().intact_mask_ptr();
    let env_poison_ptr = context
        .vm
        .frame()
        .realm
        .environment()
        .global_poisoned_flag_ptr()
        .unwrap_or(ptr::null());
    let fast_call_limit = compute_fast_call_limit(context, 0);
    let mut deopt_buf = core::mem::MaybeUninit::<[u64; MAX_DEOPT_SLOTS]>::uninit();
    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            block_mask: boa_jit_abi::IMMIX_BLOCK_MASK,
            runtime_table: table_ptr,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: launch.const_pool_ptr,
            code_invalidated: launch.inv_ptr,
            self_depth: launch.init_self_depth,
            self_entry: if is_osr { 0 } else { launch.entry_ptr as usize },
            requests_flags_ptr: requests_flags_ptr(context),
            perm_latin1_chars: context.perm_latin1_chars_ptr_or_null(),
            ..JitContext::default()
        },
        context: ptr::from_mut(context),
        opt_cell: opt_root.cell_ptr().addr(),
        bump_start: 0,
        safepoint_ret_pc: 0,
        safepoint_caller_sp: 0,
        last_deopt_id: u32::MAX,
        rc_pin_spill: false,
        rc_pin_base: rc_base,
        active_generic_iters: init_active_generic_iters,
        native_sp_head: ptr::null(),
        shadow_synced_head: ptr::null(),
        cur_global_bits: core::cell::Cell::new(cur_global_raw),
        protectors_mask_ptr: prot_mask_ptr,
        global_env_poisoned_ptr: env_poison_ptr,
        fast_call_depth: 0,
        fast_call_limit,
        iter_entry_val: core::cell::Cell::new(RawValue::UNDEFINED),
        rc_pin_bytes: 0,
        direct_args_ptr: ptr::null(),
        direct_argc: 0,
    };
    if launch.has_alloc {
        refresh_jit_bump(&mut exec_ctx, &context.heap);
    }

    let exec_guard = T2ActiveExecGuard::push(context, &raw const exec_ctx);
    let mut out_ret = RawValue::UNDEFINED.to_bits();
    // SAFETY: `launch.entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `exec_ctx`, `args_ptr`, and `out_ret` remain live for the duration of the call.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(launch.entry_ptr);
        func(&raw mut exec_ctx.jcx, args_ptr, &raw mut out_ret)
    };
    drop(exec_guard);
    if launch.has_alloc || exec_ctx.bump_start != 0 {
        sync_jit_bump(&mut exec_ctx, &mut context.heap);
    }

    match status {
        x if x == Status::Ok as u32 => {
            let ret_val = TracedValue::clone_from_raw(RawValue::from_bits(out_ret));
            crate::baseline::state::jit_state_mut(context)
                .t2_rc_pin_pool
                .truncate(rc_base);
            context.vm.set_return_value_raw(ret_val);
            Some(context.handle_return())
        }
        x if x == Status::Deopt as u32 => {
            // SAFETY: `deopt_buf` slots `0..live_values.len() (+1 if after_call)` were initialized
            // by the cold deopt exit, and `materialize_frame_chain_js` only reads those initialized slots.
            let deopt_slice = unsafe {
                core::slice::from_raw_parts(deopt_buf.as_ptr().cast::<u64>(), MAX_DEOPT_SLOTS)
            };
            if context.vm.pending_exception.is_some()
                && let Some(exc_pc) = unsafe {
                    OptCode::from_cell(opt_root.cell_ptr())
                        .try_exc_pc_for_deopt(exec_ctx.last_deopt_id)
                }
            {
                let flow = handle_t2_try_exception(
                    context,
                    opt_root,
                    exec_ctx.last_deopt_id,
                    deopt_slice,
                    exc_pc,
                    base_iter_len,
                );
                crate::baseline::state::jit_state_mut(context)
                    .t2_rc_pin_pool
                    .truncate(rc_base);
                return Some(flow);
            }
            let pushed_inlined = handle_t2_deopt(
                context,
                opt_root,
                exec_ctx.last_deopt_id,
                deopt_slice,
                is_osr,
                exec_ctx.rc_pin_spill,
                base_iter_len,
            );
            crate::baseline::state::jit_state_mut(context)
                .t2_rc_pin_pool
                .truncate(rc_base);
            if pushed_inlined {
                Some(ControlFlow::Continue(()))
            } else {
                None
            }
        }
        _ => {
            crate::baseline::state::jit_state_mut(context)
                .t2_rc_pin_pool
                .truncate(rc_base);
            let is_engine_err = context
                .vm
                .pending_exception
                .as_ref()
                .is_some_and(|e| e.as_engine().is_some());
            if !is_engine_err {
                if exec_ctx.active_generic_iters > 0 {
                    close_active_generic_iters_on_throw(
                        context,
                        exec_ctx.active_generic_iters,
                        base_iter_len,
                    );
                }
                if launch.has_for_of_handlers
                    && !context.protectors().is_intact(ProtectorKind::ArrayIterator)
                {
                    close_invalidated_array_iter_on_throw(context);
                }
            }
            Some(context.handle_throw())
        }
    }
}

/// Closes any active generic synchronous `for-of` iterators pushed during a T2 execution that
/// terminated abruptly with a thrown exception (LIFO order, preserving the original throw).
fn close_active_generic_iters_on_throw(
    context: &mut Context,
    active_count: u32,
    base_iter_len: usize,
) {
    let Some(err) = context.vm.pending_exception.take() else {
        return;
    };
    for _ in 0..active_count {
        if context.vm.frame().iterators.len() <= base_iter_len {
            break;
        }
        let Some(stored) = context.vm.frame_mut().iterators.pop() else {
            break;
        };
        let iter = stored.into_rooted_with_context(context);
        drop(iter.close(Err(err.clone()), context));
    }
    context.vm.pending_exception = Some(err);
}

/// Cold spec fallback: if a T2 frame with lowered array `for-of` loops threw after user code
/// installed a custom `%ArrayIteratorPrototype%.return` (invalidating `ArrayIterator`), invoke it
/// and ignore its result/error per ECMA-262 `IteratorClose` on `ThrowCompletion`.
pub(super) fn close_invalidated_array_iter_on_throw(context: &mut Context) {
    let saved = context.vm.pending_exception.take();
    let proto = context.intrinsics().objects().iterator_prototypes().array();
    if let Ok(ret) = proto.get(boa_core::js_str!("return"), context)
        && let Some(ret_fn) = ret.as_callable()
        && let Ok(arr) = boa_core::builtins::Array::array_create(0, None, context)
    {
        let iter = boa_core::builtins::array::ArrayIterator::create_array_iterator_at(
            arr.upcast(),
            boa_core::property::PropertyNameKind::Value,
            0,
            false,
            context,
        );
        drop(ret_fn.call(&iter.into(), &[], context));
    }
    context.vm.pending_exception = saved;
}

fn resolve_env_cell_bits(context: &Context, idx: u32) -> Option<u64> {
    let env = context.vm.frame().environments.get(idx as usize)?;
    let Environment::Declarative(decl) = env else {
        return None;
    };
    if decl.poisoned() {
        return None;
    }
    let ctx_cell = decl.context_cell()?;
    ctx_cell.to_raw_value().map(RawValue::to_bits)
}

fn populate_osr_args(
    context: &Context,
    osr_buf: &mut [u64; OSR_BUF_LEN],
    max_args: usize,
    uses_this: bool,
    env_idx: Option<u32>,
    osr_entry_for_of: bool,
) -> bool {
    let frame = context.vm.frame();
    let reg_count = frame.code_block.register_count as usize;
    let slot_count = reg_count + 1;
    let capped_args = max_args.min(MAX_T2_ARGS as usize);
    let needed = slot_count + 2 + capped_args + usize::from(osr_entry_for_of);
    if needed > OSR_BUF_LEN {
        return false;
    }
    let rp = frame.rp as usize;
    for (i, dst) in osr_buf[..reg_count].iter_mut().enumerate() {
        *dst = context.vm.stack.get_slot(rp + i).to_bits();
    }
    osr_buf[reg_count] = context.vm.get_return_value_raw().to_bits();
    if uses_this {
        if !frame.has_this_value_cached() {
            return false;
        }
        osr_buf[slot_count] = context.vm.stack.get_slot(frame.this_index()).to_bits();
    }
    if let Some(idx) = env_idx {
        let Some(bits) = resolve_env_cell_bits(context, idx) else {
            return false;
        };
        osr_buf[slot_count + 1] = bits;
    }
    let raw_args = context.vm.stack.get_arguments_raw(frame);
    let copy_len = raw_args.len().min(capped_args);
    for (dst, src) in osr_buf[slot_count + 2..slot_count + 2 + copy_len]
        .iter_mut()
        .zip(&raw_args[..copy_len])
    {
        *dst = src.to_bits();
    }
    if osr_entry_for_of {
        let iter_len = frame.iterators.len();
        let Ok(iter_len_i32) = i32::try_from(iter_len) else {
            return false;
        };
        if iter_len_i32 <= 0 {
            return false;
        }
        osr_buf[slot_count + 2 + capped_args] = RawValue::from_i32(-iter_len_i32).to_bits();
    }
    true
}

fn populate_t2_args(
    context: &Context,
    args_buf: &mut [u64; ARGS_BUF_LEN],
    max_args: usize,
    uses_this: bool,
    env_idx: Option<u32>,
) -> bool {
    let frame = context.vm.frame();
    if uses_this {
        if !frame.has_this_value_cached() {
            return false;
        }
        args_buf[usize::from(THIS_PARAM_IDX)] =
            context.vm.stack.get_slot(frame.this_index()).to_bits();
    }
    if let Some(idx) = env_idx {
        let Some(bits) = resolve_env_cell_bits(context, idx) else {
            return false;
        };
        args_buf[usize::from(ENV_PARAM_IDX)] = bits;
    }
    let raw_args = context.vm.stack.get_arguments_raw(frame);
    let copy_len = raw_args.len().min(max_args.min(MAX_T2_ARGS as usize));
    for (dst, src) in args_buf[..copy_len].iter_mut().zip(&raw_args[..copy_len]) {
        *dst = src.to_bits();
    }
    true
}

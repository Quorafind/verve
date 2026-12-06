//! T2 execution boundary, `RuntimeFn` dispatch table, and exact deoptimization materializer
//! (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{ManuallyDrop, offset_of};
use std::ops::ControlFlow;
use std::ptr::{self, NonNull};
use std::rc::Rc;

use boa_heap::{CellPtr, RawValue, ValueTag, Visitor};
use boa_jit_abi::{
    Bump, CELL_ALIGN, HOLE_BITS, INOBJECT_SLOTS_OFFSET, InstanceType, JitContext,
    MAX_T2_SELF_RECURSION, NULL_BITS, ObjectFlags, RuntimeFn, Status, UNDEFINED_BITS,
    feedback_flags,
};
use boa_masm::Assembler;
use boa_masm::exec::{ExecError, ExecRegion, LiveCode};
use boa_masm::x64::{Gpr, Mem, X64};
use boa_mir::{AllocId, ConstVal, DeoptReason, Dependency, FsValue, Repr, VirtualObject};
use boa_string::JsString;
use rustc_hash::FxHashMap;

use crate::Context;
use crate::builtins::function::{OrdinaryFunction, callee_parts, enter_ordinary_function};
use crate::builtins::{Array, RegExp};
use crate::environments::Environment;
use crate::error::JsNativeError;
use crate::heap::TracedValue;
use crate::native_function::{NativeFunctionObject, NativeFunctionPointer};
use crate::object::cell::{
    alloc_array_cell_in, alloc_ordinary_cell_in, cell_function_direct_info,
    cell_function_feedback_cell, cell_is_array, cell_is_function, cell_set_inobject,
    cell_try_downcast_ref,
};
use crate::object::protectors::ProtectorKind;
use crate::object::shape::v2::{ShapeCell, TempRoot};
use crate::object::{ErasedObjectData, JsObject, cell_to_js_object};
use crate::value::JsValue;
use crate::vm::baseline::code_cell::CodeCell;
use crate::vm::feedback::{FeedbackCell, FeedbackVector};
use crate::vm::options::DeoptStress;
use crate::vm::sfi::SharedFunctionInfo;
use crate::vm::source_info::SourceInfo;
use crate::vm::{CallFrame, CompletionRecord, Lent};

use super::code::OptCode;
use super::emit_mem::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};
use super::graph::MAX_T2_ARGS;
use super::osr::OSR_BUF_LEN;

/// Maximum number of deoptimization buffer slots supported per exit point.
pub(super) const MAX_DEOPT_SLOTS: usize = 256;
/// Maximum deoptimizations before marking a function `NO_SPECULATION` to prevent deopt loops.
const MAX_DEOPTS_BEFORE_BAIL: u16 = 8;
/// Maximum nested T2 frames on the native stack (via `CallGeneric` / `host_call_depth`) before
/// yielding to the flat VM loop, preventing OS stack overflow on 1 `MiB` Windows threads.
const MAX_T2_NATIVE_DEPTH: usize = 32;
/// Maximum external RC leaves pinned per active T2 frame before soft-deoptimizing to drain them.
const MAX_RC_PIN_POOL: usize = 1024;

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
pub(super) struct T2ExecCtx {
    pub(super) jcx: JitContext,
    pub(super) context: *mut Context,
    pub(super) opt_cell: usize,
    pub(super) bump_start: usize,
    pub(super) safepoint_ret_pc: usize,
    pub(super) safepoint_caller_sp: usize,
    pub(super) last_deopt_id: u32,
    pub(super) rc_pin_spill: bool,
    pub(super) rc_pin_base: usize,
}

const T2_SF_PC_OFFSET: i32 = offset_of!(T2ExecCtx, safepoint_ret_pc) as i32;
const T2_SF_SP_OFFSET: i32 = offset_of!(T2ExecCtx, safepoint_caller_sp) as i32;
const _: () = assert!(offset_of!(T2ExecCtx, jcx) == 0);

/// Bundle of shared T2 safepoint trampoline entry pointers for `build_runtime_table`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct T2Trampolines {
    pub(crate) call: *const u8,
    pub(crate) alloc: *const u8,
    pub(crate) construct: *const u8,
    pub(crate) add: *const u8,
    pub(crate) array_push: *const u8,
    pub(crate) set_keyed: *const u8,
    pub(crate) regexp_exec_bool: *const u8,
}

impl T2Trampolines {
    #[inline]
    #[must_use]
    pub(crate) const fn null() -> Self {
        Self {
            call: ptr::null(),
            alloc: ptr::null(),
            construct: ptr::null(),
            add: ptr::null(),
            array_push: ptr::null(),
            set_keyed: ptr::null(),
            regexp_exec_bool: ptr::null(),
        }
    }
}

/// Shared ~28-byte x86-64 safepoint trampoline capturing `[rsp]` (`ret_pc`) and `rsp + 8`
/// (`caller_sp`) into [`T2ExecCtx`] without altering stack alignment or argument registers.
#[derive(Debug)]
pub(crate) struct T2SafepointTrampoline {
    region: ExecRegion,
}

impl T2SafepointTrampoline {
    /// Emits and maps the shared `CallGeneric` safepoint trampoline.
    pub(crate) fn new_call_generic(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_call_generic as *const () as usize as u64)
    }

    /// Emits and maps the shared `AllocSlow` safepoint trampoline.
    pub(crate) fn new_alloc_slow(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_alloc_slow as *const () as usize as u64)
    }

    /// Emits and maps the shared `ConstructGeneric` safepoint trampoline.
    pub(crate) fn new_construct_generic(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_construct_generic as *const () as usize as u64)
    }

    /// Emits and maps the shared `AddGeneric` safepoint trampoline.
    pub(crate) fn new_add_generic(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_add_generic as *const () as usize as u64)
    }

    /// Emits and maps the shared `GetKeyedGeneric` (`array_push_slow`) safepoint trampoline.
    pub(crate) fn new_array_push_slow(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_array_push_slow as *const () as usize as u64)
    }

    /// Emits and maps the shared `SetKeyedGeneric` safepoint trampoline.
    pub(crate) fn new_set_keyed_generic(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_set_keyed_generic as *const () as usize as u64)
    }

    /// Emits and maps the shared `ToBoolean` (`regexp_exec_bool`) safepoint trampoline.
    pub(crate) fn new_regexp_exec_bool(live: &Rc<LiveCode>) -> Result<Self, ExecError> {
        Self::new_for_target(live, rt_t2_regexp_exec_bool as *const () as usize as u64)
    }

    pub(crate) fn new_for_target(live: &Rc<LiveCode>, target_addr: u64) -> Result<Self, ExecError> {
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
        let bytes = asm
            .finish()
            .map_err(|_| ExecError::MapFailed("T2 safepoint trampoline assembly failed".into()))?;
        let region = ExecRegion::new(&bytes, live, None)?;
        Ok(Self { region })
    }

    #[inline]
    #[must_use]
    pub(crate) fn entry_ptr(&self) -> *const u8 {
        self.region.as_ptr()
    }
}

/// Traces and pins all live heap objects across active T2 safepoint frames during Moving GC.
pub(crate) fn trace_active_t2_safepoints(active: &[ActiveT2Safepoint], visitor: &mut Visitor) {
    for sp in active {
        visitor.visit_cell(sp.opt_cell);
        visitor.visit_raw_value(RawValue::from_bits(sp.callee_bits));
        visitor.visit_raw_value(RawValue::from_bits(sp.this_bits));
        if sp.argc > 0 && !sp.args_ptr.is_null() {
            // SAFETY: `sp.args_ptr` points to `sp.argc` live `u64` slots on the suspended T2 stack.
            let args = unsafe { core::slice::from_raw_parts(sp.args_ptr, sp.argc) };
            for &bits in args {
                visitor.visit_raw_value(RawValue::from_bits(bits));
            }
        }
        // SAFETY: `sp.opt_cell` is a live `ManagedCell<OptCode>` pinned above for this collection.
        let opt = unsafe { OptCode::from_cell(sp.opt_cell) };
        for slot in &opt.const_pool {
            visitor.visit_raw_value(slot.get());
        }
        if let Some(rel) = sp.ret_pc.checked_sub(opt.entry_ptr() as usize)
            && let Ok(rel_u32) = u32::try_from(rel)
            && let Ok(idx) = opt.safepoints.binary_search_by_key(&rel_u32, |(pc, _)| *pc)
        {
            for &slot_off in &opt.safepoints[idx].1 {
                // SAFETY: Cranelift `user_stack_maps` guarantees `caller_sp + slot_off` is an
                // 8-byte aligned `Repr::Tagged` stack slot in the suspended T2 frame.
                let bits = unsafe { *((sp.caller_sp + slot_off as usize) as *const u64) };
                visitor.visit_raw_value(RawValue::from_bits(bits));
            }
        }
    }
}

struct T2SafepointGuard {
    context: *mut Context,
}

impl T2SafepointGuard {
    fn push(context: &mut Context, sp: ActiveT2Safepoint) -> Self {
        context.vm.active_t2_safepoints.push(sp);
        Self {
            context: ptr::from_mut(context),
        }
    }
}

impl Drop for T2SafepointGuard {
    fn drop(&mut self) {
        // SAFETY: `context` outlives the guard across the entire runtime call.
        unsafe { (*self.context).vm.active_t2_safepoints.pop() };
    }
}

#[inline]
const fn is_external_rc_bits(bits: u64) -> bool {
    matches!(
        RawValue::from_bits(bits).tag(),
        ValueTag::String | ValueTag::Symbol | ValueTag::BigInt
    )
}

fn pin_rc_return(exec: &mut T2ExecCtx, context: &mut Context, traced: TracedValue) {
    context.vm.t2_rc_pin_pool.push(traced);
    if context
        .vm
        .t2_rc_pin_pool
        .len()
        .saturating_sub(exec.rc_pin_base)
        >= MAX_RC_PIN_POOL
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
fn refresh_jit_bump(exec: &mut T2ExecCtx, heap: &boa_heap::Heap) {
    let w = heap.jit_bump_window();
    exec.jcx.bump = w;
    exec.bump_start = w.cursor;
}

#[inline]
fn sync_jit_bump(exec: &mut T2ExecCtx, heap: &mut boa_heap::Heap) {
    let end = exec.jcx.bump.cursor;
    if end > exec.bump_start {
        heap.commit_jit_bump(exec.bump_start, end);
    }
    exec.jcx.bump = Bump::default();
    exec.bump_start = 0;
}

struct T2BumpRefreshGuard {
    exec: *mut T2ExecCtx,
}

impl T2BumpRefreshGuard {
    fn new(exec: &mut T2ExecCtx) -> Self {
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

extern "C" fn rt_t2_alloc_slow(jcx: *mut JitContext, shape_bits: u64, _bytes: u64) -> u64 {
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
    let live_shape = shape_root.cell_ptr();
    // SAFETY: `live_shape` is rooted by `shape_root` and is a valid `ShapeCell`.
    let is_array_shape =
        unsafe { ShapeCell::from_cell(live_shape) }.instance_type == InstanceType::Array;
    let obj_cell = if is_array_shape {
        alloc_array_cell_in(live_shape, ObjectFlags::EMPTY, 0, &mut context.heap)
    } else {
        alloc_ordinary_cell_in(live_shape, ObjectFlags::EMPTY, &mut context.heap)
    };
    obj_cell
        .to_raw_value()
        .map_or(UNDEFINED_BITS, RawValue::to_bits)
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
    let argc = usize::try_from(argc_u64).unwrap_or(0);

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

    let args_slice: &[u64] = if argc == 0 || args_ptr.is_null() {
        &[]
    } else {
        // SAFETY: `args_ptr` points to `argc` contiguous stack `u64` words in the T2 caller frame.
        unsafe { core::slice::from_raw_parts(args_ptr, argc) }
    };

    // Fast path 1: zero-CallFrame direct T2-to-T2 call for already-compiled hot targets.
    if let Some(res_bits) = try_direct_t2_call(exec, context, callee_bits, this_bits, args_slice) {
        return res_bits;
    }

    // Fast path 2: direct `RegExp.prototype.exec(string)` avoiding `JsObject::call` and string clone.
    if let Some(res_bits) =
        try_direct_regexp_exec(exec, context, callee_bits, this_bits, args_slice)
    {
        return res_bits;
    }

    // Standard fallback: call any JS/native/bound/proxy callable through the VM.
    let callee_raw = RawValue::from_bits(callee_bits);
    let Some(callee_cell) = boa_heap::cell_ptr_from_raw_value(callee_raw) else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("not a callable function")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };
    let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
    let this_val = TracedValue::clone_from_raw(RawValue::from_bits(this_bits)).into_js_value();
    let call_res = if args_slice.len() <= 4 {
        let mut stack_args = [
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
        ];
        for (dst, &bits) in stack_args.iter_mut().zip(args_slice) {
            *dst = TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value();
        }
        callee_obj.call(&this_val, &stack_args[..args_slice.len()], context)
    } else {
        let mut js_args = Vec::with_capacity(args_slice.len());
        for &bits in args_slice {
            js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
        }
        callee_obj.call(&this_val, &js_args, context)
    };

    match call_res {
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
    let ctor_obj = cell_to_js_object::<ErasedObjectData>(ctor_cell);
    let ctor_res = if args_slice.len() <= 4 {
        let mut stack_args = [
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
            JsValue::undefined(),
        ];
        for (dst, &bits) in stack_args.iter_mut().zip(args_slice) {
            *dst = TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value();
        }
        ctor_obj.construct(&stack_args[..args_slice.len()], None, context)
    } else {
        let mut js_args = Vec::with_capacity(args_slice.len());
        for &bits in args_slice {
            js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
        }
        ctor_obj.construct(&js_args, None, context)
    };

    match ctor_res {
        Ok(obj) => obj
            .cell_ptr()
            .to_raw_value()
            .map_or(UNDEFINED_BITS, RawValue::to_bits),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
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
    if arg0_raw.tag() != ValueTag::String {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    let expected: NativeFunctionPointer = RegExp::exec;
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
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    let str_ptr = NonNull::new(ptr::with_exposed_provenance_mut(
        arg0_raw.as_pointer_addr()?,
    ))?;
    // SAFETY: `arg0_raw` is a live `STRING_TAG` value kept alive by the caller's T2 frame;
    // wrapping in `ManuallyDrop` borrows `&JsString` without touching refcount.
    let input = unsafe { ManuallyDrop::new(JsString::from_raw(str_ptr)) };
    match RegExp::abstract_builtin_exec(rx_obj, &input, context) {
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

struct DirectShadowGuard {
    context: *mut Context,
}

impl DirectShadowGuard {
    #[inline]
    fn push(context: &mut Context, source_info: *const SourceInfo) -> Self {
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

fn try_direct_t2_call(
    parent_exec: &mut T2ExecCtx,
    context: &mut Context,
    callee_bits: u64,
    this_bits: u64,
    args_slice: &[u64],
) -> Option<u64> {
    let opts = context.vm.jit_options;
    if opts.deopt_stress != DeoptStress::Off
        || context.vm.requests.is_some()
        || context.vm.runtime_limits.loop_iteration_limit() != u64::MAX
        || context.vm.active_t2_safepoints.len() >= MAX_T2_NATIVE_DEPTH
        || context.vm.host_call_depth >= MAX_T2_NATIVE_DEPTH
    {
        return None;
    }
    let callee_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(callee_bits))?;
    if !cell_is_function(callee_cell) {
        return None;
    }
    let fc = cell_function_feedback_cell(callee_cell)?;
    let fb = FeedbackCell::from_cell(fc).vector()?;
    let opt_cell = FeedbackVector::optimized_code(fb)?;

    let total_depth = context
        .vm
        .frames
        .len()
        .saturating_add(context.vm.active_t2_safepoints.len());
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(total_depth);
    if avail <= usize::from(super::inline::MAX_INLINE_DEPTH) + 1 {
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
        env_idx,
        uses_env_chain,
        global_env_len,
        realm_global_raw,
        source_info_ptr,
    ) = unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if !opt.direct_call_ok || opt.osr_pc.is_some() || opt.is_invalidated() {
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
            opt.env_stack_idx,
            opt.uses_env_chain,
            opt.global_env_len,
            opt.realm_global.get(),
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
        }
        bits
    };

    let mut args_buf = [UNDEFINED_BITS; ARGS_BUF_LEN];
    let needed_args = max_args.min(MAX_T2_ARGS as usize);
    let copy_len = args_slice.len().min(needed_args);
    args_buf[..copy_len].copy_from_slice(&args_slice[..copy_len]);
    args_buf[usize::from(THIS_PARAM_IDX)] = this_bits;
    args_buf[usize::from(ENV_PARAM_IDX)] = env_bits;

    let init_self_depth =
        MAX_T2_SELF_RECURSION.saturating_sub(u32::try_from(avail).unwrap_or(MAX_T2_SELF_RECURSION));
    // Reuse parent's deopt buffer: only written on cold `Status::Deopt` and consumed before return.
    let child_rc_base = context.vm.t2_rc_pin_pool.len();
    let mut child_exec = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            runtime_table: parent_exec.jcx.runtime_table,
            deopt_buf: parent_exec.jcx.deopt_buf,
            const_pool: const_pool_ptr,
            code_invalidated: inv_ptr,
            self_depth: init_self_depth,
            self_entry: entry_ptr as usize,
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
    };
    if has_alloc {
        refresh_jit_bump(&mut child_exec, &context.heap);
    }
    let shadow_guard = DirectShadowGuard::push(context, source_info_ptr);

    let mut out_ret = UNDEFINED_BITS;
    // SAFETY: `entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `child_exec`, `args_buf`, and `out_ret` remain live, and nested GC safepoints pin `opt_cell`.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(entry_ptr);
        func(&raw mut child_exec.jcx, args_buf.as_ptr(), &raw mut out_ret)
    };
    drop(shadow_guard);
    if has_alloc {
        sync_jit_bump(&mut child_exec, &mut context.heap);
    }

    if status == Status::Ok as u32 {
        if is_external_rc_bits(out_ret) {
            let retained = TracedValue::clone_from_raw(RawValue::from_bits(out_ret));
            context.vm.t2_rc_pin_pool.truncate(child_rc_base);
            pin_rc_return(parent_exec, context, retained);
        } else {
            context.vm.t2_rc_pin_pool.truncate(child_rc_base);
        }
        return Some(out_ret);
    }
    if status == Status::Exception as u32 {
        context.vm.t2_rc_pin_pool.truncate(child_rc_base);
        parent_exec.jcx.pending_exception = 1;
        return Some(UNDEFINED_BITS);
    }

    // Re-read live `opt_cell` from `FeedbackVector` in case a nested GC relocated it while
    // `child_exec` was not on the safepoint stack (though active safepoints pin it).
    let live_opt_cell = FeedbackVector::optimized_code(fb).unwrap_or(opt_cell);
    let opt_root = TempRoot::new(live_opt_cell);

    // `Status::Deopt`: pure read-only callees safely fall back to standard `callee_obj.call`.
    if is_pure {
        if child_exec.rc_pin_spill {
            // SAFETY: `opt_root` roots the live `OptCode`.
            unsafe { OptCode::from_cell(opt_root.cell_ptr()).invalidated.set(0) };
        }
        context.vm.t2_rc_pin_pool.truncate(child_rc_base);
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
    );
    context.vm.t2_rc_pin_pool.truncate(child_rc_base);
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

#[allow(clippy::too_many_arguments)]
fn resume_deopted_direct_t2(
    context: &mut Context,
    callee_cell: CellPtr,
    this_bits: u64,
    args_slice: &[u64],
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64; MAX_DEOPT_SLOTS],
    rc_pin_spill: bool,
) -> crate::JsResult<JsValue> {
    // Root `callee`, `this`, and `args` before materialization (which may allocate virtual objects).
    let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
    let this_val = TracedValue::clone_from_raw(RawValue::from_bits(this_bits)).into_js_value();
    let mut js_args = Vec::with_capacity(args_slice.len());
    for &bits in args_slice {
        js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
    }

    // SAFETY: `opt_root` roots the live `OptCode`.
    unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        if rc_pin_spill {
            opt.invalidated.set(0);
        } else {
            opt.invalidate();
        }
    }
    let materialized_chain = materialize_frame_chain_js(context, opt_root, deopt_id, deopt_buf);

    context.vm.stack.push(this_val);
    context.vm.stack.push(callee_obj.clone());
    let arg_count = js_args.len();
    context.vm.stack.calling_convention_push_arguments(&js_args);

    let setup_res = (|| {
        let function = callee_obj
            .downcast_ref::<OrdinaryFunction>()
            .ok_or_else(|| JsNativeError::typ().with_message("not a callable function"))?;
        let parts = callee_parts(&callee_obj, function, 1, arg_count, context)?;
        enter_ordinary_function(context, &callee_obj, parts, arg_count)
    })();
    if let Err(err) = setup_res {
        for _ in 0..(arg_count + 2) {
            drop(context.vm.stack.pop());
        }
        return Err(err);
    }

    if !rc_pin_spill && let Some(fb) = context.vm.frame().feedback.get() {
        FeedbackVector::set_optimized_code(fb, None);
        FeedbackVector::reset_tiering_counters(fb);
        if let Some(sfi) = context.vm.frame().code_block.sfi.get() {
            if let Some(base_code) = SharedFunctionInfo::from_cell(sfi).baseline_code_cell() {
                CodeCell::set_opt_code(base_code, None);
            }
            if SharedFunctionInfo::increment_deopt_count(sfi) >= MAX_DEOPTS_BEFORE_BAIL {
                FeedbackVector::or_flags(fb, feedback_flags::NO_SPECULATION);
            }
        }
    }

    context.vm.frame_mut().set_exit_early(true);
    let _pushed = apply_materialized_chain(context, materialized_chain)?;

    context.vm.host_call_depth += 1;
    let result = context.run().consume();
    context.vm.host_call_depth = context.vm.host_call_depth.saturating_sub(1);
    if let Some(frame) = context.vm.pop_frame() {
        context.vm.stack.truncate_to_frame(&frame);
    }
    result
}

extern "C" fn rt_t2_deoptimize(jcx: *mut JitContext, deopt_id: u32) {
    // SAFETY: `jcx` points to offset `0` of the live stack-allocated `T2ExecCtx`.
    let exec = unsafe { &mut *jcx.cast::<T2ExecCtx>() };
    exec.last_deopt_id = deopt_id;
}

extern "C" fn rt_t2_write_barrier(_jcx: *mut JitContext, owner_bits: u64, val_bits: u64) {
    let val = RawValue::from_bits(val_bits);
    if !val.is_object() {
        return;
    }
    if let Some(cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(owner_bits)) {
        boa_heap::mark_dirty_cell(cell);
    }
}

extern "C" fn rt_t2_get_global_decl(jcx: *mut JitContext, idx_bits: u64) -> u64 {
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
extern "C" fn rt_t2_store_inobject_rc(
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
extern "C" fn rt_t2_add_generic(jcx: *mut JitContext, lhs_bits: u64, rhs_bits: u64) -> u64 {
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
extern "C" fn rt_t2_array_push_slow(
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
extern "C" fn rt_t2_set_keyed_generic(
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

/// Safepoint-protected allocation-free `RegExp.prototype.exec` for sites whose result is only
/// compared against `null` / tested for truthiness: returns `TRUE_BITS` on match or `NULL_BITS`.
extern "C" fn rt_t2_regexp_exec_bool(jcx: *mut JitContext, rx_bits: u64, arg_bits: u64) -> u64 {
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

pub(crate) fn build_runtime_table(tramps: T2Trampolines) -> [*const u8; RuntimeFn::COUNT] {
    let mut table = [ptr::null::<u8>(); RuntimeFn::COUNT];
    table[RuntimeFn::Deoptimize.index()] = rt_t2_deoptimize as *const u8;
    table[RuntimeFn::WriteBarrier.index()] = rt_t2_write_barrier as *const u8;
    table[RuntimeFn::GetNamedGeneric.index()] = rt_t2_get_global_decl as *const u8;
    table[RuntimeFn::SetNamedGeneric.index()] = rt_t2_store_inobject_rc as *const u8;
    table[RuntimeFn::CallGeneric.index()] = tramps.call;
    table[RuntimeFn::ConstructGeneric.index()] = tramps.construct;
    table[RuntimeFn::AllocSlow.index()] = tramps.alloc;
    table[RuntimeFn::AddGeneric.index()] = tramps.add;
    table[RuntimeFn::GetKeyedGeneric.index()] = tramps.array_push;
    table[RuntimeFn::SetKeyedGeneric.index()] = tramps.set_keyed;
    table[RuntimeFn::ToBoolean.index()] = tramps.regexp_exec_bool;
    table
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
    env_idx: Option<u32>,
    init_self_depth: u32,
}

fn validate_opt_launch(context: &Context, opt_cell: CellPtr) -> Option<OptLaunch> {
    if context.vm.active_t2_safepoints.len() >= MAX_T2_NATIVE_DEPTH
        || context.vm.host_call_depth >= MAX_T2_NATIVE_DEPTH
    {
        return None;
    }
    let avail = context
        .runtime_limits()
        .recursion_limit()
        .saturating_sub(context.vm.frames.len());
    if avail <= usize::from(super::inline::MAX_INLINE_DEPTH) {
        return None;
    }
    // SAFETY: Caller roots `opt_cell` via `TempRoot`; read-only checks never trigger GC.
    unsafe {
        let opt = OptCode::from_cell(opt_cell);
        if opt.is_invalidated() {
            return None;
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
    let table_ptr = context.vm.baseline.ensure_t2_runtime_table_ptr();
    let rc_base = context.vm.t2_rc_pin_pool.len();
    let mut deopt_buf = core::mem::MaybeUninit::<[u64; MAX_DEOPT_SLOTS]>::uninit();
    let mut exec_ctx = T2ExecCtx {
        jcx: JitContext {
            side_table_base: 1,
            runtime_table: table_ptr,
            deopt_buf: deopt_buf.as_mut_ptr() as usize,
            const_pool: launch.const_pool_ptr,
            code_invalidated: launch.inv_ptr,
            self_depth: launch.init_self_depth,
            self_entry: if is_osr { 0 } else { launch.entry_ptr as usize },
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
    };
    if launch.has_alloc {
        refresh_jit_bump(&mut exec_ctx, &context.heap);
    }

    let mut out_ret = RawValue::UNDEFINED.to_bits();
    // SAFETY: `launch.entry_ptr` points to verified Cranelift machine code matching `T2EntryFn`;
    // `exec_ctx`, `args_ptr`, and `out_ret` remain live for the duration of the call.
    let status = unsafe {
        let func: T2EntryFn = core::mem::transmute(launch.entry_ptr);
        func(&raw mut exec_ctx.jcx, args_ptr, &raw mut out_ret)
    };
    if launch.has_alloc {
        sync_jit_bump(&mut exec_ctx, &mut context.heap);
    }

    match status {
        x if x == Status::Ok as u32 => {
            let ret_val = TracedValue::clone_from_raw(RawValue::from_bits(out_ret));
            context.vm.t2_rc_pin_pool.truncate(rc_base);
            context.vm.set_return_value_raw(ret_val);
            Some(context.handle_return())
        }
        x if x == Status::Deopt as u32 => {
            // SAFETY: `deopt_buf` slots `0..live_values.len() (+1 if after_call)` were initialized
            // by the cold deopt exit, and `materialize_frame_chain_js` only reads those initialized slots.
            let deopt_slice = unsafe {
                core::slice::from_raw_parts(deopt_buf.as_ptr().cast::<u64>(), MAX_DEOPT_SLOTS)
            };
            let pushed_inlined = handle_t2_deopt(
                context,
                opt_root,
                exec_ctx.last_deopt_id,
                deopt_slice,
                is_osr,
                exec_ctx.rc_pin_spill,
            );
            context.vm.t2_rc_pin_pool.truncate(rc_base);
            if pushed_inlined {
                Some(ControlFlow::Continue(()))
            } else {
                None
            }
        }
        _ => {
            context.vm.t2_rc_pin_pool.truncate(rc_base);
            Some(context.handle_throw())
        }
    }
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
) -> bool {
    let frame = context.vm.frame();
    let reg_count = frame.code_block.register_count as usize;
    let slot_count = reg_count + 1;
    let needed = slot_count + 2 + max_args.min(MAX_T2_ARGS as usize);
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
    let copy_len = raw_args.len().min(max_args.min(MAX_T2_ARGS as usize));
    for (dst, src) in osr_buf[slot_count + 2..slot_count + 2 + copy_len]
        .iter_mut()
        .zip(&raw_args[..copy_len])
    {
        *dst = src.to_bits();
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

fn handle_t2_deopt(
    context: &mut Context,
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64],
    is_osr: bool,
    rc_pin_spill: bool,
) -> bool {
    // SAFETY: `opt_root` roots the live `OptCode` and no GC runs while reading metadata.
    let reason = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let reason = layout.reason;
        if rc_pin_spill {
            opt.invalidated.set(0);
        } else if !(is_osr && reason == DeoptReason::Unreached) {
            opt.invalidate();
        }
        reason
    };
    let materialized = materialize_frame_chain_js(context, opt_root, deopt_id, deopt_buf);

    // Clear the invalidated optimized code on the active outer frame BEFORE pushing any
    // inlined callee frames on top of `context.vm.frames`.
    if !(rc_pin_spill || (is_osr && reason == DeoptReason::Unreached))
        && let Some(fb) = context.vm.frame().feedback.get()
    {
        let sfi_opt = context.vm.frame().code_block.sfi.get();
        let base_code =
            sfi_opt.and_then(|sfi| SharedFunctionInfo::from_cell(sfi).baseline_code_cell());
        if is_osr {
            if FeedbackVector::osr_code(fb) == Some(opt_root.cell_ptr()) {
                // SAFETY: `opt_root` roots the live `OptCode` cell.
                let next = unsafe { OptCode::from_cell(opt_root.cell_ptr()) }.next_osr_cell();
                FeedbackVector::set_osr_code(fb, next);
                if let Some(bc) = base_code {
                    CodeCell::set_osr_code(bc, next);
                }
            }
        } else {
            FeedbackVector::set_optimized_code(fb, None);
            FeedbackVector::reset_tiering_counters(fb);
            if let Some(bc) = base_code {
                CodeCell::set_opt_code(bc, None);
            }
        }
        if let Some(sfi) = sfi_opt
            && SharedFunctionInfo::increment_deopt_count(sfi) >= MAX_DEOPTS_BEFORE_BAIL
        {
            FeedbackVector::or_flags(fb, feedback_flags::NO_SPECULATION);
        }
    }

    let pushed = apply_materialized_chain(context, materialized).unwrap_or(0);
    if pushed > 0 && context.vm.jit_options.enabled {
        context.vm.jit_check_pending.set(true);
    }
    pushed > 0
}

struct MaterializedFrame {
    callee: Option<JsObject>,
    this_val: JsValue,
    args: Vec<JsValue>,
    registers: Vec<JsValue>,
    pc: u32,
    after_call: Option<u32>,
}

/// Applies an outer-to-inner chain of materialized frames: restores registers & `pc` on the
/// active outermost VM frame, then pushes and initializes each inlined callee frame in order.
fn apply_materialized_chain(
    context: &mut Context,
    frames: Vec<MaterializedFrame>,
) -> crate::JsResult<usize> {
    let mut iter = frames.into_iter();
    let Some(outer) = iter.next() else {
        return Ok(0);
    };
    write_frame_registers_and_pc(context, outer.registers, outer.pc);
    let mut pending_ret_dst = outer.after_call;
    let mut pushed = 0usize;

    for inner in iter {
        let Some(callee_obj) = inner.callee else {
            return Err(JsNativeError::typ()
                .with_message("missing inlined callee during deoptimization")
                .into());
        };
        let arg_count = inner.args.len();
        context.vm.stack.push(inner.this_val);
        context.vm.stack.push(callee_obj.clone());
        context
            .vm
            .stack
            .calling_convention_push_arguments(&inner.args);

        let setup_res = (|| {
            let function = callee_obj
                .downcast_ref::<OrdinaryFunction>()
                .ok_or_else(|| JsNativeError::typ().with_message("not a callable function"))?;
            let parts = callee_parts(&callee_obj, function, 1, arg_count, context)?;
            enter_ordinary_function(context, &callee_obj, parts, arg_count)
        })();
        if let Err(err) = setup_res {
            for _ in 0..(arg_count + 2) {
                drop(context.vm.stack.pop());
            }
            return Err(err);
        }

        context.vm.frame_mut().ret_dst = pending_ret_dst.unwrap_or(CallFrame::DISCARD_RET);
        write_frame_registers_and_pc(context, inner.registers, inner.pc);
        pending_ret_dst = inner.after_call;
        pushed += 1;
    }
    Ok(pushed)
}

fn write_frame_registers_and_pc(context: &mut Context, registers: Vec<JsValue>, pc: u32) {
    let reg_count = context.vm.frame().code_block.register_count as usize;
    for (idx, js_val) in registers.into_iter().enumerate() {
        let val = TracedValue::from_js_value(js_val);
        if idx < reg_count {
            context.vm.set_register_raw(idx, val);
        } else if idx == reg_count {
            context.vm.set_return_value_raw(val);
        }
    }
    context.vm.frame_mut().pc = pc;
}

/// Materializes an entire deoptimized frame chain (`outermost .. innermost`) into GC-rooted
/// [`MaterializedFrame`]s, allocating any escape-analyzed [`VirtualObject`]s in exact
/// Moving-GC-safe order matching `boa_mir::lower::deopt::collect_live_values`.
fn materialize_frame_chain_js(
    context: &mut Context,
    opt_root: &TempRoot,
    deopt_id: u32,
    deopt_buf: &[u64],
) -> Vec<MaterializedFrame> {
    // Phase 1 (zero GC): walk `fs -> fs.outer -> ...` and decode every raw `deopt_buf` slot into
    // GC-rooted `JsValue`s before any heap allocation can occur.
    // SAFETY: `opt_root` roots `OptCode`; no heap allocation occurs in this block.
    let (chain, allocs, slots, mut after_call_ret) = unsafe {
        let opt = OptCode::from_cell(opt_root.cell_ptr());
        let layout = &opt.deopt_layouts[deopt_id as usize];
        let mut chain = Vec::new();
        let mut seen = Vec::new();
        let mut cur = Some(layout.fs);
        while let Some(fid) = cur.filter(|id| !seen.contains(id)) {
            seen.push(fid);
            let fs = &opt.frame_states[fid.index()];
            cur = fs.outer;
            chain.push(fs.clone());
        }
        let mut slots = Vec::with_capacity(layout.value_reprs.len());
        for (i, &repr) in layout.value_reprs.iter().enumerate() {
            let bits = deopt_buf.get(i).copied().unwrap_or(UNDEFINED_BITS);
            let raw = decode_deopt_slot(bits, repr);
            slots.push(TracedValue::clone_from_raw(raw).into_js_value());
        }
        let after_call_ret = chain.first().and_then(|inner| {
            inner.after_call.map(|_| {
                let ret_bits = deopt_buf
                    .get(layout.value_reprs.len())
                    .copied()
                    .unwrap_or(UNDEFINED_BITS);
                TracedValue::clone_from_raw(RawValue::from_bits(ret_bits)).into_js_value()
            })
        });
        let has_mat = chain.iter().any(|fs| {
            matches!(fs.this, FsValue::Materialize(_))
                || matches!(fs.context, FsValue::Materialize(_))
                || fs
                    .args
                    .iter()
                    .chain(&fs.registers)
                    .any(|v| matches!(v, FsValue::Materialize(_)))
        });
        let allocs = if has_mat {
            opt.allocations.to_vec()
        } else {
            Vec::new()
        };
        (chain, allocs, slots, after_call_ret)
    };

    // Phase 2 (Moving-GC safe): walk `chain` inner-to-outer in exact lockstep with
    // `boa_mir::lower::deopt::collect_live_values`, sharing `cursor` and `mat_cache`.
    let mut cursor = 0usize;
    let mut mat_cache: FxHashMap<AllocId, JsObject> = FxHashMap::default();
    let mut frames_inner_to_outer = Vec::with_capacity(chain.len());

    for (depth_idx, fs) in chain.iter().enumerate() {
        let this_val = resolve_fs_value(
            fs.this,
            &mut cursor,
            &slots,
            &allocs,
            opt_root,
            &mut mat_cache,
            context,
        );
        drop(resolve_fs_value(
            fs.context,
            &mut cursor,
            &slots,
            &allocs,
            opt_root,
            &mut mat_cache,
            context,
        ));
        let mut args = Vec::with_capacity(fs.args.len());
        for &fv in &fs.args {
            args.push(resolve_fs_value(
                fv,
                &mut cursor,
                &slots,
                &allocs,
                opt_root,
                &mut mat_cache,
                context,
            ));
        }
        let mut registers = Vec::with_capacity(fs.registers.len());
        for &fv in &fs.registers {
            registers.push(resolve_fs_value(
                fv,
                &mut cursor,
                &slots,
                &allocs,
                opt_root,
                &mut mat_cache,
                context,
            ));
        }
        if depth_idx == 0
            && let (Some(dst_reg), Some(ret_val)) = (fs.after_call, after_call_ret.take())
        {
            let idx = usize::from(dst_reg.raw());
            if idx < registers.len() {
                registers[idx] = ret_val;
            }
        }
        let callee = if fs.outer.is_some() {
            // Re-read the (possibly GC-relocated) callee cell from `OptCode::const_pool`.
            // SAFETY: `opt_root` keeps `OptCode` and its traced `const_pool` live.
            let raw = unsafe {
                let opt = OptCode::from_cell(opt_root.cell_ptr());
                opt.const_pool
                    .get(fs.function.raw() as usize)
                    .map_or(RawValue::UNDEFINED, core::cell::Cell::get)
            };
            boa_heap::cell_ptr_from_raw_value(raw).map(cell_to_js_object::<ErasedObjectData>)
        } else {
            None
        };
        frames_inner_to_outer.push(MaterializedFrame {
            callee,
            this_val,
            args,
            registers,
            pc: fs.bytecode_offset,
            after_call: fs.after_call.map(|r| u32::from(r.raw())),
        });
    }

    frames_inner_to_outer.reverse();
    frames_inner_to_outer
}

fn resolve_fs_value(
    fv: FsValue,
    cursor: &mut usize,
    slots: &[JsValue],
    allocs: &[VirtualObject],
    opt_root: &TempRoot,
    mat_cache: &mut FxHashMap<AllocId, JsObject>,
    context: &mut Context,
) -> JsValue {
    match fv {
        FsValue::Value(_) => {
            let val = slots.get(*cursor).cloned().unwrap_or_default();
            *cursor += 1;
            val
        }
        FsValue::Const(c) => {
            // SAFETY: `opt_root` keeps `OptCode` live and relocated across any prior materializations.
            let raw = unsafe {
                let opt = OptCode::from_cell(opt_root.cell_ptr());
                decode_const_val(c, &opt.const_pool)
            };
            TracedValue::clone_from_raw(raw).into_js_value()
        }
        FsValue::Undefined | FsValue::OptimizedOut => JsValue::undefined(),
        FsValue::Materialize(aid) => {
            if let Some(existing) = mat_cache.get(&aid) {
                return JsValue::from(existing.clone());
            }
            let Some(vobj) = allocs.get(aid.index()) else {
                return JsValue::undefined();
            };
            // Resolve `existing` and every field value first so `cursor` advances identically
            // to `boa_mir::lower::deopt::collect_fs_value`.
            let existing_val = vobj.existing.map(|ex| {
                resolve_fs_value(ex, cursor, slots, allocs, opt_root, mat_cache, context)
            });
            let mut field_vals = Vec::with_capacity(vobj.fields.len());
            for &field_fv in &vobj.fields {
                field_vals.push(resolve_fs_value(
                    field_fv, cursor, slots, allocs, opt_root, mat_cache, context,
                ));
            }
            if let Some(ex_obj) = existing_val.as_ref().and_then(JsValue::as_object) {
                mat_cache.insert(aid, ex_obj.clone());
                return JsValue::from(ex_obj.clone());
            }
            // Fetch the up-to-date (possibly GC-relocated) shape cell from `OptCode::const_pool`.
            // SAFETY: `opt_root` roots `OptCode` and its traced `const_pool`.
            let shape_raw = unsafe {
                let opt = OptCode::from_cell(opt_root.cell_ptr());
                opt.const_pool
                    .get(vobj.shape.index())
                    .map_or(RawValue::UNDEFINED, core::cell::Cell::get)
            };
            let Some(shape_cell) = boa_heap::cell_ptr_from_raw_value(shape_raw) else {
                return JsValue::undefined();
            };
            let obj_cell =
                alloc_ordinary_cell_in(shape_cell, ObjectFlags::EMPTY, &mut context.heap);
            let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
            for (&off, val) in vobj.field_offsets.iter().zip(field_vals) {
                let off_usize = off as usize;
                if off_usize >= INOBJECT_SLOTS_OFFSET
                    && (off_usize - INOBJECT_SLOTS_OFFSET).is_multiple_of(CELL_ALIGN)
                {
                    let slot_idx = (off_usize - INOBJECT_SLOTS_OFFSET) / CELL_ALIGN;
                    cell_set_inobject(obj.cell_ptr(), slot_idx, TracedValue::from_js_value(val));
                }
            }
            mat_cache.insert(aid, obj.clone());
            JsValue::from(obj)
        }
    }
}

#[inline]
fn decode_deopt_slot(bits: u64, repr: Repr) -> RawValue {
    match repr {
        Repr::Tagged | Repr::Word => RawValue::from_bits(bits),
        Repr::Int32 =>
        {
            #[allow(clippy::cast_possible_truncation)]
            RawValue::from_i32((bits as u32).cast_signed())
        }
        Repr::Float64 => RawValue::from_f64(f64::from_bits(bits)),
        Repr::Bool => RawValue::from_bool(bits != 0),
    }
}

#[inline]
fn decode_const_val(c: ConstVal, const_pool: &[core::cell::Cell<RawValue>]) -> RawValue {
    match c {
        ConstVal::Undefined => RawValue::UNDEFINED,
        ConstVal::Null => RawValue::NULL,
        ConstVal::Hole => RawValue::HOLE,
        ConstVal::Bool(b) => RawValue::from_bool(b),
        ConstVal::Int32(n) => RawValue::from_i32(n),
        ConstVal::Float64(bits) => RawValue::from_f64(f64::from_bits(bits)),
        ConstVal::Word(w) => RawValue::from_bits(w),
        ConstVal::Heap(href) => const_pool
            .get(href.index())
            .map_or(RawValue::UNDEFINED, core::cell::Cell::get),
        ConstVal::Raw(r) => r,
    }
}

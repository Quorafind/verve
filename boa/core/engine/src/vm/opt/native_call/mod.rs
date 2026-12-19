//! Shared native T2-to-T2 call trampoline (x86-64 and `AArch64`), stack-linked Moving-GC
//! safepoint chain, O24 zero-`NativeT2Link` `fast_reg` direct-call path, and cold deoptimization
//! / external-RC helpers (O18-1 + O24).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "aarch64", test))]
mod a64;

#[cfg(target_arch = "aarch64")]
pub(super) use a64::emit_native_t2_call_trampoline;

#[cfg(target_arch = "x86_64")]
use core::mem::offset_of;
use core::mem::size_of;
use std::ptr;
#[cfg(target_arch = "x86_64")]
use std::rc::Rc;

use boa_heap::{CellPtr, RawValue, Visitor, raw_value_slot_ref};
use boa_jit_abi::UNDEFINED_BITS;
#[cfg(target_arch = "x86_64")]
use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, FEEDBACK_CELL_VECTOR_OFFSET,
    FEEDBACK_VECTOR_OPTIMIZED_OFFSET, FUNCTION_CONTEXT_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    HOLE_BITS, InstanceType, OBJECT_SHAPE_OFFSET, OBJECT_TAG, POINTER_MASK,
    SHAPE_INSTANCE_TYPE_OFFSET, Status, jit_context_offsets,
};
#[cfg(target_arch = "x86_64")]
use boa_masm::Assembler;
#[cfg(target_arch = "x86_64")]
use boa_masm::exec::{ExecError, ExecRegion, LiveCode};
#[cfg(target_arch = "x86_64")]
use boa_masm::x64::{Cond, Gpr, Mem, Scale, X64};

use crate::Context;
use crate::error::JsNativeError;
use crate::heap::TracedValue;
use crate::object::shape::v2::TempRoot;
use crate::object::{ErasedObjectData, cell_to_js_object};
use crate::vm::Lent;
use crate::vm::source_info::SourceInfo;

use super::code::OptCode;
#[cfg(target_arch = "x86_64")]
use super::code::{
    OPT_CELL_PAYLOAD_OFFSET, OPT_FAST_NEEDS_ENV, OPT_FAST_OK, OPT_FAST_PIN_FN, OPT_FAST_REG,
    OPT_FAST_REG_ENV, OPT_FAST_SLOPPY_THIS, OPT_FAST_TOP_CTX, OptFastHeader,
};
use super::deopt::resume_deopted_direct_t2;
use super::runtime::{
    MAX_DEOPT_SLOTS, T2BumpRefreshGuard, T2ExecCtx, is_external_rc_bits, pin_rc_return,
    sync_jit_bump, trace_opt_const_pool, trace_opt_safepoint,
};
use super::snapshot::{ARGS_BUF_LEN, ENV_PARAM_IDX, THIS_PARAM_IDX};

/// Stack-allocated 80-byte safepoint and frame link chained through `T2ExecCtx::native_sp_head`
/// for zero-heap-allocation native T2-to-T2 calls.
#[repr(C)]
pub(crate) struct NativeT2Link {
    pub(crate) prev: *const Self,
    /// Suspended caller's `ManagedCell<OptCode>` raw address.
    pub(crate) opt_cell: usize,
    /// Suspended caller's return PC inside its compiled code region.
    pub(crate) ret_pc: usize,
    /// Suspended caller's stack pointer for Cranelift `user_stack_maps` lookup.
    pub(crate) caller_sp: usize,
    /// Callee function NaN-boxed `RawValue` bits.
    pub(crate) callee_bits: u64,
    /// Receiver `this` NaN-boxed `RawValue` bits.
    pub(crate) this_bits: u64,
    /// Pointer to caller's original argument array (needed for exact cold deopt).
    pub(crate) orig_args_ptr: *const u64,
    /// Caller's original argument count.
    pub(crate) orig_argc: u32,
    /// Number of initialized argument slots in `args_buf[0..needed_args]`.
    pub(crate) needed_args: u32,
    /// Pointer to the child's `[u64; ARGS_BUF_LEN]` stack argument buffer.
    pub(crate) args_buf_ptr: *const u64,
    /// Stable pointer to the callee's heap-boxed `SourceInfo` for lazy `ShadowStack` synthesis.
    pub(crate) source_info_ptr: usize,
}

const _: () = {
    assert!(size_of::<NativeT2Link>() == 80);
    assert!(ARGS_BUF_LEN == 16);
    assert!(THIS_PARAM_IDX == 15);
    assert!(ENV_PARAM_IDX == 14);
};

// Trampoline stack-frame layout (288 bytes = 18 * 16, 16-byte aligned on both x86-64 and AArch64).
pub(super) const OUT_RET_OFF: i32 = 32;
pub(super) const SAVED_OPT_CELL_OFF: i32 = 40;
pub(super) const SAVED_CONST_POOL_OFF: i32 = 48;
pub(super) const SAVED_CODE_INV_OFF: i32 = 56;
pub(super) const SAVED_SELF_ENTRY_OFF: i32 = 64;
pub(super) const LINK_OFF: i32 = 80;
pub(super) const ARGS_BUF_OFF: i32 = 160;
pub(super) const FRAME_SIZE: i32 = 288;

// Lightweight `fast_reg` stack-frame layout (x86-64: 32B shadow space + 16B saved words = 48B).
#[cfg(target_arch = "x86_64")]
const FAST_REG_SAVED_CP_OFF: i32 = 32;
#[cfg(target_arch = "x86_64")]
const FAST_REG_SAVED_INV_OFF: i32 = 40;
#[cfg(target_arch = "x86_64")]
const FAST_REG_FRAME_SIZE: i32 = 48;

const _: () = {
    assert!(LINK_OFF + size_of::<NativeT2Link>() as i32 == ARGS_BUF_OFF);
    assert!(ARGS_BUF_OFF + (ARGS_BUF_LEN * 8) as i32 == FRAME_SIZE);
    assert!(FRAME_SIZE % 16 == 0);
};

/// RAII guard registering a live stack-allocated [`T2ExecCtx`] with `Vm::active_t2_execs`
/// so Moving GC traces `cur_global_bits`, `opt_cell`, and the full `NativeT2Link` chain.
pub(super) struct T2ActiveExecGuard {
    context: *mut Context,
}

impl T2ActiveExecGuard {
    #[inline]
    pub(super) fn push(context: &mut Context, exec: *const T2ExecCtx) -> Self {
        context.vm.active_t2_execs.push(exec);
        Self {
            context: ptr::from_mut(context),
        }
    }
}

impl Drop for T2ActiveExecGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `context` outlives the guard across the entire T2 execution.
        unsafe { (*self.context).vm.active_t2_execs.pop() };
    }
}

/// Lazily pushes any unsynced native T2-to-T2 frames from `head` down to `exec.shadow_synced_head`
/// onto `Vm::shadow_stack` before crossing into arbitrary JS/native code (keeping `Error.stack`
/// 100% accurate with zero overhead on the native fast path).
pub(super) struct NativeShadowSyncGuard {
    exec: *mut T2ExecCtx,
    context: *mut Context,
    prev_synced: *const NativeT2Link,
    pushed: usize,
}

impl NativeShadowSyncGuard {
    #[inline]
    pub(super) fn sync_from(
        exec: &mut T2ExecCtx,
        context: &mut Context,
        head: *const NativeT2Link,
    ) -> Self {
        let prev_synced = exec.shadow_synced_head;
        if head.is_null() || ptr::eq(head, prev_synced) {
            return Self {
                exec: ptr::from_mut(exec),
                context: ptr::from_mut(context),
                prev_synced,
                pushed: 0,
            };
        }
        Self::sync_slow(exec, context, head, prev_synced)
    }

    #[cold]
    fn sync_slow(
        exec: &mut T2ExecCtx,
        context: &mut Context,
        head: *const NativeT2Link,
        prev_synced: *const NativeT2Link,
    ) -> Self {
        let mut infos: Vec<*const SourceInfo> = Vec::new();
        let mut cur = head;
        while !cur.is_null() && !ptr::eq(cur, prev_synced) {
            // SAFETY: Every node in `exec.native_sp_head` is live on an active trampoline frame.
            let link = unsafe { &*cur };
            if link.source_info_ptr != 0 {
                infos.push(link.source_info_ptr as *const SourceInfo);
            }
            cur = link.prev;
        }
        let pushed = infos.len();
        for &info_ptr in infos.iter().rev() {
            // SAFETY: `info_ptr` points to heap-boxed `OptCode::source_info` pinned by `NativeT2Link`.
            let lent = unsafe { Lent::lend(&*info_ptr) };
            context.vm.shadow_stack.push_bytecode(0, lent);
        }
        exec.shadow_synced_head = head;
        Self {
            exec: ptr::from_mut(exec),
            context: ptr::from_mut(context),
            prev_synced,
            pushed,
        }
    }
}

impl Drop for NativeShadowSyncGuard {
    #[inline]
    fn drop(&mut self) {
        if self.pushed > 0 {
            // SAFETY: `context` and `exec` outlive this guard across the cold call.
            unsafe {
                let ctx = &mut *self.context;
                for _ in 0..self.pushed {
                    ctx.vm.shadow_stack.pop();
                }
                (*self.exec).shadow_synced_head = self.prev_synced;
            }
        }
    }
}

/// Traces and pins all active T2 execution contexts and their stack-linked `NativeT2Link` chains.
pub(crate) fn trace_active_t2_execs(active: &[*const T2ExecCtx], visitor: &mut Visitor) {
    for &exec_ptr in active {
        if exec_ptr.is_null() {
            continue;
        }
        // SAFETY: `exec_ptr` is registered by `T2ActiveExecGuard` and lives on an active frame.
        let exec = unsafe { &*exec_ptr };
        visitor.visit_raw_value_slot(raw_value_slot_ref(&exec.cur_global_bits));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&exec.iter_entry_val));
        if let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) {
            visitor.visit_cell(opt_cell);
            trace_opt_const_pool(opt_cell, visitor);
        }
        let mut cur = exec.native_sp_head;
        while !cur.is_null() {
            // SAFETY: Every `NativeT2Link` in the chain sits on an active trampoline stack frame.
            let link = unsafe { &*cur };
            if let Some(opt_cell) = CellPtr::from_addr(link.opt_cell) {
                trace_opt_safepoint(opt_cell, link.ret_pc, link.caller_sp, visitor);
            }
            visitor.visit_raw_value(RawValue::from_bits(link.callee_bits));
            visitor.visit_raw_value(RawValue::from_bits(link.this_bits));
            let orig_argc = link.orig_argc as usize;
            if orig_argc > 0 && !link.orig_args_ptr.is_null() {
                // SAFETY: `orig_args_ptr` points to `orig_argc` live `u64` words on the caller frame.
                let args = unsafe { core::slice::from_raw_parts(link.orig_args_ptr, orig_argc) };
                for &bits in args {
                    visitor.visit_raw_value(RawValue::from_bits(bits));
                }
            }
            if !link.args_buf_ptr.is_null() {
                let needed = (link.needed_args as usize).min(usize::from(ENV_PARAM_IDX));
                // SAFETY: `args_buf_ptr` points to `[u64; ARGS_BUF_LEN]` with `0..needed`,
                // `ENV_PARAM_IDX`, and `THIS_PARAM_IDX` initialized.
                unsafe {
                    for i in 0..needed {
                        visitor.visit_raw_value(RawValue::from_bits(*link.args_buf_ptr.add(i)));
                    }
                    visitor.visit_raw_value(RawValue::from_bits(
                        *link.args_buf_ptr.add(usize::from(ENV_PARAM_IDX)),
                    ));
                    visitor.visit_raw_value(RawValue::from_bits(
                        *link.args_buf_ptr.add(usize::from(THIS_PARAM_IDX)),
                    ));
                }
            }
            cur = link.prev;
        }
    }
}

/// Cold helper invoked by the native T2-to-T2 trampoline only when a callee returns an external
/// ref-counted value (`String` / `Symbol` / `BigInt`) that must be pinned in `t2_rc_pin_pool`.
pub(super) extern "C" fn rt_t2_pin_rc_ret(exec_ptr: *mut T2ExecCtx, ret_bits: u64) -> u64 {
    // SAFETY: `exec_ptr` and `exec.context` are live across the trampoline return.
    let exec = unsafe { &mut *exec_ptr };
    let context = unsafe { &mut *exec.context };
    let retained = TracedValue::clone_from_raw(RawValue::from_bits(ret_bits));
    pin_rc_return(exec, context, retained);
    ret_bits
}

/// Cold helper invoked when a natively dispatched T2 callee exits with `Status::Deopt`.
///
/// The caller's `NativeT2Link` remains linked at `exec.native_sp_head` throughout this helper so
/// every enclosing T2 frame is fully rooted across materialization and interpreter resumption.
pub(super) extern "C" fn rt_t2_native_call_deopt(
    exec_ptr: *mut T2ExecCtx,
    child_opt_addr: usize,
    link_ptr: *const NativeT2Link,
) -> u64 {
    // SAFETY: `exec_ptr`, `exec.context`, and `link_ptr` are live on the active stack.
    let exec = unsafe { &mut *exec_ptr };
    let context = unsafe { &mut *exec.context };
    let link = unsafe { &*link_ptr };

    let deopt_id = exec.last_deopt_id;
    let spill = core::mem::replace(&mut exec.rc_pin_spill, false);
    exec.jcx.pending_exception = 0;

    let Some(child_opt_cell) = CellPtr::from_addr(child_opt_addr) else {
        return UNDEFINED_BITS;
    };
    let opt_root = TempRoot::new(child_opt_cell);

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    // Sync enclosing native frames above `link` (`link.prev`), since `callee_obj.call` /
    // `resume_deopted_direct_t2` will push the callee's own JS frame onto `shadow_stack`.
    let _shadow_guard = NativeShadowSyncGuard::sync_from(exec, context, link.prev);

    let Some(callee_cell) =
        boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(link.callee_bits))
    else {
        context.vm.pending_exception = Some(
            JsNativeError::typ()
                .with_message("not a callable function")
                .into(),
        );
        exec.jcx.pending_exception = 1;
        return UNDEFINED_BITS;
    };
    let arg_count = link.orig_argc as usize;
    let orig_args: &[u64] = if arg_count == 0 || link.orig_args_ptr.is_null() {
        &[]
    } else {
        // SAFETY: `link.orig_args_ptr` points to `arg_count` live `u64` words on the caller frame.
        unsafe { core::slice::from_raw_parts(link.orig_args_ptr, arg_count) }
    };

    // SAFETY: `opt_root` roots the live child `OptCode`.
    let is_pure = unsafe { OptCode::from_cell(opt_root.cell_ptr()).is_pure_read_only };
    let res = if is_pure {
        if spill {
            // SAFETY: `opt_root` roots the live child `OptCode`.
            unsafe { OptCode::from_cell(opt_root.cell_ptr()).invalidated.set(0) };
        }
        let callee_obj = cell_to_js_object::<ErasedObjectData>(callee_cell);
        let this_val =
            TracedValue::clone_from_raw(RawValue::from_bits(link.this_bits)).into_js_value();
        let mut js_args = Vec::with_capacity(orig_args.len());
        for &bits in orig_args {
            js_args.push(TracedValue::clone_from_raw(RawValue::from_bits(bits)).into_js_value());
        }
        callee_obj.call(&this_val, &js_args, context)
    } else {
        // SAFETY: `exec.jcx.deopt_buf` points to the live `[u64; MAX_DEOPT_SLOTS]` buffer.
        let deopt_buf = unsafe { &*(exec.jcx.deopt_buf as *const [u64; MAX_DEOPT_SLOTS]) };
        resume_deopted_direct_t2(
            context,
            callee_cell,
            link.this_bits,
            orig_args,
            &opt_root,
            deopt_id,
            deopt_buf,
            spill,
        )
    };

    if spill {
        exec.rc_pin_spill = true;
        let inv_ptr = exec.jcx.code_invalidated as *mut u8;
        if !inv_ptr.is_null() {
            // SAFETY: `code_invalidated` points to the caller's live `OptCode::invalidated` byte.
            unsafe { *inv_ptr = 1 };
        }
    }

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

/// Emits the shared x86-64 native T2-to-T2 call trampoline replacing the plain `CallGeneric`
/// safepoint stub.
///
/// Fast-checks `callee` -> `FeedbackCell` -> `FeedbackVector` -> `OptCode` (`OPT_FAST_OK`,
/// non-invalidated, same realm, intact protectors, sloppy-`this`/cached-env guards, depth limit)
/// using only volatile scratch registers (`rax`, `r10`, `r11`).
///
/// - **O24 Leaf `OPT_FAST_REG` path**: invokes pure read-only `fast_reg_entry(jcx, a0, a1, a2)`
///   without building `NativeT2Link`, `args_buf`, or switching `opt_cell`/`self_entry`/depths.
/// - **General T2-to-T2 path**: unrolls 1..=4 argument copies without loop branches before
///   linking `NativeT2Link` and invoking `callee_entry(jcx, &args_buf, &mut out_ret)`.
/// - On any guard miss (or `HOLE_BITS` deopt from `fast_reg`), tail-jumps to `fallback_addr`
///   with zero stack frame and all incoming argument registers untouched.
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_lines)]
pub(super) fn emit_native_t2_call_trampoline(
    live: &Rc<LiveCode>,
    fallback_addr: u64,
) -> Result<ExecRegion, ExecError> {
    let mut asm = Assembler::<X64>::with_capacity(1024);

    // Calling convention input registers (identical for both checks and frame setup).
    let (jcx_reg, callee_reg, this_reg, args_ptr_reg) = if cfg!(windows) {
        (Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9)
    } else {
        (Gpr::Rdi, Gpr::Rsi, Gpr::Rdx, Gpr::Rcx)
    };

    let sf_pc_off = offset_of!(T2ExecCtx, safepoint_ret_pc) as i32;
    let sf_sp_off = offset_of!(T2ExecCtx, safepoint_caller_sp) as i32;
    let opt_cell_off = offset_of!(T2ExecCtx, opt_cell) as i32;
    let native_head_off = offset_of!(T2ExecCtx, native_sp_head) as i32;
    let cur_global_off = offset_of!(T2ExecCtx, cur_global_bits) as i32;
    let prot_mask_ptr_off = offset_of!(T2ExecCtx, protectors_mask_ptr) as i32;
    let env_poison_ptr_off = offset_of!(T2ExecCtx, global_env_poisoned_ptr) as i32;
    let fast_depth_off = offset_of!(T2ExecCtx, fast_call_depth) as i32;
    let fast_limit_off = offset_of!(T2ExecCtx, fast_call_limit) as i32;

    let jcx_const_pool_off = jit_context_offsets::CONST_POOL as i32;
    let jcx_code_inv_off = jit_context_offsets::CODE_INVALIDATED as i32;
    let jcx_pending_exc_off = jit_context_offsets::PENDING_EXCEPTION as i32;
    let jcx_self_depth_off = jit_context_offsets::SELF_DEPTH as i32;
    let jcx_self_entry_off = jit_context_offsets::SELF_ENTRY as i32;
    let jcx_requests_flags_ptr_off = jit_context_offsets::REQUESTS_FLAGS_PTR as i32;

    let p = OPT_CELL_PAYLOAD_OFFSET as i32;
    let opt_entry_off = p + offset_of!(OptFastHeader, entry_ptr) as i32;
    let opt_const_pool_off = p + offset_of!(OptFastHeader, const_pool_ptr) as i32;
    let opt_inv_ptr_off = p + offset_of!(OptFastHeader, inv_ptr) as i32;
    let opt_realm_global_off = p + offset_of!(OptFastHeader, realm_global) as i32;
    let opt_cached_fn_off = p + offset_of!(OptFastHeader, cached_env_fn) as i32;
    let opt_cached_ctx_off = p + offset_of!(OptFastHeader, cached_env_ctx) as i32;
    let opt_flags_off = p + offset_of!(OptFastHeader, flags) as i32;
    let opt_dep_prot_off = p + offset_of!(OptFastHeader, dep_protector_mask) as i32;
    let opt_max_args_off = p + offset_of!(OptFastHeader, max_arg_count) as i32;
    let opt_source_info_off = p + offset_of!(OptFastHeader, source_info_ptr) as i32;
    let opt_fast_reg_entry_off = p + offset_of!(OptCode, fast_reg_entry) as i32;

    let obj_tag_hi = (OBJECT_TAG >> 48) as i32;

    let l_fallback = asm.new_label();
    let l_prot_ok = asm.new_label();
    let l_this_ok = asm.new_label();
    let l_env_top_ctx = asm.new_label();
    let l_env_none = asm.new_label();
    let l_env_none_ok = asm.new_label();
    let l_dispatch = asm.new_label();
    let l_fast_reg = asm.new_label();
    let l_fr_args_done = asm.new_label();
    let l_fr_env_done = asm.new_label();
    let l_fr_ret = asm.new_label();
    let l_fr_pin_rc = asm.new_label();
    let l_fr_deopt = asm.new_label();
    let l_copy_slow = asm.new_label();
    let l_copy_check = asm.new_label();
    let l_copy_loop = asm.new_label();
    let l_undef_check = asm.new_label();
    let l_undef_loop = asm.new_label();
    let l_args_done = asm.new_label();
    let l_epilogue = asm.new_label();
    let l_cold_pin_rc = asm.new_label();
    let l_cold_non_ok = asm.new_label();
    let l_cold_deopt = asm.new_label();

    // 1. Always record caller safepoint (`ret_pc`, `caller_sp`) first so both fast & fallback see it.
    asm.mov_rm(Gpr::Rax, Mem::base(Gpr::Rsp));
    asm.mov_mr(Mem::disp(jcx_reg, sf_pc_off), Gpr::Rax);
    asm.lea(Gpr::Rax, Mem::disp(Gpr::Rsp, 8));
    asm.mov_mr(Mem::disp(jcx_reg, sf_sp_off), Gpr::Rax);

    // 2. Unified depth / stress / loop-limit / recursion-limit gate + host request poll.
    asm.mov32_rm(Gpr::Rax, Mem::disp(jcx_reg, fast_depth_off));
    asm.cmp32_rm(Gpr::Rax, Mem::disp(jcx_reg, fast_limit_off));
    asm.jcc(Cond::Ae, l_fallback);
    asm.mov_rm(Gpr::Rax, Mem::disp(jcx_reg, jcx_requests_flags_ptr_off));
    asm.movzx_rm8(Gpr::Rax, Mem::base(Gpr::Rax));
    asm.test32_rr(Gpr::Rax, Gpr::Rax);
    asm.jcc(Cond::Ne, l_fallback);

    // 3. `callee_bits` must be `OBJECT_TAG` -> `r10 = callee_cell`, `r11 = POINTER_MASK`.
    asm.mov_rr(Gpr::R10, callee_reg);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, obj_tag_hi);
    asm.jcc(Cond::Ne, l_fallback);
    asm.mov_ri64(Gpr::R11, POINTER_MASK);
    asm.mov_rr(Gpr::R10, callee_reg);
    asm.and_rr(Gpr::R10, Gpr::R11);

    // 4. `cell_is_function(callee_cell)`: `shape->instance_type == InstanceType::Function`.
    asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, OBJECT_SHAPE_OFFSET as i32));
    asm.and_ri(Gpr::Rax, -8);
    asm.movzx_rm8(
        Gpr::Rax,
        Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
    );
    asm.cmp32_ri(Gpr::Rax, i32::from(InstanceType::Function as u8));
    asm.jcc(Cond::Ne, l_fallback);

    // 5. `callee -> feedback_cell -> feedback_vector -> optimized_code (WeakSlot)` -> `r10 = opt_cell`.
    asm.mov_rm(
        Gpr::Rax,
        Mem::disp(Gpr::R10, FUNCTION_FEEDBACK_CELL_OFFSET as i32),
    );
    asm.mov_rr(Gpr::R10, Gpr::Rax);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, obj_tag_hi);
    asm.jcc(Cond::Ne, l_fallback);
    asm.and_rr(Gpr::Rax, Gpr::R11);
    asm.mov_rm(
        Gpr::Rax,
        Mem::disp(Gpr::Rax, FEEDBACK_CELL_VECTOR_OFFSET as i32),
    );
    asm.mov_rr(Gpr::R10, Gpr::Rax);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, obj_tag_hi);
    asm.jcc(Cond::Ne, l_fallback);
    asm.and_rr(Gpr::Rax, Gpr::R11);
    asm.mov_rm(
        Gpr::R10,
        Mem::disp(Gpr::Rax, FEEDBACK_VECTOR_OPTIMIZED_OFFSET as i32),
    );
    asm.test_rr(Gpr::R10, Gpr::R10);
    asm.jcc(Cond::E, l_fallback);

    // 6. Check `OPT_FAST_OK`, `!invalidated`, same `realm_global`, and `dep_protector_mask`.
    // Preserve `eax = opt.fast.flags` across Step 7 (only reload when `dep_protector_mask != 0`).
    asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, opt_flags_off));
    asm.test32_ri(Gpr::Rax, OPT_FAST_OK);
    asm.jcc(Cond::E, l_fallback);
    asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, opt_inv_ptr_off));
    asm.movzx_rm8(Gpr::R11, Mem::base(Gpr::R11));
    asm.test32_rr(Gpr::R11, Gpr::R11);
    asm.jcc(Cond::Ne, l_fallback);
    asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, opt_realm_global_off));
    asm.cmp_rm(Gpr::R11, Mem::disp(jcx_reg, cur_global_off));
    asm.jcc(Cond::Ne, l_fallback);
    asm.movzx_rm16(Gpr::R11, Mem::disp(Gpr::R10, opt_dep_prot_off));
    asm.test32_rr(Gpr::R11, Gpr::R11);
    asm.jcc(Cond::E, l_prot_ok);
    asm.mov_rm(Gpr::Rax, Mem::disp(jcx_reg, prot_mask_ptr_off));
    asm.movzx_rm16(Gpr::Rax, Mem::base(Gpr::Rax));
    asm.and32_rr(Gpr::Rax, Gpr::R11);
    asm.cmp32_rr(Gpr::Rax, Gpr::R11);
    asm.jcc(Cond::Ne, l_fallback);
    asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, opt_flags_off));

    // 7. Check `OPT_FAST_SLOPPY_THIS` and resolve `env_bits` into `r11`.
    let _ = asm.bind(l_prot_ok);
    asm.test32_ri(Gpr::Rax, OPT_FAST_SLOPPY_THIS);
    asm.jcc(Cond::E, l_this_ok);
    asm.mov_rr(Gpr::R11, this_reg);
    asm.shr_imm(Gpr::R11, 48);
    asm.cmp32_ri(Gpr::R11, obj_tag_hi);
    asm.jcc(Cond::Ne, l_fallback);

    let _ = asm.bind(l_this_ok);
    asm.test32_ri(Gpr::Rax, OPT_FAST_NEEDS_ENV);
    asm.jcc(Cond::E, l_env_none);
    asm.mov_rm(Gpr::R11, Mem::disp(jcx_reg, env_poison_ptr_off));
    asm.test_rr(Gpr::R11, Gpr::R11);
    asm.jcc(Cond::E, l_fallback);
    asm.movzx_rm8(Gpr::R11, Mem::base(Gpr::R11));
    asm.test32_rr(Gpr::R11, Gpr::R11);
    asm.jcc(Cond::Ne, l_fallback);
    asm.cmp_rm(callee_reg, Mem::disp(Gpr::R10, opt_cached_fn_off));
    asm.jcc(Cond::Ne, l_env_top_ctx);
    asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, opt_cached_ctx_off));
    asm.jmp(l_dispatch);

    // Multi-closure fast path (`OPT_FAST_TOP_CTX`): load each closure's own top `ContextCell`
    // directly from `callee_cell + FUNCTION_CONTEXT_OFFSET` and verify tag + `!POISONED`.
    let _ = asm.bind(l_env_top_ctx);
    asm.test32_ri(Gpr::Rax, OPT_FAST_TOP_CTX);
    asm.jcc(Cond::E, l_fallback);
    asm.mov_ri64(Gpr::R11, POINTER_MASK);
    asm.and_rr(Gpr::R11, callee_reg);
    asm.mov_rm(
        Gpr::R11,
        Mem::disp(Gpr::R11, FUNCTION_CONTEXT_OFFSET as i32),
    );
    asm.mov_rr(Gpr::Rax, Gpr::R11);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, obj_tag_hi);
    asm.jcc(Cond::Ne, l_fallback);
    asm.mov_ri64(Gpr::Rax, POINTER_MASK);
    asm.and_rr(Gpr::Rax, Gpr::R11);
    asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rax, CONTEXT_FLAGS_OFFSET as i32));
    asm.test32_ri(Gpr::Rax, CONTEXT_FLAG_POISONED);
    asm.jcc(Cond::Ne, l_fallback);
    asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, opt_flags_off));
    asm.jmp(l_dispatch);

    let _ = asm.bind(l_env_none);
    asm.test32_ri(Gpr::Rax, OPT_FAST_PIN_FN);
    asm.jcc(Cond::E, l_env_none_ok);
    asm.cmp_rm(callee_reg, Mem::disp(Gpr::R10, opt_cached_fn_off));
    asm.jcc(Cond::Ne, l_fallback);
    let _ = asm.bind(l_env_none_ok);
    asm.mov_ri64(Gpr::R11, UNDEFINED_BITS);

    // 7b. O24 dispatch: take zero-`NativeT2Link` `fast_reg` path for pure read-only leaf callees.
    let _ = asm.bind(l_dispatch);
    asm.test32_ri(Gpr::Rax, OPT_FAST_REG);
    asm.jcc(Cond::Ne, l_fast_reg);

    // 8. General fast enter: establish aligned trampoline frame, populate `args_buf` & `NativeT2Link`.
    asm.push_r(Gpr::Rbx);
    asm.push_r(Gpr::R12);
    asm.push_r(Gpr::R13);
    asm.push_r(Gpr::R14);
    asm.push_r(Gpr::R15);
    // rbx = exec, r12 = child_opt_cell, r13 = orig_args_ptr, r14 = orig_argc, r15 = callee_bits.
    asm.mov_rr(Gpr::Rbx, jcx_reg);
    asm.mov_rr(Gpr::R12, Gpr::R10);
    asm.mov_rr(Gpr::R13, args_ptr_reg);
    if cfg!(windows) {
        // 5 pushes (40B) + ret_pc (8B) + 32B shadow space = 80B to 5th argument (`argc`).
        asm.mov_rm(Gpr::R14, Mem::disp(Gpr::Rsp, 80));
    } else {
        asm.mov_rr(Gpr::R14, Gpr::R8);
    }
    asm.mov_rr(Gpr::R15, callee_reg);
    asm.sub_ri(Gpr::Rsp, FRAME_SIZE);

    // Store `this_bits` (`this_reg`) and `env_bits` (`r11`) into `args_buf` and `NativeT2Link`.
    asm.mov_mr(
        Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + i32::from(THIS_PARAM_IDX) * 8),
        this_reg,
    );
    asm.mov_mr(
        Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + i32::from(ENV_PARAM_IDX) * 8),
        Gpr::R11,
    );
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, this_bits) as i32,
        ),
        this_reg,
    );

    // Populate `args_buf[0..needed_args]` and store `orig_argc`/`needed_args` in `NativeT2Link`.
    asm.movzx_rm16(Gpr::Rax, Mem::disp(Gpr::R12, opt_max_args_off));
    asm.mov32_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, orig_argc) as i32,
        ),
        Gpr::R14,
    );
    asm.mov32_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, needed_args) as i32,
        ),
        Gpr::Rax,
    );
    asm.test32_rr(Gpr::Rax, Gpr::Rax);
    asm.jcc(Cond::E, l_args_done);

    // O24 unrolled 1..=4 argument copy fast path when `orig_argc >= needed_args && needed_args <= 4`.
    asm.cmp_rr(Gpr::R14, Gpr::Rax);
    asm.jcc(Cond::B, l_copy_slow);
    asm.cmp32_ri(Gpr::Rax, 4);
    asm.jcc(Cond::A, l_copy_slow);
    asm.test_rr(Gpr::R13, Gpr::R13);
    asm.jcc(Cond::E, l_copy_slow);
    asm.mov_rm(Gpr::R10, Mem::base(Gpr::R13));
    asm.mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF), Gpr::R10);
    asm.cmp32_ri(Gpr::Rax, 1);
    asm.jcc(Cond::E, l_args_done);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 8));
    asm.mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 8), Gpr::R10);
    asm.cmp32_ri(Gpr::Rax, 2);
    asm.jcc(Cond::E, l_args_done);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 16));
    asm.mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 16), Gpr::R10);
    asm.cmp32_ri(Gpr::Rax, 3);
    asm.jcc(Cond::E, l_args_done);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 24));
    asm.mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 24), Gpr::R10);
    asm.jmp(l_args_done);

    // Slow/general argument copy + `UNDEFINED_BITS` padding loop.
    let _ = asm.bind(l_copy_slow);
    asm.mov_rr(Gpr::Rdx, Gpr::R14);
    asm.cmp_rr(Gpr::Rdx, Gpr::Rax);
    asm.cmovcc_rr(Cond::A, Gpr::Rdx, Gpr::Rax);
    asm.test_rr(Gpr::R13, Gpr::R13);
    asm.jcc(Cond::Ne, l_copy_check);
    asm.xor32_rr(Gpr::Rdx, Gpr::Rdx);

    let _ = asm.bind(l_copy_check);
    asm.xor32_rr(Gpr::Rcx, Gpr::Rcx);

    let _ = asm.bind(l_copy_loop);
    asm.cmp_rr(Gpr::Rcx, Gpr::Rdx);
    asm.jcc(Cond::Ae, l_undef_check);
    asm.mov_rm(Gpr::R10, Mem::indexed(Gpr::R13, Gpr::Rcx, Scale::X8, 0));
    asm.mov_mr(
        Mem::indexed(Gpr::Rsp, Gpr::Rcx, Scale::X8, ARGS_BUF_OFF),
        Gpr::R10,
    );
    asm.add_ri(Gpr::Rcx, 1);
    asm.jmp(l_copy_loop);

    let _ = asm.bind(l_undef_check);
    asm.cmp_rr(Gpr::Rcx, Gpr::Rax);
    asm.jcc(Cond::Ae, l_args_done);
    asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);

    let _ = asm.bind(l_undef_loop);
    asm.mov_mr(
        Mem::indexed(Gpr::Rsp, Gpr::Rcx, Scale::X8, ARGS_BUF_OFF),
        Gpr::R10,
    );
    asm.add_ri(Gpr::Rcx, 1);
    asm.cmp_rr(Gpr::Rcx, Gpr::Rax);
    asm.jcc(Cond::B, l_undef_loop);

    let _ = asm.bind(l_args_done);
    // Save caller's 4 exec words and complete `NativeT2Link`.
    asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rbx, opt_cell_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_OPT_CELL_OFF), Gpr::Rax);
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, opt_cell) as i32,
        ),
        Gpr::Rax,
    );
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, jcx_const_pool_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_CONST_POOL_OFF), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, jcx_code_inv_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_CODE_INV_OFF), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, jcx_self_entry_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_SELF_ENTRY_OFF), Gpr::R10);

    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, native_head_off));
    asm.mov_mr(
        Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        Gpr::R10,
    );
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, sf_pc_off));
    asm.mov_mr(
        Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, ret_pc) as i32),
        Gpr::R10,
    );
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, sf_sp_off));
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, caller_sp) as i32,
        ),
        Gpr::R10,
    );
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, callee_bits) as i32,
        ),
        Gpr::R15,
    );
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, orig_args_ptr) as i32,
        ),
        Gpr::R13,
    );
    asm.lea(Gpr::R10, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, args_buf_ptr) as i32,
        ),
        Gpr::R10,
    );
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R12, opt_source_info_off));
    asm.mov_mr(
        Mem::disp(
            Gpr::Rsp,
            LINK_OFF + offset_of!(NativeT2Link, source_info_ptr) as i32,
        ),
        Gpr::R10,
    );

    // Link `NativeT2Link` at `exec.native_sp_head`.
    asm.lea(Gpr::R10, Mem::disp(Gpr::Rsp, LINK_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, native_head_off), Gpr::R10);

    // Switch exec's 4 active-function words to callee and bump call/self depths.
    asm.mov_mr(Mem::disp(Gpr::Rbx, opt_cell_off), Gpr::R12);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R12, opt_const_pool_off));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_const_pool_off), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R12, opt_inv_ptr_off));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_code_inv_off), Gpr::R10);
    asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R12, opt_entry_off));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_self_entry_off), Gpr::Rax);

    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, fast_depth_off));
    asm.add32_ri(Gpr::R10, 1);
    asm.mov32_mr(Mem::disp(Gpr::Rbx, fast_depth_off), Gpr::R10);
    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, jcx_self_depth_off));
    asm.add32_ri(Gpr::R10, 1);
    asm.mov32_mr(Mem::disp(Gpr::Rbx, jcx_self_depth_off), Gpr::R10);

    // Initialize `out_ret = UNDEFINED_BITS` and invoke `callee_entry(jcx, &args_buf, &mut out_ret)`.
    asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);
    asm.mov_mr(Mem::disp(Gpr::Rsp, OUT_RET_OFF), Gpr::R10);
    if cfg!(windows) {
        asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
        asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
        asm.lea(Gpr::R8, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
    } else {
        asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
        asm.lea(Gpr::Rsi, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
        asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
    }
    asm.call_r(Gpr::Rax);

    // Restore caller's 4 exec words and depths (preserving `eax = status`).
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_OPT_CELL_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, opt_cell_off), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_CONST_POOL_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_const_pool_off), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_CODE_INV_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_code_inv_off), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_SELF_ENTRY_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_self_entry_off), Gpr::R10);

    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, fast_depth_off));
    asm.sub32_ri(Gpr::R10, 1);
    asm.mov32_mr(Mem::disp(Gpr::Rbx, fast_depth_off), Gpr::R10);
    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, jcx_self_depth_off));
    asm.sub32_ri(Gpr::R10, 1);
    asm.mov32_mr(Mem::disp(Gpr::Rbx, jcx_self_depth_off), Gpr::R10);

    // Dispatch on `eax = status` (`Status::Ok == 0`).
    asm.test32_rr(Gpr::Rax, Gpr::Rax);
    asm.jcc(Cond::Ne, l_cold_non_ok);

    // Hot `Status::Ok`: unlink `NativeT2Link`, load `out_ret`, and fast-check external RC tag.
    asm.mov_rm(
        Gpr::R10,
        Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.mov_mr(Mem::disp(Gpr::Rbx, native_head_off), Gpr::R10);
    asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
    asm.mov_rr(Gpr::R10, Gpr::Rax);
    asm.shr_imm(Gpr::R10, 48);
    asm.sub32_ri(Gpr::R10, 0x7FFD);
    asm.cmp32_ri(Gpr::R10, 2);
    asm.jcc(Cond::Be, l_cold_pin_rc);

    let _ = asm.bind(l_epilogue);
    asm.add_ri(Gpr::Rsp, FRAME_SIZE);
    asm.pop_r(Gpr::R15);
    asm.pop_r(Gpr::R14);
    asm.pop_r(Gpr::R13);
    asm.pop_r(Gpr::R12);
    asm.pop_r(Gpr::Rbx);
    asm.ret();

    // O24 Lightweight pure read-only leaf `fast_reg` call (0 `NativeT2Link`, 0 `args_buf`).
    let _ = asm.bind(l_fast_reg);
    asm.push_r(Gpr::Rbx);
    asm.push_r(Gpr::R12);
    asm.push_r(Gpr::R13);
    asm.push_r(Gpr::R14);
    asm.push_r(Gpr::R15);
    // Preserve incoming args so `HOLE_BITS` deopt restores them losslessly before `l_fallback`.
    asm.mov_rr(Gpr::Rbx, jcx_reg);
    asm.mov_rr(Gpr::R12, callee_reg);
    asm.mov_rr(Gpr::R13, this_reg);
    asm.mov_rr(Gpr::R14, args_ptr_reg);
    if cfg!(windows) {
        asm.mov_rm(Gpr::R15, Mem::disp(Gpr::Rsp, 80));
    } else {
        asm.mov_rr(Gpr::R15, Gpr::R8);
    }
    asm.sub_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);

    // Save & switch only `jcx.const_pool` and `jcx.code_invalidated` (pure leaf never GCs/recurses).
    let (fr_arg1, fr_arg2, fr_arg3) = if cfg!(windows) {
        (Gpr::Rdx, Gpr::R8, Gpr::R9)
    } else {
        (Gpr::Rsi, Gpr::Rdx, Gpr::Rcx)
    };
    asm.mov_rm(jcx_reg, Mem::disp(Gpr::Rbx, jcx_const_pool_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, FAST_REG_SAVED_CP_OFF), jcx_reg);
    asm.mov_rm(jcx_reg, Mem::disp(Gpr::R10, opt_const_pool_off));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_const_pool_off), jcx_reg);
    asm.mov_rm(jcx_reg, Mem::disp(Gpr::Rbx, jcx_code_inv_off));
    asm.mov_mr(Mem::disp(Gpr::Rsp, FAST_REG_SAVED_INV_OFF), jcx_reg);
    asm.mov_rm(jcx_reg, Mem::disp(Gpr::R10, opt_inv_ptr_off));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_code_inv_off), jcx_reg);

    asm.mov_ri64(fr_arg1, UNDEFINED_BITS);
    asm.mov_rr(fr_arg2, fr_arg1);
    asm.mov_rr(fr_arg3, fr_arg1);
    asm.test_rr(Gpr::R14, Gpr::R14);
    asm.jcc(Cond::E, l_fr_args_done);
    asm.test_rr(Gpr::R15, Gpr::R15);
    asm.jcc(Cond::E, l_fr_args_done);
    asm.mov_rm(fr_arg1, Mem::base(Gpr::R14));
    asm.cmp_ri(Gpr::R15, 1);
    asm.jcc(Cond::E, l_fr_args_done);
    asm.mov_rm(fr_arg2, Mem::disp(Gpr::R14, 8));
    asm.cmp_ri(Gpr::R15, 2);
    asm.jcc(Cond::E, l_fr_args_done);
    asm.mov_rm(fr_arg3, Mem::disp(Gpr::R14, 16));

    let _ = asm.bind(l_fr_args_done);
    asm.test32_ri(Gpr::Rax, OPT_FAST_REG_ENV);
    asm.jcc(Cond::E, l_fr_env_done);
    asm.mov_rr(fr_arg3, Gpr::R11);

    let _ = asm.bind(l_fr_env_done);
    asm.mov_rr(jcx_reg, Gpr::Rbx);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R10, opt_fast_reg_entry_off));
    asm.call_r(Gpr::R10);

    // Restore `jcx.const_pool` and `jcx.code_invalidated` (preserving `rax = ret_bits`).
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, FAST_REG_SAVED_CP_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_const_pool_off), Gpr::R10);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, FAST_REG_SAVED_INV_OFF));
    asm.mov_mr(Mem::disp(Gpr::Rbx, jcx_code_inv_off), Gpr::R10);

    // `HOLE_BITS` signals deopt or pending host interrupt; replay cleanly through `l_fallback`.
    asm.mov_ri64(Gpr::R10, HOLE_BITS);
    asm.cmp_rr(Gpr::Rax, Gpr::R10);
    asm.jcc(Cond::E, l_fr_deopt);

    // Fast-check external RC tag (`0x7FFD..=0x7FFF`).
    asm.mov_rr(Gpr::R10, Gpr::Rax);
    asm.shr_imm(Gpr::R10, 48);
    asm.sub32_ri(Gpr::R10, 0x7FFD);
    asm.cmp32_ri(Gpr::R10, 2);
    asm.jcc(Cond::Be, l_fr_pin_rc);

    let _ = asm.bind(l_fr_ret);
    asm.add_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);
    asm.pop_r(Gpr::R15);
    asm.pop_r(Gpr::R14);
    asm.pop_r(Gpr::R13);
    asm.pop_r(Gpr::R12);
    asm.pop_r(Gpr::Rbx);
    asm.ret();

    let _ = asm.bind(l_fr_pin_rc);
    if cfg!(windows) {
        asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
        asm.mov_rr(Gpr::Rdx, Gpr::Rax);
    } else {
        asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
        asm.mov_rr(Gpr::Rsi, Gpr::Rax);
    }
    asm.mov_ri64(Gpr::R10, rt_t2_pin_rc_ret as *const () as usize as u64);
    asm.call_r(Gpr::R10);
    asm.jmp(l_fr_ret);

    let _ = asm.bind(l_fr_deopt);
    asm.mov_rr(jcx_reg, Gpr::Rbx);
    asm.mov_rr(callee_reg, Gpr::R12);
    asm.mov_rr(this_reg, Gpr::R13);
    asm.mov_rr(args_ptr_reg, Gpr::R14);
    if !cfg!(windows) {
        asm.mov_rr(Gpr::R8, Gpr::R15);
    }
    asm.add_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);
    asm.pop_r(Gpr::R15);
    asm.pop_r(Gpr::R14);
    asm.pop_r(Gpr::R13);
    asm.pop_r(Gpr::R12);
    asm.pop_r(Gpr::Rbx);
    asm.jmp(l_fallback);

    // Cold external-RC pin return (general path).
    let _ = asm.bind(l_cold_pin_rc);
    if cfg!(windows) {
        asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
        asm.mov_rr(Gpr::Rdx, Gpr::Rax);
    } else {
        asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
        asm.mov_rr(Gpr::Rsi, Gpr::Rax);
    }
    asm.mov_ri64(Gpr::R10, rt_t2_pin_rc_ret as *const () as usize as u64);
    asm.call_r(Gpr::R10);
    asm.jmp(l_epilogue);

    // Cold `Status::Exception` or `Status::Deopt`.
    let _ = asm.bind(l_cold_non_ok);
    asm.cmp32_ri(Gpr::Rax, Status::Exception as i32);
    asm.jcc(Cond::Ne, l_cold_deopt);
    asm.mov_rm(
        Gpr::R10,
        Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.mov_mr(Mem::disp(Gpr::Rbx, native_head_off), Gpr::R10);
    asm.mov32_ri(Gpr::Rax, 1);
    asm.mov8_mr(Mem::disp(Gpr::Rbx, jcx_pending_exc_off), Gpr::Rax);
    asm.mov_ri64(Gpr::Rax, UNDEFINED_BITS);
    asm.jmp(l_epilogue);

    // Cold `Status::Deopt`: keep `NativeT2Link` linked across `rt_t2_native_call_deopt` for GC.
    let _ = asm.bind(l_cold_deopt);
    if cfg!(windows) {
        asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
        asm.mov_rr(Gpr::Rdx, Gpr::R12);
        asm.lea(Gpr::R8, Mem::disp(Gpr::Rsp, LINK_OFF));
    } else {
        asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
        asm.mov_rr(Gpr::Rsi, Gpr::R12);
        asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, LINK_OFF));
    }
    asm.mov_ri64(
        Gpr::R10,
        rt_t2_native_call_deopt as *const () as usize as u64,
    );
    asm.call_r(Gpr::R10);
    asm.mov_rm(
        Gpr::R10,
        Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.mov_mr(Mem::disp(Gpr::Rbx, native_head_off), Gpr::R10);
    asm.jmp(l_epilogue);

    // Cold fallback tail-jump to `rt_t2_call_generic` with original stack & argument registers.
    let _ = asm.bind(l_fallback);
    asm.mov_ri64(Gpr::Rax, fallback_addr);
    asm.jmp_r(Gpr::Rax);

    let bytes = asm.finish().map_err(|_| {
        ExecError::MapFailed("native T2-to-T2 call trampoline assembly failed".into())
    })?;
    ExecRegion::new(&bytes, live, None)
}

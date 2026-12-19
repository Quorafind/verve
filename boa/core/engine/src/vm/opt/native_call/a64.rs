//! `AArch64` (AAPCS64) native T2-to-T2 call trampoline with O24 zero-`NativeT2Link` `fast_reg`
//! leaf dispatch and unrolled 1..=4 argument copies.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::offset_of;
#[cfg(target_arch = "aarch64")]
use std::rc::Rc;

use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, FEEDBACK_CELL_VECTOR_OFFSET,
    FEEDBACK_VECTOR_OPTIMIZED_OFFSET, FUNCTION_CONTEXT_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    HOLE_BITS, InstanceType, OBJECT_SHAPE_OFFSET, OBJECT_TAG, POINTER_MASK,
    SHAPE_INSTANCE_TYPE_OFFSET, Status, UNDEFINED_BITS, jit_context_offsets,
};
use boa_masm::Assembler;
use boa_masm::aarch64::{AArch64, Cond as A64Cond, Gpr as A64Gpr, Mem as A64Mem, PairMode};
#[cfg(target_arch = "aarch64")]
use boa_masm::exec::{ExecError, ExecRegion, LiveCode};

use super::super::code::{
    OPT_CELL_PAYLOAD_OFFSET, OPT_FAST_NEEDS_ENV, OPT_FAST_OK, OPT_FAST_PIN_FN, OPT_FAST_REG,
    OPT_FAST_REG_ENV, OPT_FAST_SLOPPY_THIS, OPT_FAST_TOP_CTX, OptCode, OptFastHeader,
};
use super::super::runtime::T2ExecCtx;
use super::super::snapshot::{ENV_PARAM_IDX, THIS_PARAM_IDX};
use super::{
    ARGS_BUF_OFF, FRAME_SIZE, LINK_OFF, NativeT2Link, OUT_RET_OFF, SAVED_CODE_INV_OFF,
    SAVED_CONST_POOL_OFF, SAVED_OPT_CELL_OFF, SAVED_SELF_ENTRY_OFF,
};
#[cfg(target_arch = "aarch64")]
use super::{rt_t2_native_call_deopt, rt_t2_pin_rc_ret};

const FAST_REG_A64_FRAME_SIZE: u32 = 16;
const FAST_REG_A64_SAVED_CP_OFF: i32 = 0;
const FAST_REG_A64_SAVED_INV_OFF: i32 = 8;

/// Emits the shared `AArch64` native T2-to-T2 call trampoline bytes (AAPCS64).
///
/// Incoming arguments: `X0 = jcx`, `X1 = callee_bits`, `X2 = this_bits`, `X3 = args_ptr`,
/// `X4 = argc`, `X30 = caller_ret_pc`, `SP = caller_sp`. Fast checks use only volatile scratch
/// registers (`X9..X12`, `X16`) so any miss tail-jumps directly to `fallback_addr` with zero
/// stack frame and all incoming arguments untouched.
#[allow(clippy::too_many_lines)]
fn emit_native_t2_call_trampoline_a64_bytes(
    fallback_addr: u64,
    pin_rc_addr: u64,
    deopt_addr: u64,
) -> Result<Vec<u8>, boa_masm::AsmError> {
    let mut asm = Assembler::<AArch64>::with_capacity(1024);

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

    let obj_tag_hi = (OBJECT_TAG >> 48) as u16;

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
    let l_copy_loop = asm.new_label();
    let l_undef_check = asm.new_label();
    let l_undef_loop = asm.new_label();
    let l_args_done = asm.new_label();
    let l_epilogue = asm.new_label();
    let l_cold_pin_rc = asm.new_label();
    let l_cold_non_ok = asm.new_label();
    let l_cold_deopt = asm.new_label();

    // 1. Record caller safepoint (`X30 = ret_pc`, `SP = caller_sp`, no +8 on AAPCS64).
    asm.str(A64Gpr::X30, A64Mem::disp(A64Gpr::X0, sf_pc_off));
    asm.mov_rr(A64Gpr::X16, A64Gpr::Sp);
    asm.str(A64Gpr::X16, A64Mem::disp(A64Gpr::X0, sf_sp_off));

    // 2. Depth/stress/loop-limit/recursion gate + host request poll.
    asm.ldr32(A64Gpr::X9, A64Mem::disp(A64Gpr::X0, fast_depth_off));
    asm.ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X0, fast_limit_off));
    asm.cmp32_reg(A64Gpr::X9, A64Gpr::X10);
    asm.b_cond(A64Cond::HS, l_fallback);
    asm.ldr(
        A64Gpr::X9,
        A64Mem::disp(A64Gpr::X0, jcx_requests_flags_ptr_off),
    );
    asm.ldrb(A64Gpr::X9, A64Mem::base(A64Gpr::X9));
    asm.cbnz32(A64Gpr::X9, l_fallback);

    // 3. `callee_bits` (`X1`) must have `OBJECT_TAG` -> `X10 = callee_cell`.
    asm.lsr_imm(A64Gpr::X9, A64Gpr::X1, 48);
    asm.movz32(A64Gpr::X16, obj_tag_hi, 0);
    asm.cmp32_reg(A64Gpr::X9, A64Gpr::X16);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.and_imm(A64Gpr::X10, A64Gpr::X1, POINTER_MASK);

    // 4. `cell_is_function(callee_cell)`: `shape->instance_type == InstanceType::Function`.
    asm.ldr(
        A64Gpr::X9,
        A64Mem::disp(A64Gpr::X10, OBJECT_SHAPE_OFFSET as i32),
    );
    asm.and_imm(A64Gpr::X9, A64Gpr::X9, !7_u64);
    asm.ldrb(
        A64Gpr::X9,
        A64Mem::disp(A64Gpr::X9, SHAPE_INSTANCE_TYPE_OFFSET as i32),
    );
    asm.cmp32_imm(A64Gpr::X9, u32::from(InstanceType::Function as u8));
    asm.b_cond(A64Cond::Ne, l_fallback);

    // 5. `callee -> feedback_cell -> feedback_vector -> optimized_code` -> `X10 = opt_cell`.
    asm.ldr(
        A64Gpr::X9,
        A64Mem::disp(A64Gpr::X10, FUNCTION_FEEDBACK_CELL_OFFSET as i32),
    );
    asm.lsr_imm(A64Gpr::X11, A64Gpr::X9, 48);
    asm.movz32(A64Gpr::X16, obj_tag_hi, 0);
    asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.and_imm(A64Gpr::X9, A64Gpr::X9, POINTER_MASK);
    asm.ldr(
        A64Gpr::X9,
        A64Mem::disp(A64Gpr::X9, FEEDBACK_CELL_VECTOR_OFFSET as i32),
    );
    asm.lsr_imm(A64Gpr::X11, A64Gpr::X9, 48);
    asm.movz32(A64Gpr::X16, obj_tag_hi, 0);
    asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.and_imm(A64Gpr::X9, A64Gpr::X9, POINTER_MASK);
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::X9, FEEDBACK_VECTOR_OPTIMIZED_OFFSET as i32),
    );
    asm.cbz(A64Gpr::X10, l_fallback);

    // 6. Check `OPT_FAST_OK`, `!invalidated`, same `realm_global`, and `dep_protector_mask`.
    // Keep `opt.flags` in `X9` through Step 7b.
    asm.ldr32(A64Gpr::X9, A64Mem::disp(A64Gpr::X10, opt_flags_off));
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_OK);
    asm.b_cond(A64Cond::Eq, l_fallback);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_inv_ptr_off));
    asm.ldrb(A64Gpr::X11, A64Mem::base(A64Gpr::X11));
    asm.cbnz32(A64Gpr::X11, l_fallback);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_realm_global_off));
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X0, cur_global_off));
    asm.cmp_reg(A64Gpr::X11, A64Gpr::X12);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.ldrh(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_dep_prot_off));
    asm.cbz32(A64Gpr::X11, l_prot_ok);
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X0, prot_mask_ptr_off));
    asm.ldrh(A64Gpr::X12, A64Mem::base(A64Gpr::X12));
    asm.and32_reg(A64Gpr::X12, A64Gpr::X12, A64Gpr::X11);
    asm.cmp32_reg(A64Gpr::X12, A64Gpr::X11);
    asm.b_cond(A64Cond::Ne, l_fallback);

    // 7. Check `OPT_FAST_SLOPPY_THIS` and resolve `env_bits` into `X11`.
    asm.bind(l_prot_ok)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_SLOPPY_THIS);
    asm.b_cond(A64Cond::Eq, l_this_ok);
    asm.lsr_imm(A64Gpr::X11, A64Gpr::X2, 48);
    asm.movz32(A64Gpr::X16, obj_tag_hi, 0);
    asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
    asm.b_cond(A64Cond::Ne, l_fallback);

    asm.bind(l_this_ok)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_NEEDS_ENV);
    asm.b_cond(A64Cond::Eq, l_env_none);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X0, env_poison_ptr_off));
    asm.cbz(A64Gpr::X11, l_fallback);
    asm.ldrb(A64Gpr::X11, A64Mem::base(A64Gpr::X11));
    asm.cbnz32(A64Gpr::X11, l_fallback);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_cached_fn_off));
    asm.cmp_reg(A64Gpr::X1, A64Gpr::X11);
    asm.b_cond(A64Cond::Ne, l_env_top_ctx);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_cached_ctx_off));
    asm.b(l_dispatch);

    // Multi-closure fast path (`OPT_FAST_TOP_CTX`): load each closure's own top `ContextCell`
    // directly from `callee_cell + FUNCTION_CONTEXT_OFFSET` and verify tag + `!POISONED`.
    asm.bind(l_env_top_ctx)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_TOP_CTX);
    asm.b_cond(A64Cond::Eq, l_fallback);
    asm.and_imm(A64Gpr::X11, A64Gpr::X1, POINTER_MASK);
    asm.ldr(
        A64Gpr::X11,
        A64Mem::disp(A64Gpr::X11, FUNCTION_CONTEXT_OFFSET as i32),
    );
    asm.lsr_imm(A64Gpr::X12, A64Gpr::X11, 48);
    asm.movz32(A64Gpr::X16, obj_tag_hi, 0);
    asm.cmp32_reg(A64Gpr::X12, A64Gpr::X16);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.and_imm(A64Gpr::X12, A64Gpr::X11, POINTER_MASK);
    asm.ldr32(
        A64Gpr::X12,
        A64Mem::disp(A64Gpr::X12, CONTEXT_FLAGS_OFFSET as i32),
    );
    asm.tst32_imm(A64Gpr::X12, CONTEXT_FLAG_POISONED);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.b(l_dispatch);

    asm.bind(l_env_none)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_PIN_FN);
    asm.b_cond(A64Cond::Eq, l_env_none_ok);
    asm.ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, opt_cached_fn_off));
    asm.cmp_reg(A64Gpr::X1, A64Gpr::X11);
    asm.b_cond(A64Cond::Ne, l_fallback);
    asm.bind(l_env_none_ok)?;
    asm.mov_imm64(A64Gpr::X11, UNDEFINED_BITS);

    // 7b. O24 dispatch: take zero-`NativeT2Link` `fast_reg` path for pure read-only leaf callees.
    asm.bind(l_dispatch)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG);
    asm.b_cond(A64Cond::Ne, l_fast_reg);

    // 8. General fast enter: establish 16B-aligned AAPCS64 frame (4 register pairs + 288B local frame).
    // X19=exec, X20=child_opt_cell, X21=orig_args_ptr, X22=orig_argc, X23=callee_bits, X24=this_bits.
    asm.stp(
        A64Gpr::X29,
        A64Gpr::X30,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.mov_rr(A64Gpr::X29, A64Gpr::Sp);
    asm.stp(
        A64Gpr::X19,
        A64Gpr::X20,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.stp(
        A64Gpr::X21,
        A64Gpr::X22,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.stp(
        A64Gpr::X23,
        A64Gpr::X24,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.sub_imm(A64Gpr::Sp, A64Gpr::Sp, FRAME_SIZE as u32);

    asm.mov_rr(A64Gpr::X19, A64Gpr::X0);
    asm.mov_rr(A64Gpr::X20, A64Gpr::X10);
    asm.mov_rr(A64Gpr::X21, A64Gpr::X3);
    asm.mov_rr(A64Gpr::X22, A64Gpr::X4);
    asm.mov_rr(A64Gpr::X23, A64Gpr::X1);
    asm.mov_rr(A64Gpr::X24, A64Gpr::X2);

    // Store `this_bits` (`X24`) and `env_bits` (`X11`) into `args_buf` and `NativeT2Link`.
    asm.str(
        A64Gpr::X24,
        A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + i32::from(THIS_PARAM_IDX) * 8),
    );
    asm.str(
        A64Gpr::X11,
        A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + i32::from(ENV_PARAM_IDX) * 8),
    );
    asm.str(
        A64Gpr::X24,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, this_bits) as i32,
        ),
    );

    // Populate `args_buf[0..needed_args]` and store `orig_argc`/`needed_args` in `NativeT2Link`.
    asm.ldrh(A64Gpr::X9, A64Mem::disp(A64Gpr::X20, opt_max_args_off));
    asm.str32(
        A64Gpr::X22,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, orig_argc) as i32,
        ),
    );
    asm.str32(
        A64Gpr::X9,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, needed_args) as i32,
        ),
    );
    asm.cbz32(A64Gpr::X9, l_args_done);

    // O24 unrolled 1..=4 argument copy fast path when `orig_argc >= needed_args && needed_args <= 4`.
    asm.cmp_reg(A64Gpr::X22, A64Gpr::X9);
    asm.b_cond(A64Cond::LO, l_copy_slow);
    asm.cmp32_imm(A64Gpr::X9, 4);
    asm.b_cond(A64Cond::Hi, l_copy_slow);
    asm.cbz(A64Gpr::X21, l_copy_slow);
    asm.ldr(A64Gpr::X14, A64Mem::base(A64Gpr::X21));
    asm.str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF));
    asm.cmp32_imm(A64Gpr::X9, 1);
    asm.b_cond(A64Cond::Eq, l_args_done);
    asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 8));
    asm.str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 8));
    asm.cmp32_imm(A64Gpr::X9, 2);
    asm.b_cond(A64Cond::Eq, l_args_done);
    asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 16));
    asm.str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 16));
    asm.cmp32_imm(A64Gpr::X9, 3);
    asm.b_cond(A64Cond::Eq, l_args_done);
    asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 24));
    asm.str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 24));
    asm.b(l_args_done);

    // Slow/general argument copy + `UNDEFINED_BITS` padding loop.
    asm.bind(l_copy_slow)?;
    asm.cmp_reg(A64Gpr::X22, A64Gpr::X9);
    asm.csel(A64Gpr::X10, A64Gpr::X9, A64Gpr::X22, A64Cond::Hi);
    asm.cmp_imm(A64Gpr::X21, 0);
    asm.csel(A64Gpr::X10, A64Gpr::Xzr, A64Gpr::X10, A64Cond::Eq);

    asm.add_imm(A64Gpr::X12, A64Gpr::Sp, ARGS_BUF_OFF as u32);
    asm.movz(A64Gpr::X13, 0, 0);

    asm.bind(l_copy_loop)?;
    asm.cmp_reg(A64Gpr::X13, A64Gpr::X10);
    asm.b_cond(A64Cond::HS, l_undef_check);
    asm.ldr(A64Gpr::X14, A64Mem::indexed(A64Gpr::X21, A64Gpr::X13, true));
    asm.str(A64Gpr::X14, A64Mem::indexed(A64Gpr::X12, A64Gpr::X13, true));
    asm.add_imm(A64Gpr::X13, A64Gpr::X13, 1);
    asm.b(l_copy_loop);

    asm.bind(l_undef_check)?;
    asm.cmp_reg(A64Gpr::X13, A64Gpr::X9);
    asm.b_cond(A64Cond::HS, l_args_done);
    asm.mov_imm64(A64Gpr::X14, UNDEFINED_BITS);

    asm.bind(l_undef_loop)?;
    asm.str(A64Gpr::X14, A64Mem::indexed(A64Gpr::X12, A64Gpr::X13, true));
    asm.add_imm(A64Gpr::X13, A64Gpr::X13, 1);
    asm.cmp_reg(A64Gpr::X13, A64Gpr::X9);
    asm.b_cond(A64Cond::LO, l_undef_loop);

    asm.bind(l_args_done)?;
    // Save caller's 4 exec words and complete `NativeT2Link`.
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, opt_cell_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_OPT_CELL_OFF));
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, opt_cell) as i32,
        ),
    );
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CONST_POOL_OFF));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CODE_INV_OFF));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_entry_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_SELF_ENTRY_OFF));

    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, native_head_off));
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, sf_pc_off));
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, ret_pc) as i32,
        ),
    );
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, sf_sp_off));
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, caller_sp) as i32,
        ),
    );
    asm.str(
        A64Gpr::X23,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, callee_bits) as i32,
        ),
    );
    asm.str(
        A64Gpr::X21,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, orig_args_ptr) as i32,
        ),
    );
    asm.add_imm(A64Gpr::X10, A64Gpr::Sp, ARGS_BUF_OFF as u32);
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, args_buf_ptr) as i32,
        ),
    );
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, opt_source_info_off));
    asm.str(
        A64Gpr::X10,
        A64Mem::disp(
            A64Gpr::Sp,
            LINK_OFF + offset_of!(NativeT2Link, source_info_ptr) as i32,
        ),
    );

    // Link `NativeT2Link` at `exec.native_sp_head`.
    asm.add_imm(A64Gpr::X10, A64Gpr::Sp, LINK_OFF as u32);
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, native_head_off));

    // Switch exec's 4 active-function words to callee and bump call/self depths.
    asm.str(A64Gpr::X20, A64Mem::disp(A64Gpr::X19, opt_cell_off));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, opt_const_pool_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, opt_inv_ptr_off));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));
    asm.ldr(A64Gpr::X9, A64Mem::disp(A64Gpr::X20, opt_entry_off));
    asm.str(A64Gpr::X9, A64Mem::disp(A64Gpr::X19, jcx_self_entry_off));

    asm.ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, fast_depth_off));
    asm.add32_imm(A64Gpr::X10, A64Gpr::X10, 1);
    asm.str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, fast_depth_off));
    asm.ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_depth_off));
    asm.add32_imm(A64Gpr::X10, A64Gpr::X10, 1);
    asm.str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_depth_off));

    // Initialize `out_ret = UNDEFINED_BITS` and invoke `callee_entry(jcx, &args_buf, &mut out_ret)`.
    asm.mov_imm64(A64Gpr::X10, UNDEFINED_BITS);
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, OUT_RET_OFF));
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.add_imm(A64Gpr::X1, A64Gpr::Sp, ARGS_BUF_OFF as u32);
    asm.add_imm(A64Gpr::X2, A64Gpr::Sp, OUT_RET_OFF as u32);
    asm.blr(A64Gpr::X9);

    // Restore caller's 4 exec words and depths (preserving `W0 = status`).
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_OPT_CELL_OFF));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, opt_cell_off));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CONST_POOL_OFF));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CODE_INV_OFF));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));
    asm.ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_SELF_ENTRY_OFF));
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_entry_off));

    asm.ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, fast_depth_off));
    asm.sub32_imm(A64Gpr::X10, A64Gpr::X10, 1);
    asm.str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, fast_depth_off));
    asm.ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_depth_off));
    asm.sub32_imm(A64Gpr::X10, A64Gpr::X10, 1);
    asm.str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_self_depth_off));

    // Dispatch on `W0 = status` (`Status::Ok == 0`).
    asm.cbnz32(A64Gpr::X0, l_cold_non_ok);

    // Hot `Status::Ok`: unlink `NativeT2Link`, load `out_ret`, and fast-check external RC tag.
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, native_head_off));
    asm.ldr(A64Gpr::X0, A64Mem::disp(A64Gpr::Sp, OUT_RET_OFF));
    asm.lsr_imm(A64Gpr::X10, A64Gpr::X0, 48);
    asm.movz32(A64Gpr::X16, 0x7FFD, 0);
    asm.sub32_reg(A64Gpr::X10, A64Gpr::X10, A64Gpr::X16);
    asm.cmp32_imm(A64Gpr::X10, 2);
    asm.b_cond(A64Cond::Ls, l_cold_pin_rc);

    asm.bind(l_epilogue)?;
    asm.add_imm(A64Gpr::Sp, A64Gpr::Sp, FRAME_SIZE as u32);
    asm.ldp(
        A64Gpr::X23,
        A64Gpr::X24,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X21,
        A64Gpr::X22,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X19,
        A64Gpr::X20,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X29,
        A64Gpr::X30,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ret();

    // O24 Lightweight pure read-only leaf `fast_reg` call (0 `NativeT2Link`, 0 `args_buf`).
    // Preserve incoming `X0..X4` in `X19..X23` (plus `X24 = child_opt_cell`) so `HOLE_BITS`
    // deopt restores them losslessly and tail-jumps to `l_fallback`.
    asm.bind(l_fast_reg)?;
    asm.stp(
        A64Gpr::X29,
        A64Gpr::X30,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.mov_rr(A64Gpr::X29, A64Gpr::Sp);
    asm.stp(
        A64Gpr::X19,
        A64Gpr::X20,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.stp(
        A64Gpr::X21,
        A64Gpr::X22,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.stp(
        A64Gpr::X23,
        A64Gpr::X24,
        A64Gpr::Sp,
        -16,
        PairMode::PreIndex,
    );
    asm.sub_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);

    asm.mov_rr(A64Gpr::X19, A64Gpr::X0);
    asm.mov_rr(A64Gpr::X20, A64Gpr::X1);
    asm.mov_rr(A64Gpr::X21, A64Gpr::X2);
    asm.mov_rr(A64Gpr::X22, A64Gpr::X3);
    asm.mov_rr(A64Gpr::X23, A64Gpr::X4);
    asm.mov_rr(A64Gpr::X24, A64Gpr::X10);

    // Save & switch only `jcx.const_pool` and `jcx.code_invalidated`.
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.str(
        A64Gpr::X12,
        A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_CP_OFF),
    );
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X24, opt_const_pool_off));
    asm.str(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));
    asm.str(
        A64Gpr::X12,
        A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_INV_OFF),
    );
    asm.ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X24, opt_inv_ptr_off));
    asm.str(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));

    // Populate `(X0, X1, X2, X3) = (jcx, a0, a1, a2|env_bits)`.
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.mov_imm64(A64Gpr::X1, UNDEFINED_BITS);
    asm.mov_rr(A64Gpr::X2, A64Gpr::X1);
    asm.mov_rr(A64Gpr::X3, A64Gpr::X1);
    asm.cbz(A64Gpr::X22, l_fr_args_done);
    asm.cbz(A64Gpr::X23, l_fr_args_done);
    asm.ldr(A64Gpr::X1, A64Mem::base(A64Gpr::X22));
    asm.cmp_imm(A64Gpr::X23, 1);
    asm.b_cond(A64Cond::Eq, l_fr_args_done);
    asm.ldr(A64Gpr::X2, A64Mem::disp(A64Gpr::X22, 8));
    asm.cmp_imm(A64Gpr::X23, 2);
    asm.b_cond(A64Cond::Eq, l_fr_args_done);
    asm.ldr(A64Gpr::X3, A64Mem::disp(A64Gpr::X22, 16));

    asm.bind(l_fr_args_done)?;
    asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG_ENV);
    asm.b_cond(A64Cond::Eq, l_fr_env_done);
    asm.mov_rr(A64Gpr::X3, A64Gpr::X11);

    asm.bind(l_fr_env_done)?;
    asm.ldr(
        A64Gpr::X16,
        A64Mem::disp(A64Gpr::X24, opt_fast_reg_entry_off),
    );
    asm.blr(A64Gpr::X16);

    // Restore `jcx.const_pool` and `jcx.code_invalidated` (preserving `X0 = ret_bits`).
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_CP_OFF),
    );
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_const_pool_off));
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_INV_OFF),
    );
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_code_inv_off));

    asm.mov_imm64(A64Gpr::X10, HOLE_BITS);
    asm.cmp_reg(A64Gpr::X0, A64Gpr::X10);
    asm.b_cond(A64Cond::Eq, l_fr_deopt);

    asm.lsr_imm(A64Gpr::X10, A64Gpr::X0, 48);
    asm.movz32(A64Gpr::X16, 0x7FFD, 0);
    asm.sub32_reg(A64Gpr::X10, A64Gpr::X10, A64Gpr::X16);
    asm.cmp32_imm(A64Gpr::X10, 2);
    asm.b_cond(A64Cond::Ls, l_fr_pin_rc);

    asm.bind(l_fr_ret)?;
    asm.add_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);
    asm.ldp(
        A64Gpr::X23,
        A64Gpr::X24,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X21,
        A64Gpr::X22,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X19,
        A64Gpr::X20,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X29,
        A64Gpr::X30,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ret();

    asm.bind(l_fr_pin_rc)?;
    asm.mov_rr(A64Gpr::X1, A64Gpr::X0);
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.mov_imm64(A64Gpr::X16, pin_rc_addr);
    asm.blr(A64Gpr::X16);
    asm.b(l_fr_ret);

    asm.bind(l_fr_deopt)?;
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.mov_rr(A64Gpr::X1, A64Gpr::X20);
    asm.mov_rr(A64Gpr::X2, A64Gpr::X21);
    asm.mov_rr(A64Gpr::X3, A64Gpr::X22);
    asm.mov_rr(A64Gpr::X4, A64Gpr::X23);
    asm.add_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);
    asm.ldp(
        A64Gpr::X23,
        A64Gpr::X24,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X21,
        A64Gpr::X22,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X19,
        A64Gpr::X20,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.ldp(
        A64Gpr::X29,
        A64Gpr::X30,
        A64Gpr::Sp,
        16,
        PairMode::PostIndex,
    );
    asm.b(l_fallback);

    // Cold external-RC pin return (general path).
    asm.bind(l_cold_pin_rc)?;
    asm.mov_rr(A64Gpr::X1, A64Gpr::X0);
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.mov_imm64(A64Gpr::X16, pin_rc_addr);
    asm.blr(A64Gpr::X16);
    asm.b(l_epilogue);

    // Cold `Status::Exception` or `Status::Deopt`.
    asm.bind(l_cold_non_ok)?;
    asm.cmp32_imm(A64Gpr::X0, Status::Exception as u32);
    asm.b_cond(A64Cond::Ne, l_cold_deopt);
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, native_head_off));
    asm.movz32(A64Gpr::X10, 1, 0);
    asm.strb(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, jcx_pending_exc_off));
    asm.mov_imm64(A64Gpr::X0, UNDEFINED_BITS);
    asm.b(l_epilogue);

    // Cold `Status::Deopt`: keep `NativeT2Link` linked across `rt_t2_native_call_deopt` for GC.
    asm.bind(l_cold_deopt)?;
    asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
    asm.mov_rr(A64Gpr::X1, A64Gpr::X20);
    asm.add_imm(A64Gpr::X2, A64Gpr::Sp, LINK_OFF as u32);
    asm.mov_imm64(A64Gpr::X16, deopt_addr);
    asm.blr(A64Gpr::X16);
    asm.ldr(
        A64Gpr::X10,
        A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
    );
    asm.str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, native_head_off));
    asm.b(l_epilogue);

    // Cold fallback tail-jump to `rt_t2_call_generic` with original stack & argument registers.
    asm.bind(l_fallback)?;
    asm.mov_imm64(A64Gpr::X16, fallback_addr);
    asm.br(A64Gpr::X16);

    asm.finish()
}

/// Emits and maps the shared `AArch64` native T2-to-T2 call trampoline replacing the plain
/// `CallGeneric` safepoint stub.
#[cfg(target_arch = "aarch64")]
pub(in crate::vm::opt) fn emit_native_t2_call_trampoline(
    live: &Rc<LiveCode>,
    fallback_addr: u64,
) -> Result<ExecRegion, ExecError> {
    let bytes = emit_native_t2_call_trampoline_a64_bytes(
        fallback_addr,
        rt_t2_pin_rc_ret as *const () as usize as u64,
        rt_t2_native_call_deopt as *const () as usize as u64,
    )
    .map_err(|_| ExecError::MapFailed("native T2-to-T2 call trampoline assembly failed".into()))?;
    ExecRegion::new(&bytes, live, None)
}

#[cfg(test)]
mod a64_trampoline_tests {
    use std::io::ErrorKind;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        ARGS_BUF_OFF, FRAME_SIZE, LINK_OFF, NativeT2Link, emit_native_t2_call_trampoline_a64_bytes,
    };

    fn wrap_elf64_aarch64(code: &[u8]) -> Vec<u8> {
        let shstrtab = b"\0.text\0.shstrtab\0";
        let code_len = code.len() as u64;
        let shstr_off = 64 + code_len;
        let sh_off = (shstr_off + shstrtab.len() as u64 + 7) & !7;

        let mut ehdr = [0_u8; 64];
        ehdr[0..8].copy_from_slice(&[0x7F, b'E', b'L', b'F', 2, 1, 1, 0]);
        ehdr[16..18].copy_from_slice(&1_u16.to_le_bytes()); // ET_REL
        ehdr[18..20].copy_from_slice(&183_u16.to_le_bytes()); // EM_AARCH64
        ehdr[20..24].copy_from_slice(&1_u32.to_le_bytes());
        ehdr[40..48].copy_from_slice(&sh_off.to_le_bytes());
        ehdr[52..54].copy_from_slice(&64_u16.to_le_bytes());
        ehdr[58..60].copy_from_slice(&64_u16.to_le_bytes());
        ehdr[60..62].copy_from_slice(&3_u16.to_le_bytes());
        ehdr[62..64].copy_from_slice(&2_u16.to_le_bytes());

        let shdr = |name: u32, kind: u32, flags: u64, off: u64, size: u64, align: u64| {
            let mut s = [0_u8; 64];
            s[0..4].copy_from_slice(&name.to_le_bytes());
            s[4..8].copy_from_slice(&kind.to_le_bytes());
            s[8..16].copy_from_slice(&flags.to_le_bytes());
            s[24..32].copy_from_slice(&off.to_le_bytes());
            s[32..40].copy_from_slice(&size.to_le_bytes());
            s[48..56].copy_from_slice(&align.to_le_bytes());
            s
        };

        let mut out = Vec::with_capacity(sh_off as usize + 192);
        out.extend_from_slice(&ehdr);
        out.extend_from_slice(code);
        out.extend_from_slice(shstrtab);
        out.resize(sh_off as usize + 64, 0);
        out.extend_from_slice(&shdr(1, 1, 0x6, 64, code_len, 4));
        out.extend_from_slice(&shdr(7, 3, 0, shstr_off, shstrtab.len() as u64, 1));
        out
    }

    fn disassemble_a64(code: &[u8]) -> Option<Vec<String>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        assert_eq!(code.len() % 4, 0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("boa_t2_native_a64_{}_{id}.o", std::process::id()));
        std::fs::write(&path, wrap_elf64_aarch64(code)).unwrap();
        let output = Command::new("llvm-objdump")
            .args(["-d", "--no-show-raw-insn"])
            .arg(&path)
            .output();
        drop(std::fs::remove_file(&path));
        let output = match output {
            Ok(out) => out,
            Err(err) if err.kind() == ErrorKind::NotFound => return None,
            Err(err) => panic!("failed to invoke llvm-objdump: {err}"),
        };
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut insns = Vec::new();
        let mut in_text = false;
        for line in stdout.lines() {
            if line.contains("<.text>:") {
                in_text = true;
                continue;
            }
            let Some((addr, rest)) = in_text.then(|| line.split_once(':')).flatten() else {
                continue;
            };
            if addr.trim().is_empty() || !addr.trim().bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            assert!(
                !rest.contains("<unknown>") && !rest.contains(".word") && !rest.contains("udf"),
                "invalid AArch64 instruction: {line}"
            );
            let text = rest.split("//").next().unwrap_or(rest);
            let text = text.split('<').next().unwrap_or(text);
            let norm = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !norm.is_empty() {
                insns.push(norm);
            }
        }
        assert_eq!(insns.len(), code.len() / 4);
        Some(insns)
    }

    #[test]
    fn a64_native_t2_call_trampoline_disassembly_and_frame_balance() {
        assert_eq!(size_of::<NativeT2Link>(), 80);
        assert_eq!(
            (FRAME_SIZE, FRAME_SIZE % 16, LINK_OFF, ARGS_BUF_OFF),
            (288, 0, 80, 160)
        );

        let bytes = emit_native_t2_call_trampoline_a64_bytes(
            0x0000_1234_5678_9AB0,
            0x0000_2345_6789_ABC0,
            0x0000_3456_789A_BCD0,
        )
        .expect("AArch64 native T2-to-T2 trampoline encodes cleanly");
        assert_eq!(bytes.len() % 4, 0);

        if let Some(insns) = disassemble_a64(&bytes) {
            assert!(insns[0].starts_with("str x30, [x0, #"), "got {}", insns[0]);
            assert_eq!(insns[1], "mov x16, sp");
            assert!(insns[2].starts_with("str x16, [x0, #"), "got {}", insns[2]);

            // Balanced 16B-aligned frames for both general (0x120) and O24 fast_reg (0x10) paths.
            for expected in [
                "stp x29, x30, [sp, #-0x10]!",
                "mov x29, sp",
                "stp x19, x20, [sp, #-0x10]!",
                "stp x21, x22, [sp, #-0x10]!",
                "stp x23, x24, [sp, #-0x10]!",
                "sub sp, sp, #0x120",
                "sub sp, sp, #0x10",
                "blr x9",
                "add sp, sp, #0x120",
                "add sp, sp, #0x10",
                "ldp x23, x24, [sp], #0x10",
                "ldp x21, x22, [sp], #0x10",
                "ldp x19, x20, [sp], #0x10",
                "ldp x29, x30, [sp], #0x10",
                "ret",
                "blr x16",
                "br x16",
            ] {
                assert!(
                    insns.iter().any(|i| i == expected),
                    "missing `{expected}` in AArch64 native T2 trampoline disassembly"
                );
            }
            assert_eq!(insns.last().map(String::as_str), Some("br x16"));
        }
    }
}

//! `AArch64` (AAPCS64) native T2-to-T2 call trampoline with O24 zero-`NativeT2Link` `fast_reg`
//! leaf dispatch and unrolled 1..=4 argument copies.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::offset_of;

use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, FEEDBACK_CELL_VECTOR_OFFSET,
    FEEDBACK_VECTOR_OPTIMIZED_OFFSET, FUNCTION_CONTEXT_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    HOLE_BITS, InstanceType, OBJECT_SHAPE_OFFSET, OBJECT_TAG, POINTER_MASK,
    SHAPE_INSTANCE_TYPE_OFFSET, Status, UNDEFINED_BITS,
};
use boa_masm::aarch64::{AArch64, Cond as A64Cond, Gpr as A64Gpr, Mem as A64Mem, PairMode};
#[cfg(target_arch = "aarch64")]
use boa_masm::exec::ExecError;
use boa_masm::{AsmError, Assembler, Label};

use super::super::code::{
    OPT_FAST_FOR_OF, OPT_FAST_NEEDS_ENV, OPT_FAST_OK, OPT_FAST_PIN_FN, OPT_FAST_REG,
    OPT_FAST_REG_ENV, OPT_FAST_REG_THIS, OPT_FAST_SLOPPY_THIS, OPT_FAST_TOP_CTX,
};
use super::super::snapshot::{ENV_PARAM_IDX, THIS_PARAM_IDX};
use super::{
    ARGS_BUF_OFF, FRAME_SIZE, LINK_OFF, NativeT2Link, OUT_RET_OFF, SAVED_CODE_INV_OFF,
    SAVED_CONST_POOL_OFF, SAVED_OPT_CELL_OFF, SAVED_SELF_ENTRY_OFF, off,
};
#[cfg(target_arch = "aarch64")]
use super::{rt_t2_native_call_deopt, rt_t2_native_call_for_of_exc, rt_t2_pin_rc_ret};

const FAST_REG_A64_FRAME_SIZE: u32 = 16;
const FAST_REG_A64_SAVED_CP_OFF: i32 = 0;
const FAST_REG_A64_SAVED_INV_OFF: i32 = 8;
const OBJ_TAG_HI: u16 = (OBJECT_TAG >> 48) as u16;

struct A64Labels {
    fallback: Label,
    prot_ok: Label,
    this_ok: Label,
    env_top_ctx: Label,
    env_none: Label,
    env_none_ok: Label,
    dispatch: Label,
    fast_reg: Label,
    fr_args_done: Label,
    fr_env_only: Label,
    fr_env_done: Label,
    fr_this_done: Label,
    fr_ret: Label,
    fr_pin_rc: Label,
    fr_deopt: Label,
    copy_slow: Label,
    copy_loop: Label,
    undef_check: Label,
    undef_loop: Label,
    args_done: Label,
    epilogue: Label,
    cold_pin_rc: Label,
    cold_non_ok: Label,
    cold_exc_done: Label,
    cold_deopt: Label,
}

struct A64TrampolineEmitter {
    asm: Assembler<AArch64>,
    lbl: A64Labels,
}

impl A64TrampolineEmitter {
    fn new() -> Self {
        let mut asm = Assembler::<AArch64>::with_capacity(1024);
        let lbl = A64Labels {
            fallback: asm.new_label(),
            prot_ok: asm.new_label(),
            this_ok: asm.new_label(),
            env_top_ctx: asm.new_label(),
            env_none: asm.new_label(),
            env_none_ok: asm.new_label(),
            dispatch: asm.new_label(),
            fast_reg: asm.new_label(),
            fr_args_done: asm.new_label(),
            fr_env_only: asm.new_label(),
            fr_env_done: asm.new_label(),
            fr_this_done: asm.new_label(),
            fr_ret: asm.new_label(),
            fr_pin_rc: asm.new_label(),
            fr_deopt: asm.new_label(),
            copy_slow: asm.new_label(),
            copy_loop: asm.new_label(),
            undef_check: asm.new_label(),
            undef_loop: asm.new_label(),
            args_done: asm.new_label(),
            epilogue: asm.new_label(),
            cold_pin_rc: asm.new_label(),
            cold_non_ok: asm.new_label(),
            cold_exc_done: asm.new_label(),
            cold_deopt: asm.new_label(),
        };
        Self { asm, lbl }
    }

    fn emit_callee_guards(&mut self) -> Result<(), AsmError> {
        // 1. Record caller safepoint (`X30 = ret_pc`, `SP = caller_sp`, no +8 on AAPCS64).
        self.asm
            .str(A64Gpr::X30, A64Mem::disp(A64Gpr::X0, off::SF_PC));
        self.asm.mov_rr(A64Gpr::X16, A64Gpr::Sp);
        self.asm
            .str(A64Gpr::X16, A64Mem::disp(A64Gpr::X0, off::SF_SP));

        // 2. Depth/stress/loop-limit/recursion gate + host request poll.
        self.asm
            .ldr32(A64Gpr::X9, A64Mem::disp(A64Gpr::X0, off::FAST_DEPTH));
        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X0, off::FAST_LIMIT));
        self.asm.cmp32_reg(A64Gpr::X9, A64Gpr::X10);
        self.asm.b_cond(A64Cond::HS, self.lbl.fallback);
        self.asm.ldr(
            A64Gpr::X9,
            A64Mem::disp(A64Gpr::X0, off::JCX_REQUESTS_FLAGS_PTR),
        );
        self.asm.ldrb(A64Gpr::X9, A64Mem::base(A64Gpr::X9));
        self.asm.cbnz32(A64Gpr::X9, self.lbl.fallback);

        // 3. `callee_bits` (`X1`) must have `OBJECT_TAG` -> `X10 = callee_cell`.
        self.asm.lsr_imm(A64Gpr::X9, A64Gpr::X1, 48);
        self.asm.movz32(A64Gpr::X16, OBJ_TAG_HI, 0);
        self.asm.cmp32_reg(A64Gpr::X9, A64Gpr::X16);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.and_imm(A64Gpr::X10, A64Gpr::X1, POINTER_MASK);

        // 4. `cell_is_function(callee_cell)`: `shape->instance_type == InstanceType::Function`.
        self.asm.ldr(
            A64Gpr::X9,
            A64Mem::disp(A64Gpr::X10, OBJECT_SHAPE_OFFSET as i32),
        );
        self.asm.and_imm(A64Gpr::X9, A64Gpr::X9, !7_u64);
        self.asm.ldrb(
            A64Gpr::X9,
            A64Mem::disp(A64Gpr::X9, SHAPE_INSTANCE_TYPE_OFFSET as i32),
        );
        self.asm
            .cmp32_imm(A64Gpr::X9, u32::from(InstanceType::Function as u8));
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);

        // 5. `callee -> feedback_cell -> feedback_vector -> optimized_code` -> `X10 = opt_cell`.
        self.asm.ldr(
            A64Gpr::X9,
            A64Mem::disp(A64Gpr::X10, FUNCTION_FEEDBACK_CELL_OFFSET as i32),
        );
        self.asm.lsr_imm(A64Gpr::X11, A64Gpr::X9, 48);
        self.asm.movz32(A64Gpr::X16, OBJ_TAG_HI, 0);
        self.asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.and_imm(A64Gpr::X9, A64Gpr::X9, POINTER_MASK);
        self.asm.ldr(
            A64Gpr::X9,
            A64Mem::disp(A64Gpr::X9, FEEDBACK_CELL_VECTOR_OFFSET as i32),
        );
        self.asm.lsr_imm(A64Gpr::X11, A64Gpr::X9, 48);
        self.asm.movz32(A64Gpr::X16, OBJ_TAG_HI, 0);
        self.asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.and_imm(A64Gpr::X9, A64Gpr::X9, POINTER_MASK);
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::X9, FEEDBACK_VECTOR_OPTIMIZED_OFFSET as i32),
        );
        self.asm.cbz(A64Gpr::X10, self.lbl.fallback);

        // 6. Check `OPT_FAST_OK`, `!invalidated`, same `realm_global`, and `dep_protector_mask`.
        // Keep `opt.flags` in `X9` through Step 7b.
        self.asm
            .ldr32(A64Gpr::X9, A64Mem::disp(A64Gpr::X10, off::OPT_FLAGS));
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_OK);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fallback);
        self.asm
            .ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, off::OPT_INV_PTR));
        self.asm.ldrb(A64Gpr::X11, A64Mem::base(A64Gpr::X11));
        self.asm.cbnz32(A64Gpr::X11, self.lbl.fallback);
        self.asm.ldr(
            A64Gpr::X11,
            A64Mem::disp(A64Gpr::X10, off::OPT_REALM_GLOBAL),
        );
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X0, off::CUR_GLOBAL));
        self.asm.cmp_reg(A64Gpr::X11, A64Gpr::X12);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm
            .ldrh(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, off::OPT_DEP_PROT));
        self.asm.cbz32(A64Gpr::X11, self.lbl.prot_ok);
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X0, off::PROT_MASK_PTR));
        self.asm.ldrh(A64Gpr::X12, A64Mem::base(A64Gpr::X12));
        self.asm.and32_reg(A64Gpr::X12, A64Gpr::X12, A64Gpr::X11);
        self.asm.cmp32_reg(A64Gpr::X12, A64Gpr::X11);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);

        // 7. Check `OPT_FAST_SLOPPY_THIS` and resolve `env_bits` into `X11`.
        self.asm.bind(self.lbl.prot_ok)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_SLOPPY_THIS);
        self.asm.b_cond(A64Cond::Eq, self.lbl.this_ok);
        self.asm.lsr_imm(A64Gpr::X11, A64Gpr::X2, 48);
        self.asm.movz32(A64Gpr::X16, OBJ_TAG_HI, 0);
        self.asm.cmp32_reg(A64Gpr::X11, A64Gpr::X16);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);

        self.asm.bind(self.lbl.this_ok)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_NEEDS_ENV);
        self.asm.b_cond(A64Cond::Eq, self.lbl.env_none);
        self.asm
            .ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X0, off::ENV_POISON_PTR));
        self.asm.cbz(A64Gpr::X11, self.lbl.fallback);
        self.asm.ldrb(A64Gpr::X11, A64Mem::base(A64Gpr::X11));
        self.asm.cbnz32(A64Gpr::X11, self.lbl.fallback);
        self.asm
            .ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, off::OPT_CACHED_FN));
        self.asm.cmp_reg(A64Gpr::X1, A64Gpr::X11);
        self.asm.b_cond(A64Cond::Ne, self.lbl.env_top_ctx);
        self.asm
            .ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, off::OPT_CACHED_CTX));
        self.asm.b(self.lbl.dispatch);

        // Multi-closure fast path (`OPT_FAST_TOP_CTX`): load each closure's own top `ContextCell`
        // directly from `callee_cell + FUNCTION_CONTEXT_OFFSET` and verify tag + `!POISONED`.
        self.asm.bind(self.lbl.env_top_ctx)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_TOP_CTX);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fallback);
        self.asm.and_imm(A64Gpr::X11, A64Gpr::X1, POINTER_MASK);
        self.asm.ldr(
            A64Gpr::X11,
            A64Mem::disp(A64Gpr::X11, FUNCTION_CONTEXT_OFFSET as i32),
        );
        self.asm.lsr_imm(A64Gpr::X12, A64Gpr::X11, 48);
        self.asm.movz32(A64Gpr::X16, OBJ_TAG_HI, 0);
        self.asm.cmp32_reg(A64Gpr::X12, A64Gpr::X16);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.and_imm(A64Gpr::X12, A64Gpr::X11, POINTER_MASK);
        self.asm.ldr32(
            A64Gpr::X12,
            A64Mem::disp(A64Gpr::X12, CONTEXT_FLAGS_OFFSET as i32),
        );
        self.asm.tst32_imm(A64Gpr::X12, CONTEXT_FLAG_POISONED);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.b(self.lbl.dispatch);

        self.asm.bind(self.lbl.env_none)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_PIN_FN);
        self.asm.b_cond(A64Cond::Eq, self.lbl.env_none_ok);
        self.asm
            .ldr(A64Gpr::X11, A64Mem::disp(A64Gpr::X10, off::OPT_CACHED_FN));
        self.asm.cmp_reg(A64Gpr::X1, A64Gpr::X11);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fallback);
        self.asm.bind(self.lbl.env_none_ok)?;
        self.asm.mov_imm64(A64Gpr::X11, UNDEFINED_BITS);

        // 7b. O24 dispatch: take zero-`NativeT2Link` `fast_reg` path for pure read-only leaf callees.
        self.asm.bind(self.lbl.dispatch)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG);
        self.asm.b_cond(A64Cond::Ne, self.lbl.fast_reg);

        Ok(())
    }

    fn emit_general_frame_and_args(&mut self) -> Result<(), AsmError> {
        // 8. General fast enter: establish 16B-aligned AAPCS64 frame (4 register pairs + 288B local frame).
        // X19=exec, X20=child_opt_cell, X21=orig_args_ptr, X22=orig_argc, X23=callee_bits, X24=this_bits.
        self.asm.stp(
            A64Gpr::X29,
            A64Gpr::X30,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.mov_rr(A64Gpr::X29, A64Gpr::Sp);
        self.asm.stp(
            A64Gpr::X19,
            A64Gpr::X20,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.stp(
            A64Gpr::X21,
            A64Gpr::X22,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.stp(
            A64Gpr::X23,
            A64Gpr::X24,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.sub_imm(A64Gpr::Sp, A64Gpr::Sp, FRAME_SIZE as u32);

        self.asm.mov_rr(A64Gpr::X19, A64Gpr::X0);
        self.asm.mov_rr(A64Gpr::X20, A64Gpr::X10);
        self.asm.mov_rr(A64Gpr::X21, A64Gpr::X3);
        self.asm.mov_rr(A64Gpr::X22, A64Gpr::X4);
        self.asm.mov_rr(A64Gpr::X23, A64Gpr::X1);
        self.asm.mov_rr(A64Gpr::X24, A64Gpr::X2);

        // Store `this_bits` (`X24`) and `env_bits` (`X11`) into `args_buf` and `NativeT2Link`.
        self.asm.str(
            A64Gpr::X24,
            A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + i32::from(THIS_PARAM_IDX) * 8),
        );
        self.asm.str(
            A64Gpr::X11,
            A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + i32::from(ENV_PARAM_IDX) * 8),
        );
        self.asm.str(
            A64Gpr::X24,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, this_bits) as i32,
            ),
        );

        // Populate `args_buf[0..needed_args]` and store `orig_argc`/`needed_args` in `NativeT2Link`.
        self.asm
            .ldrh(A64Gpr::X9, A64Mem::disp(A64Gpr::X20, off::OPT_MAX_ARGS));
        self.asm.str32(
            A64Gpr::X22,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, orig_argc) as i32,
            ),
        );
        self.asm.str32(
            A64Gpr::X9,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, needed_args) as i32,
            ),
        );
        self.asm.cbz32(A64Gpr::X9, self.lbl.args_done);

        // O24 unrolled 1..=4 argument copy fast path when `orig_argc >= needed_args && needed_args <= 4`.
        self.asm.cmp_reg(A64Gpr::X22, A64Gpr::X9);
        self.asm.b_cond(A64Cond::LO, self.lbl.copy_slow);
        self.asm.cmp32_imm(A64Gpr::X9, 4);
        self.asm.b_cond(A64Cond::Hi, self.lbl.copy_slow);
        self.asm.cbz(A64Gpr::X21, self.lbl.copy_slow);
        self.asm.ldr(A64Gpr::X14, A64Mem::base(A64Gpr::X21));
        self.asm
            .str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF));
        self.asm.cmp32_imm(A64Gpr::X9, 1);
        self.asm.b_cond(A64Cond::Eq, self.lbl.args_done);
        self.asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 8));
        self.asm
            .str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 8));
        self.asm.cmp32_imm(A64Gpr::X9, 2);
        self.asm.b_cond(A64Cond::Eq, self.lbl.args_done);
        self.asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 16));
        self.asm
            .str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 16));
        self.asm.cmp32_imm(A64Gpr::X9, 3);
        self.asm.b_cond(A64Cond::Eq, self.lbl.args_done);
        self.asm.ldr(A64Gpr::X14, A64Mem::disp(A64Gpr::X21, 24));
        self.asm
            .str(A64Gpr::X14, A64Mem::disp(A64Gpr::Sp, ARGS_BUF_OFF + 24));
        self.asm.b(self.lbl.args_done);

        // Slow/general argument copy + `UNDEFINED_BITS` padding loop.
        self.asm.bind(self.lbl.copy_slow)?;
        self.asm.cmp_reg(A64Gpr::X22, A64Gpr::X9);
        self.asm
            .csel(A64Gpr::X10, A64Gpr::X9, A64Gpr::X22, A64Cond::Hi);
        self.asm.cmp_imm(A64Gpr::X21, 0);
        self.asm
            .csel(A64Gpr::X10, A64Gpr::Xzr, A64Gpr::X10, A64Cond::Eq);

        self.asm
            .add_imm(A64Gpr::X12, A64Gpr::Sp, ARGS_BUF_OFF as u32);
        self.asm.movz(A64Gpr::X13, 0, 0);

        self.asm.bind(self.lbl.copy_loop)?;
        self.asm.cmp_reg(A64Gpr::X13, A64Gpr::X10);
        self.asm.b_cond(A64Cond::HS, self.lbl.undef_check);
        self.asm
            .ldr(A64Gpr::X14, A64Mem::indexed(A64Gpr::X21, A64Gpr::X13, true));
        self.asm
            .str(A64Gpr::X14, A64Mem::indexed(A64Gpr::X12, A64Gpr::X13, true));
        self.asm.add_imm(A64Gpr::X13, A64Gpr::X13, 1);
        self.asm.b(self.lbl.copy_loop);

        self.asm.bind(self.lbl.undef_check)?;
        self.asm.cmp_reg(A64Gpr::X13, A64Gpr::X9);
        self.asm.b_cond(A64Cond::HS, self.lbl.args_done);
        self.asm.mov_imm64(A64Gpr::X14, UNDEFINED_BITS);

        self.asm.bind(self.lbl.undef_loop)?;
        self.asm
            .str(A64Gpr::X14, A64Mem::indexed(A64Gpr::X12, A64Gpr::X13, true));
        self.asm.add_imm(A64Gpr::X13, A64Gpr::X13, 1);
        self.asm.cmp_reg(A64Gpr::X13, A64Gpr::X9);
        self.asm.b_cond(A64Cond::LO, self.lbl.undef_loop);

        Ok(())
    }

    fn emit_general_invoke_and_epilogue(&mut self) -> Result<(), AsmError> {
        self.asm.bind(self.lbl.args_done)?;
        // Save caller's 4 exec words and complete `NativeT2Link`.
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::OPT_CELL));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_OPT_CELL_OFF));
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, opt_cell) as i32,
            ),
        );
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CONST_POOL_OFF));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CODE_INV_OFF));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_ENTRY));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_SELF_ENTRY_OFF));

        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::NATIVE_HEAD));
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::SF_PC));
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, ret_pc) as i32,
            ),
        );
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::SF_SP));
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, caller_sp) as i32,
            ),
        );
        self.asm.str(
            A64Gpr::X23,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, callee_bits) as i32,
            ),
        );
        self.asm.str(
            A64Gpr::X21,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, orig_args_ptr) as i32,
            ),
        );
        self.asm
            .add_imm(A64Gpr::X10, A64Gpr::Sp, ARGS_BUF_OFF as u32);
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, args_buf_ptr) as i32,
            ),
        );
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, off::OPT_SOURCE_INFO));
        self.asm.str(
            A64Gpr::X10,
            A64Mem::disp(
                A64Gpr::Sp,
                LINK_OFF + offset_of!(NativeT2Link, source_info_ptr) as i32,
            ),
        );

        // Link `NativeT2Link` at `exec.native_sp_head`.
        self.asm.add_imm(A64Gpr::X10, A64Gpr::Sp, LINK_OFF as u32);
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::NATIVE_HEAD));

        // Switch exec's 4 active-function words to callee and bump call/self depths.
        self.asm
            .str(A64Gpr::X20, A64Mem::disp(A64Gpr::X19, off::OPT_CELL));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, off::OPT_CONST_POOL));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, off::OPT_INV_PTR));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));
        self.asm
            .ldr(A64Gpr::X9, A64Mem::disp(A64Gpr::X20, off::OPT_ENTRY));
        self.asm
            .str(A64Gpr::X9, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_ENTRY));

        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::FAST_DEPTH));
        self.asm.add32_imm(A64Gpr::X10, A64Gpr::X10, 1);
        self.asm
            .str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::FAST_DEPTH));
        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_DEPTH));
        self.asm.add32_imm(A64Gpr::X10, A64Gpr::X10, 1);
        self.asm
            .str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_DEPTH));

        // Initialize `out_ret = UNDEFINED_BITS` and invoke `callee_entry(jcx, &args_buf, &mut out_ret)`.
        self.asm.mov_imm64(A64Gpr::X10, UNDEFINED_BITS);
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, OUT_RET_OFF));
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm
            .add_imm(A64Gpr::X1, A64Gpr::Sp, ARGS_BUF_OFF as u32);
        self.asm.add_imm(A64Gpr::X2, A64Gpr::Sp, OUT_RET_OFF as u32);
        self.asm.blr(A64Gpr::X9);

        // Restore caller's 4 exec words and depths (preserving `W0 = status`).
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_OPT_CELL_OFF));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::OPT_CELL));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CONST_POOL_OFF));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_CODE_INV_OFF));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));
        self.asm
            .ldr(A64Gpr::X10, A64Mem::disp(A64Gpr::Sp, SAVED_SELF_ENTRY_OFF));
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_ENTRY));

        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::FAST_DEPTH));
        self.asm.sub32_imm(A64Gpr::X10, A64Gpr::X10, 1);
        self.asm
            .str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::FAST_DEPTH));
        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_DEPTH));
        self.asm.sub32_imm(A64Gpr::X10, A64Gpr::X10, 1);
        self.asm
            .str32(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_SELF_DEPTH));

        // Dispatch on `W0 = status` (`Status::Ok == 0`).
        self.asm.cbnz32(A64Gpr::X0, self.lbl.cold_non_ok);

        // Hot `Status::Ok`: unlink `NativeT2Link`, load `out_ret`, and fast-check external RC tag.
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::NATIVE_HEAD));
        self.asm
            .ldr(A64Gpr::X0, A64Mem::disp(A64Gpr::Sp, OUT_RET_OFF));
        self.asm.lsr_imm(A64Gpr::X10, A64Gpr::X0, 48);
        self.asm.movz32(A64Gpr::X16, 0x7FFD, 0);
        self.asm.sub32_reg(A64Gpr::X10, A64Gpr::X10, A64Gpr::X16);
        self.asm.cmp32_imm(A64Gpr::X10, 2);
        self.asm.b_cond(A64Cond::Ls, self.lbl.cold_pin_rc);

        self.asm.bind(self.lbl.epilogue)?;
        self.asm.add_imm(A64Gpr::Sp, A64Gpr::Sp, FRAME_SIZE as u32);
        self.asm.ldp(
            A64Gpr::X23,
            A64Gpr::X24,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X21,
            A64Gpr::X22,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X19,
            A64Gpr::X20,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X29,
            A64Gpr::X30,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ret();

        Ok(())
    }

    fn emit_fast_reg_path(&mut self, pin_rc_addr: u64) -> Result<(), AsmError> {
        // O24 Lightweight pure read-only leaf `fast_reg` call (0 `NativeT2Link`, 0 `args_buf`).
        // Preserve incoming `X0..X4` in `X19..X23` (plus `X24 = child_opt_cell`) so `HOLE_BITS`
        // deopt restores them losslessly and tail-jumps to `self.lbl.fallback`.
        self.asm.bind(self.lbl.fast_reg)?;
        self.asm.stp(
            A64Gpr::X29,
            A64Gpr::X30,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.mov_rr(A64Gpr::X29, A64Gpr::Sp);
        self.asm.stp(
            A64Gpr::X19,
            A64Gpr::X20,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.stp(
            A64Gpr::X21,
            A64Gpr::X22,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm.stp(
            A64Gpr::X23,
            A64Gpr::X24,
            A64Gpr::Sp,
            -16,
            PairMode::PreIndex,
        );
        self.asm
            .sub_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);

        self.asm.mov_rr(A64Gpr::X19, A64Gpr::X0);
        self.asm.mov_rr(A64Gpr::X20, A64Gpr::X1);
        self.asm.mov_rr(A64Gpr::X21, A64Gpr::X2);
        self.asm.mov_rr(A64Gpr::X22, A64Gpr::X3);
        self.asm.mov_rr(A64Gpr::X23, A64Gpr::X4);
        self.asm.mov_rr(A64Gpr::X24, A64Gpr::X10);

        // Save & switch only `jcx.const_pool` and `jcx.code_invalidated`.
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm.str(
            A64Gpr::X12,
            A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_CP_OFF),
        );
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X24, off::OPT_CONST_POOL));
        self.asm
            .str(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));
        self.asm.str(
            A64Gpr::X12,
            A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_INV_OFF),
        );
        self.asm
            .ldr(A64Gpr::X12, A64Mem::disp(A64Gpr::X24, off::OPT_INV_PTR));
        self.asm
            .str(A64Gpr::X12, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));

        // Populate `(X0, X1, X2, X3) = (jcx, a0, a1, a2|env_bits)`.
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_imm64(A64Gpr::X1, UNDEFINED_BITS);
        self.asm.mov_rr(A64Gpr::X2, A64Gpr::X1);
        self.asm.mov_rr(A64Gpr::X3, A64Gpr::X1);
        self.asm.cbz(A64Gpr::X22, self.lbl.fr_args_done);
        self.asm.cbz(A64Gpr::X23, self.lbl.fr_args_done);
        self.asm.ldr(A64Gpr::X1, A64Mem::base(A64Gpr::X22));
        self.asm.cmp_imm(A64Gpr::X23, 1);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_args_done);
        self.asm.ldr(A64Gpr::X2, A64Mem::disp(A64Gpr::X22, 8));
        self.asm.cmp_imm(A64Gpr::X23, 2);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_args_done);
        self.asm.ldr(A64Gpr::X3, A64Mem::disp(A64Gpr::X22, 16));

        self.asm.bind(self.lbl.fr_args_done)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG_ENV);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_env_done);
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG_THIS);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_env_only);
        self.asm.mov_rr(A64Gpr::X2, A64Gpr::X11);
        self.asm.mov_rr(A64Gpr::X3, A64Gpr::X21);
        self.asm.b(self.lbl.fr_this_done);

        self.asm.bind(self.lbl.fr_env_only)?;
        self.asm.mov_rr(A64Gpr::X3, A64Gpr::X11);
        self.asm.b(self.lbl.fr_this_done);

        self.asm.bind(self.lbl.fr_env_done)?;
        self.asm.tst32_imm(A64Gpr::X9, OPT_FAST_REG_THIS);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_this_done);
        self.asm.mov_rr(A64Gpr::X3, A64Gpr::X21);

        self.asm.bind(self.lbl.fr_this_done)?;
        self.asm.ldr(
            A64Gpr::X16,
            A64Mem::disp(A64Gpr::X24, off::OPT_FAST_REG_ENTRY),
        );
        self.asm.blr(A64Gpr::X16);

        // Restore `jcx.const_pool` and `jcx.code_invalidated` (preserving `X0 = ret_bits`).
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_CP_OFF),
        );
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CONST_POOL));
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, FAST_REG_A64_SAVED_INV_OFF),
        );
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_CODE_INV));

        self.asm.mov_imm64(A64Gpr::X10, HOLE_BITS);
        self.asm.cmp_reg(A64Gpr::X0, A64Gpr::X10);
        self.asm.b_cond(A64Cond::Eq, self.lbl.fr_deopt);

        self.asm.lsr_imm(A64Gpr::X10, A64Gpr::X0, 48);
        self.asm.movz32(A64Gpr::X16, 0x7FFD, 0);
        self.asm.sub32_reg(A64Gpr::X10, A64Gpr::X10, A64Gpr::X16);
        self.asm.cmp32_imm(A64Gpr::X10, 2);
        self.asm.b_cond(A64Cond::Ls, self.lbl.fr_pin_rc);

        self.asm.bind(self.lbl.fr_ret)?;
        self.asm
            .add_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);
        self.asm.ldp(
            A64Gpr::X23,
            A64Gpr::X24,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X21,
            A64Gpr::X22,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X19,
            A64Gpr::X20,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X29,
            A64Gpr::X30,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ret();

        self.asm.bind(self.lbl.fr_pin_rc)?;
        self.asm.mov_rr(A64Gpr::X1, A64Gpr::X0);
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_imm64(A64Gpr::X16, pin_rc_addr);
        self.asm.blr(A64Gpr::X16);
        self.asm.b(self.lbl.fr_ret);

        self.asm.bind(self.lbl.fr_deopt)?;
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_rr(A64Gpr::X1, A64Gpr::X20);
        self.asm.mov_rr(A64Gpr::X2, A64Gpr::X21);
        self.asm.mov_rr(A64Gpr::X3, A64Gpr::X22);
        self.asm.mov_rr(A64Gpr::X4, A64Gpr::X23);
        self.asm
            .add_imm(A64Gpr::Sp, A64Gpr::Sp, FAST_REG_A64_FRAME_SIZE);
        self.asm.ldp(
            A64Gpr::X23,
            A64Gpr::X24,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X21,
            A64Gpr::X22,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X19,
            A64Gpr::X20,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.ldp(
            A64Gpr::X29,
            A64Gpr::X30,
            A64Gpr::Sp,
            16,
            PairMode::PostIndex,
        );
        self.asm.b(self.lbl.fallback);

        Ok(())
    }

    fn emit_cold_handlers(
        &mut self,
        fallback_addr: u64,
        pin_rc_addr: u64,
        deopt_addr: u64,
        for_of_exc_addr: u64,
    ) -> Result<(), AsmError> {
        // Cold external-RC pin return (general path).
        self.asm.bind(self.lbl.cold_pin_rc)?;
        self.asm.mov_rr(A64Gpr::X1, A64Gpr::X0);
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_imm64(A64Gpr::X16, pin_rc_addr);
        self.asm.blr(A64Gpr::X16);
        self.asm.b(self.lbl.epilogue);

        // Cold `Status::Exception` or `Status::Deopt`.
        self.asm.bind(self.lbl.cold_non_ok)?;
        self.asm.cmp32_imm(A64Gpr::X0, Status::Exception as u32);
        self.asm.b_cond(A64Cond::Ne, self.lbl.cold_deopt);
        self.asm
            .ldr32(A64Gpr::X10, A64Mem::disp(A64Gpr::X20, off::OPT_FLAGS));
        self.asm.tst32_imm(A64Gpr::X10, OPT_FAST_FOR_OF);
        self.asm.b_cond(A64Cond::Eq, self.lbl.cold_exc_done);
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_imm64(A64Gpr::X16, for_of_exc_addr);
        self.asm.blr(A64Gpr::X16);
        self.asm.bind(self.lbl.cold_exc_done)?;
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::NATIVE_HEAD));
        self.asm.movz32(A64Gpr::X10, 1, 0);
        self.asm
            .strb(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::JCX_PENDING_EXC));
        self.asm.mov_imm64(A64Gpr::X0, UNDEFINED_BITS);
        self.asm.b(self.lbl.epilogue);

        // Cold `Status::Deopt`: keep `NativeT2Link` linked across `rt_t2_native_call_deopt` for GC.
        self.asm.bind(self.lbl.cold_deopt)?;
        self.asm.mov_rr(A64Gpr::X0, A64Gpr::X19);
        self.asm.mov_rr(A64Gpr::X1, A64Gpr::X20);
        self.asm.add_imm(A64Gpr::X2, A64Gpr::Sp, LINK_OFF as u32);
        self.asm.mov_imm64(A64Gpr::X16, deopt_addr);
        self.asm.blr(A64Gpr::X16);
        self.asm.ldr(
            A64Gpr::X10,
            A64Mem::disp(A64Gpr::Sp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .str(A64Gpr::X10, A64Mem::disp(A64Gpr::X19, off::NATIVE_HEAD));
        self.asm.b(self.lbl.epilogue);

        // Cold fallback tail-jump to `rt_t2_call_generic` with original stack & argument registers.
        self.asm.bind(self.lbl.fallback)?;
        self.asm.mov_imm64(A64Gpr::X16, fallback_addr);
        self.asm.br(A64Gpr::X16);
        Ok(())
    }
}

/// Emits the shared `AArch64` native T2-to-T2 call trampoline bytes (AAPCS64).
fn emit_native_t2_call_trampoline_a64_bytes(
    fallback_addr: u64,
    pin_rc_addr: u64,
    deopt_addr: u64,
    for_of_exc_addr: u64,
) -> Result<Vec<u8>, AsmError> {
    let mut em = A64TrampolineEmitter::new();
    em.emit_callee_guards()?;
    em.emit_general_frame_and_args()?;
    em.emit_general_invoke_and_epilogue()?;
    em.emit_fast_reg_path(pin_rc_addr)?;
    em.emit_cold_handlers(fallback_addr, pin_rc_addr, deopt_addr, for_of_exc_addr)?;
    em.asm.finish()
}

/// Emits the shared `AArch64` native T2-to-T2 call trampoline machine code replacing the plain
/// `CallGeneric` safepoint stub.
#[cfg(target_arch = "aarch64")]
pub(in crate::opt) fn emit_native_t2_call_trampoline_bytes(
    fallback_addr: u64,
) -> Result<Vec<u8>, ExecError> {
    emit_native_t2_call_trampoline_a64_bytes(
        fallback_addr,
        rt_t2_pin_rc_ret as *const () as usize as u64,
        rt_t2_native_call_deopt as *const () as usize as u64,
        rt_t2_native_call_for_of_exc as *const () as usize as u64,
    )
    .map_err(|_| ExecError::MapFailed("native T2-to-T2 call trampoline assembly failed".into()))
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
            0x0000_4567_89AB_CDE0,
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

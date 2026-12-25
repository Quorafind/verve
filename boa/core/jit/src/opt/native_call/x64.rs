//! x86-64 (Win64 / SysV) native T2-to-T2 call trampoline with O24 zero-`NativeT2Link`
//! `fast_reg` leaf dispatch and unrolled 1..=4 argument copies.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::offset_of;

use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, FEEDBACK_CELL_VECTOR_OFFSET,
    FEEDBACK_VECTOR_OPTIMIZED_OFFSET, FUNCTION_CONTEXT_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    HOLE_BITS, InstanceType, OBJECT_SHAPE_OFFSET, OBJECT_TAG, POINTER_MASK,
    SHAPE_INSTANCE_TYPE_OFFSET, Status, UNDEFINED_BITS,
};
use boa_masm::exec::ExecError;
use boa_masm::x64::{Cond, Gpr, Mem, Scale, X64};
use boa_masm::{Assembler, Label};

use super::super::code::{
    OPT_FAST_FOR_OF, OPT_FAST_NEEDS_ENV, OPT_FAST_OK, OPT_FAST_PIN_FN, OPT_FAST_REG,
    OPT_FAST_REG_ENV, OPT_FAST_REG_THIS, OPT_FAST_SLOPPY_THIS, OPT_FAST_TOP_CTX,
};
use super::super::snapshot::{ENV_PARAM_IDX, THIS_PARAM_IDX};
use super::{
    ARGS_BUF_OFF, FRAME_SIZE, LINK_OFF, NativeT2Link, OUT_RET_OFF, SAVED_CODE_INV_OFF,
    SAVED_CONST_POOL_OFF, SAVED_OPT_CELL_OFF, SAVED_SELF_ENTRY_OFF, off, rt_t2_native_call_deopt,
    rt_t2_native_call_for_of_exc, rt_t2_pin_rc_ret,
};

// Lightweight `fast_reg` stack-frame layout (x86-64: 32B shadow space + 16B saved words = 48B).
const FAST_REG_SAVED_CP_OFF: i32 = 32;
const FAST_REG_SAVED_INV_OFF: i32 = 40;
const FAST_REG_FRAME_SIZE: i32 = 48;

const OBJ_TAG_HI: i32 = (OBJECT_TAG >> 48) as i32;
const JCX_REG: Gpr = if cfg!(windows) { Gpr::Rcx } else { Gpr::Rdi };
const CALLEE_REG: Gpr = if cfg!(windows) { Gpr::Rdx } else { Gpr::Rsi };
const THIS_REG: Gpr = if cfg!(windows) { Gpr::R8 } else { Gpr::Rdx };
const ARGS_PTR_REG: Gpr = if cfg!(windows) { Gpr::R9 } else { Gpr::Rcx };

struct X64Labels {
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
    copy_check: Label,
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

struct X64TrampolineEmitter {
    asm: Assembler<X64>,
    lbl: X64Labels,
}

impl X64TrampolineEmitter {
    fn new() -> Self {
        let mut asm = Assembler::<X64>::with_capacity(1024);
        let lbl = X64Labels {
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
            copy_check: asm.new_label(),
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

    fn emit_callee_guards(&mut self) {
        // 1. Always record caller safepoint (`ret_pc`, `caller_sp`) first so both fast & fallback see it.
        self.asm.mov_rm(Gpr::Rax, Mem::base(Gpr::Rsp));
        self.asm.mov_mr(Mem::disp(JCX_REG, off::SF_PC), Gpr::Rax);
        self.asm.lea(Gpr::Rax, Mem::disp(Gpr::Rsp, 8));
        self.asm.mov_mr(Mem::disp(JCX_REG, off::SF_SP), Gpr::Rax);

        // 2. Unified depth / stress / loop-limit / recursion-limit gate + host request poll.
        self.asm
            .mov32_rm(Gpr::Rax, Mem::disp(JCX_REG, off::FAST_DEPTH));
        self.asm
            .cmp32_rm(Gpr::Rax, Mem::disp(JCX_REG, off::FAST_LIMIT));
        self.asm.jcc(Cond::Ae, self.lbl.fallback);
        self.asm
            .mov_rm(Gpr::Rax, Mem::disp(JCX_REG, off::JCX_REQUESTS_FLAGS_PTR));
        self.asm.movzx_rm8(Gpr::Rax, Mem::base(Gpr::Rax));
        self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);

        // 3. `callee_bits` must be `OBJECT_TAG` -> `r10 = callee_cell`, `r11 = POINTER_MASK`.
        self.asm.mov_rr(Gpr::R10, CALLEE_REG);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm.mov_ri64(Gpr::R11, POINTER_MASK);
        self.asm.mov_rr(Gpr::R10, CALLEE_REG);
        self.asm.and_rr(Gpr::R10, Gpr::R11);

        // 4. `cell_is_function(callee_cell)`: `shape->instance_type == InstanceType::Function`.
        self.asm
            .mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, OBJECT_SHAPE_OFFSET as i32));
        self.asm.and_ri(Gpr::Rax, -8);
        self.asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
        );
        self.asm
            .cmp32_ri(Gpr::Rax, i32::from(InstanceType::Function as u8));
        self.asm.jcc(Cond::Ne, self.lbl.fallback);

        // 5. `callee -> feedback_cell -> feedback_vector -> optimized_code (WeakSlot)` -> `r10 = opt_cell`.
        self.asm.mov_rm(
            Gpr::Rax,
            Mem::disp(Gpr::R10, FUNCTION_FEEDBACK_CELL_OFFSET as i32),
        );
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm.and_rr(Gpr::Rax, Gpr::R11);
        self.asm.mov_rm(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, FEEDBACK_CELL_VECTOR_OFFSET as i32),
        );
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm.and_rr(Gpr::Rax, Gpr::R11);
        self.asm.mov_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, FEEDBACK_VECTOR_OPTIMIZED_OFFSET as i32),
        );
        self.asm.test_rr(Gpr::R10, Gpr::R10);
        self.asm.jcc(Cond::E, self.lbl.fallback);

        // 6. Check `OPT_FAST_OK`, `!invalidated`, same `realm_global`, and `dep_protector_mask`.
        // Preserve `eax = opt.fast.flags` across Step 7 (only reload when `dep_protector_mask != 0`).
        self.asm
            .mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, off::OPT_FLAGS));
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_OK);
        self.asm.jcc(Cond::E, self.lbl.fallback);
        self.asm
            .mov_rm(Gpr::R11, Mem::disp(Gpr::R10, off::OPT_INV_PTR));
        self.asm.movzx_rm8(Gpr::R11, Mem::base(Gpr::R11));
        self.asm.test32_rr(Gpr::R11, Gpr::R11);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm
            .mov_rm(Gpr::R11, Mem::disp(Gpr::R10, off::OPT_REALM_GLOBAL));
        self.asm
            .cmp_rm(Gpr::R11, Mem::disp(JCX_REG, off::CUR_GLOBAL));
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm
            .movzx_rm16(Gpr::R11, Mem::disp(Gpr::R10, off::OPT_DEP_PROT));
        self.asm.test32_rr(Gpr::R11, Gpr::R11);
        self.asm.jcc(Cond::E, self.lbl.prot_ok);
        self.asm
            .mov_rm(Gpr::Rax, Mem::disp(JCX_REG, off::PROT_MASK_PTR));
        self.asm.movzx_rm16(Gpr::Rax, Mem::base(Gpr::Rax));
        self.asm.and32_rr(Gpr::Rax, Gpr::R11);
        self.asm.cmp32_rr(Gpr::Rax, Gpr::R11);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm
            .mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, off::OPT_FLAGS));

        // 7. Check `OPT_FAST_SLOPPY_THIS` and resolve `env_bits` into `r11`.
        let _ = self.asm.bind(self.lbl.prot_ok);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_SLOPPY_THIS);
        self.asm.jcc(Cond::E, self.lbl.this_ok);
        self.asm.mov_rr(Gpr::R11, THIS_REG);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, OBJ_TAG_HI);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);

        let _ = self.asm.bind(self.lbl.this_ok);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_NEEDS_ENV);
        self.asm.jcc(Cond::E, self.lbl.env_none);
        self.asm
            .mov_rm(Gpr::R11, Mem::disp(JCX_REG, off::ENV_POISON_PTR));
        self.asm.test_rr(Gpr::R11, Gpr::R11);
        self.asm.jcc(Cond::E, self.lbl.fallback);
        self.asm.movzx_rm8(Gpr::R11, Mem::base(Gpr::R11));
        self.asm.test32_rr(Gpr::R11, Gpr::R11);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm
            .cmp_rm(CALLEE_REG, Mem::disp(Gpr::R10, off::OPT_CACHED_FN));
        self.asm.jcc(Cond::Ne, self.lbl.env_top_ctx);
        self.asm
            .mov_rm(Gpr::R11, Mem::disp(Gpr::R10, off::OPT_CACHED_CTX));
        self.asm.jmp(self.lbl.dispatch);

        // Multi-closure fast path (`OPT_FAST_TOP_CTX`): load each closure's own top `ContextCell`
        // directly from `callee_cell + FUNCTION_CONTEXT_OFFSET` and verify tag + `!POISONED`.
        let _ = self.asm.bind(self.lbl.env_top_ctx);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_TOP_CTX);
        self.asm.jcc(Cond::E, self.lbl.fallback);
        self.asm.mov_ri64(Gpr::R11, POINTER_MASK);
        self.asm.and_rr(Gpr::R11, CALLEE_REG);
        self.asm.mov_rm(
            Gpr::R11,
            Mem::disp(Gpr::R11, FUNCTION_CONTEXT_OFFSET as i32),
        );
        self.asm.mov_rr(Gpr::Rax, Gpr::R11);
        self.asm.shr_imm(Gpr::Rax, 48);
        self.asm.cmp32_ri(Gpr::Rax, OBJ_TAG_HI);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm.mov_ri64(Gpr::Rax, POINTER_MASK);
        self.asm.and_rr(Gpr::Rax, Gpr::R11);
        self.asm
            .mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rax, CONTEXT_FLAGS_OFFSET as i32));
        self.asm.test32_ri(Gpr::Rax, CONTEXT_FLAG_POISONED);
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        self.asm
            .mov32_rm(Gpr::Rax, Mem::disp(Gpr::R10, off::OPT_FLAGS));
        self.asm.jmp(self.lbl.dispatch);

        let _ = self.asm.bind(self.lbl.env_none);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_PIN_FN);
        self.asm.jcc(Cond::E, self.lbl.env_none_ok);
        self.asm
            .cmp_rm(CALLEE_REG, Mem::disp(Gpr::R10, off::OPT_CACHED_FN));
        self.asm.jcc(Cond::Ne, self.lbl.fallback);
        let _ = self.asm.bind(self.lbl.env_none_ok);
        self.asm.mov_ri64(Gpr::R11, UNDEFINED_BITS);

        // 7b. O24 dispatch: take zero-`NativeT2Link` `fast_reg` path for pure read-only leaf callees.
        let _ = self.asm.bind(self.lbl.dispatch);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_REG);
        self.asm.jcc(Cond::Ne, self.lbl.fast_reg);
    }

    fn emit_general_frame_and_args(&mut self) {
        // 8. General fast enter: establish aligned trampoline frame, populate `args_buf` & `NativeT2Link`.
        self.asm.push_r(Gpr::Rbx);
        self.asm.push_r(Gpr::R12);
        self.asm.push_r(Gpr::R13);
        self.asm.push_r(Gpr::R14);
        self.asm.push_r(Gpr::R15);
        // rbx = exec, r12 = child_opt_cell, r13 = orig_args_ptr, r14 = orig_argc, r15 = callee_bits.
        self.asm.mov_rr(Gpr::Rbx, JCX_REG);
        self.asm.mov_rr(Gpr::R12, Gpr::R10);
        self.asm.mov_rr(Gpr::R13, ARGS_PTR_REG);
        if cfg!(windows) {
            // 5 pushes (40B) + ret_pc (8B) + 32B shadow space = 80B to 5th argument (`argc`).
            self.asm.mov_rm(Gpr::R14, Mem::disp(Gpr::Rsp, 80));
        } else {
            self.asm.mov_rr(Gpr::R14, Gpr::R8);
        }
        self.asm.mov_rr(Gpr::R15, CALLEE_REG);
        self.asm.sub_ri(Gpr::Rsp, FRAME_SIZE);

        // Store `this_bits` (`THIS_REG`) and `env_bits` (`r11`) into `args_buf` and `NativeT2Link`.
        self.asm.mov_mr(
            Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + i32::from(THIS_PARAM_IDX) * 8),
            THIS_REG,
        );
        self.asm.mov_mr(
            Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + i32::from(ENV_PARAM_IDX) * 8),
            Gpr::R11,
        );
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, this_bits) as i32,
            ),
            THIS_REG,
        );

        // Populate `args_buf[0..needed_args]` and store `orig_argc`/`needed_args` in `NativeT2Link`.
        self.asm
            .movzx_rm16(Gpr::Rax, Mem::disp(Gpr::R12, off::OPT_MAX_ARGS));
        self.asm.mov32_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, orig_argc) as i32,
            ),
            Gpr::R14,
        );
        self.asm.mov32_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, needed_args) as i32,
            ),
            Gpr::Rax,
        );
        self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
        self.asm.jcc(Cond::E, self.lbl.args_done);

        // O24 unrolled 1..=4 argument copy fast path when `orig_argc >= needed_args && needed_args <= 4`.
        self.asm.cmp_rr(Gpr::R14, Gpr::Rax);
        self.asm.jcc(Cond::B, self.lbl.copy_slow);
        self.asm.cmp32_ri(Gpr::Rax, 4);
        self.asm.jcc(Cond::A, self.lbl.copy_slow);
        self.asm.test_rr(Gpr::R13, Gpr::R13);
        self.asm.jcc(Cond::E, self.lbl.copy_slow);
        self.asm.mov_rm(Gpr::R10, Mem::base(Gpr::R13));
        self.asm.mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF), Gpr::R10);
        self.asm.cmp32_ri(Gpr::Rax, 1);
        self.asm.jcc(Cond::E, self.lbl.args_done);
        self.asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 8));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 8), Gpr::R10);
        self.asm.cmp32_ri(Gpr::Rax, 2);
        self.asm.jcc(Cond::E, self.lbl.args_done);
        self.asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 16));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 16), Gpr::R10);
        self.asm.cmp32_ri(Gpr::Rax, 3);
        self.asm.jcc(Cond::E, self.lbl.args_done);
        self.asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R13, 24));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, ARGS_BUF_OFF + 24), Gpr::R10);
        self.asm.jmp(self.lbl.args_done);

        // Slow/general argument copy + `UNDEFINED_BITS` padding loop.
        let _ = self.asm.bind(self.lbl.copy_slow);
        self.asm.mov_rr(Gpr::Rdx, Gpr::R14);
        self.asm.cmp_rr(Gpr::Rdx, Gpr::Rax);
        self.asm.cmovcc_rr(Cond::A, Gpr::Rdx, Gpr::Rax);
        self.asm.test_rr(Gpr::R13, Gpr::R13);
        self.asm.jcc(Cond::Ne, self.lbl.copy_check);
        self.asm.xor32_rr(Gpr::Rdx, Gpr::Rdx);

        let _ = self.asm.bind(self.lbl.copy_check);
        self.asm.xor32_rr(Gpr::Rcx, Gpr::Rcx);

        let _ = self.asm.bind(self.lbl.copy_loop);
        self.asm.cmp_rr(Gpr::Rcx, Gpr::Rdx);
        self.asm.jcc(Cond::Ae, self.lbl.undef_check);
        self.asm
            .mov_rm(Gpr::R10, Mem::indexed(Gpr::R13, Gpr::Rcx, Scale::X8, 0));
        self.asm.mov_mr(
            Mem::indexed(Gpr::Rsp, Gpr::Rcx, Scale::X8, ARGS_BUF_OFF),
            Gpr::R10,
        );
        self.asm.add_ri(Gpr::Rcx, 1);
        self.asm.jmp(self.lbl.copy_loop);

        let _ = self.asm.bind(self.lbl.undef_check);
        self.asm.cmp_rr(Gpr::Rcx, Gpr::Rax);
        self.asm.jcc(Cond::Ae, self.lbl.args_done);
        self.asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);

        let _ = self.asm.bind(self.lbl.undef_loop);
        self.asm.mov_mr(
            Mem::indexed(Gpr::Rsp, Gpr::Rcx, Scale::X8, ARGS_BUF_OFF),
            Gpr::R10,
        );
        self.asm.add_ri(Gpr::Rcx, 1);
        self.asm.cmp_rr(Gpr::Rcx, Gpr::Rax);
        self.asm.jcc(Cond::B, self.lbl.undef_loop);
    }

    fn emit_general_invoke_and_epilogue(&mut self) {
        let _ = self.asm.bind(self.lbl.args_done);
        // Save caller's 4 exec words and complete `NativeT2Link`.
        self.asm
            .mov_rm(Gpr::Rax, Mem::disp(Gpr::Rbx, off::OPT_CELL));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, SAVED_OPT_CELL_OFF), Gpr::Rax);
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, opt_cell) as i32,
            ),
            Gpr::Rax,
        );
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, SAVED_CONST_POOL_OFF), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::JCX_CODE_INV));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, SAVED_CODE_INV_OFF), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::JCX_SELF_ENTRY));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, SAVED_SELF_ENTRY_OFF), Gpr::R10);

        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::NATIVE_HEAD));
        self.asm.mov_mr(
            Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
            Gpr::R10,
        );
        self.asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::SF_PC));
        self.asm.mov_mr(
            Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, ret_pc) as i32),
            Gpr::R10,
        );
        self.asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::SF_SP));
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, caller_sp) as i32,
            ),
            Gpr::R10,
        );
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, callee_bits) as i32,
            ),
            Gpr::R15,
        );
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, orig_args_ptr) as i32,
            ),
            Gpr::R13,
        );
        self.asm.lea(Gpr::R10, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, args_buf_ptr) as i32,
            ),
            Gpr::R10,
        );
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R12, off::OPT_SOURCE_INFO));
        self.asm.mov_mr(
            Mem::disp(
                Gpr::Rsp,
                LINK_OFF + offset_of!(NativeT2Link, source_info_ptr) as i32,
            ),
            Gpr::R10,
        );

        // Link `NativeT2Link` at `exec.native_sp_head`.
        self.asm.lea(Gpr::R10, Mem::disp(Gpr::Rsp, LINK_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::NATIVE_HEAD), Gpr::R10);

        // Switch exec's 4 active-function words to callee and bump call/self depths.
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::OPT_CELL), Gpr::R12);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R12, off::OPT_CONST_POOL));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R12, off::OPT_INV_PTR));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CODE_INV), Gpr::R10);
        self.asm
            .mov_rm(Gpr::Rax, Mem::disp(Gpr::R12, off::OPT_ENTRY));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_SELF_ENTRY), Gpr::Rax);

        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::FAST_DEPTH));
        self.asm.add32_ri(Gpr::R10, 1);
        self.asm
            .mov32_mr(Mem::disp(Gpr::Rbx, off::FAST_DEPTH), Gpr::R10);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::JCX_SELF_DEPTH));
        self.asm.add32_ri(Gpr::R10, 1);
        self.asm
            .mov32_mr(Mem::disp(Gpr::Rbx, off::JCX_SELF_DEPTH), Gpr::R10);

        // Initialize `out_ret = UNDEFINED_BITS` and invoke `callee_entry(jcx, &args_buf, &mut out_ret)`.
        self.asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);
        self.asm.mov_mr(Mem::disp(Gpr::Rsp, OUT_RET_OFF), Gpr::R10);
        if cfg!(windows) {
            self.asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
            self.asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
            self.asm.lea(Gpr::R8, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
        } else {
            self.asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
            self.asm.lea(Gpr::Rsi, Mem::disp(Gpr::Rsp, ARGS_BUF_OFF));
            self.asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
        }
        self.asm.call_r(Gpr::Rax);

        // Restore caller's 4 exec words and depths (preserving `eax = status`).
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_OPT_CELL_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::OPT_CELL), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_CONST_POOL_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_CODE_INV_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CODE_INV), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, SAVED_SELF_ENTRY_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_SELF_ENTRY), Gpr::R10);

        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::FAST_DEPTH));
        self.asm.sub32_ri(Gpr::R10, 1);
        self.asm
            .mov32_mr(Mem::disp(Gpr::Rbx, off::FAST_DEPTH), Gpr::R10);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rbx, off::JCX_SELF_DEPTH));
        self.asm.sub32_ri(Gpr::R10, 1);
        self.asm
            .mov32_mr(Mem::disp(Gpr::Rbx, off::JCX_SELF_DEPTH), Gpr::R10);

        // Dispatch on `eax = status` (`Status::Ok == 0`).
        self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
        self.asm.jcc(Cond::Ne, self.lbl.cold_non_ok);

        // Hot `Status::Ok`: unlink `NativeT2Link`, load `out_ret`, and fast-check external RC tag.
        self.asm.mov_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::NATIVE_HEAD), Gpr::R10);
        self.asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rsp, OUT_RET_OFF));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.sub32_ri(Gpr::R10, 0x7FFD);
        self.asm.cmp32_ri(Gpr::R10, 2);
        self.asm.jcc(Cond::Be, self.lbl.cold_pin_rc);

        let _ = self.asm.bind(self.lbl.epilogue);
        self.asm.add_ri(Gpr::Rsp, FRAME_SIZE);
        self.asm.pop_r(Gpr::R15);
        self.asm.pop_r(Gpr::R14);
        self.asm.pop_r(Gpr::R13);
        self.asm.pop_r(Gpr::R12);
        self.asm.pop_r(Gpr::Rbx);
        self.asm.ret();
    }

    fn emit_fast_reg_path(&mut self) {
        // O24 Lightweight pure read-only leaf `fast_reg` call (0 `NativeT2Link`, 0 `args_buf`).
        let _ = self.asm.bind(self.lbl.fast_reg);
        self.asm.push_r(Gpr::Rbx);
        self.asm.push_r(Gpr::R12);
        self.asm.push_r(Gpr::R13);
        self.asm.push_r(Gpr::R14);
        self.asm.push_r(Gpr::R15);
        // Preserve incoming args so `HOLE_BITS` deopt restores them losslessly before `self.lbl.fallback`.
        self.asm.mov_rr(Gpr::Rbx, JCX_REG);
        self.asm.mov_rr(Gpr::R12, CALLEE_REG);
        self.asm.mov_rr(Gpr::R13, THIS_REG);
        self.asm.mov_rr(Gpr::R14, ARGS_PTR_REG);
        if cfg!(windows) {
            self.asm.mov_rm(Gpr::R15, Mem::disp(Gpr::Rsp, 80));
        } else {
            self.asm.mov_rr(Gpr::R15, Gpr::R8);
        }
        self.asm.sub_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);

        // Save & switch only `jcx.const_pool` and `jcx.code_invalidated` (pure leaf never GCs/recurses).
        let (fr_arg1, fr_arg2, fr_arg3) = if cfg!(windows) {
            (Gpr::Rdx, Gpr::R8, Gpr::R9)
        } else {
            (Gpr::Rsi, Gpr::Rdx, Gpr::Rcx)
        };
        self.asm
            .mov_rm(JCX_REG, Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, FAST_REG_SAVED_CP_OFF), JCX_REG);
        self.asm
            .mov_rm(JCX_REG, Mem::disp(Gpr::R10, off::OPT_CONST_POOL));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL), JCX_REG);
        self.asm
            .mov_rm(JCX_REG, Mem::disp(Gpr::Rbx, off::JCX_CODE_INV));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rsp, FAST_REG_SAVED_INV_OFF), JCX_REG);
        self.asm
            .mov_rm(JCX_REG, Mem::disp(Gpr::R10, off::OPT_INV_PTR));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CODE_INV), JCX_REG);

        self.asm.mov_ri64(fr_arg1, UNDEFINED_BITS);
        self.asm.mov_rr(fr_arg2, fr_arg1);
        self.asm.mov_rr(fr_arg3, fr_arg1);
        self.asm.test_rr(Gpr::R14, Gpr::R14);
        self.asm.jcc(Cond::E, self.lbl.fr_args_done);
        self.asm.test_rr(Gpr::R15, Gpr::R15);
        self.asm.jcc(Cond::E, self.lbl.fr_args_done);
        self.asm.mov_rm(fr_arg1, Mem::base(Gpr::R14));
        self.asm.cmp_ri(Gpr::R15, 1);
        self.asm.jcc(Cond::E, self.lbl.fr_args_done);
        self.asm.mov_rm(fr_arg2, Mem::disp(Gpr::R14, 8));
        self.asm.cmp_ri(Gpr::R15, 2);
        self.asm.jcc(Cond::E, self.lbl.fr_args_done);
        self.asm.mov_rm(fr_arg3, Mem::disp(Gpr::R14, 16));

        let _ = self.asm.bind(self.lbl.fr_args_done);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_REG_ENV);
        self.asm.jcc(Cond::E, self.lbl.fr_env_done);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_REG_THIS);
        self.asm.jcc(Cond::E, self.lbl.fr_env_only);
        self.asm.mov_rr(fr_arg2, Gpr::R11);
        self.asm.mov_rr(fr_arg3, Gpr::R13);
        self.asm.jmp(self.lbl.fr_this_done);

        let _ = self.asm.bind(self.lbl.fr_env_only);
        self.asm.mov_rr(fr_arg3, Gpr::R11);
        self.asm.jmp(self.lbl.fr_this_done);

        let _ = self.asm.bind(self.lbl.fr_env_done);
        self.asm.test32_ri(Gpr::Rax, OPT_FAST_REG_THIS);
        self.asm.jcc(Cond::E, self.lbl.fr_this_done);
        self.asm.mov_rr(fr_arg3, Gpr::R13);

        let _ = self.asm.bind(self.lbl.fr_this_done);
        self.asm.mov_rr(JCX_REG, Gpr::Rbx);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R10, off::OPT_FAST_REG_ENTRY));
        self.asm.call_r(Gpr::R10);

        // Restore `jcx.const_pool` and `jcx.code_invalidated` (preserving `rax = ret_bits`).
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, FAST_REG_SAVED_CP_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CONST_POOL), Gpr::R10);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rsp, FAST_REG_SAVED_INV_OFF));
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::JCX_CODE_INV), Gpr::R10);

        // `HOLE_BITS` signals deopt or pending host interrupt; replay cleanly through `self.lbl.fallback`.
        self.asm.mov_ri64(Gpr::R10, HOLE_BITS);
        self.asm.cmp_rr(Gpr::Rax, Gpr::R10);
        self.asm.jcc(Cond::E, self.lbl.fr_deopt);

        // Fast-check external RC tag (`0x7FFD..=0x7FFF`).
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.sub32_ri(Gpr::R10, 0x7FFD);
        self.asm.cmp32_ri(Gpr::R10, 2);
        self.asm.jcc(Cond::Be, self.lbl.fr_pin_rc);

        let _ = self.asm.bind(self.lbl.fr_ret);
        self.asm.add_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);
        self.asm.pop_r(Gpr::R15);
        self.asm.pop_r(Gpr::R14);
        self.asm.pop_r(Gpr::R13);
        self.asm.pop_r(Gpr::R12);
        self.asm.pop_r(Gpr::Rbx);
        self.asm.ret();

        let _ = self.asm.bind(self.lbl.fr_pin_rc);
        if cfg!(windows) {
            self.asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rdx, Gpr::Rax);
        } else {
            self.asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rsi, Gpr::Rax);
        }
        self.asm
            .mov_ri64(Gpr::R10, rt_t2_pin_rc_ret as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
        self.asm.jmp(self.lbl.fr_ret);

        let _ = self.asm.bind(self.lbl.fr_deopt);
        self.asm.mov_rr(JCX_REG, Gpr::Rbx);
        self.asm.mov_rr(CALLEE_REG, Gpr::R12);
        self.asm.mov_rr(THIS_REG, Gpr::R13);
        self.asm.mov_rr(ARGS_PTR_REG, Gpr::R14);
        if !cfg!(windows) {
            self.asm.mov_rr(Gpr::R8, Gpr::R15);
        }
        self.asm.add_ri(Gpr::Rsp, FAST_REG_FRAME_SIZE);
        self.asm.pop_r(Gpr::R15);
        self.asm.pop_r(Gpr::R14);
        self.asm.pop_r(Gpr::R13);
        self.asm.pop_r(Gpr::R12);
        self.asm.pop_r(Gpr::Rbx);
        self.asm.jmp(self.lbl.fallback);
    }

    fn emit_cold_handlers(&mut self, fallback_addr: u64) {
        // Cold external-RC pin return (general path).
        let _ = self.asm.bind(self.lbl.cold_pin_rc);
        if cfg!(windows) {
            self.asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rdx, Gpr::Rax);
        } else {
            self.asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rsi, Gpr::Rax);
        }
        self.asm
            .mov_ri64(Gpr::R10, rt_t2_pin_rc_ret as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
        self.asm.jmp(self.lbl.epilogue);

        // Cold `Status::Exception` or `Status::Deopt`.
        let _ = self.asm.bind(self.lbl.cold_non_ok);
        self.asm.cmp32_ri(Gpr::Rax, Status::Exception as i32);
        self.asm.jcc(Cond::Ne, self.lbl.cold_deopt);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::R12, off::OPT_FLAGS));
        self.asm.test32_ri(Gpr::R10, OPT_FAST_FOR_OF);
        self.asm.jcc(Cond::E, self.lbl.cold_exc_done);
        if cfg!(windows) {
            self.asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
        } else {
            self.asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
        }
        self.asm.mov_ri64(
            Gpr::R10,
            rt_t2_native_call_for_of_exc as *const () as usize as u64,
        );
        self.asm.call_r(Gpr::R10);
        let _ = self.asm.bind(self.lbl.cold_exc_done);
        self.asm.mov_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::NATIVE_HEAD), Gpr::R10);
        self.asm.mov32_ri(Gpr::Rax, 1);
        self.asm
            .mov8_mr(Mem::disp(Gpr::Rbx, off::JCX_PENDING_EXC), Gpr::Rax);
        self.asm.mov_ri64(Gpr::Rax, UNDEFINED_BITS);
        self.asm.jmp(self.lbl.epilogue);

        // Cold `Status::Deopt`: keep `NativeT2Link` linked across `rt_t2_native_call_deopt` for GC.
        let _ = self.asm.bind(self.lbl.cold_deopt);
        if cfg!(windows) {
            self.asm.mov_rr(Gpr::Rcx, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rdx, Gpr::R12);
            self.asm.lea(Gpr::R8, Mem::disp(Gpr::Rsp, LINK_OFF));
        } else {
            self.asm.mov_rr(Gpr::Rdi, Gpr::Rbx);
            self.asm.mov_rr(Gpr::Rsi, Gpr::R12);
            self.asm.lea(Gpr::Rdx, Mem::disp(Gpr::Rsp, LINK_OFF));
        }
        self.asm.mov_ri64(
            Gpr::R10,
            rt_t2_native_call_deopt as *const () as usize as u64,
        );
        self.asm.call_r(Gpr::R10);
        self.asm.mov_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rsp, LINK_OFF + offset_of!(NativeT2Link, prev) as i32),
        );
        self.asm
            .mov_mr(Mem::disp(Gpr::Rbx, off::NATIVE_HEAD), Gpr::R10);
        self.asm.jmp(self.lbl.epilogue);

        // Cold fallback tail-jump to `rt_t2_call_generic` with original stack & argument registers.
        let _ = self.asm.bind(self.lbl.fallback);
        self.asm.mov_ri64(Gpr::Rax, fallback_addr);
        self.asm.jmp_r(Gpr::Rax);
    }
}

/// Emits the shared x86-64 native T2-to-T2 call trampoline machine code replacing the plain
/// `CallGeneric` safepoint stub.
pub(in crate::opt) fn emit_native_t2_call_trampoline_bytes(
    fallback_addr: u64,
) -> Result<Vec<u8>, ExecError> {
    let mut em = X64TrampolineEmitter::new();
    em.emit_callee_guards();
    em.emit_general_frame_and_args();
    em.emit_general_invoke_and_epilogue();
    em.emit_fast_reg_path();
    em.emit_cold_handlers(fallback_addr);
    em.asm
        .finish()
        .map_err(|_| ExecError::MapFailed("native T2-to-T2 call trampoline assembly failed".into()))
}

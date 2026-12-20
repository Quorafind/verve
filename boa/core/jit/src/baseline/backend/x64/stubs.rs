//! x86-64 machine-code emitter for `CacheIR` inline-cache stubs (JIT v2 J6-3).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    ARRAY_LENGTH_OFFSET, ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET,
    HOLE_BITS, INOBJECT_SLOTS_OFFSET, INT32_TAG, InstanceType, NULL_BITS, OBJECT_ELEMENTS_OFFSET,
    OBJECT_FLAGS_OFFSET, OBJECT_SHAPE_OFFSET, OBJECT_SLOTS_OFFSET, SLOT_ARRAY_CAPACITY_OFFSET,
    SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET, STRING_CELL_DATA_OFFSET,
    STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, UNDEFINED_BITS,
};
use boa_masm::x64::{Cond, Gpr, Mem, Scale, X64};
use boa_masm::{Assembler, Label};
use boa_string::{
    JS_STRING_KIND_LATIN1_SEQ, JS_STRING_KIND_OFFSET, JS_STRING_LEN_OFFSET,
    JS_STRING_SEQ_DATA_OFFSET,
};

use boa_core::object::prototype::VALIDITY_CELL_VALID_OFFSET;
use boa_core::object::shape::v2::{SHAPE_ELEMENTS_KIND_OFFSET, SHAPE_INSTANCE_TYPE_OFFSET};
use boa_core::vm::cache_ir::{
    CacheIrInstr, MAX_STUB_OPERANDS, STUB_FIELD_SCALAR_OFFSET, STUB_FIELD_WEAK_OFFSET,
    STUB_FIELDS_PTR_OFFSET,
};

use super::super::super::ic_stubs::{IcStubBackend, field_disp};
use super::super::super::ops::{
    HEAP_STRING_TAG_HI, INT32_TAG_HI, NON_NUMBER_TAG_BASE, NON_NUMBER_TAG_SPAN, OBJ_TAG_HI,
    PROTO_OR_WATCHED_MASK, STORE_DENSE_FORBIDDEN_FLAGS, STRING_TAG_HI,
};
use super::super::super::runtime::rt_mark_dirty_cell;
use super::{ARG0, emit_branch_if_rc_leaf};

/// Fixed stack frame size for generic `CacheIR` stubs (`8B ret + 168B = 176B`, 16-byte aligned).
/// Layout: `[rsp+0..32]` Win64 shadow space, `[rsp+32]` saved `R8`, `[rsp+40..168]` 16 op slots.
const STUB_FRAME_BYTES: i32 = 168;
const SAVED_R8_OFFSET: i32 = 32;
const REGS_BASE_OFFSET: i32 = 40;

#[inline]
const fn op_slot(id: u8) -> Mem {
    debug_assert!((id as usize) < MAX_STUB_OPERANDS);
    Mem::disp(Gpr::Rsp, REGS_BASE_OFFSET + (id as i32) * 8)
}

/// x86-64 [`IcStubBackend`] backed directly by [`Assembler<X64>`].
pub(crate) struct X64StubBackend {
    asm: Assembler<X64>,
}

impl IcStubBackend for X64StubBackend {
    fn emit_leaf_own_load(shape_disp: i32, slot_disp: i32, in_object: bool) -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();

        // GuardToObject on RCX -> RCX = raw object CellPtr.
        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(OBJ_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);

        // GuardShape against fields[shape_field].weak.
        asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
        asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, shape_disp));
        asm.test_rr(Gpr::R11, Gpr::R11);
        asm.jcc(Cond::E, miss);
        asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        asm.and_ri(Gpr::Rax, -8);
        asm.cmp_rr(Gpr::Rax, Gpr::R11);
        asm.jcc(Cond::Ne, miss);

        // Load slot index and read fixed or dynamic slot.
        asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, slot_disp));
        if in_object {
            asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32),
            );
        } else {
            asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
            asm.mov_rr(Gpr::R11, Gpr::Rcx);
            asm.shr_imm(Gpr::R11, 48);
            asm.cmp32_ri(Gpr::R11, i32::from(OBJ_TAG_HI));
            asm.jcc(Cond::Ne, miss);
            asm.shl_imm(Gpr::Rcx, 16);
            asm.shr_imm(Gpr::Rcx, 16);
            asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
            );
        }
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_proto_load(
        shape_disp: i32,
        validity_disp: i32,
        holder_disp: i32,
        slot_disp: i32,
        in_object: bool,
    ) -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();

        // GuardToObject on RCX -> RCX = raw object CellPtr.
        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(OBJ_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);

        // GuardShape against fields[shape_field].weak.
        asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
        asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, shape_disp));
        asm.test_rr(Gpr::R11, Gpr::R11);
        asm.jcc(Cond::E, miss);
        asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        asm.and_ri(Gpr::Rax, -8);
        asm.cmp_rr(Gpr::Rax, Gpr::R11);
        asm.jcc(Cond::Ne, miss);

        // GuardValidity on fields[validity_field].weak.
        asm.mov_rm(Gpr::R11, Mem::disp(Gpr::R10, validity_disp));
        asm.test_rr(Gpr::R11, Gpr::R11);
        asm.jcc(Cond::E, miss);
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::R11, VALIDITY_CELL_VALID_OFFSET as i32),
        );
        asm.test32_rr(Gpr::Rax, Gpr::Rax);
        asm.jcc(Cond::E, miss);

        // Load prototype holder and read fixed or dynamic slot directly.
        asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::R10, holder_disp));
        asm.test_rr(Gpr::Rcx, Gpr::Rcx);
        asm.jcc(Cond::E, miss);
        asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, slot_disp));
        if in_object {
            asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32),
            );
        } else {
            asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
            asm.mov_rr(Gpr::R11, Gpr::Rcx);
            asm.shr_imm(Gpr::R11, 48);
            asm.cmp32_ri(Gpr::R11, i32::from(OBJ_TAG_HI));
            asm.jcc(Cond::Ne, miss);
            asm.shl_imm(Gpr::Rcx, 16);
            asm.shr_imm(Gpr::Rcx, 16);
            asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
            );
        }
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_array_length() -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();

        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(OBJ_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);

        asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        asm.and_ri(Gpr::R10, -8);
        asm.movzx_rm8(
            Gpr::R10,
            Mem::disp(Gpr::R10, SHAPE_INSTANCE_TYPE_OFFSET as i32),
        );
        asm.cmp32_ri(Gpr::R10, i32::from(InstanceType::Array as u8));
        asm.jcc(Cond::Ne, miss);

        asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, ARRAY_LENGTH_OFFSET as i32));
        asm.test32_rr(Gpr::Rax, Gpr::Rax);
        asm.jcc(Cond::S, miss);
        asm.mov_ri64(Gpr::R10, INT32_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_string_length() -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();
        let ext_str = asm.new_label();

        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(HEAP_STRING_TAG_HI));
        asm.jcc(Cond::Ne, ext_str);

        // Nursery/Perm `StringCell` (`HEAP_STRING_TAG`): `u32` len at `+8`.
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, STRING_CELL_LEN_OFFSET as i32));
        asm.test32_rr(Gpr::Rax, Gpr::Rax);
        asm.jcc(Cond::S, miss);
        asm.mov_ri64(Gpr::R10, INT32_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        asm.ret();

        // External `JsString` (`STRING_TAG`): `usize` len at `+40`.
        asm.bind(ext_str).ok()?;
        asm.cmp32_ri(Gpr::Rax, i32::from(STRING_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, JS_STRING_LEN_OFFSET as i32));
        asm.mov_ri64(Gpr::R10, i32::MAX as u64);
        asm.cmp_rr(Gpr::Rax, Gpr::R10);
        asm.jcc(Cond::A, miss);
        asm.mov_ri64(Gpr::R10, INT32_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_string_char(char_table_ptr: usize) -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();
        let ext_str = asm.new_label();
        let lookup = asm.new_label();

        // GuardIsInt32 (>= 0) on RDX; zero-extend low 32 bits of RDX to 64-bit index.
        asm.mov_rr(Gpr::Rax, Gpr::Rdx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(INT32_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.mov32_rr(Gpr::Rdx, Gpr::Rdx);
        asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
        asm.jcc(Cond::S, miss);

        // Dispatch receiver on `HEAP_STRING_TAG` vs `STRING_TAG`.
        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(HEAP_STRING_TAG_HI));
        asm.jcc(Cond::Ne, ext_str);

        // Latin-1 `StringCell` (`HEAP_STRING_TAG`).
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rcx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        asm.jcc(Cond::Ne, miss);
        asm.cmp32_rm(Gpr::Rdx, Mem::disp(Gpr::Rcx, STRING_CELL_LEN_OFFSET as i32));
        asm.jcc(Cond::Ae, miss);
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::indexed(
                Gpr::Rcx,
                Gpr::Rdx,
                Scale::X1,
                STRING_CELL_DATA_OFFSET as i32,
            ),
        );
        asm.jmp(lookup);

        // Inline Latin-1 `SequenceString` (`STRING_TAG` with `kind == Latin1Sequence`).
        asm.bind(ext_str).ok()?;
        asm.cmp32_ri(Gpr::Rax, i32::from(STRING_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.movzx_rm8(Gpr::R10, Mem::disp(Gpr::Rcx, JS_STRING_KIND_OFFSET as i32));
        asm.cmp32_ri(Gpr::R10, i32::from(JS_STRING_KIND_LATIN1_SEQ));
        asm.jcc(Cond::Ne, miss);
        asm.cmp_rm(Gpr::Rdx, Mem::disp(Gpr::Rcx, JS_STRING_LEN_OFFSET as i32));
        asm.jcc(Cond::Ae, miss);
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::indexed(
                Gpr::Rcx,
                Gpr::Rdx,
                Scale::X1,
                JS_STRING_SEQ_DATA_OFFSET as i32,
            ),
        );

        // Return immortal `PermSpace` 1-byte Latin-1 `StringCell` (`HEAP_STRING_TAG`) from table.
        asm.bind(lookup).ok()?;
        asm.mov_ri64(Gpr::R10, char_table_ptr as u64);
        asm.mov_rm(Gpr::Rax, Mem::indexed(Gpr::R10, Gpr::Rax, Scale::X8, 0));
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_dense_load() -> Option<Vec<u8>> {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();

        // GuardToObject on RCX, GuardIsInt32 (>= 0) on RDX.
        asm.mov_rr(Gpr::Rax, Gpr::Rcx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(OBJ_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.mov_rr(Gpr::Rax, Gpr::Rdx);
        asm.shr_imm(Gpr::Rax, 48);
        asm.cmp32_ri(Gpr::Rax, i32::from(INT32_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.mov32_rr(Gpr::Rdx, Gpr::Rdx);
        asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
        asm.jcc(Cond::S, miss);

        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        asm.and_ri(Gpr::R10, -8);
        asm.movzx_rm8(
            Gpr::R11,
            Mem::disp(Gpr::R10, SHAPE_INSTANCE_TYPE_OFFSET as i32),
        );
        asm.cmp32_ri(Gpr::R11, i32::from(InstanceType::Array as u8));
        asm.jcc(Cond::Ne, miss);
        asm.movzx_rm8(
            Gpr::R11,
            Mem::disp(Gpr::R10, SHAPE_ELEMENTS_KIND_OFFSET as i32),
        );
        asm.sub32_ri(Gpr::R11, 1);
        asm.cmp32_ri(Gpr::R11, 5);
        asm.jcc(Cond::A, miss);

        asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_ELEMENTS_OFFSET as i32));
        asm.mov_rr(Gpr::R10, Gpr::Rcx);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.cmp32_rm(
            Gpr::Rdx,
            Mem::disp(Gpr::Rcx, ELEMENTS_CAPACITY_OFFSET as i32),
        );
        asm.jcc(Cond::Ae, miss);

        asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, ELEMENTS_DATA_OFFSET as i32),
        );
        asm.mov_ri64(Gpr::R10, HOLE_BITS);
        asm.cmp_rr(Gpr::Rax, Gpr::R10);
        asm.jcc(Cond::E, miss);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn new_generic(inputs: u16) -> (Self, Label) {
        let mut asm = Assembler::<X64>::new();
        let miss = asm.new_label();
        asm.sub_ri(Gpr::Rsp, STUB_FRAME_BYTES);
        asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET), Gpr::R8);
        asm.mov_mr(op_slot(0), Gpr::Rcx);
        if inputs >= 2 {
            asm.mov_mr(op_slot(1), Gpr::Rdx);
        }
        if inputs >= 3 {
            asm.mov_mr(op_slot(2), Gpr::R9);
        }
        (Self { asm }, miss)
    }

    fn emit_generic_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool {
        match instr {
            CacheIrInstr::GuardToObject { .. }
            | CacheIrInstr::GuardIsInt32 { .. }
            | CacheIrInstr::GuardIsNullOrUndefined { .. }
            | CacheIrInstr::GuardShape { .. }
            | CacheIrInstr::GuardInstanceType { .. }
            | CacheIrInstr::GuardIsArray { .. }
            | CacheIrInstr::GuardValidity { .. }
            | CacheIrInstr::GuardElementsKind { .. }
            | CacheIrInstr::GuardNotPrototypeOrWatched { .. } => self.emit_guard_instr(instr, miss),
            CacheIrInstr::LoadFixedSlot { .. }
            | CacheIrInstr::LoadDynamicSlot { .. }
            | CacheIrInstr::LoadProtoFixedSlot { .. }
            | CacheIrInstr::LoadProtoDynamicSlot { .. }
            | CacheIrInstr::LoadDenseElement { .. }
            | CacheIrInstr::LoadArrayLength { .. }
            | CacheIrInstr::LoadUndefined { .. } => self.emit_load_instr(instr, miss),
            CacheIrInstr::StoreFixedSlot { .. }
            | CacheIrInstr::StoreDynamicSlot { .. }
            | CacheIrInstr::StoreDenseElement { .. } => self.emit_store_instr(instr, miss),
            CacheIrInstr::ReturnValue { val } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(val));
                self.emit_generic_epilogue();
                true
            }
            CacheIrInstr::ReturnUndefined {} | CacheIrInstr::ReturnUnit {} => {
                self.asm.mov_ri64(Gpr::Rax, UNDEFINED_BITS);
                self.emit_generic_epilogue();
                true
            }
            _ => false,
        }
    }

    fn finish_generic(mut self, miss: Label) -> Option<Vec<u8>> {
        self.asm.bind(miss).ok()?;
        self.asm.mov_ri64(Gpr::Rax, HOLE_BITS);
        self.emit_generic_epilogue();
        self.asm.finish().ok()
    }
}

impl X64StubBackend {
    fn emit_generic_epilogue(&mut self) {
        self.asm
            .mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
        self.asm.add_ri(Gpr::Rsp, STUB_FRAME_BYTES);
        self.asm.ret();
    }

    fn emit_guard_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool {
        match instr {
            CacheIrInstr::GuardToObject { src, dst } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(src));
                self.asm.mov_rr(Gpr::Rdx, Gpr::Rax);
                self.asm.shr_imm(Gpr::Rdx, 48);
                self.asm.cmp32_ri(Gpr::Rdx, i32::from(OBJ_TAG_HI));
                self.asm.jcc(Cond::Ne, miss);
                self.asm.shl_imm(Gpr::Rax, 16);
                self.asm.shr_imm(Gpr::Rax, 16);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            CacheIrInstr::GuardIsInt32 { src, dst } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(src));
                self.asm.mov_rr(Gpr::Rdx, Gpr::Rax);
                self.asm.shr_imm(Gpr::Rdx, 48);
                self.asm.cmp32_ri(Gpr::Rdx, i32::from(INT32_TAG_HI));
                self.asm.jcc(Cond::Ne, miss);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            CacheIrInstr::GuardIsNullOrUndefined { src } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(src));
                self.asm.and_ri(Gpr::Rax, -2);
                self.asm.mov_ri64(Gpr::Rdx, NULL_BITS);
                self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::Ne, miss);
            }
            CacheIrInstr::GuardValidity { validity_field } => {
                let Some(disp) = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET) else {
                    return false;
                };
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
                self.asm.test_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::E, miss);
                self.asm.movzx_rm8(
                    Gpr::Rax,
                    Mem::disp(Gpr::Rax, VALIDITY_CELL_VALID_OFFSET as i32),
                );
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::E, miss);
            }
            CacheIrInstr::GuardShape { obj, shape_field } => {
                let Some(disp) = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET) else {
                    return false;
                };
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.mov_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
                self.asm.test_rr(Gpr::Rdx, Gpr::Rdx);
                self.asm.jcc(Cond::E, miss);
                self.asm.mov_rm(Gpr::Rax, op_slot(obj));
                self.asm
                    .mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
                self.asm.and_ri(Gpr::Rax, -8);
                self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::Ne, miss);
            }
            CacheIrInstr::GuardInstanceType { obj, kind_field } => {
                let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.asm.mov_rm(Gpr::Rax, op_slot(obj));
                self.asm
                    .mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
                self.asm.and_ri(Gpr::Rax, -8);
                self.asm.movzx_rm8(
                    Gpr::Rax,
                    Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
                );
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.cmp32_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
                self.asm.jcc(Cond::Ne, miss);
            }
            CacheIrInstr::GuardIsArray { obj } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(obj));
                self.asm
                    .mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
                self.asm.and_ri(Gpr::Rax, -8);
                self.asm.movzx_rm8(
                    Gpr::Rax,
                    Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
                );
                self.asm
                    .cmp32_ri(Gpr::Rax, i32::from(InstanceType::Array as u8));
                self.asm.jcc(Cond::Ne, miss);
            }
            CacheIrInstr::GuardElementsKind { obj, kind_field } => {
                let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.asm.mov_rm(Gpr::Rax, op_slot(obj));
                self.asm
                    .mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
                self.asm.and_ri(Gpr::Rax, -8);
                self.asm.movzx_rm8(
                    Gpr::Rax,
                    Mem::disp(Gpr::Rax, SHAPE_ELEMENTS_KIND_OFFSET as i32),
                );
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.cmp32_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
                self.asm.jcc(Cond::Ne, miss);
            }
            CacheIrInstr::GuardNotPrototypeOrWatched { obj } => {
                self.asm.mov_rm(Gpr::Rax, op_slot(obj));
                self.asm
                    .mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_FLAGS_OFFSET as i32));
                self.asm.test32_ri(Gpr::Rax, PROTO_OR_WATCHED_MASK);
                self.asm.jcc(Cond::Ne, miss);
            }
            _ => return false,
        }
        true
    }

    fn emit_load_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool {
        match instr {
            CacheIrInstr::LoadFixedSlot {
                obj,
                slot_field,
                dst,
            }
            | CacheIrInstr::LoadDynamicSlot {
                obj,
                slot_field,
                dst,
            } => {
                let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                let in_obj = matches!(instr, CacheIrInstr::LoadFixedSlot { .. });
                self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
                self.emit_read_cell_slot(disp, in_obj, miss);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            CacheIrInstr::LoadProtoFixedSlot {
                holder_field,
                slot_field,
                dst,
            }
            | CacheIrInstr::LoadProtoDynamicSlot {
                holder_field,
                slot_field,
                dst,
            } => {
                let Some(h_disp) = field_disp(holder_field, STUB_FIELD_WEAK_OFFSET) else {
                    return false;
                };
                let Some(s_disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                let in_obj = matches!(instr, CacheIrInstr::LoadProtoFixedSlot { .. });
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::R10, h_disp));
                self.asm.test_rr(Gpr::Rcx, Gpr::Rcx);
                self.asm.jcc(Cond::E, miss);
                self.emit_read_cell_slot(s_disp, in_obj, miss);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            CacheIrInstr::LoadDenseElement { obj, index, dst } => {
                self.emit_load_dense_element(obj, index, dst, miss);
            }
            CacheIrInstr::LoadArrayLength { obj, dst } => {
                self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
                self.asm
                    .mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, ARRAY_LENGTH_OFFSET as i32));
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::S, miss);
                self.asm.mov_ri64(Gpr::R10, INT32_TAG);
                self.asm.or_rr(Gpr::Rax, Gpr::R10);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            CacheIrInstr::LoadUndefined { dst } => {
                self.asm.mov_ri64(Gpr::Rax, UNDEFINED_BITS);
                self.asm.mov_mr(op_slot(dst), Gpr::Rax);
            }
            _ => return false,
        }
        true
    }

    fn emit_load_dense_element(&mut self, obj: u8, index: u8, dst: u8, miss: Label) {
        self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        self.asm.and_ri(Gpr::R10, -8);
        self.asm.movzx_rm8(
            Gpr::R10,
            Mem::disp(Gpr::R10, SHAPE_ELEMENTS_KIND_OFFSET as i32),
        );
        self.asm.sub32_ri(Gpr::R10, 1);
        self.asm.cmp32_ri(Gpr::R10, 5);
        self.asm.jcc(Cond::A, miss);
        self.asm.mov32_rm(Gpr::Rdx, op_slot(index));
        self.asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
        self.asm.jcc(Cond::S, miss);
        self.asm
            .mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_ELEMENTS_OFFSET as i32));
        self.asm.mov_rr(Gpr::R10, Gpr::Rcx);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::Ne, miss);
        self.asm.shl_imm(Gpr::Rcx, 16);
        self.asm.shr_imm(Gpr::Rcx, 16);
        self.asm.cmp32_rm(
            Gpr::Rdx,
            Mem::disp(Gpr::Rcx, ELEMENTS_CAPACITY_OFFSET as i32),
        );
        self.asm.jcc(Cond::Ae, miss);
        self.asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, ELEMENTS_DATA_OFFSET as i32),
        );
        self.asm.mov_ri64(Gpr::R10, HOLE_BITS);
        self.asm.cmp_rr(Gpr::Rax, Gpr::R10);
        self.asm.jcc(Cond::E, miss);
        self.asm.mov_mr(op_slot(dst), Gpr::Rax);
    }

    /// Reads an in-object or dynamic property slot from bare `RCX` into `RAX`.
    fn emit_read_cell_slot(&mut self, slot_disp: i32, in_obj: bool, miss: Label) {
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
        self.asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, slot_disp));
        if in_obj {
            self.asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32),
            );
        } else {
            self.asm
                .mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
            self.asm.mov_rr(Gpr::R11, Gpr::Rcx);
            self.asm.shr_imm(Gpr::R11, 48);
            self.asm.cmp32_ri(Gpr::R11, i32::from(OBJ_TAG_HI));
            self.asm.jcc(Cond::Ne, miss);
            self.asm.shl_imm(Gpr::Rcx, 16);
            self.asm.shr_imm(Gpr::Rcx, 16);
            self.asm.mov_rm(
                Gpr::Rax,
                Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
            );
        }
    }

    /// Calls `rt_mark_dirty_cell(owner)` if `val` holds any GC-managed cell pointer (`OBJECT_TAG`
    /// or `HEAP_STRING_TAG`), restoring `R8`.
    fn emit_write_barrier_if_object(&mut self, owner: Gpr, val: Gpr) {
        let do_wb = self.asm.new_label();
        let skip = self.asm.new_label();
        self.asm.mov_rr(Gpr::R10, val);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::E, do_wb);
        self.asm.cmp32_ri(Gpr::R10, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, skip);
        let _ = self.asm.bind(do_wb);
        self.asm.mov_rr(ARG0, owner);
        self.asm
            .mov_ri64(Gpr::R10, rt_mark_dirty_cell as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
        self.asm
            .mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
        let _ = self.asm.bind(skip);
    }

    fn emit_store_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool {
        match instr {
            CacheIrInstr::StoreFixedSlot {
                obj,
                slot_field,
                val,
            } => {
                let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.asm.mov_rm(Gpr::Rax, op_slot(val));
                emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, miss);
                self.asm
                    .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
                self.asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
                self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
                let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32);
                self.asm.mov_rm(Gpr::R10, mem);
                emit_branch_if_rc_leaf(&mut self.asm, Gpr::R10, Gpr::R11, miss);
                self.asm.mov_mr(mem, Gpr::Rax);
                self.emit_write_barrier_if_object(Gpr::Rcx, Gpr::Rax);
            }
            CacheIrInstr::StoreDynamicSlot {
                obj,
                slot_field,
                val,
            } => {
                let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.emit_store_dynamic_slot(obj, disp, val, miss);
            }
            CacheIrInstr::StoreDenseElement { obj, index, val } => {
                self.emit_store_dense_element(obj, index, val, miss);
            }
            _ => return false,
        }
        true
    }

    fn emit_store_dynamic_slot(&mut self, obj: u8, disp: i32, val: u8, miss: Label) {
        self.asm.mov_rm(Gpr::Rax, op_slot(val));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, miss);
        self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
        self.asm
            .mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
        self.asm.mov_rr(Gpr::R11, Gpr::Rcx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::Ne, miss);
        self.asm.shl_imm(Gpr::Rcx, 16);
        self.asm.shr_imm(Gpr::Rcx, 16);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
        self.asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
        self.asm.cmp32_rm(
            Gpr::Rdx,
            Mem::disp(Gpr::Rcx, SLOT_ARRAY_CAPACITY_OFFSET as i32),
        );
        self.asm.jcc(Cond::Ae, miss);
        let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32);
        self.asm.mov_rm(Gpr::R10, mem);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::R10, Gpr::R11, miss);
        self.asm.mov_mr(mem, Gpr::Rax);
        let skip_used = self.asm.new_label();
        self.asm.mov32_rr(Gpr::R10, Gpr::Rdx);
        self.asm.add32_ri(Gpr::R10, 1);
        self.asm
            .cmp32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, SLOT_ARRAY_USED_OFFSET as i32));
        self.asm.jcc(Cond::Be, skip_used);
        self.asm
            .mov32_mr(Mem::disp(Gpr::Rcx, SLOT_ARRAY_USED_OFFSET as i32), Gpr::R10);
        let _ = self.asm.bind(skip_used);
        self.emit_write_barrier_if_object(Gpr::Rcx, Gpr::Rax);
    }

    fn emit_store_dense_element(&mut self, obj: u8, index: u8, val: u8, miss: Label) {
        let check_num = self.asm.new_label();
        let kind_ok = self.asm.new_label();

        self.asm.mov_rm(Gpr::Rax, op_slot(val));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, miss);

        self.asm.mov_rm(Gpr::Rcx, op_slot(obj));
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_FLAGS_OFFSET as i32));
        self.asm.test32_ri(Gpr::R10, STORE_DENSE_FORBIDDEN_FLAGS);
        self.asm.jcc(Cond::Ne, miss);

        self.asm.mov32_rm(Gpr::Rdx, op_slot(index));
        self.asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
        self.asm.jcc(Cond::S, miss);

        // Ensure `val` fits the array's current dense `ElementsKind` without transitioning shape.
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
        self.asm.and_ri(Gpr::R10, -8);
        self.asm.movzx_rm8(
            Gpr::R10,
            Mem::disp(Gpr::R10, SHAPE_ELEMENTS_KIND_OFFSET as i32),
        );
        self.asm.sub32_ri(Gpr::R10, 1);
        self.asm.cmp32_ri(Gpr::R10, 5);
        self.asm.jcc(Cond::A, miss);
        self.asm.cmp32_ri(Gpr::R10, 4);
        self.asm.jcc(Cond::Ae, kind_ok);
        self.asm.mov_rr(Gpr::R11, Gpr::Rax);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R10, 2);
        self.asm.jcc(Cond::Ae, check_num);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, miss);
        self.asm.jmp(kind_ok);

        let _ = self.asm.bind(check_num);
        self.asm.cmp32_ri(Gpr::R11, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::E, miss);
        self.asm.sub32_ri(Gpr::R11, i32::from(NON_NUMBER_TAG_BASE));
        self.asm
            .cmp32_ri(Gpr::R11, NON_NUMBER_TAG_SPAN.cast_signed());
        self.asm.jcc(Cond::Be, miss);

        let _ = self.asm.bind(kind_ok);
        self.asm
            .mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_ELEMENTS_OFFSET as i32));
        self.asm.mov_rr(Gpr::R10, Gpr::Rcx);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::Ne, miss);
        self.asm.shl_imm(Gpr::Rcx, 16);
        self.asm.shr_imm(Gpr::Rcx, 16);
        // Check non-COW and bounds.
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, ELEMENTS_FLAGS_OFFSET as i32));
        self.asm.test32_ri(Gpr::R10, 1);
        self.asm.jcc(Cond::Ne, miss);
        self.asm.cmp32_rm(
            Gpr::Rdx,
            Mem::disp(Gpr::Rcx, ELEMENTS_CAPACITY_OFFSET as i32),
        );
        self.asm.jcc(Cond::Ae, miss);

        let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, ELEMENTS_DATA_OFFSET as i32);
        self.asm.mov_rm(Gpr::R10, mem);
        self.asm.mov_ri64(Gpr::R11, HOLE_BITS);
        self.asm.cmp_rr(Gpr::R10, Gpr::R11);
        self.asm.jcc(Cond::E, miss);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::R10, Gpr::R11, miss);
        self.asm.mov_mr(mem, Gpr::Rax);
        self.emit_write_barrier_if_object(Gpr::Rcx, Gpr::Rax);
    }
}

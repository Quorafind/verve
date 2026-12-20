//! `AArch64` machine-code emitter for `CacheIR` inline-cache stubs (JIT v2 J6-6).
//!
//! # Calling Convention (AAPCS64)
//! Every compiled stub adheres to:
//! `extern "C" fn(obj: u64 [X0], arg1: u64 [X1], stub_ptr: *const u8 [X2], arg2: u64 [X3]) -> u64 [X0]`
//! returning either the loaded `RawValue` (or `UNDEFINED_BITS` for stores) on hit, or `HOLE_BITS`
//! on miss. Leaf read-only stubs execute with zero stack frame; generic stubs maintain a standard
//! 16-byte-aligned `X29`/`X30` frame so write-barrier calls to `rt_mark_dirty_cell` unwind cleanly.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    ARRAY_LENGTH_OFFSET, ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET,
    HOLE_BITS, INOBJECT_SLOTS_OFFSET, InstanceType, NULL_BITS, OBJECT_ELEMENTS_OFFSET,
    OBJECT_FLAGS_OFFSET, OBJECT_SHAPE_OFFSET, OBJECT_SLOTS_OFFSET, SLOT_ARRAY_CAPACITY_OFFSET,
    SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET, STRING_CELL_DATA_OFFSET,
    STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, UNDEFINED_BITS,
};
use boa_masm::aarch64::{AArch64, Cond, Gpr, Mem, PairMode};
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
use super::{
    SCRATCH_ADDR, emit_box_int32, emit_branch_if_rc_leaf, emit_cmp_tag_hi, emit_ldr32_disp,
    emit_ldr64_disp, emit_ldr64_indexed_disp, emit_ldrb_disp, emit_ldrb_indexed_disp,
    emit_str32_disp, emit_str64_indexed_disp, emit_strip_tag, emit_tst32_mask,
};

/// Local stack allocation for generic `CacheIR` stubs (`144 = 9 * 16`, 16-byte aligned).
/// Layout: `[sp + 0..128]` 16 operand slots, `[sp + 128]` saved `X2` (`stub_ptr`).
const STUB_LOCAL_BYTES: u32 = 144;
const SAVED_STUB_PTR_OFFSET: i32 = 128;

#[inline]
const fn op_slot(id: u8) -> Mem {
    debug_assert!((id as usize) < MAX_STUB_OPERANDS);
    Mem::disp(Gpr::Sp, (id as i32) * 8)
}

/// `AArch64` [`IcStubBackend`] backed directly by [`Assembler<AArch64>`].
pub(crate) struct AArch64StubBackend {
    asm: Assembler<AArch64>,
}

impl IcStubBackend for AArch64StubBackend {
    fn emit_leaf_own_load(shape_disp: i32, slot_disp: i32, in_object: bool) -> Option<Vec<u8>> {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();

        // GuardToObject on X0 -> X0 = raw object CellPtr.
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);

        // GuardShape against fields[shape_field].weak (`X2 = stub_ptr`).
        emit_ldr64_disp(&mut asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
        emit_ldr64_disp(&mut asm, Gpr::X10, Gpr::X9, shape_disp);
        asm.cbz(Gpr::X10, miss);
        emit_ldr64_disp(&mut asm, Gpr::X11, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
        asm.and_imm(Gpr::X11, Gpr::X11, !7_u64);
        asm.cmp_reg(Gpr::X11, Gpr::X10);
        asm.b_cond(Cond::Ne, miss);

        // Load slot index and read fixed or dynamic slot into X0.
        emit_ldr32_disp(&mut asm, Gpr::X1, Gpr::X9, slot_disp);
        if in_object {
            emit_ldr64_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, INOBJECT_SLOTS_OFFSET);
        } else {
            emit_ldr64_disp(&mut asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
            asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
            emit_cmp_tag_hi(&mut asm, Gpr::X10, OBJ_TAG_HI);
            asm.b_cond(Cond::Ne, miss);
            emit_strip_tag(&mut asm, Gpr::X0);
            emit_ldr64_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, SLOT_ARRAY_DATA_OFFSET);
        }
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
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
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();

        // GuardToObject on X0 -> X0 = raw object CellPtr.
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);

        // GuardShape against fields[shape_field].weak.
        emit_ldr64_disp(&mut asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
        emit_ldr64_disp(&mut asm, Gpr::X10, Gpr::X9, shape_disp);
        asm.cbz(Gpr::X10, miss);
        emit_ldr64_disp(&mut asm, Gpr::X11, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
        asm.and_imm(Gpr::X11, Gpr::X11, !7_u64);
        asm.cmp_reg(Gpr::X11, Gpr::X10);
        asm.b_cond(Cond::Ne, miss);

        // GuardValidity on fields[validity_field].weak.
        emit_ldr64_disp(&mut asm, Gpr::X10, Gpr::X9, validity_disp);
        asm.cbz(Gpr::X10, miss);
        emit_ldrb_disp(
            &mut asm,
            Gpr::X11,
            Gpr::X10,
            VALIDITY_CELL_VALID_OFFSET as i32,
        );
        asm.cbz32(Gpr::X11, miss);

        // Load prototype holder and read fixed or dynamic slot directly.
        emit_ldr64_disp(&mut asm, Gpr::X0, Gpr::X9, holder_disp);
        asm.cbz(Gpr::X0, miss);
        emit_ldr32_disp(&mut asm, Gpr::X1, Gpr::X9, slot_disp);
        if in_object {
            emit_ldr64_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, INOBJECT_SLOTS_OFFSET);
        } else {
            emit_ldr64_disp(&mut asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
            asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
            emit_cmp_tag_hi(&mut asm, Gpr::X10, OBJ_TAG_HI);
            asm.b_cond(Cond::Ne, miss);
            emit_strip_tag(&mut asm, Gpr::X0);
            emit_ldr64_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, SLOT_ARRAY_DATA_OFFSET);
        }
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_array_length() -> Option<Vec<u8>> {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();

        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);

        emit_ldr64_disp(&mut asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
        asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
        emit_ldrb_disp(
            &mut asm,
            Gpr::X9,
            Gpr::X9,
            SHAPE_INSTANCE_TYPE_OFFSET as i32,
        );
        asm.cmp32_imm(Gpr::X9, u32::from(InstanceType::Array as u8));
        asm.b_cond(Cond::Ne, miss);

        emit_ldr32_disp(&mut asm, Gpr::X0, Gpr::X0, ARRAY_LENGTH_OFFSET as i32);
        asm.cmp32_imm(Gpr::X0, 0);
        asm.b_cond(Cond::Lt, miss);
        emit_box_int32(&mut asm, Gpr::X0);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_string_length() -> Option<Vec<u8>> {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();
        let ext_str = asm.new_label();

        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, HEAP_STRING_TAG_HI);
        asm.b_cond(Cond::Ne, ext_str);

        // Nursery/Perm `StringCell` (`HEAP_STRING_TAG`): `u32` len at `+8`.
        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldr32_disp(&mut asm, Gpr::X0, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_imm(Gpr::X0, 0);
        asm.b_cond(Cond::Lt, miss);
        emit_box_int32(&mut asm, Gpr::X0);
        asm.ret();

        // External `JsString` (`STRING_TAG`): `usize` len at `+40`.
        asm.bind(ext_str).ok()?;
        emit_cmp_tag_hi(&mut asm, Gpr::X9, STRING_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldr64_disp(&mut asm, Gpr::X0, Gpr::X0, JS_STRING_LEN_OFFSET as i32);
        asm.mov_imm64(Gpr::X10, i32::MAX as u64);
        asm.cmp_reg(Gpr::X0, Gpr::X10);
        asm.b_cond(Cond::Hi, miss);
        emit_box_int32(&mut asm, Gpr::X0);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_string_char(char_table_ptr: usize) -> Option<Vec<u8>> {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();
        let ext_str = asm.new_label();
        let lookup = asm.new_label();

        // GuardIsInt32 (>= 0) on X1; zero-extend low 32 bits of X1 to 64-bit index.
        asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, INT32_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        asm.mov32_rr(Gpr::X1, Gpr::X1);
        asm.cmp32_imm(Gpr::X1, 0);
        asm.b_cond(Cond::Lt, miss);

        // Dispatch receiver on `HEAP_STRING_TAG` vs `STRING_TAG`.
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, HEAP_STRING_TAG_HI);
        asm.b_cond(Cond::Ne, ext_str);

        // Latin-1 `StringCell` (`HEAP_STRING_TAG`).
        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldr32_disp(&mut asm, Gpr::X10, Gpr::X0, STRING_CELL_FLAGS_OFFSET as i32);
        emit_tst32_mask(&mut asm, Gpr::X10, STRING_CELL_FLAG_UTF16);
        asm.b_cond(Cond::Ne, miss);
        emit_ldr32_disp(&mut asm, Gpr::X10, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_reg(Gpr::X1, Gpr::X10);
        asm.b_cond(Cond::HS, miss);
        emit_ldrb_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, STRING_CELL_DATA_OFFSET);
        asm.b(lookup);

        // Inline Latin-1 `SequenceString` (`STRING_TAG` with `kind == Latin1Sequence`).
        asm.bind(ext_str).ok()?;
        emit_cmp_tag_hi(&mut asm, Gpr::X9, STRING_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldrb_disp(&mut asm, Gpr::X10, Gpr::X0, JS_STRING_KIND_OFFSET as i32);
        asm.cmp32_imm(Gpr::X10, u32::from(JS_STRING_KIND_LATIN1_SEQ));
        asm.b_cond(Cond::Ne, miss);
        emit_ldr64_disp(&mut asm, Gpr::X10, Gpr::X0, JS_STRING_LEN_OFFSET as i32);
        asm.cmp_reg(Gpr::X1, Gpr::X10);
        asm.b_cond(Cond::HS, miss);
        emit_ldrb_indexed_disp(
            &mut asm,
            Gpr::X0,
            Gpr::X0,
            Gpr::X1,
            JS_STRING_SEQ_DATA_OFFSET,
        );

        // Return immortal `PermSpace` 1-byte Latin-1 `StringCell` (`HEAP_STRING_TAG`) from table.
        asm.bind(lookup).ok()?;
        asm.mov_imm64(Gpr::X10, char_table_ptr as u64);
        asm.ldr(Gpr::X0, Mem::indexed(Gpr::X10, Gpr::X0, true));
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn emit_leaf_dense_load() -> Option<Vec<u8>> {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();

        // GuardToObject on X0, GuardIsInt32 (>= 0) on X1.
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, INT32_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        asm.mov32_rr(Gpr::X1, Gpr::X1);
        asm.cmp32_imm(Gpr::X1, 0);
        asm.b_cond(Cond::Lt, miss);

        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldr64_disp(&mut asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
        asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
        emit_ldrb_disp(
            &mut asm,
            Gpr::X10,
            Gpr::X9,
            SHAPE_INSTANCE_TYPE_OFFSET as i32,
        );
        asm.cmp32_imm(Gpr::X10, u32::from(InstanceType::Array as u8));
        asm.b_cond(Cond::Ne, miss);
        emit_ldrb_disp(
            &mut asm,
            Gpr::X10,
            Gpr::X9,
            SHAPE_ELEMENTS_KIND_OFFSET as i32,
        );
        asm.sub32_imm(Gpr::X10, Gpr::X10, 1);
        asm.cmp32_imm(Gpr::X10, 5);
        asm.b_cond(Cond::Hi, miss);

        emit_ldr64_disp(&mut asm, Gpr::X0, Gpr::X0, OBJECT_ELEMENTS_OFFSET as i32);
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut asm, Gpr::X0);
        emit_ldr32_disp(&mut asm, Gpr::X10, Gpr::X0, ELEMENTS_CAPACITY_OFFSET as i32);
        asm.cmp32_reg(Gpr::X1, Gpr::X10);
        asm.b_cond(Cond::HS, miss);

        emit_ldr64_indexed_disp(&mut asm, Gpr::X0, Gpr::X0, Gpr::X1, ELEMENTS_DATA_OFFSET);
        asm.mov_imm64(Gpr::X10, HOLE_BITS);
        asm.cmp_reg(Gpr::X0, Gpr::X10);
        asm.b_cond(Cond::Eq, miss);
        asm.ret();

        asm.bind(miss).ok()?;
        asm.mov_imm64(Gpr::X0, HOLE_BITS);
        asm.ret();
        asm.finish().ok()
    }

    fn new_generic(inputs: u16) -> (Self, Label) {
        let mut asm = Assembler::<AArch64>::new();
        let miss = asm.new_label();
        asm.stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        asm.mov_rr(Gpr::X29, Gpr::Sp);
        asm.sub_imm(Gpr::Sp, Gpr::Sp, STUB_LOCAL_BYTES);
        asm.str(Gpr::X2, Mem::disp(Gpr::Sp, SAVED_STUB_PTR_OFFSET));
        asm.str(Gpr::X0, op_slot(0));
        if inputs >= 2 {
            asm.str(Gpr::X1, op_slot(1));
        }
        if inputs >= 3 {
            asm.str(Gpr::X3, op_slot(2));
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
                self.asm.ldr(Gpr::X0, op_slot(val));
                self.emit_generic_epilogue();
                true
            }
            CacheIrInstr::ReturnUndefined {} | CacheIrInstr::ReturnUnit {} => {
                self.asm.mov_imm64(Gpr::X0, UNDEFINED_BITS);
                self.emit_generic_epilogue();
                true
            }
            _ => false,
        }
    }

    fn finish_generic(mut self, miss: Label) -> Option<Vec<u8>> {
        self.asm.bind(miss).ok()?;
        self.asm.mov_imm64(Gpr::X0, HOLE_BITS);
        self.emit_generic_epilogue();
        self.asm.finish().ok()
    }
}

impl AArch64StubBackend {
    fn emit_generic_epilogue(&mut self) {
        self.asm.add_imm(Gpr::Sp, Gpr::Sp, STUB_LOCAL_BYTES);
        self.asm
            .ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        self.asm.ret();
    }

    fn emit_guard_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool {
        match instr {
            CacheIrInstr::GuardToObject { src, dst } => {
                self.asm.ldr(Gpr::X0, op_slot(src));
                self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
                emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
                self.asm.b_cond(Cond::Ne, miss);
                emit_strip_tag(&mut self.asm, Gpr::X0);
                self.asm.str(Gpr::X0, op_slot(dst));
            }
            CacheIrInstr::GuardIsInt32 { src, dst } => {
                self.asm.ldr(Gpr::X0, op_slot(src));
                self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
                emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
                self.asm.b_cond(Cond::Ne, miss);
                self.asm.str(Gpr::X0, op_slot(dst));
            }
            CacheIrInstr::GuardIsNullOrUndefined { src } => {
                self.asm.ldr(Gpr::X0, op_slot(src));
                self.asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
                self.asm.mov_imm64(Gpr::X9, NULL_BITS);
                self.asm.cmp_reg(Gpr::X0, Gpr::X9);
                self.asm.b_cond(Cond::Ne, miss);
            }
            CacheIrInstr::GuardValidity { validity_field } => {
                let Some(disp) = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET) else {
                    return false;
                };
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X9, disp);
                self.asm.cbz(Gpr::X0, miss);
                emit_ldrb_disp(
                    &mut self.asm,
                    Gpr::X0,
                    Gpr::X0,
                    VALIDITY_CELL_VALID_OFFSET as i32,
                );
                self.asm.cbz32(Gpr::X0, miss);
            }
            CacheIrInstr::GuardShape { obj, shape_field } => {
                let Some(disp) = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET) else {
                    return false;
                };
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr64_disp(&mut self.asm, Gpr::X10, Gpr::X9, disp);
                self.asm.cbz(Gpr::X10, miss);
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
                self.asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
                self.asm.cmp_reg(Gpr::X0, Gpr::X10);
                self.asm.b_cond(Cond::Ne, miss);
            }
            CacheIrInstr::GuardInstanceType { obj, kind_field } => {
                let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
                self.asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
                emit_ldrb_disp(
                    &mut self.asm,
                    Gpr::X0,
                    Gpr::X0,
                    SHAPE_INSTANCE_TYPE_OFFSET as i32,
                );
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr32_disp(&mut self.asm, Gpr::X10, Gpr::X9, disp);
                self.asm.cmp32_reg(Gpr::X0, Gpr::X10);
                self.asm.b_cond(Cond::Ne, miss);
            }
            CacheIrInstr::GuardIsArray { obj } => {
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
                self.asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
                emit_ldrb_disp(
                    &mut self.asm,
                    Gpr::X0,
                    Gpr::X0,
                    SHAPE_INSTANCE_TYPE_OFFSET as i32,
                );
                self.asm
                    .cmp32_imm(Gpr::X0, u32::from(InstanceType::Array as u8));
                self.asm.b_cond(Cond::Ne, miss);
            }
            CacheIrInstr::GuardElementsKind { obj, kind_field } => {
                let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                    return false;
                };
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
                self.asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
                emit_ldrb_disp(
                    &mut self.asm,
                    Gpr::X0,
                    Gpr::X0,
                    SHAPE_ELEMENTS_KIND_OFFSET as i32,
                );
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr32_disp(&mut self.asm, Gpr::X10, Gpr::X9, disp);
                self.asm.cmp32_reg(Gpr::X0, Gpr::X10);
                self.asm.b_cond(Cond::Ne, miss);
            }
            CacheIrInstr::GuardNotPrototypeOrWatched { obj } => {
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr32_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_FLAGS_OFFSET as i32);
                emit_tst32_mask(&mut self.asm, Gpr::X0, PROTO_OR_WATCHED_MASK);
                self.asm.b_cond(Cond::Ne, miss);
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
                self.asm.ldr(Gpr::X0, op_slot(obj));
                self.emit_read_cell_slot(disp, in_obj, miss);
                self.asm.str(Gpr::X0, op_slot(dst));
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
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X9, h_disp);
                self.asm.cbz(Gpr::X0, miss);
                self.emit_read_cell_slot(s_disp, in_obj, miss);
                self.asm.str(Gpr::X0, op_slot(dst));
            }
            CacheIrInstr::LoadDenseElement { obj, index, dst } => {
                self.emit_load_dense_element(obj, index, dst, miss);
            }
            CacheIrInstr::LoadArrayLength { obj, dst } => {
                self.asm.ldr(Gpr::X0, op_slot(obj));
                emit_ldr32_disp(&mut self.asm, Gpr::X0, Gpr::X0, ARRAY_LENGTH_OFFSET as i32);
                self.asm.cmp32_imm(Gpr::X0, 0);
                self.asm.b_cond(Cond::Lt, miss);
                emit_box_int32(&mut self.asm, Gpr::X0);
                self.asm.str(Gpr::X0, op_slot(dst));
            }
            CacheIrInstr::LoadUndefined { dst } => {
                self.asm.mov_imm64(Gpr::X0, UNDEFINED_BITS);
                self.asm.str(Gpr::X0, op_slot(dst));
            }
            _ => return false,
        }
        true
    }

    fn emit_load_dense_element(&mut self, obj: u8, index: u8, dst: u8, miss: Label) {
        self.asm.ldr(Gpr::X0, op_slot(obj));
        emit_ldr64_disp(&mut self.asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
        self.asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X9,
            SHAPE_ELEMENTS_KIND_OFFSET as i32,
        );
        self.asm.sub32_imm(Gpr::X9, Gpr::X9, 1);
        self.asm.cmp32_imm(Gpr::X9, 5);
        self.asm.b_cond(Cond::Hi, miss);
        self.asm.ldr32(Gpr::X1, op_slot(index));
        self.asm.cmp32_imm(Gpr::X1, 0);
        self.asm.b_cond(Cond::Lt, miss);

        emit_ldr64_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X0,
            OBJECT_ELEMENTS_OFFSET as i32,
        );
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut self.asm, Gpr::X0);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            ELEMENTS_CAPACITY_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X1, Gpr::X9);
        self.asm.b_cond(Cond::HS, miss);

        emit_ldr64_indexed_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X0,
            Gpr::X1,
            ELEMENTS_DATA_OFFSET,
        );
        self.asm.mov_imm64(Gpr::X10, HOLE_BITS);
        self.asm.cmp_reg(Gpr::X0, Gpr::X10);
        self.asm.b_cond(Cond::Eq, miss);
        self.asm.str(Gpr::X0, op_slot(dst));
    }

    /// Reads an in-object or dynamic property slot from bare `X0` into `X0` (`X2 = stub_ptr`).
    fn emit_read_cell_slot(&mut self, slot_disp: i32, in_obj: bool, miss: Label) {
        emit_ldr64_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X2,
            STUB_FIELDS_PTR_OFFSET as i32,
        );
        emit_ldr32_disp(&mut self.asm, Gpr::X1, Gpr::X9, slot_disp);
        if in_obj {
            emit_ldr64_indexed_disp(
                &mut self.asm,
                Gpr::X0,
                Gpr::X0,
                Gpr::X1,
                INOBJECT_SLOTS_OFFSET,
            );
        } else {
            emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
            self.asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
            emit_cmp_tag_hi(&mut self.asm, Gpr::X10, OBJ_TAG_HI);
            self.asm.b_cond(Cond::Ne, miss);
            emit_strip_tag(&mut self.asm, Gpr::X0);
            emit_ldr64_indexed_disp(
                &mut self.asm,
                Gpr::X0,
                Gpr::X0,
                Gpr::X1,
                SLOT_ARRAY_DATA_OFFSET,
            );
        }
    }

    /// Calls `rt_mark_dirty_cell(owner)` if `val` holds any GC-managed cell pointer (`OBJECT_TAG`
    /// or `HEAP_STRING_TAG`), then restores `X2` (`stub_ptr`) from the stub stack frame.
    fn emit_write_barrier_if_object(&mut self, owner: Gpr, val: Gpr) {
        let do_wb = self.asm.new_label();
        let skip = self.asm.new_label();
        self.asm.lsr_imm(Gpr::X9, val, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Eq, do_wb);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, skip);

        let _ = self.asm.bind(do_wb);
        self.asm.mov_rr(Gpr::X0, owner);
        self.asm.mov_imm64(
            SCRATCH_ADDR,
            rt_mark_dirty_cell as *const () as usize as u64,
        );
        self.asm.blr(SCRATCH_ADDR);
        self.asm
            .ldr(Gpr::X2, Mem::disp(Gpr::Sp, SAVED_STUB_PTR_OFFSET));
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
                self.asm.ldr(Gpr::X0, op_slot(val));
                emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, miss);
                emit_ldr64_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X2,
                    STUB_FIELDS_PTR_OFFSET as i32,
                );
                emit_ldr32_disp(&mut self.asm, Gpr::X3, Gpr::X9, disp);
                self.asm.ldr(Gpr::X1, op_slot(obj));
                emit_ldr64_indexed_disp(
                    &mut self.asm,
                    Gpr::X9,
                    Gpr::X1,
                    Gpr::X3,
                    INOBJECT_SLOTS_OFFSET,
                );
                emit_branch_if_rc_leaf(&mut self.asm, Gpr::X9, Gpr::X10, miss);
                emit_str64_indexed_disp(
                    &mut self.asm,
                    Gpr::X0,
                    Gpr::X1,
                    Gpr::X3,
                    INOBJECT_SLOTS_OFFSET,
                );
                self.emit_write_barrier_if_object(Gpr::X1, Gpr::X0);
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
        let skip_used = self.asm.new_label();
        self.asm.ldr(Gpr::X0, op_slot(val));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, miss);

        self.asm.ldr(Gpr::X1, op_slot(obj));
        emit_ldr64_disp(&mut self.asm, Gpr::X1, Gpr::X1, OBJECT_SLOTS_OFFSET as i32);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut self.asm, Gpr::X1);

        emit_ldr64_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X2,
            STUB_FIELDS_PTR_OFFSET as i32,
        );
        emit_ldr32_disp(&mut self.asm, Gpr::X3, Gpr::X9, disp);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            SLOT_ARRAY_CAPACITY_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X3, Gpr::X9);
        self.asm.b_cond(Cond::HS, miss);

        emit_ldr64_indexed_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            Gpr::X3,
            SLOT_ARRAY_DATA_OFFSET,
        );
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X9, Gpr::X10, miss);
        emit_str64_indexed_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X1,
            Gpr::X3,
            SLOT_ARRAY_DATA_OFFSET,
        );

        self.asm.add32_imm(Gpr::X9, Gpr::X3, 1);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            SLOT_ARRAY_USED_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X9, Gpr::X10);
        self.asm.b_cond(Cond::Ls, skip_used);
        emit_str32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            SLOT_ARRAY_USED_OFFSET as i32,
        );
        let _ = self.asm.bind(skip_used);
        self.emit_write_barrier_if_object(Gpr::X1, Gpr::X0);
    }

    fn emit_store_dense_element(&mut self, obj: u8, index: u8, val: u8, miss: Label) {
        let check_num = self.asm.new_label();
        let kind_ok = self.asm.new_label();

        self.asm.ldr(Gpr::X0, op_slot(val));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, miss);

        self.asm.ldr(Gpr::X1, op_slot(obj));
        emit_ldr32_disp(&mut self.asm, Gpr::X9, Gpr::X1, OBJECT_FLAGS_OFFSET as i32);
        emit_tst32_mask(&mut self.asm, Gpr::X9, STORE_DENSE_FORBIDDEN_FLAGS);
        self.asm.b_cond(Cond::Ne, miss);

        self.asm.ldr32(Gpr::X3, op_slot(index));
        self.asm.cmp32_imm(Gpr::X3, 0);
        self.asm.b_cond(Cond::Lt, miss);

        // Ensure `val` fits the array's current dense `ElementsKind` without transitioning shape.
        emit_ldr64_disp(&mut self.asm, Gpr::X9, Gpr::X1, OBJECT_SHAPE_OFFSET as i32);
        self.asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X9,
            SHAPE_ELEMENTS_KIND_OFFSET as i32,
        );
        self.asm.sub32_imm(Gpr::X9, Gpr::X9, 1);
        self.asm.cmp32_imm(Gpr::X9, 5);
        self.asm.b_cond(Cond::Hi, miss);
        self.asm.cmp32_imm(Gpr::X9, 4);
        self.asm.b_cond(Cond::HS, kind_ok);
        self.asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
        self.asm.cmp32_imm(Gpr::X9, 2);
        self.asm.b_cond(Cond::HS, check_num);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.b(kind_ok);

        let _ = self.asm.bind(check_num);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Eq, miss);
        self.asm.movz32(SCRATCH_ADDR, NON_NUMBER_TAG_BASE, 0);
        self.asm.sub32_reg(Gpr::X10, Gpr::X10, SCRATCH_ADDR);
        self.asm.cmp32_imm(Gpr::X10, NON_NUMBER_TAG_SPAN);
        self.asm.b_cond(Cond::Ls, miss);

        let _ = self.asm.bind(kind_ok);
        emit_ldr64_disp(
            &mut self.asm,
            Gpr::X1,
            Gpr::X1,
            OBJECT_ELEMENTS_OFFSET as i32,
        );
        self.asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(&mut self.asm, Gpr::X1);

        // Check non-COW and bounds.
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            ELEMENTS_FLAGS_OFFSET as i32,
        );
        self.asm.tst32_imm(Gpr::X9, 1);
        self.asm.b_cond(Cond::Ne, miss);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            ELEMENTS_CAPACITY_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X3, Gpr::X9);
        self.asm.b_cond(Cond::HS, miss);

        emit_ldr64_indexed_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X1,
            Gpr::X3,
            ELEMENTS_DATA_OFFSET,
        );
        self.asm.mov_imm64(Gpr::X10, HOLE_BITS);
        self.asm.cmp_reg(Gpr::X9, Gpr::X10);
        self.asm.b_cond(Cond::Eq, miss);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X9, Gpr::X10, miss);
        emit_str64_indexed_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X1,
            Gpr::X3,
            ELEMENTS_DATA_OFFSET,
        );
        self.emit_write_barrier_if_object(Gpr::X1, Gpr::X0);
    }
}

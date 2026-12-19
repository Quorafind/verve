//! Shared `AArch64` machine-code compiler and cache for `CacheIR` inline-cache stubs (J6-6).
//!
//! # Calling Convention (AAPCS64)
//! Every compiled stub adheres to:
//! `extern "C" fn(obj: u64 [X0], arg1: u64 [X1], stub_ptr: *const u8 [X2], arg2: u64 [X3]) -> u64 [X0]`
//! returning either the loaded `RawValue` (or `UNDEFINED_BITS` for stores) on hit, or `HOLE_BITS`
//! on miss. Leaf read-only stubs execute with zero stack frame; generic stubs maintain a standard
//! 16-byte-aligned `X29`/`X30` frame so write-barrier calls to `rt_mark_dirty_cell` unwind cleanly.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(target_arch = "aarch64")]
use std::rc::Rc;

use boa_jit_abi::{
    ARRAY_LENGTH_OFFSET, ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET,
    HEAP_STRING_TAG, HOLE_BITS, INOBJECT_SLOTS_OFFSET, InstanceType, NULL_BITS,
    OBJECT_ELEMENTS_OFFSET, OBJECT_FLAGS_OFFSET, OBJECT_SHAPE_OFFSET, OBJECT_SLOTS_OFFSET,
    OBJECT_TAG, ObjectFlags, SLOT_ARRAY_CAPACITY_OFFSET, SLOT_ARRAY_DATA_OFFSET,
    SLOT_ARRAY_USED_OFFSET, STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16,
    STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, STRING_TAG, UNDEFINED_BITS,
};
use boa_masm::Label;
use boa_masm::aarch64::{Cond, Gpr, Mem, PairMode};
#[cfg(target_arch = "aarch64")]
use boa_masm::exec::{ExecRegion, LiveCode};
use boa_masm::macro_asm::{AArch64MacroAssembler, MacroAssembler};
use boa_string::{
    JS_STRING_KIND_LATIN1_SEQ, JS_STRING_KIND_OFFSET, JS_STRING_LEN_OFFSET,
    JS_STRING_SEQ_DATA_OFFSET,
};
#[cfg(target_arch = "aarch64")]
use rustc_hash::FxHashMap;

use crate::object::prototype::VALIDITY_CELL_VALID_OFFSET;
use crate::object::shape::v2::{SHAPE_ELEMENTS_KIND_OFFSET, SHAPE_INSTANCE_TYPE_OFFSET};
use crate::vm::cache_ir::{
    CacheIrDecoder, CacheIrInstr, CacheIrStub, FastStub, MAX_STUB_OPERANDS,
    STUB_FIELD_SCALAR_OFFSET, STUB_FIELD_STRIDE, STUB_FIELD_WEAK_OFFSET, STUB_FIELDS_PTR_OFFSET,
};

use super::super::runtime::rt_mark_dirty_cell;
use super::{
    INT32_HI, SCRATCH_ADDR, emit_box_int32, emit_branch_if_rc_leaf, emit_cmp_tag_hi,
    emit_ldr32_disp, emit_ldr64_disp, emit_ldr64_indexed_disp, emit_ldrb_disp,
    emit_ldrb_indexed_disp, emit_str32_disp, emit_str64_indexed_disp, emit_strip_tag,
    emit_tst32_mask,
};

#[cfg(target_arch = "aarch64")]
const MAX_CACHED_STUBS: usize = 512;

/// Local stack allocation for generic `CacheIR` stubs (`144 = 9 * 16`, 16-byte aligned).
/// Layout: `[sp + 0..128]` 16 operand slots, `[sp + 128]` saved `X2` (`stub_ptr`).
const STUB_LOCAL_BYTES: u32 = 144;
const SAVED_STUB_PTR_OFFSET: i32 = 128;

const OBJ_TAG_HI: u16 = (OBJECT_TAG >> 48) as u16;
const HEAP_STRING_TAG_HI: u16 = (HEAP_STRING_TAG >> 48) as u16;
const STRING_TAG_HI: u16 = (STRING_TAG >> 48) as u16;
const NON_NUMBER_TAG_BASE: u16 = 0x7FFA;
const NON_NUMBER_TAG_SPAN: u32 = 5;
const PROTO_OR_WATCHED_MASK: u32 = ObjectFlags::IS_PROTOTYPE.bits() | ObjectFlags::WATCHED.bits();
const STORE_DENSE_FORBIDDEN_FLAGS: u32 = ObjectFlags::NOT_EXTENSIBLE.bits() | PROTO_OR_WATCHED_MASK;

#[inline]
const fn op_slot(id: u8) -> Mem {
    debug_assert!((id as usize) < MAX_STUB_OPERANDS);
    Mem::disp(Gpr::Sp, (id as i32) * 8)
}

#[inline]
fn field_disp(field_idx: u16, extra: usize) -> Option<i32> {
    let off = usize::from(field_idx)
        .checked_mul(STUB_FIELD_STRIDE)?
        .checked_add(extra)?;
    i32::try_from(off).ok()
}

/// Per-`BaselineEngine` cache of compiled shared `AArch64` `CacheIR` native stubs.
#[cfg(target_arch = "aarch64")]
#[derive(Debug)]
pub(crate) struct IcStubCache {
    live: Rc<LiveCode>,
    entries: FxHashMap<(u8, Box<[u8]>), ExecRegion>,
}

#[cfg(target_arch = "aarch64")]
impl IcStubCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            live: Rc::new(LiveCode::unlimited()),
            entries: FxHashMap::default(),
        }
    }

    /// Returns a shared compiled native entry pointer for `stub`, or `0` if unsupported.
    pub(crate) fn get_or_compile(&mut self, stub: &CacheIrStub, char_table_ptr: usize) -> usize {
        let key = (stub.kind as u8, stub.ops.clone());
        if let Some(region) = self.entries.get(&key) {
            return region.as_ptr() as usize;
        }
        if self.entries.len() >= MAX_CACHED_STUBS {
            return 0;
        }
        let Some(bytes) = compile_stub_bytes(stub, char_table_ptr) else {
            return 0;
        };
        let Ok(region) = ExecRegion::new(&bytes, &self.live, None) else {
            return 0;
        };
        let entry = region.as_ptr() as usize;
        self.entries.insert(key, region);
        entry
    }
}

/// Compiles a `CacheIrStub` into raw `AArch64` machine code bytes (shared by runtime cache and
/// offline disassembly verification tests).
pub(crate) fn compile_stub_bytes(stub: &CacheIrStub, char_table_ptr: usize) -> Option<Vec<u8>> {
    if let Some(fast_bytes) = try_compile_leaf_fast_stub(stub, char_table_ptr) {
        return Some(fast_bytes);
    }
    compile_generic_stub(stub)
}

/// Emits zero-stack-frame pure-register leaf stubs for the hottest read-only `CacheIR` patterns.
fn try_compile_leaf_fast_stub(stub: &CacheIrStub, char_table_ptr: usize) -> Option<Vec<u8>> {
    let mut dec = CacheIrDecoder::new(&stub.ops);
    let mut instrs = [CacheIrInstr::ReturnUndefined {}; 8];
    let mut len = 0usize;
    while let Ok(Some(ins)) = dec.next_instr() {
        if len >= instrs.len() {
            return None;
        }
        instrs[len] = ins;
        len += 1;
    }

    match stub.fast {
        FastStub::OwnFixedLoad { shape_field, .. } => {
            if let CacheIrInstr::LoadFixedSlot { slot_field, .. } = instrs[2] {
                return emit_leaf_own_load(shape_field, slot_field, true);
            }
        }
        FastStub::OwnDynamicLoad { shape_field, .. } => {
            if let CacheIrInstr::LoadDynamicSlot { slot_field, .. } = instrs[2] {
                return emit_leaf_own_load(shape_field, slot_field, false);
            }
        }
        FastStub::ProtoLoad {
            shape_field,
            validity_field,
            holder_field,
            in_object,
            ..
        } => {
            let (CacheIrInstr::LoadProtoFixedSlot { slot_field, .. }
            | CacheIrInstr::LoadProtoDynamicSlot { slot_field, .. }) = instrs[3]
            else {
                return None;
            };
            return emit_leaf_proto_load(
                shape_field,
                validity_field,
                holder_field,
                slot_field,
                in_object,
            );
        }
        FastStub::ArrayLength => return emit_leaf_array_length(),
        FastStub::StringLength => return emit_leaf_string_length(),
        FastStub::StringChar => return emit_leaf_string_char(char_table_ptr),
        FastStub::DenseElementLoad => return emit_leaf_dense_load(),
        _ => {}
    }
    None
}

fn emit_leaf_own_load(shape_field: u16, slot_field: u16, in_object: bool) -> Option<Vec<u8>> {
    let shape_disp = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET)?;
    let slot_disp = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET)?;
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on X0 -> X0 = raw object CellPtr.
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);

    // GuardShape against fields[shape_field].weak (`X2 = stub_ptr`).
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
    emit_ldr64_disp(asm, Gpr::X10, Gpr::X9, shape_disp);
    asm.cbz(Gpr::X10, miss);
    emit_ldr64_disp(asm, Gpr::X11, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X11, Gpr::X11, !7_u64);
    asm.cmp_reg(Gpr::X11, Gpr::X10);
    asm.b_cond(Cond::Ne, miss);

    // Load slot index and read fixed or dynamic slot into X0.
    emit_ldr32_disp(asm, Gpr::X1, Gpr::X9, slot_disp);
    if in_object {
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, INOBJECT_SLOTS_OFFSET);
    } else {
        emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
        asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(asm, Gpr::X0);
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, SLOT_ARRAY_DATA_OFFSET);
    }
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_proto_load(
    shape_field: u16,
    validity_field: u16,
    holder_field: u16,
    slot_field: u16,
    in_object: bool,
) -> Option<Vec<u8>> {
    let shape_disp = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET)?;
    let validity_disp = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET)?;
    let holder_disp = field_disp(holder_field, STUB_FIELD_WEAK_OFFSET)?;
    let slot_disp = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET)?;
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on X0 -> X0 = raw object CellPtr.
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);

    // GuardShape against fields[shape_field].weak.
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
    emit_ldr64_disp(asm, Gpr::X10, Gpr::X9, shape_disp);
    asm.cbz(Gpr::X10, miss);
    emit_ldr64_disp(asm, Gpr::X11, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X11, Gpr::X11, !7_u64);
    asm.cmp_reg(Gpr::X11, Gpr::X10);
    asm.b_cond(Cond::Ne, miss);

    // GuardValidity on fields[validity_field].weak.
    emit_ldr64_disp(asm, Gpr::X10, Gpr::X9, validity_disp);
    asm.cbz(Gpr::X10, miss);
    emit_ldrb_disp(asm, Gpr::X11, Gpr::X10, VALIDITY_CELL_VALID_OFFSET as i32);
    asm.cbz32(Gpr::X11, miss);

    // Load prototype holder and read fixed or dynamic slot directly.
    emit_ldr64_disp(asm, Gpr::X0, Gpr::X9, holder_disp);
    asm.cbz(Gpr::X0, miss);
    emit_ldr32_disp(asm, Gpr::X1, Gpr::X9, slot_disp);
    if in_object {
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, INOBJECT_SLOTS_OFFSET);
    } else {
        emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
        asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(asm, Gpr::X0);
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, SLOT_ARRAY_DATA_OFFSET);
    }
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_array_length() -> Option<Vec<u8>> {
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);

    emit_ldr64_disp(asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
    emit_ldrb_disp(asm, Gpr::X9, Gpr::X9, SHAPE_INSTANCE_TYPE_OFFSET as i32);
    asm.cmp32_imm(Gpr::X9, u32::from(InstanceType::Array as u8));
    asm.b_cond(Cond::Ne, miss);

    emit_ldr32_disp(asm, Gpr::X0, Gpr::X0, ARRAY_LENGTH_OFFSET as i32);
    asm.cmp32_imm(Gpr::X0, 0);
    asm.b_cond(Cond::Lt, miss);
    emit_box_int32(asm, Gpr::X0);
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_string_length() -> Option<Vec<u8>> {
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();
    let ext_str = masm.new_label();

    let asm = masm.asm_mut();
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_TAG_HI);
    asm.b_cond(Cond::Ne, ext_str);

    // Nursery/Perm `StringCell` (`HEAP_STRING_TAG`): `u32` len at `+8`.
    emit_strip_tag(asm, Gpr::X0);
    emit_ldr32_disp(asm, Gpr::X0, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
    asm.cmp32_imm(Gpr::X0, 0);
    asm.b_cond(Cond::Lt, miss);
    emit_box_int32(asm, Gpr::X0);
    asm.ret();

    // External `JsString` (`STRING_TAG`): `usize` len at `+40`.
    masm.bind(ext_str).ok()?;
    let asm = masm.asm_mut();
    emit_cmp_tag_hi(asm, Gpr::X9, STRING_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);
    emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, JS_STRING_LEN_OFFSET as i32);
    asm.mov_imm64(Gpr::X10, i32::MAX as u64);
    asm.cmp_reg(Gpr::X0, Gpr::X10);
    asm.b_cond(Cond::Hi, miss);
    emit_box_int32(asm, Gpr::X0);
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_string_char(char_table_ptr: usize) -> Option<Vec<u8>> {
    if char_table_ptr == 0 {
        return None;
    }
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();
    let ext_str = masm.new_label();
    let lookup = masm.new_label();

    let asm = masm.asm_mut();
    // GuardIsInt32 (>= 0) on X1; zero-extend low 32 bits of X1 to 64-bit index.
    asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
    asm.b_cond(Cond::Ne, miss);
    asm.mov32_rr(Gpr::X1, Gpr::X1);
    asm.cmp32_imm(Gpr::X1, 0);
    asm.b_cond(Cond::Lt, miss);

    // Dispatch receiver on `HEAP_STRING_TAG` vs `STRING_TAG`.
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_TAG_HI);
    asm.b_cond(Cond::Ne, ext_str);

    // Latin-1 `StringCell` (`HEAP_STRING_TAG`).
    emit_strip_tag(asm, Gpr::X0);
    emit_ldr32_disp(asm, Gpr::X10, Gpr::X0, STRING_CELL_FLAGS_OFFSET as i32);
    emit_tst32_mask(asm, Gpr::X10, STRING_CELL_FLAG_UTF16);
    asm.b_cond(Cond::Ne, miss);
    emit_ldr32_disp(asm, Gpr::X10, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
    asm.cmp32_reg(Gpr::X1, Gpr::X10);
    asm.b_cond(Cond::HS, miss);
    emit_ldrb_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, STRING_CELL_DATA_OFFSET);
    asm.b(lookup);

    // Inline Latin-1 `SequenceString` (`STRING_TAG` with `kind == Latin1Sequence`).
    masm.bind(ext_str).ok()?;
    let asm = masm.asm_mut();
    emit_cmp_tag_hi(asm, Gpr::X9, STRING_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);
    emit_ldrb_disp(asm, Gpr::X10, Gpr::X0, JS_STRING_KIND_OFFSET as i32);
    asm.cmp32_imm(Gpr::X10, u32::from(JS_STRING_KIND_LATIN1_SEQ));
    asm.b_cond(Cond::Ne, miss);
    emit_ldr64_disp(asm, Gpr::X10, Gpr::X0, JS_STRING_LEN_OFFSET as i32);
    asm.cmp_reg(Gpr::X1, Gpr::X10);
    asm.b_cond(Cond::HS, miss);
    emit_ldrb_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, JS_STRING_SEQ_DATA_OFFSET);

    // Return immortal `PermSpace` 1-byte Latin-1 `StringCell` (`HEAP_STRING_TAG`) from table.
    masm.bind(lookup).ok()?;
    let asm = masm.asm_mut();
    asm.mov_imm64(Gpr::X10, char_table_ptr as u64);
    asm.ldr(Gpr::X0, Mem::indexed(Gpr::X10, Gpr::X0, true));
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_dense_load() -> Option<Vec<u8>> {
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on X0, GuardIsInt32 (>= 0) on X1.
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
    asm.b_cond(Cond::Ne, miss);
    asm.mov32_rr(Gpr::X1, Gpr::X1);
    asm.cmp32_imm(Gpr::X1, 0);
    asm.b_cond(Cond::Lt, miss);

    emit_strip_tag(asm, Gpr::X0);
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
    emit_ldrb_disp(asm, Gpr::X10, Gpr::X9, SHAPE_INSTANCE_TYPE_OFFSET as i32);
    asm.cmp32_imm(Gpr::X10, u32::from(InstanceType::Array as u8));
    asm.b_cond(Cond::Ne, miss);
    emit_ldrb_disp(asm, Gpr::X10, Gpr::X9, SHAPE_ELEMENTS_KIND_OFFSET as i32);
    asm.sub32_imm(Gpr::X10, Gpr::X10, 1);
    asm.cmp32_imm(Gpr::X10, 5);
    asm.b_cond(Cond::Hi, miss);

    emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_ELEMENTS_OFFSET as i32);
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);
    emit_ldr32_disp(asm, Gpr::X10, Gpr::X0, ELEMENTS_CAPACITY_OFFSET as i32);
    asm.cmp32_reg(Gpr::X1, Gpr::X10);
    asm.b_cond(Cond::HS, miss);

    emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, ELEMENTS_DATA_OFFSET);
    asm.mov_imm64(Gpr::X10, HOLE_BITS);
    asm.cmp_reg(Gpr::X0, Gpr::X10);
    asm.b_cond(Cond::Eq, miss);
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_generic_epilogue(masm: &mut AArch64MacroAssembler) {
    let asm = masm.asm_mut();
    asm.add_imm(Gpr::Sp, Gpr::Sp, STUB_LOCAL_BYTES);
    asm.ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
    asm.ret();
}

fn compile_generic_stub(stub: &CacheIrStub) -> Option<Vec<u8>> {
    let mut masm = AArch64MacroAssembler::new();
    let miss = masm.new_label();
    let inputs = stub.kind.input_count();

    let asm = masm.asm_mut();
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

    let mut dec = CacheIrDecoder::new(&stub.ops);
    while let Some(instr) = dec.next_instr().ok()? {
        if !emit_generic_instr(&mut masm, instr, miss) {
            return None;
        }
    }

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::X0, HOLE_BITS);
    emit_generic_epilogue(&mut masm);
    masm.finish().ok()
}

fn emit_generic_instr(masm: &mut AArch64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    match instr {
        CacheIrInstr::GuardToObject { .. }
        | CacheIrInstr::GuardIsInt32 { .. }
        | CacheIrInstr::GuardIsNullOrUndefined { .. }
        | CacheIrInstr::GuardShape { .. }
        | CacheIrInstr::GuardInstanceType { .. }
        | CacheIrInstr::GuardIsArray { .. }
        | CacheIrInstr::GuardValidity { .. }
        | CacheIrInstr::GuardElementsKind { .. }
        | CacheIrInstr::GuardNotPrototypeOrWatched { .. } => emit_guard_instr(masm, instr, miss),
        CacheIrInstr::LoadFixedSlot { .. }
        | CacheIrInstr::LoadDynamicSlot { .. }
        | CacheIrInstr::LoadProtoFixedSlot { .. }
        | CacheIrInstr::LoadProtoDynamicSlot { .. }
        | CacheIrInstr::LoadDenseElement { .. }
        | CacheIrInstr::LoadArrayLength { .. }
        | CacheIrInstr::LoadUndefined { .. } => emit_load_instr(masm, instr, miss),
        CacheIrInstr::StoreFixedSlot { .. }
        | CacheIrInstr::StoreDynamicSlot { .. }
        | CacheIrInstr::StoreDenseElement { .. } => emit_store_instr(masm, instr, miss),
        CacheIrInstr::ReturnValue { val } => {
            masm.asm_mut().ldr(Gpr::X0, op_slot(val));
            emit_generic_epilogue(masm);
            true
        }
        CacheIrInstr::ReturnUndefined {} | CacheIrInstr::ReturnUnit {} => {
            masm.load_imm64(Gpr::X0, UNDEFINED_BITS);
            emit_generic_epilogue(masm);
            true
        }
        _ => false,
    }
}

fn emit_guard_instr(masm: &mut AArch64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    match instr {
        CacheIrInstr::GuardToObject { .. }
        | CacheIrInstr::GuardIsInt32 { .. }
        | CacheIrInstr::GuardIsNullOrUndefined { .. }
        | CacheIrInstr::GuardValidity { .. } => emit_guard_value_instr(masm, instr, miss),
        CacheIrInstr::GuardShape { .. }
        | CacheIrInstr::GuardInstanceType { .. }
        | CacheIrInstr::GuardIsArray { .. }
        | CacheIrInstr::GuardElementsKind { .. }
        | CacheIrInstr::GuardNotPrototypeOrWatched { .. } => {
            emit_guard_obj_instr(masm, instr, miss)
        }
        _ => false,
    }
}

fn emit_guard_value_instr(
    masm: &mut AArch64MacroAssembler,
    instr: CacheIrInstr,
    miss: Label,
) -> bool {
    let asm = masm.asm_mut();
    match instr {
        CacheIrInstr::GuardToObject { src, dst } => {
            asm.ldr(Gpr::X0, op_slot(src));
            asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
            emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
            asm.b_cond(Cond::Ne, miss);
            emit_strip_tag(asm, Gpr::X0);
            asm.str(Gpr::X0, op_slot(dst));
        }
        CacheIrInstr::GuardIsInt32 { src, dst } => {
            asm.ldr(Gpr::X0, op_slot(src));
            asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
            emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
            asm.b_cond(Cond::Ne, miss);
            asm.str(Gpr::X0, op_slot(dst));
        }
        CacheIrInstr::GuardIsNullOrUndefined { src } => {
            asm.ldr(Gpr::X0, op_slot(src));
            asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
            asm.mov_imm64(Gpr::X9, NULL_BITS);
            asm.cmp_reg(Gpr::X0, Gpr::X9);
            asm.b_cond(Cond::Ne, miss);
        }
        CacheIrInstr::GuardValidity { validity_field } => {
            let Some(disp) = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET) else {
                return false;
            };
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X9, disp);
            asm.cbz(Gpr::X0, miss);
            emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, VALIDITY_CELL_VALID_OFFSET as i32);
            asm.cbz32(Gpr::X0, miss);
        }
        _ => return false,
    }
    true
}

fn emit_guard_obj_instr(
    masm: &mut AArch64MacroAssembler,
    instr: CacheIrInstr,
    miss: Label,
) -> bool {
    let asm = masm.asm_mut();
    match instr {
        CacheIrInstr::GuardShape { obj, shape_field } => {
            let Some(disp) = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET) else {
                return false;
            };
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr64_disp(asm, Gpr::X10, Gpr::X9, disp);
            asm.cbz(Gpr::X10, miss);
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
            asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
            asm.cmp_reg(Gpr::X0, Gpr::X10);
            asm.b_cond(Cond::Ne, miss);
        }
        CacheIrInstr::GuardInstanceType { obj, kind_field } => {
            let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
            asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
            emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, SHAPE_INSTANCE_TYPE_OFFSET as i32);
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr32_disp(asm, Gpr::X10, Gpr::X9, disp);
            asm.cmp32_reg(Gpr::X0, Gpr::X10);
            asm.b_cond(Cond::Ne, miss);
        }
        CacheIrInstr::GuardIsArray { obj } => {
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
            asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
            emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, SHAPE_INSTANCE_TYPE_OFFSET as i32);
            asm.cmp32_imm(Gpr::X0, u32::from(InstanceType::Array as u8));
            asm.b_cond(Cond::Ne, miss);
        }
        CacheIrInstr::GuardElementsKind { obj, kind_field } => {
            let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
            asm.and_imm(Gpr::X0, Gpr::X0, !7_u64);
            emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, SHAPE_ELEMENTS_KIND_OFFSET as i32);
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr32_disp(asm, Gpr::X10, Gpr::X9, disp);
            asm.cmp32_reg(Gpr::X0, Gpr::X10);
            asm.b_cond(Cond::Ne, miss);
        }
        CacheIrInstr::GuardNotPrototypeOrWatched { obj } => {
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr32_disp(asm, Gpr::X0, Gpr::X0, OBJECT_FLAGS_OFFSET as i32);
            emit_tst32_mask(asm, Gpr::X0, PROTO_OR_WATCHED_MASK);
            asm.b_cond(Cond::Ne, miss);
        }
        _ => return false,
    }
    true
}

fn emit_load_instr(masm: &mut AArch64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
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
            masm.asm_mut().ldr(Gpr::X0, op_slot(obj));
            emit_read_cell_slot(masm, disp, in_obj, miss);
            masm.asm_mut().str(Gpr::X0, op_slot(dst));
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
            let asm = masm.asm_mut();
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr64_disp(asm, Gpr::X0, Gpr::X9, h_disp);
            asm.cbz(Gpr::X0, miss);
            emit_read_cell_slot(masm, s_disp, in_obj, miss);
            masm.asm_mut().str(Gpr::X0, op_slot(dst));
        }
        CacheIrInstr::LoadDenseElement { obj, index, dst } => {
            emit_load_dense_element(masm, obj, index, dst, miss);
        }
        CacheIrInstr::LoadArrayLength { obj, dst } => {
            let asm = masm.asm_mut();
            asm.ldr(Gpr::X0, op_slot(obj));
            emit_ldr32_disp(asm, Gpr::X0, Gpr::X0, ARRAY_LENGTH_OFFSET as i32);
            asm.cmp32_imm(Gpr::X0, 0);
            asm.b_cond(Cond::Lt, miss);
            emit_box_int32(asm, Gpr::X0);
            asm.str(Gpr::X0, op_slot(dst));
        }
        CacheIrInstr::LoadUndefined { dst } => {
            masm.load_imm64(Gpr::X0, UNDEFINED_BITS);
            masm.asm_mut().str(Gpr::X0, op_slot(dst));
        }
        _ => return false,
    }
    true
}

fn emit_load_dense_element(
    masm: &mut AArch64MacroAssembler,
    obj: u8,
    index: u8,
    dst: u8,
    miss: Label,
) {
    let asm = masm.asm_mut();
    asm.ldr(Gpr::X0, op_slot(obj));
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X0, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
    emit_ldrb_disp(asm, Gpr::X9, Gpr::X9, SHAPE_ELEMENTS_KIND_OFFSET as i32);
    asm.sub32_imm(Gpr::X9, Gpr::X9, 1);
    asm.cmp32_imm(Gpr::X9, 5);
    asm.b_cond(Cond::Hi, miss);
    asm.ldr32(Gpr::X1, op_slot(index));
    asm.cmp32_imm(Gpr::X1, 0);
    asm.b_cond(Cond::Lt, miss);

    emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_ELEMENTS_OFFSET as i32);
    asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X0);
    emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, ELEMENTS_CAPACITY_OFFSET as i32);
    asm.cmp32_reg(Gpr::X1, Gpr::X9);
    asm.b_cond(Cond::HS, miss);

    emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, ELEMENTS_DATA_OFFSET);
    asm.mov_imm64(Gpr::X10, HOLE_BITS);
    asm.cmp_reg(Gpr::X0, Gpr::X10);
    asm.b_cond(Cond::Eq, miss);
    asm.str(Gpr::X0, op_slot(dst));
}

/// Reads an in-object or dynamic property slot from bare `X0` into `X0` (using `X2` as `stub_ptr`).
fn emit_read_cell_slot(
    masm: &mut AArch64MacroAssembler,
    slot_disp: i32,
    in_obj: bool,
    miss: Label,
) {
    let asm = masm.asm_mut();
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
    emit_ldr32_disp(asm, Gpr::X1, Gpr::X9, slot_disp);
    if in_obj {
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, INOBJECT_SLOTS_OFFSET);
    } else {
        emit_ldr64_disp(asm, Gpr::X0, Gpr::X0, OBJECT_SLOTS_OFFSET as i32);
        asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, miss);
        emit_strip_tag(asm, Gpr::X0);
        emit_ldr64_indexed_disp(asm, Gpr::X0, Gpr::X0, Gpr::X1, SLOT_ARRAY_DATA_OFFSET);
    }
}

/// Calls `rt_mark_dirty_cell(owner)` if `val` holds any GC-managed cell pointer (`OBJECT_TAG` or
/// `HEAP_STRING_TAG`), then restores `X2` (`stub_ptr`) from the stub stack frame.
fn emit_write_barrier_if_object(masm: &mut AArch64MacroAssembler, owner: Gpr, val: Gpr) {
    let do_wb = masm.new_label();
    let skip = masm.new_label();
    let asm = masm.asm_mut();
    asm.lsr_imm(Gpr::X9, val, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Eq, do_wb);
    emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_TAG_HI);
    asm.b_cond(Cond::Ne, skip);

    let _ = masm.bind(do_wb);
    let asm = masm.asm_mut();
    asm.mov_rr(Gpr::X0, owner);
    asm.mov_imm64(
        SCRATCH_ADDR,
        rt_mark_dirty_cell as *const () as usize as u64,
    );
    asm.blr(SCRATCH_ADDR);
    asm.ldr(Gpr::X2, Mem::disp(Gpr::Sp, SAVED_STUB_PTR_OFFSET));
    let _ = masm.bind(skip);
}

fn emit_store_instr(masm: &mut AArch64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    match instr {
        CacheIrInstr::StoreFixedSlot {
            obj,
            slot_field,
            val,
        } => {
            let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            let asm = masm.asm_mut();
            asm.ldr(Gpr::X0, op_slot(val));
            emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, miss);
            emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
            emit_ldr32_disp(asm, Gpr::X3, Gpr::X9, disp);
            asm.ldr(Gpr::X1, op_slot(obj));
            emit_ldr64_indexed_disp(asm, Gpr::X9, Gpr::X1, Gpr::X3, INOBJECT_SLOTS_OFFSET);
            emit_branch_if_rc_leaf(asm, Gpr::X9, Gpr::X10, miss);
            emit_str64_indexed_disp(asm, Gpr::X0, Gpr::X1, Gpr::X3, INOBJECT_SLOTS_OFFSET);
            emit_write_barrier_if_object(masm, Gpr::X1, Gpr::X0);
        }
        CacheIrInstr::StoreDynamicSlot {
            obj,
            slot_field,
            val,
        } => {
            let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            emit_store_dynamic_slot(masm, obj, disp, val, miss);
        }
        CacheIrInstr::StoreDenseElement { obj, index, val } => {
            emit_store_dense_element(masm, obj, index, val, miss);
        }
        _ => return false,
    }
    true
}

fn emit_store_dynamic_slot(
    masm: &mut AArch64MacroAssembler,
    obj: u8,
    disp: i32,
    val: u8,
    miss: Label,
) {
    let skip_used = masm.new_label();
    let asm = masm.asm_mut();
    asm.ldr(Gpr::X0, op_slot(val));
    emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, miss);

    asm.ldr(Gpr::X1, op_slot(obj));
    emit_ldr64_disp(asm, Gpr::X1, Gpr::X1, OBJECT_SLOTS_OFFSET as i32);
    asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
    emit_cmp_tag_hi(asm, Gpr::X10, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X1);

    emit_ldr64_disp(asm, Gpr::X9, Gpr::X2, STUB_FIELDS_PTR_OFFSET as i32);
    emit_ldr32_disp(asm, Gpr::X3, Gpr::X9, disp);
    emit_ldr32_disp(asm, Gpr::X9, Gpr::X1, SLOT_ARRAY_CAPACITY_OFFSET as i32);
    asm.cmp32_reg(Gpr::X3, Gpr::X9);
    asm.b_cond(Cond::HS, miss);

    emit_ldr64_indexed_disp(asm, Gpr::X9, Gpr::X1, Gpr::X3, SLOT_ARRAY_DATA_OFFSET);
    emit_branch_if_rc_leaf(asm, Gpr::X9, Gpr::X10, miss);
    emit_str64_indexed_disp(asm, Gpr::X0, Gpr::X1, Gpr::X3, SLOT_ARRAY_DATA_OFFSET);

    asm.add32_imm(Gpr::X9, Gpr::X3, 1);
    emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, SLOT_ARRAY_USED_OFFSET as i32);
    asm.cmp32_reg(Gpr::X9, Gpr::X10);
    asm.b_cond(Cond::Ls, skip_used);
    emit_str32_disp(asm, Gpr::X9, Gpr::X1, SLOT_ARRAY_USED_OFFSET as i32);
    let _ = masm.bind(skip_used);
    emit_write_barrier_if_object(masm, Gpr::X1, Gpr::X0);
}

fn emit_store_dense_element(
    masm: &mut AArch64MacroAssembler,
    obj: u8,
    index: u8,
    val: u8,
    miss: Label,
) {
    let check_num = masm.new_label();
    let kind_ok = masm.new_label();

    let asm = masm.asm_mut();
    asm.ldr(Gpr::X0, op_slot(val));
    emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, miss);

    asm.ldr(Gpr::X1, op_slot(obj));
    emit_ldr32_disp(asm, Gpr::X9, Gpr::X1, OBJECT_FLAGS_OFFSET as i32);
    emit_tst32_mask(asm, Gpr::X9, STORE_DENSE_FORBIDDEN_FLAGS);
    asm.b_cond(Cond::Ne, miss);

    asm.ldr32(Gpr::X3, op_slot(index));
    asm.cmp32_imm(Gpr::X3, 0);
    asm.b_cond(Cond::Lt, miss);

    // Ensure `val` fits the array's current dense `ElementsKind` without transitioning its shape.
    emit_ldr64_disp(asm, Gpr::X9, Gpr::X1, OBJECT_SHAPE_OFFSET as i32);
    asm.and_imm(Gpr::X9, Gpr::X9, !7_u64);
    emit_ldrb_disp(asm, Gpr::X9, Gpr::X9, SHAPE_ELEMENTS_KIND_OFFSET as i32);
    asm.sub32_imm(Gpr::X9, Gpr::X9, 1);
    asm.cmp32_imm(Gpr::X9, 5);
    asm.b_cond(Cond::Hi, miss);
    asm.cmp32_imm(Gpr::X9, 4);
    asm.b_cond(Cond::HS, kind_ok);
    asm.lsr_imm(Gpr::X10, Gpr::X0, 48);
    asm.cmp32_imm(Gpr::X9, 2);
    asm.b_cond(Cond::HS, check_num);
    emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
    asm.b_cond(Cond::Ne, miss);
    asm.b(kind_ok);

    let _ = masm.bind(check_num);
    let asm = masm.asm_mut();
    emit_cmp_tag_hi(asm, Gpr::X10, HEAP_STRING_TAG_HI);
    asm.b_cond(Cond::Eq, miss);
    asm.movz32(SCRATCH_ADDR, NON_NUMBER_TAG_BASE, 0);
    asm.sub32_reg(Gpr::X10, Gpr::X10, SCRATCH_ADDR);
    asm.cmp32_imm(Gpr::X10, NON_NUMBER_TAG_SPAN);
    asm.b_cond(Cond::Ls, miss);

    let _ = masm.bind(kind_ok);
    let asm = masm.asm_mut();
    emit_ldr64_disp(asm, Gpr::X1, Gpr::X1, OBJECT_ELEMENTS_OFFSET as i32);
    asm.lsr_imm(Gpr::X9, Gpr::X1, 48);
    emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
    asm.b_cond(Cond::Ne, miss);
    emit_strip_tag(asm, Gpr::X1);

    // Check non-COW and bounds.
    emit_ldr32_disp(asm, Gpr::X9, Gpr::X1, ELEMENTS_FLAGS_OFFSET as i32);
    asm.tst32_imm(Gpr::X9, 1);
    asm.b_cond(Cond::Ne, miss);
    emit_ldr32_disp(asm, Gpr::X9, Gpr::X1, ELEMENTS_CAPACITY_OFFSET as i32);
    asm.cmp32_reg(Gpr::X3, Gpr::X9);
    asm.b_cond(Cond::HS, miss);

    emit_ldr64_indexed_disp(asm, Gpr::X9, Gpr::X1, Gpr::X3, ELEMENTS_DATA_OFFSET);
    asm.mov_imm64(Gpr::X10, HOLE_BITS);
    asm.cmp_reg(Gpr::X9, Gpr::X10);
    asm.b_cond(Cond::Eq, miss);
    emit_branch_if_rc_leaf(asm, Gpr::X9, Gpr::X10, miss);
    emit_str64_indexed_disp(asm, Gpr::X0, Gpr::X1, Gpr::X3, ELEMENTS_DATA_OFFSET);
    emit_write_barrier_if_object(masm, Gpr::X1, Gpr::X0);
}

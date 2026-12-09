//! Shared x86-64 machine-code compiler and cache for `CacheIR` inline-cache stubs (JIT v2 J6-3).
//!
//! Each distinct `(IcKind, ops)` bytecode pattern is compiled at most once per `BaselineEngine`
//! and shared across every IC site in the context. Site-specific weak cells (`Shape`, `Holder`,
//! `ValidityCell`) and slot indices are loaded out-of-line from `CacheIrStub::fields_ptr` at
//! runtime so moving GC updates weak pointers in place without patching executable pages.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::rc::Rc;

use boa_jit_abi::{
    ARRAY_LENGTH_OFFSET, ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET,
    HOLE_BITS, INOBJECT_SLOTS_OFFSET, INT32_TAG, InstanceType, NULL_BITS, OBJECT_ELEMENTS_OFFSET,
    OBJECT_FLAGS_OFFSET, OBJECT_SHAPE_OFFSET, OBJECT_SLOTS_OFFSET, ObjectFlags,
    SLOT_ARRAY_CAPACITY_OFFSET, SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET,
    STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET,
    STRING_CELL_LEN_OFFSET, STRING_TAG, UNDEFINED_BITS,
};
use boa_masm::Label;
use boa_masm::exec::{ExecRegion, LiveCode};
use boa_masm::macro_asm::{MacroAssembler, X64MacroAssembler, X64Regs};
use boa_masm::x64::{Cond, Gpr, Mem, Scale};
use boa_string::{
    JS_STRING_KIND_LATIN1_SEQ, JS_STRING_KIND_OFFSET, JS_STRING_LEN_OFFSET,
    JS_STRING_SEQ_DATA_OFFSET,
};
use rustc_hash::FxHashMap;

use crate::object::prototype::VALIDITY_CELL_VALID_OFFSET;
use crate::object::shape::v2::{SHAPE_ELEMENTS_KIND_OFFSET, SHAPE_INSTANCE_TYPE_OFFSET};
use crate::vm::cache_ir::{
    CacheIrDecoder, CacheIrInstr, CacheIrStub, FastStub, MAX_STUB_OPERANDS,
    STUB_FIELD_SCALAR_OFFSET, STUB_FIELD_STRIDE, STUB_FIELD_WEAK_OFFSET, STUB_FIELDS_PTR_OFFSET,
};

use super::compiler::{EXTERNAL_RC_TAG_BASE, EXTERNAL_RC_TAG_SPAN};
use super::runtime::rt_mark_dirty_cell;

const MAX_CACHED_STUBS: usize = 512;

/// Fixed stack frame size for generic `CacheIR` stubs (`8B ret + 168B = 176B`, 16-byte aligned).
/// Layout: `[rsp+0..32]` Win64 shadow space, `[rsp+32]` saved `R8`, `[rsp+40..168]` 16 op slots.
const STUB_FRAME_BYTES: i32 = 168;
const SAVED_R8_OFFSET: i32 = 32;
const REGS_BASE_OFFSET: i32 = 40;

const OBJ_TAG_HI: i32 = 0x7FFC;
const HEAP_STRING_TAG_HI: i32 = 0x7FF7;
const STRING_TAG_HI: i32 = (STRING_TAG >> 48) as i32;
const INT32_TAG_HI: i32 = 0x7FF9;
const NON_NUMBER_TAG_BASE: i32 = 0x7FFA;
const NON_NUMBER_TAG_SPAN: i32 = 5;
const PROTO_OR_WATCHED_MASK: u32 = ObjectFlags::IS_PROTOTYPE.bits() | ObjectFlags::WATCHED.bits();
const STORE_DENSE_FORBIDDEN_FLAGS: u32 = ObjectFlags::NOT_EXTENSIBLE.bits() | PROTO_OR_WATCHED_MASK;

#[inline]
const fn op_slot(id: u8) -> Mem {
    debug_assert!((id as usize) < MAX_STUB_OPERANDS);
    Mem::disp(Gpr::Rsp, REGS_BASE_OFFSET + (id as i32) * 8)
}

#[inline]
fn field_disp(field_idx: u16, extra: usize) -> Option<i32> {
    let off = usize::from(field_idx)
        .checked_mul(STUB_FIELD_STRIDE)?
        .checked_add(extra)?;
    i32::try_from(off).ok()
}

/// Per-`BaselineEngine` cache of compiled shared `CacheIR` native stubs keyed by `(IcKind, ops)`.
#[derive(Debug)]
pub(crate) struct IcStubCache {
    live: Rc<LiveCode>,
    entries: FxHashMap<(u8, Box<[u8]>), ExecRegion>,
}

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

fn compile_stub_bytes(stub: &CacheIrStub, char_table_ptr: usize) -> Option<Vec<u8>> {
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
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on RCX -> RCX = raw object CellPtr.
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, OBJ_TAG_HI);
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
        asm.cmp32_ri(Gpr::R11, OBJ_TAG_HI);
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
        );
    }
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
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
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on RCX -> RCX = raw object CellPtr.
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, OBJ_TAG_HI);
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
        asm.cmp32_ri(Gpr::R11, OBJ_TAG_HI);
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
        );
    }
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_array_length() -> Option<Vec<u8>> {
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, OBJ_TAG_HI);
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

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_string_length() -> Option<Vec<u8>> {
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();
    let ext_str = masm.new_label();

    let asm = masm.asm_mut();
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, HEAP_STRING_TAG_HI);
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
    masm.bind(ext_str).ok()?;
    let asm = masm.asm_mut();
    asm.cmp32_ri(Gpr::Rax, STRING_TAG_HI);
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

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_string_char(char_table_ptr: usize) -> Option<Vec<u8>> {
    if char_table_ptr == 0 {
        return None;
    }
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();
    let ext_str = masm.new_label();
    let lookup = masm.new_label();

    let asm = masm.asm_mut();
    // GuardIsInt32 (>= 0) on RDX; zero-extend low 32 bits of RDX to 64-bit index.
    asm.mov_rr(Gpr::Rax, Gpr::Rdx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, INT32_TAG_HI);
    asm.jcc(Cond::Ne, miss);
    asm.mov32_rr(Gpr::Rdx, Gpr::Rdx);
    asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
    asm.jcc(Cond::S, miss);

    // Dispatch receiver on `HEAP_STRING_TAG` vs `STRING_TAG`.
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, HEAP_STRING_TAG_HI);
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
    masm.bind(ext_str).ok()?;
    let asm = masm.asm_mut();
    asm.cmp32_ri(Gpr::Rax, STRING_TAG_HI);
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
    masm.bind(lookup).ok()?;
    let asm = masm.asm_mut();
    asm.mov_ri64(Gpr::R10, char_table_ptr as u64);
    asm.mov_rm(Gpr::Rax, Mem::indexed(Gpr::R10, Gpr::Rax, Scale::X8, 0));
    asm.ret();

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn emit_leaf_dense_load() -> Option<Vec<u8>> {
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();

    let asm = masm.asm_mut();
    // GuardToObject on RCX, GuardIsInt32 (>= 0) on RDX.
    asm.mov_rr(Gpr::Rax, Gpr::Rcx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, OBJ_TAG_HI);
    asm.jcc(Cond::Ne, miss);
    asm.mov_rr(Gpr::Rax, Gpr::Rdx);
    asm.shr_imm(Gpr::Rax, 48);
    asm.cmp32_ri(Gpr::Rax, INT32_TAG_HI);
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
    asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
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

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    masm.asm_mut().ret();
    masm.finish().ok()
}

fn compile_generic_stub(stub: &CacheIrStub) -> Option<Vec<u8>> {
    let mut masm = X64MacroAssembler::new();
    let miss = masm.new_label();
    let inputs = stub.kind.input_count();

    let asm = masm.asm_mut();
    asm.sub_ri(Gpr::Rsp, STUB_FRAME_BYTES);
    asm.mov_mr(Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET), Gpr::R8);
    asm.mov_mr(op_slot(0), Gpr::Rcx);
    if inputs >= 2 {
        asm.mov_mr(op_slot(1), Gpr::Rdx);
    }
    if inputs >= 3 {
        asm.mov_mr(op_slot(2), Gpr::R9);
    }

    let mut dec = CacheIrDecoder::new(&stub.ops);
    while let Some(instr) = dec.next_instr().ok()? {
        if !emit_generic_instr(&mut masm, instr, miss) {
            return None;
        }
    }

    masm.bind(miss).ok()?;
    masm.load_imm64(Gpr::Rax, HOLE_BITS);
    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
    asm.add_ri(Gpr::Rsp, STUB_FRAME_BYTES);
    asm.ret();
    masm.finish().ok()
}

fn emit_generic_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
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
            let asm = masm.asm_mut();
            asm.mov_rm(Gpr::Rax, op_slot(val));
            asm.mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
            asm.add_ri(Gpr::Rsp, STUB_FRAME_BYTES);
            asm.ret();
            true
        }
        CacheIrInstr::ReturnUndefined {} | CacheIrInstr::ReturnUnit {} => {
            masm.load_imm64(Gpr::Rax, UNDEFINED_BITS);
            let asm = masm.asm_mut();
            asm.mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
            asm.add_ri(Gpr::Rsp, STUB_FRAME_BYTES);
            asm.ret();
            true
        }
        _ => false,
    }
}

fn emit_guard_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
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

fn emit_guard_value_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    let asm = masm.asm_mut();
    match instr {
        CacheIrInstr::GuardToObject { src, dst } => {
            asm.mov_rm(Gpr::Rax, op_slot(src));
            asm.mov_rr(Gpr::Rdx, Gpr::Rax);
            asm.shr_imm(Gpr::Rdx, 48);
            asm.cmp32_ri(Gpr::Rdx, OBJ_TAG_HI);
            asm.jcc(Cond::Ne, miss);
            asm.shl_imm(Gpr::Rax, 16);
            asm.shr_imm(Gpr::Rax, 16);
            asm.mov_mr(op_slot(dst), Gpr::Rax);
        }
        CacheIrInstr::GuardIsInt32 { src, dst } => {
            asm.mov_rm(Gpr::Rax, op_slot(src));
            asm.mov_rr(Gpr::Rdx, Gpr::Rax);
            asm.shr_imm(Gpr::Rdx, 48);
            asm.cmp32_ri(Gpr::Rdx, INT32_TAG_HI);
            asm.jcc(Cond::Ne, miss);
            asm.mov_mr(op_slot(dst), Gpr::Rax);
        }
        CacheIrInstr::GuardIsNullOrUndefined { src } => {
            asm.mov_rm(Gpr::Rax, op_slot(src));
            asm.and_ri(Gpr::Rax, -2);
            asm.mov_ri64(Gpr::Rdx, NULL_BITS);
            asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
            asm.jcc(Cond::Ne, miss);
        }
        CacheIrInstr::GuardValidity { validity_field } => {
            let Some(disp) = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET) else {
                return false;
            };
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
            asm.test_rr(Gpr::Rax, Gpr::Rax);
            asm.jcc(Cond::E, miss);
            asm.movzx_rm8(
                Gpr::Rax,
                Mem::disp(Gpr::Rax, VALIDITY_CELL_VALID_OFFSET as i32),
            );
            asm.test32_rr(Gpr::Rax, Gpr::Rax);
            asm.jcc(Cond::E, miss);
        }
        _ => return false,
    }
    true
}

fn emit_guard_obj_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    let asm = masm.asm_mut();
    match instr {
        CacheIrInstr::GuardShape { obj, shape_field } => {
            let Some(disp) = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET) else {
                return false;
            };
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.mov_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
            asm.test_rr(Gpr::Rdx, Gpr::Rdx);
            asm.jcc(Cond::E, miss);
            asm.mov_rm(Gpr::Rax, op_slot(obj));
            asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
            asm.and_ri(Gpr::Rax, -8);
            asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
            asm.jcc(Cond::Ne, miss);
        }
        CacheIrInstr::GuardInstanceType { obj, kind_field } => {
            let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            asm.mov_rm(Gpr::Rax, op_slot(obj));
            asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
            asm.and_ri(Gpr::Rax, -8);
            asm.movzx_rm8(
                Gpr::Rax,
                Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
            );
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.cmp32_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
            asm.jcc(Cond::Ne, miss);
        }
        CacheIrInstr::GuardIsArray { obj } => {
            asm.mov_rm(Gpr::Rax, op_slot(obj));
            asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
            asm.and_ri(Gpr::Rax, -8);
            asm.movzx_rm8(
                Gpr::Rax,
                Mem::disp(Gpr::Rax, SHAPE_INSTANCE_TYPE_OFFSET as i32),
            );
            asm.cmp32_ri(Gpr::Rax, i32::from(InstanceType::Array as u8));
            asm.jcc(Cond::Ne, miss);
        }
        CacheIrInstr::GuardElementsKind { obj, kind_field } => {
            let Some(disp) = field_disp(kind_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            asm.mov_rm(Gpr::Rax, op_slot(obj));
            asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_SHAPE_OFFSET as i32));
            asm.and_ri(Gpr::Rax, -8);
            asm.movzx_rm8(
                Gpr::Rax,
                Mem::disp(Gpr::Rax, SHAPE_ELEMENTS_KIND_OFFSET as i32),
            );
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.cmp32_rm(Gpr::Rax, Mem::disp(Gpr::R10, disp));
            asm.jcc(Cond::Ne, miss);
        }
        CacheIrInstr::GuardNotPrototypeOrWatched { obj } => {
            asm.mov_rm(Gpr::Rax, op_slot(obj));
            asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rax, OBJECT_FLAGS_OFFSET as i32));
            asm.test32_ri(Gpr::Rax, PROTO_OR_WATCHED_MASK);
            asm.jcc(Cond::Ne, miss);
        }
        _ => return false,
    }
    true
}

fn emit_load_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    let asm = masm.asm_mut();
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
            asm.mov_rm(Gpr::Rcx, op_slot(obj));
            emit_read_cell_slot(masm, disp, in_obj, miss);
            masm.asm_mut().mov_mr(op_slot(dst), Gpr::Rax);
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
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::R10, h_disp));
            asm.test_rr(Gpr::Rcx, Gpr::Rcx);
            asm.jcc(Cond::E, miss);
            emit_read_cell_slot(masm, s_disp, in_obj, miss);
            masm.asm_mut().mov_mr(op_slot(dst), Gpr::Rax);
        }
        CacheIrInstr::LoadDenseElement { obj, index, dst } => {
            emit_load_dense_element(masm, obj, index, dst, miss);
        }
        CacheIrInstr::LoadArrayLength { obj, dst } => {
            asm.mov_rm(Gpr::Rcx, op_slot(obj));
            asm.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, ARRAY_LENGTH_OFFSET as i32));
            asm.test32_rr(Gpr::Rax, Gpr::Rax);
            asm.jcc(Cond::S, miss);
            asm.mov_ri64(Gpr::R10, INT32_TAG);
            asm.or_rr(Gpr::Rax, Gpr::R10);
            asm.mov_mr(op_slot(dst), Gpr::Rax);
        }
        CacheIrInstr::LoadUndefined { dst } => {
            masm.load_imm64(Gpr::Rax, UNDEFINED_BITS);
            masm.asm_mut().mov_mr(op_slot(dst), Gpr::Rax);
        }
        _ => return false,
    }
    true
}

fn emit_load_dense_element(masm: &mut X64MacroAssembler, obj: u8, index: u8, dst: u8, miss: Label) {
    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::Rcx, op_slot(obj));
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
    asm.and_ri(Gpr::R10, -8);
    asm.movzx_rm8(
        Gpr::R10,
        Mem::disp(Gpr::R10, SHAPE_ELEMENTS_KIND_OFFSET as i32),
    );
    asm.sub32_ri(Gpr::R10, 1);
    asm.cmp32_ri(Gpr::R10, 5);
    asm.jcc(Cond::A, miss);
    asm.mov32_rm(Gpr::Rdx, op_slot(index));
    asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
    asm.jcc(Cond::S, miss);
    asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_ELEMENTS_OFFSET as i32));
    asm.mov_rr(Gpr::R10, Gpr::Rcx);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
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
    asm.mov_mr(op_slot(dst), Gpr::Rax);
}

/// Reads an in-object or dynamic property slot from bare `RCX` into `RAX`.
fn emit_read_cell_slot(masm: &mut X64MacroAssembler, slot_disp: i32, in_obj: bool, miss: Label) {
    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
    asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, slot_disp));
    if in_obj {
        asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32),
        );
    } else {
        asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
        asm.mov_rr(Gpr::R11, Gpr::Rcx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, OBJ_TAG_HI);
        asm.jcc(Cond::Ne, miss);
        asm.shl_imm(Gpr::Rcx, 16);
        asm.shr_imm(Gpr::Rcx, 16);
        asm.mov_rm(
            Gpr::Rax,
            Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32),
        );
    }
}

fn emit_branch_if_rc(masm: &mut X64MacroAssembler, reg: Gpr, scratch: Gpr, miss: Label) {
    let asm = masm.asm_mut();
    asm.mov_rr(scratch, reg);
    asm.shr_imm(scratch, 48);
    asm.sub32_ri(scratch, EXTERNAL_RC_TAG_BASE);
    asm.cmp32_ri(scratch, EXTERNAL_RC_TAG_SPAN);
    asm.jcc(Cond::Be, miss);
}

/// Calls `rt_mark_dirty_cell(owner)` if `val` holds any GC-managed cell pointer (`OBJECT_TAG` or
/// `HEAP_STRING_TAG`), restoring `R8`.
fn emit_write_barrier_if_object(masm: &mut X64MacroAssembler, owner: Gpr, val: Gpr) {
    let do_wb = masm.new_label();
    let skip = masm.new_label();
    let asm = masm.asm_mut();
    asm.mov_rr(Gpr::R10, val);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
    asm.jcc(Cond::E, do_wb);
    asm.cmp32_ri(Gpr::R10, HEAP_STRING_TAG_HI);
    asm.jcc(Cond::Ne, skip);
    let _ = masm.bind(do_wb);
    let asm = masm.asm_mut();
    asm.mov_rr(X64Regs::ARG0, owner);
    asm.mov_ri64(Gpr::R10, rt_mark_dirty_cell as *const () as usize as u64);
    asm.call_r(Gpr::R10);
    asm.mov_rm(Gpr::R8, Mem::disp(Gpr::Rsp, SAVED_R8_OFFSET));
    let _ = masm.bind(skip);
}

fn emit_store_instr(masm: &mut X64MacroAssembler, instr: CacheIrInstr, miss: Label) -> bool {
    match instr {
        CacheIrInstr::StoreFixedSlot {
            obj,
            slot_field,
            val,
        } => {
            let Some(disp) = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET) else {
                return false;
            };
            masm.asm_mut().mov_rm(Gpr::Rax, op_slot(val));
            emit_branch_if_rc(masm, Gpr::Rax, Gpr::R11, miss);
            let asm = masm.asm_mut();
            asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
            asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
            asm.mov_rm(Gpr::Rcx, op_slot(obj));
            let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, INOBJECT_SLOTS_OFFSET as i32);
            asm.mov_rm(Gpr::R10, mem);
            emit_branch_if_rc(masm, Gpr::R10, Gpr::R11, miss);
            masm.asm_mut().mov_mr(mem, Gpr::Rax);
            emit_write_barrier_if_object(masm, Gpr::Rcx, Gpr::Rax);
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

fn emit_store_dynamic_slot(masm: &mut X64MacroAssembler, obj: u8, disp: i32, val: u8, miss: Label) {
    masm.asm_mut().mov_rm(Gpr::Rax, op_slot(val));
    emit_branch_if_rc(masm, Gpr::Rax, Gpr::R11, miss);
    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::Rcx, op_slot(obj));
    asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_SLOTS_OFFSET as i32));
    asm.mov_rr(Gpr::R11, Gpr::Rcx);
    asm.shr_imm(Gpr::R11, 48);
    asm.cmp32_ri(Gpr::R11, OBJ_TAG_HI);
    asm.jcc(Cond::Ne, miss);
    asm.shl_imm(Gpr::Rcx, 16);
    asm.shr_imm(Gpr::Rcx, 16);
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_FIELDS_PTR_OFFSET as i32));
    asm.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::R10, disp));
    asm.cmp32_rm(
        Gpr::Rdx,
        Mem::disp(Gpr::Rcx, SLOT_ARRAY_CAPACITY_OFFSET as i32),
    );
    asm.jcc(Cond::Ae, miss);
    let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, SLOT_ARRAY_DATA_OFFSET as i32);
    asm.mov_rm(Gpr::R10, mem);
    emit_branch_if_rc(masm, Gpr::R10, Gpr::R11, miss);
    masm.asm_mut().mov_mr(mem, Gpr::Rax);
    let skip_used = masm.new_label();
    let asm = masm.asm_mut();
    asm.mov32_rr(Gpr::R10, Gpr::Rdx);
    asm.add32_ri(Gpr::R10, 1);
    asm.cmp32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, SLOT_ARRAY_USED_OFFSET as i32));
    asm.jcc(Cond::Be, skip_used);
    asm.mov32_mr(Mem::disp(Gpr::Rcx, SLOT_ARRAY_USED_OFFSET as i32), Gpr::R10);
    let _ = masm.bind(skip_used);
    emit_write_barrier_if_object(masm, Gpr::Rcx, Gpr::Rax);
}

fn emit_store_dense_element(
    masm: &mut X64MacroAssembler,
    obj: u8,
    index: u8,
    val: u8,
    miss: Label,
) {
    let check_num = masm.new_label();
    let kind_ok = masm.new_label();

    masm.asm_mut().mov_rm(Gpr::Rax, op_slot(val));
    emit_branch_if_rc(masm, Gpr::Rax, Gpr::R11, miss);

    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::Rcx, op_slot(obj));
    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_FLAGS_OFFSET as i32));
    asm.test32_ri(Gpr::R10, STORE_DENSE_FORBIDDEN_FLAGS);
    asm.jcc(Cond::Ne, miss);

    asm.mov32_rm(Gpr::Rdx, op_slot(index));
    asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
    asm.jcc(Cond::S, miss);

    // Ensure `val` fits the array's current dense `ElementsKind` without transitioning its shape.
    asm.mov_rm(Gpr::R10, Mem::disp(Gpr::Rcx, OBJECT_SHAPE_OFFSET as i32));
    asm.and_ri(Gpr::R10, -8);
    asm.movzx_rm8(
        Gpr::R10,
        Mem::disp(Gpr::R10, SHAPE_ELEMENTS_KIND_OFFSET as i32),
    );
    asm.sub32_ri(Gpr::R10, 1);
    asm.cmp32_ri(Gpr::R10, 5);
    asm.jcc(Cond::A, miss);
    asm.cmp32_ri(Gpr::R10, 4);
    asm.jcc(Cond::Ae, kind_ok);
    asm.mov_rr(Gpr::R11, Gpr::Rax);
    asm.shr_imm(Gpr::R11, 48);
    asm.cmp32_ri(Gpr::R10, 2);
    asm.jcc(Cond::Ae, check_num);
    asm.cmp32_ri(Gpr::R11, INT32_TAG_HI);
    asm.jcc(Cond::Ne, miss);
    asm.jmp(kind_ok);

    let _ = masm.bind(check_num);
    let asm = masm.asm_mut();
    asm.cmp32_ri(Gpr::R11, HEAP_STRING_TAG_HI);
    asm.jcc(Cond::E, miss);
    asm.sub32_ri(Gpr::R11, NON_NUMBER_TAG_BASE);
    asm.cmp32_ri(Gpr::R11, NON_NUMBER_TAG_SPAN);
    asm.jcc(Cond::Be, miss);

    let _ = masm.bind(kind_ok);
    let asm = masm.asm_mut();
    asm.mov_rm(Gpr::Rcx, Mem::disp(Gpr::Rcx, OBJECT_ELEMENTS_OFFSET as i32));
    asm.mov_rr(Gpr::R10, Gpr::Rcx);
    asm.shr_imm(Gpr::R10, 48);
    asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
    asm.jcc(Cond::Ne, miss);
    asm.shl_imm(Gpr::Rcx, 16);
    asm.shr_imm(Gpr::Rcx, 16);
    // Check non-COW and bounds.
    asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rcx, ELEMENTS_FLAGS_OFFSET as i32));
    asm.test32_ri(Gpr::R10, 1);
    asm.jcc(Cond::Ne, miss);
    asm.cmp32_rm(
        Gpr::Rdx,
        Mem::disp(Gpr::Rcx, ELEMENTS_CAPACITY_OFFSET as i32),
    );
    asm.jcc(Cond::Ae, miss);

    let mem = Mem::indexed(Gpr::Rcx, Gpr::Rdx, Scale::X8, ELEMENTS_DATA_OFFSET as i32);
    asm.mov_rm(Gpr::R10, mem);
    asm.mov_ri64(Gpr::R11, HOLE_BITS);
    asm.cmp_rr(Gpr::R10, Gpr::R11);
    asm.jcc(Cond::E, miss);
    emit_branch_if_rc(masm, Gpr::R10, Gpr::R11, miss);
    masm.asm_mut().mov_mr(mem, Gpr::Rax);
    emit_write_barrier_if_object(masm, Gpr::Rcx, Gpr::Rax);
}

//! Typed `CacheIR` operands, single-table macro opcode/decoder/verifier generation, and writer (J5-2).
//!
//! Constants (`Shape`, `ValidityCell`, `Holder`, slot offsets, keys) live out-of-line in
//! `StubFieldEntry` arrays rather than the opcode byte stream so T1 can compile and share one
//! machine-code stub per `(IcKind, ops)` byte pattern across every site.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::CellPtr;
use boa_jit_abi::{ElementsKind, InstanceType};

use crate::JsString;
use crate::object::protectors::ProtectorKind;

use super::stub::{StubFieldEntry, StubFieldKind};

/// Strongly typed virtual operand IDs enforced at stub-construction time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ValueId(pub(crate) u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ObjId(pub(crate) u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Int32Id(pub(crate) u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct StrId(pub(crate) u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FieldIdx(pub(crate) u16);

/// Maximum number of virtual operand registers a single linear `CacheIR` stub may address.
pub(crate) const MAX_STUB_OPERANDS: usize = 16;

macro_rules! cache_ir_field_ty {
    (use_op) => {
        u8
    };
    (def_op) => {
        u8
    };
    (field) => {
        u16
    };
}

macro_rules! cache_ir_read {
    ($dec:ident, use_op) => {
        $dec.read_u8()?
    };
    ($dec:ident, def_op) => {
        $dec.read_u8()?
    };
    ($dec:ident, field) => {
        $dec.read_u16()?
    };
}

macro_rules! cache_ir_check {
    ($val:ident, use_op, $def:ident, $fc:ident) => {
        if $def.get($val as usize).copied() != Some(true) {
            return Err("use of undefined CacheIR operand");
        }
    };
    ($val:ident, def_op, $def:ident, $fc:ident) => {
        *$def
            .get_mut($val as usize)
            .ok_or("CacheIR destination operand out of bounds")? = true;
    };
    ($val:ident, field, $def:ident, $fc:ident) => {
        if ($val as usize) >= $fc {
            return Err("CacheIR field index out of bounds");
        }
    };
}

macro_rules! define_cache_ir {
    (
        $( $name:ident = $code:literal $( [term = $term:literal] )? { $( $fname:ident : $fkind:ident ),* $(,)? } ),* $(,)?
    ) => {
        /// Opcode byte tags for the linear `CacheIR` instruction stream.
        #[repr(u8)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub(crate) enum CacheOp {
            $( $name = $code, )*
        }

        impl CacheOp {
            #[must_use]
            pub(crate) const fn from_u8(raw: u8) -> Option<Self> {
                match raw {
                    $( $code => Some(Self::$name), )*
                    _ => None,
                }
            }
        }

        /// Decoded linear `CacheIR` instruction with resolved operand/field indices.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum CacheIrInstr {
            $( $name { $( $fname: cache_ir_field_ty!($fkind), )* }, )*
        }

        impl CacheIrDecoder<'_> {
            fn decode_operands(&mut self, op: CacheOp) -> Option<CacheIrInstr> {
                Some(match op {
                    $( CacheOp::$name => CacheIrInstr::$name {
                        $( $fname: cache_ir_read!(self, $fkind), )*
                    }, )*
                })
            }
        }

        /// Verifies a linear `CacheIR` stream for well-formedness, def-before-use, field bounds,
        /// and terminator placement.
        pub(crate) fn verify_cache_ir(
            ops: &[u8],
            field_count: usize,
            input_count: u16,
        ) -> Result<(), &'static str> {
            if (input_count as usize) > MAX_STUB_OPERANDS {
                return Err("too many CacheIR inputs");
            }
            let mut defined = [false; MAX_STUB_OPERANDS];
            for slot in defined.iter_mut().take(input_count as usize) {
                *slot = true;
            }
            let mut dec = CacheIrDecoder::new(ops);
            let mut terminated = false;
            while let Some(instr) = dec.next_instr()? {
                if terminated {
                    return Err("CacheIR instructions after terminator");
                }
                match instr {
                    $( CacheIrInstr::$name { $( $fname, )* } => {
                        $( cache_ir_check!($fname, $fkind, defined, field_count); )*
                        $( terminated = $term; )?
                    } )*
                }
            }
            if !terminated {
                return Err("CacheIR stream missing terminator");
            }
            Ok(())
        }
    };
}

define_cache_ir! {
    GuardToObject = 1 { src: use_op, dst: def_op },
    GuardIsInt32 = 2 { src: use_op, dst: def_op },
    GuardIsString = 3 { src: use_op, dst: def_op },
    GuardIsNullOrUndefined = 4 { src: use_op },
    GuardShape = 5 { obj: use_op, shape_field: field },
    GuardInstanceType = 6 { obj: use_op, kind_field: field },
    GuardIsArray = 7 { obj: use_op },
    GuardValidity = 8 { validity_field: field },
    GuardProtector = 9 { protector_field: field },
    GuardElementsKind = 10 { obj: use_op, kind_field: field },
    GuardNotDetached = 11 { obj: use_op },
    GuardNotPrototypeOrWatched = 12 { obj: use_op },
    LoadFixedSlot = 13 { obj: use_op, slot_field: field, dst: def_op },
    LoadDynamicSlot = 14 { obj: use_op, slot_field: field, dst: def_op },
    LoadProtoFixedSlot = 15 { holder_field: field, slot_field: field, dst: def_op },
    LoadProtoDynamicSlot = 16 { holder_field: field, slot_field: field, dst: def_op },
    LoadDenseElement = 17 { obj: use_op, index: use_op, dst: def_op },
    LoadTypedElement = 18 { obj: use_op, index: use_op, dst: def_op },
    LoadArrayLength = 19 { obj: use_op, dst: def_op },
    LoadTypedLength = 20 { obj: use_op, dst: def_op },
    LoadStringLength = 21 { str_id: use_op, dst: def_op },
    LoadStringChar = 22 { str_id: use_op, index: use_op, dst: def_op },
    LoadUndefined = 23 { dst: def_op },
    StoreFixedSlot = 24 { obj: use_op, slot_field: field, val: use_op },
    StoreDynamicSlot = 25 { obj: use_op, slot_field: field, val: use_op },
    AddSlotAndChangeShape = 26 { obj: use_op, new_shape_field: field, slot_field: field, val: use_op },
    StoreDenseElement = 27 { obj: use_op, index: use_op, val: use_op },
    StoreTypedElement = 28 { obj: use_op, index: use_op, val: use_op },
    CallGetter = 29 { receiver: use_op, getter_field: field, dst: def_op },
    CallSetter = 30 { receiver: use_op, setter_field: field, val: use_op },
    MegamorphicLoad = 31 { obj: use_op, key_field: field, dst: def_op },
    MegamorphicStore = 32 { obj: use_op, key_field: field, val: use_op },
    ReturnValue = 33 [term = true] { val: use_op },
    ReturnUndefined = 34 [term = true] {},
    ReturnUnit = 35 [term = true] {},
}

/// Strongly typed linear `CacheIR` builder separating opcodes (`ops`) from site data (`fields`).
#[derive(Debug)]
pub(crate) struct CacheIrWriter {
    ops: Vec<u8>,
    fields: Vec<StubFieldEntry>,
    next_operand: u16,
    input_count: u16,
}

#[allow(dead_code)]
impl CacheIrWriter {
    #[must_use]
    pub(crate) fn new(input_count: u16) -> Self {
        debug_assert!((input_count as usize) <= MAX_STUB_OPERANDS);
        Self {
            ops: Vec::with_capacity(24),
            fields: Vec::with_capacity(4),
            next_operand: input_count,
            input_count,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn input(&self, idx: u16) -> ValueId {
        debug_assert!(idx < self.input_count);
        ValueId(idx)
    }

    fn alloc_op(&mut self) -> u16 {
        let id = self.next_operand;
        assert!((id as usize) < MAX_STUB_OPERANDS, "CacheIR operand limit");
        self.next_operand += 1;
        id
    }

    fn push_field(&mut self, entry: StubFieldEntry) -> FieldIdx {
        let idx = u16::try_from(self.fields.len()).expect("stub field count fits u16");
        self.fields.push(entry);
        FieldIdx(idx)
    }

    #[inline]
    fn emit(&mut self, op: CacheOp, bytes: &[u8]) {
        self.ops.push(op as u8);
        self.ops.extend_from_slice(bytes);
    }

    #[inline]
    fn emit_u8(&mut self, op: CacheOp, a: u16) {
        self.emit(op, &[a as u8]);
    }

    #[inline]
    fn emit_u8_u8(&mut self, op: CacheOp, a: u16, b: u16) {
        self.emit(op, &[a as u8, b as u8]);
    }

    #[inline]
    fn emit_u8_u16(&mut self, op: CacheOp, a: u16, f: FieldIdx) {
        let [lo, hi] = f.0.to_le_bytes();
        self.emit(op, &[a as u8, lo, hi]);
    }

    #[inline]
    fn emit_u8_u16_u8(&mut self, op: CacheOp, a: u16, f: FieldIdx, b: u16) {
        let [lo, hi] = f.0.to_le_bytes();
        self.emit(op, &[a as u8, lo, hi, b as u8]);
    }

    #[inline]
    fn emit_u16_u16_u8(&mut self, op: CacheOp, f1: FieldIdx, f2: FieldIdx, dst: u16) {
        let [a0, a1] = f1.0.to_le_bytes();
        let [b0, b1] = f2.0.to_le_bytes();
        self.emit(op, &[a0, a1, b0, b1, dst as u8]);
    }

    #[inline]
    fn emit_u8_u8_u8(&mut self, op: CacheOp, a: u16, b: u16, c: u16) {
        self.emit(op, &[a as u8, b as u8, c as u8]);
    }

    pub(crate) fn guard_to_object(&mut self, v: ValueId) -> ObjId {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::GuardToObject, v.0, d);
        ObjId(d)
    }

    pub(crate) fn guard_is_int32(&mut self, v: ValueId) -> Int32Id {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::GuardIsInt32, v.0, d);
        Int32Id(d)
    }

    pub(crate) fn guard_is_string(&mut self, v: ValueId) -> StrId {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::GuardIsString, v.0, d);
        StrId(d)
    }

    pub(crate) fn guard_is_null_or_undefined(&mut self, v: ValueId) {
        self.emit_u8(CacheOp::GuardIsNullOrUndefined, v.0);
    }

    pub(crate) fn guard_shape(&mut self, obj: ObjId, shape: CellPtr) {
        let f = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Shape, shape));
        self.emit_u8_u16(CacheOp::GuardShape, obj.0, f);
    }

    pub(crate) fn guard_instance_type(&mut self, obj: ObjId, ty: InstanceType) {
        let f = self.push_field(StubFieldEntry::int(i32::from(ty as u8)));
        self.emit_u8_u16(CacheOp::GuardInstanceType, obj.0, f);
    }

    pub(crate) fn guard_is_array(&mut self, obj: ObjId) {
        self.emit_u8(CacheOp::GuardIsArray, obj.0);
    }

    pub(crate) fn guard_validity(&mut self, validity_cell: CellPtr) {
        let f = self.push_field(StubFieldEntry::weak_cell(
            StubFieldKind::ValidityCell,
            validity_cell,
        ));
        self.emit(CacheOp::GuardValidity, &f.0.to_le_bytes());
    }

    pub(crate) fn guard_protector(&mut self, kind: ProtectorKind) {
        let f = self.push_field(StubFieldEntry::int(i32::from(kind as u8)));
        self.emit(CacheOp::GuardProtector, &f.0.to_le_bytes());
    }

    pub(crate) fn guard_elements_kind(&mut self, obj: ObjId, kind: ElementsKind) {
        let f = self.push_field(StubFieldEntry::int(i32::from(kind as u8)));
        self.emit_u8_u16(CacheOp::GuardElementsKind, obj.0, f);
    }

    pub(crate) fn guard_not_detached(&mut self, obj: ObjId) {
        self.emit_u8(CacheOp::GuardNotDetached, obj.0);
    }

    pub(crate) fn guard_not_prototype_or_watched(&mut self, obj: ObjId) {
        self.emit_u8(CacheOp::GuardNotPrototypeOrWatched, obj.0);
    }

    pub(crate) fn load_fixed_slot(&mut self, obj: ObjId, slot: u32) -> ValueId {
        let (f, d) = (
            self.push_field(StubFieldEntry::offset(slot)),
            self.alloc_op(),
        );
        self.emit_u8_u16_u8(CacheOp::LoadFixedSlot, obj.0, f, d);
        ValueId(d)
    }

    pub(crate) fn load_dynamic_slot(&mut self, obj: ObjId, dyn_idx: u32) -> ValueId {
        let (f, d) = (
            self.push_field(StubFieldEntry::offset(dyn_idx)),
            self.alloc_op(),
        );
        self.emit_u8_u16_u8(CacheOp::LoadDynamicSlot, obj.0, f, d);
        ValueId(d)
    }

    pub(crate) fn load_proto_fixed_slot(&mut self, holder: CellPtr, slot: u32) -> ValueId {
        let hf = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Holder, holder));
        let (sf, d) = (
            self.push_field(StubFieldEntry::offset(slot)),
            self.alloc_op(),
        );
        self.emit_u16_u16_u8(CacheOp::LoadProtoFixedSlot, hf, sf, d);
        ValueId(d)
    }

    pub(crate) fn load_proto_dynamic_slot(&mut self, holder: CellPtr, dyn_idx: u32) -> ValueId {
        let hf = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Holder, holder));
        let (sf, d) = (
            self.push_field(StubFieldEntry::offset(dyn_idx)),
            self.alloc_op(),
        );
        self.emit_u16_u16_u8(CacheOp::LoadProtoDynamicSlot, hf, sf, d);
        ValueId(d)
    }

    pub(crate) fn load_dense_element(&mut self, obj: ObjId, idx: Int32Id) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8_u8(CacheOp::LoadDenseElement, obj.0, idx.0, d);
        ValueId(d)
    }

    pub(crate) fn load_typed_element(&mut self, obj: ObjId, idx: Int32Id) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8_u8(CacheOp::LoadTypedElement, obj.0, idx.0, d);
        ValueId(d)
    }

    pub(crate) fn load_array_length(&mut self, obj: ObjId) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::LoadArrayLength, obj.0, d);
        ValueId(d)
    }

    pub(crate) fn load_typed_length(&mut self, obj: ObjId) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::LoadTypedLength, obj.0, d);
        ValueId(d)
    }

    pub(crate) fn load_string_length(&mut self, s: StrId) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8(CacheOp::LoadStringLength, s.0, d);
        ValueId(d)
    }

    pub(crate) fn load_string_char(&mut self, s: StrId, idx: Int32Id) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8_u8_u8(CacheOp::LoadStringChar, s.0, idx.0, d);
        ValueId(d)
    }

    pub(crate) fn load_undefined(&mut self) -> ValueId {
        let d = self.alloc_op();
        self.emit_u8(CacheOp::LoadUndefined, d);
        ValueId(d)
    }

    pub(crate) fn store_fixed_slot(&mut self, obj: ObjId, slot: u32, val: ValueId) {
        let f = self.push_field(StubFieldEntry::offset(slot));
        self.emit_u8_u16_u8(CacheOp::StoreFixedSlot, obj.0, f, val.0);
    }

    pub(crate) fn store_dynamic_slot(&mut self, obj: ObjId, dyn_idx: u32, val: ValueId) {
        let f = self.push_field(StubFieldEntry::offset(dyn_idx));
        self.emit_u8_u16_u8(CacheOp::StoreDynamicSlot, obj.0, f, val.0);
    }

    pub(crate) fn add_slot_and_change_shape(
        &mut self,
        obj: ObjId,
        new_shape: CellPtr,
        logical_slot: u32,
        val: ValueId,
    ) {
        let nf = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Shape, new_shape));
        let sf = self.push_field(StubFieldEntry::offset(logical_slot));
        let [a0, a1] = nf.0.to_le_bytes();
        let [b0, b1] = sf.0.to_le_bytes();
        self.emit(
            CacheOp::AddSlotAndChangeShape,
            &[obj.0 as u8, a0, a1, b0, b1, val.0 as u8],
        );
    }

    pub(crate) fn store_dense_element(&mut self, obj: ObjId, idx: Int32Id, val: ValueId) {
        self.emit_u8_u8_u8(CacheOp::StoreDenseElement, obj.0, idx.0, val.0);
    }

    pub(crate) fn store_typed_element(&mut self, obj: ObjId, idx: Int32Id, val: ValueId) {
        self.emit_u8_u8_u8(CacheOp::StoreTypedElement, obj.0, idx.0, val.0);
    }

    pub(crate) fn call_getter(&mut self, receiver: ValueId, getter: CellPtr) -> ValueId {
        let gf = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Function, getter));
        let d = self.alloc_op();
        self.emit_u8_u16_u8(CacheOp::CallGetter, receiver.0, gf, d);
        ValueId(d)
    }

    pub(crate) fn call_setter(&mut self, receiver: ValueId, setter: CellPtr, val: ValueId) {
        let sf = self.push_field(StubFieldEntry::weak_cell(StubFieldKind::Function, setter));
        self.emit_u8_u16_u8(CacheOp::CallSetter, receiver.0, sf, val.0);
    }

    pub(crate) fn megamorphic_load(&mut self, obj: ObjId, key: JsString) -> ValueId {
        let (kf, d) = (self.push_field(StubFieldEntry::key(key)), self.alloc_op());
        self.emit_u8_u16_u8(CacheOp::MegamorphicLoad, obj.0, kf, d);
        ValueId(d)
    }

    pub(crate) fn megamorphic_store(&mut self, obj: ObjId, key: JsString, val: ValueId) {
        let kf = self.push_field(StubFieldEntry::key(key));
        self.emit_u8_u16_u8(CacheOp::MegamorphicStore, obj.0, kf, val.0);
    }

    pub(crate) fn return_value(&mut self, val: ValueId) {
        self.emit_u8(CacheOp::ReturnValue, val.0);
    }

    pub(crate) fn return_undefined(&mut self) {
        self.emit(CacheOp::ReturnUndefined, &[]);
    }

    pub(crate) fn return_unit(&mut self) {
        self.emit(CacheOp::ReturnUnit, &[]);
    }

    #[must_use]
    pub(crate) fn finish(self) -> (Box<[u8]>, Box<[StubFieldEntry]>) {
        (self.ops.into_boxed_slice(), self.fields.into_boxed_slice())
    }
}

/// Linear cursor decoding a `CacheIR` byte stream without allocation.
pub(crate) struct CacheIrDecoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> CacheIrDecoder<'a> {
    #[inline]
    #[must_use]
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    #[inline]
    fn read_u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes([self.read_u8()?, self.read_u8()?]))
    }

    pub(crate) fn next_instr(&mut self) -> Result<Option<CacheIrInstr>, &'static str> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let op = self
            .read_u8()
            .and_then(CacheOp::from_u8)
            .ok_or("unknown CacheIR opcode")?;
        self.decode_operands(op)
            .map(Some)
            .ok_or("truncated CacheIR stream")
    }
}

/// FNV-1a 64-bit hash over `(ic_kind, ops)` used to share compiled T1 stub machine code.
#[must_use]
pub(crate) fn hash_stub_ops(kind: u8, ops: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h ^= u64::from(kind);
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in ops {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

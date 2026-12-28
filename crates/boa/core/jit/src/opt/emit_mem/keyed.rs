//! T2 MIR lowering for keyed element/property access and inline `Array.prototype.length` stores.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::RawValue;
use boa_jit_abi::{
    ARRAY_FLAGS_OFFSET, ELEMENTS_CAPACITY_OFFSET, ELEMENTS_FLAGS_OFFSET, HOLE_BITS,
    OBJECT_ELEMENTS_OFFSET, OBJECT_FLAGS_OFFSET, ObjectFlags, RuntimeFn,
};
use boa_mir::{
    BitOp, ConstVal, FieldKind, IntCmp, IntrinsicOp, OnOverflow, Op, ProtectorId, Repr, Terminator,
    TypeSet, ValueId,
};

use boa_core::object::protectors::ProtectorKind;
use boa_core::vm::opcode::{IndexOperand, RegisterOperand};

use crate::opt::graph::{BuildFailure, GraphCtx};
use crate::opt::snapshot::{IcPlan, MonoIc, u32_off};

impl GraphCtx {
    /// Inline fast path for `arr.length = int32`: handles no-op (`new_len == old_len`),
    /// backing-less shrink (`elements == NULL`), and O(1) `arr.length = 0` clear when the backing
    /// store has neither `COW` nor `HAS_RC` flags, falling back to `RuntimeFn::SetArrayLength`.
    pub(super) fn emit_inline_set_array_length(
        &mut self,
        arr: ValueId,
        val: ValueId,
        post_fs: boa_mir::FsId,
    ) {
        let new_len = self.b.emit_val(Op::UnboxInt32(val), None);
        let zero = self.c_i32(0);
        let proto_ref = self.consts.intern(self.frame.snap.array_proto);
        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

        let ge0 = self.b.emit_val(Op::CmpI32(IntCmp::Ge, new_len, zero), None);
        let chk_arr = self.b.create_block();
        self.b.br(ge0, chk_arr, slow_bb);

        self.b.switch_to_block(chk_arr);
        let is_dense = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_flags = self.b.create_block();
        let chk_empty_noop = self.b.create_block();
        self.b.br(is_dense, chk_flags, chk_empty_noop);

        self.b.switch_to_block(chk_empty_noop);
        if let Some(empty_shape) = self.frame.snap.empty_array_shape {
            let eref = self.consts.intern(empty_shape);
            let is_empty = self.b.emit_val(Op::TestShape(arr, eref), None);
            self.b.br(is_empty, chk_flags, slow_bb);
        } else {
            self.b.jmp(slow_bb);
        }

        self.b.switch_to_block(chk_flags);
        let oflags = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let forbidden = self.c_i32(
            (ObjectFlags::NOT_EXTENSIBLE.bits()
                | ObjectFlags::IS_PROTOTYPE.bits()
                | ObjectFlags::WATCHED.bits()) as i32,
        );
        let bad_o = self
            .b
            .emit_val(Op::BitOpI32(BitOp::And, oflags, forbidden), None);
        let oflags_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, bad_o, zero), None);
        let chk_writable = self.b.create_block();
        self.b.br(oflags_ok, chk_writable, slow_bb);

        self.b.switch_to_block(chk_writable);
        let aflags = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(ARRAY_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let one = self.c_i32(1);
        let writable = self.b.emit_val(Op::BitOpI32(BitOp::And, aflags, one), None);
        let aflags_ok = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ne, writable, zero), None);
        let chk_len = self.b.create_block();
        self.b.br(aflags_ok, chk_len, slow_bb);

        self.b.switch_to_block(chk_len);
        let old_len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let same_len = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Eq, new_len, old_len), None);
        let chk_shrink = self.b.create_block();
        self.b.br(same_len, merge_bb, chk_shrink);

        self.b.switch_to_block(chk_shrink);
        let is_shrink = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, new_len, old_len), None);
        let chk_elems = self.b.create_block();
        self.b.br(is_shrink, chk_elems, slow_bb);

        self.b.switch_to_block(chk_elems);
        let elems = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let null_v = self.c_val(ConstVal::Null);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
        let set_len_only = self.b.create_block();
        let chk_clear_zero = self.b.create_block();
        self.b.br(is_null, set_len_only, chk_clear_zero);

        self.b.switch_to_block(set_len_only);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        self.b.jmp(merge_bb);

        self.b.switch_to_block(chk_clear_zero);
        let is_zero = self.b.emit_val(Op::CmpI32(IntCmp::Eq, new_len, zero), None);
        let chk_backing = self.b.create_block();
        self.b.br(is_zero, chk_backing, slow_bb);

        self.b.switch_to_block(chk_backing);
        let eflags = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        // Reject `COW` (bit 0) and `HAS_RC` (bit 1); non-RC non-COW backing can be dropped in O(1).
        let mask3 = self.c_i32(3);
        let bad_e = self
            .b
            .emit_val(Op::BitOpI32(BitOp::And, eflags, mask3), None);
        let eflags_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, bad_e, zero), None);
        let fast_clear = self.b.create_block();
        self.b.br(eflags_ok, fast_clear, slow_bb);

        // Keep small non-COW/non-RC backing stores (`cap <= 32 && old_len <= cap`) alive by
        // clearing `elems[0..old_len]` to `HOLE_BITS` in place so repeated `buf.length = 0;
        // buf.push(...)` loops reuse capacity with zero heap allocations or growth calls.
        self.b.switch_to_block(fast_clear);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let max_reuse_cap = self.c_i32(32);
        let cap_small = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ule, cap, max_reuse_cap), None);
        let chk_len_le_cap = self.b.create_block();
        let drop_backing = self.b.create_block();
        let reuse_hdr = self.b.create_block();
        let reuse_idx = self
            .b
            .add_block_param(reuse_hdr, Repr::Int32, TypeSet::INT32);
        let reuse_body = self.b.create_block();
        let reuse_done = self.b.create_block();
        self.b.br(cap_small, chk_len_le_cap, drop_backing);

        self.b.switch_to_block(chk_len_le_cap);
        let len_le_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ule, old_len, cap), None);
        self.b.terminate(Terminator::Branch {
            cond: len_le_cap,
            then_target: reuse_hdr,
            then_args: vec![zero],
            else_target: drop_backing,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(reuse_hdr);
        let more = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, reuse_idx, old_len), None);
        self.b.br(more, reuse_body, reuse_done);

        self.b.switch_to_block(reuse_body);
        let hole_v = self.c_val(ConstVal::Raw(RawValue::from_bits(HOLE_BITS)));
        self.b
            .emit_void(Op::StoreElement(elems, reuse_idx, hole_v, false), None);
        let next_idx = self
            .b
            .emit_val(Op::AddI32(reuse_idx, one, OnOverflow::Wrap), None);
        self.b.terminate(Terminator::Jump {
            target: reuse_hdr,
            args: vec![next_idx],
        });

        self.b.switch_to_block(reuse_done);
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, zero)), None);
        self.b.jmp(merge_bb);

        self.b.switch_to_block(drop_backing);
        self.b.emit_void(
            Op::StoreField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                null_v,
                false,
            ),
            None,
        );
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, zero)), None);
        self.b.jmp(merge_bb);

        self.b.switch_to_block(slow_bb);
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::SetArrayLength, vec![arr, val]),
            Some(post_fs),
        );
        self.b.jmp(merge_bb);

        self.b.switch_to_block(merge_bb);
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn emit_get_keyed(
        &mut self,
        dst: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj = self.reg_val(object);
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => {
                if (self.frame.snap.deopt_count >= 1
                    || self.frame.snap.invocation_count >= 64
                    || (self.frame.snap.profiler_ticks >= 2048 && !self.can_soft_deopt_cold()))
                    && !self.in_osr_tail
                    && !self.in_inline_ctor()
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let key_val = self.reg_val(key);
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, key_val, mode]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::ANY_JS);
                    return Ok(false);
                }
                self.emit_cold_unreached_or_needs_fb(pc)
            }
            IcPlan::Mono(MonoIc::DenseElementLoad) => {
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let val = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementLoad(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let raw = self.b.emit_val(Op::LoadTypedRaw(data, idx, kind), None);
                match kind.repr_and_type().0 {
                    Repr::Int32 => self.box_set_i32(dst, raw),
                    Repr::Float64 => self.box_set_f64(dst, raw),
                    _ => return Err(BuildFailure::Unsupported),
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::StringChar) => {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let idx = self.guard_unbox_i32(key, fs);
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringLength(obj)), None);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let ch = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringChar(obj, idx)), Some(fs));
                self.perm_str_vals.insert(ch);
                self.latin1_char_vals.insert(ch, None);
                self.set_reg(dst, ch, TypeSet::STRING);
                Ok(false)
            }
            _ => {
                if !self.in_inline_ctor()
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let key_val = self.reg_val(key);
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, key_val, mode]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::ANY_JS);
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn emit_set_keyed(
        &mut self,
        value: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.is_pure_read_only = false;
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => {
                if (self.frame.snap.deopt_count >= 1
                    || self.frame.snap.invocation_count >= 64
                    || (self.frame.snap.profiler_ticks >= 2048 && !self.can_soft_deopt_cold()))
                    && !self.in_osr_tail
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let key_val = self.reg_val(key);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    return Ok(false);
                }
                self.emit_cold_unreached_or_needs_fb(pc)
            }
            IcPlan::Mono(MonoIc::DenseElementStore) => {
                if !self.in_inline_ctor() && self.frame.cur_strict == self.outer_strict {
                    self.b.emit_void(
                        Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
                        Some(fs),
                    );
                    let key_val = self.reg_val(key);
                    let idx = self.guard_unbox_i32(key, fs);
                    let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
                    let proto_ref = self.consts.intern(self.frame.snap.array_proto);
                    let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

                    let is_arr = self.b.emit_val(Op::TestDenseArray(obj, proto_ref), None);
                    let chk_elems = self.b.create_block();
                    self.b.br(is_arr, chk_elems, slow_bb);

                    self.b.switch_to_block(chk_elems);
                    let elems = self.b.emit_val(
                        Op::LoadField(
                            obj,
                            FieldKind::Fixed,
                            u32_off(OBJECT_ELEMENTS_OFFSET),
                            Repr::Tagged,
                        ),
                        None,
                    );
                    let null_v = self.c_val(ConstVal::Null);
                    let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
                    let chk_bounds = self.b.create_block();
                    self.b.br(is_null, slow_bb, chk_bounds);

                    self.b.switch_to_block(chk_bounds);
                    let cap = self.b.emit_val(
                        Op::LoadField(
                            elems,
                            FieldKind::Fixed,
                            u32_off(ELEMENTS_CAPACITY_OFFSET),
                            Repr::Int32,
                        ),
                        None,
                    );
                    let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, cap), None);
                    let chk_len = self.b.create_block();
                    self.b.br(in_cap, chk_len, slow_bb);

                    self.b.switch_to_block(chk_len);
                    let len = self
                        .b
                        .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
                    let in_len = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, len), None);
                    let chk_store = self.b.create_block();
                    self.b.br(in_len, chk_store, slow_bb);

                    self.b.switch_to_block(chk_store);
                    let store_ok = self.b.emit_val(Op::TestDenseStore(obj, elems, val), None);
                    let chk_rc = self.b.create_block();
                    self.b.br(store_ok, chk_rc, slow_bb);

                    // Skip `LoadElement + TestNotRc` completely when `ElementsFlags::HAS_RC` is
                    // clear (all numeric/object arrays), avoiding an 8B RAM read per store.
                    self.b.switch_to_block(chk_rc);
                    let eflags = self.b.emit_val(
                        Op::LoadField(
                            elems,
                            FieldKind::Fixed,
                            u32_off(ELEMENTS_FLAGS_OFFSET),
                            Repr::Int32,
                        ),
                        None,
                    );
                    let rc_bit = self.c_i32(2);
                    let has_rc = self
                        .b
                        .emit_val(Op::BitOpI32(BitOp::And, eflags, rc_bit), None);
                    let zero = self.c_i32(0);
                    let no_rc = self.b.emit_val(Op::CmpI32(IntCmp::Eq, has_rc, zero), None);
                    let chk_old = self.b.create_block();
                    let fast_bb = self.b.create_block();
                    self.b.br(no_rc, fast_bb, chk_old);

                    self.b.switch_to_block(chk_old);
                    let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                    let old_not_rc = self.b.emit_val(Op::TestNotRc(old), None);
                    self.b.br(old_not_rc, fast_bb, slow_bb);

                    self.b.switch_to_block(fast_bb);
                    let wb = self.may_be_object(value);
                    self.b
                        .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                    self.b.jmp(merge_bb);

                    self.b.switch_to_block(slow_bb);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    self.b.jmp(merge_bb);

                    self.b.switch_to_block(merge_bb);
                    return Ok(false);
                }
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                self.b
                    .emit_void(Op::GuardDenseStore(obj, elems, val), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(old), Some(fs));
                self.b.emit_void(Op::GuardNotRc(old), Some(fs));
                let wb = self.may_be_object(value);
                self.b
                    .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementStore(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let unboxed = match kind.repr_and_type().0 {
                    Repr::Float64 => self.guard_unbox_f64(value, fs),
                    Repr::Int32 => {
                        if self.frame.state_ty[usize::from(value)] == TypeSet::DOUBLE {
                            let f = self.guard_unbox_f64(value, fs);
                            self.b.emit_val(Op::TruncateToInt32(f), None)
                        } else {
                            self.guard_unbox_i32(value, fs)
                        }
                    }
                    _ => return Err(BuildFailure::Unsupported),
                };
                self.b
                    .emit_void(Op::StoreTypedRaw(data, idx, unboxed, kind), None);
                Ok(false)
            }
            _ => {
                if !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let key_val = self.reg_val(key);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }
}

//! Arithmetic, bitwise, comparison, branch, and `typeof`-fusion MIR emitters for [`GraphCtx`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::RawValue;
use boa_jit_abi::{RuntimeFn, compare_bits, type_bits};
use boa_mir::{
    BitOp, BlockId, ConstVal, DeoptReason, FloatCmp, FsId, IntCmp, IntrinsicOp, JsTypeTag,
    ObjKindTest, OnOverflow, Op, Repr, Terminator, TypeSet, ValueId,
};

use boa_core::vm::opcode::{Address, IndexOperand, Instruction, RegisterOperand};

use super::{BinOperands, GraphCtx, NullishJump, NumBin, RelCmp};

impl GraphCtx {
    pub(in crate::opt) fn guard_unbox_i32(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let v = self.reg_val(reg);
        self.b.emit_void(Op::GuardInt32(v), Some(fs));
        self.b.emit_val(Op::UnboxInt32(v), None)
    }

    pub(in crate::opt) fn guard_unbox_f64(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let v = self.reg_val(reg);
        self.b.emit_void(Op::GuardNumber(v), Some(fs));
        self.b.emit_val(Op::UnboxFloat64(v), None)
    }

    pub(in crate::opt) fn box_set_i32(&mut self, dst: RegisterOperand, val: ValueId) {
        let boxed = self.b.emit_val(Op::BoxInt32(val), None);
        self.set_reg(dst, boxed, TypeSet::INT32);
    }

    pub(in crate::opt) fn box_set_f64(&mut self, dst: RegisterOperand, val: ValueId) {
        let boxed = self.b.emit_val(Op::BoxFloat64(val), None);
        self.set_reg(dst, boxed, TypeSet::DOUBLE);
    }

    pub(super) fn emit_const_i32(&mut self, dst: RegisterOperand, val: i32) {
        let c = self.c_i32(val);
        self.box_set_i32(dst, c);
    }

    pub(super) fn emit_const_f64(&mut self, dst: RegisterOperand, val: f64) {
        let c = self.c_f64(val);
        self.box_set_f64(dst, c);
    }

    pub(super) fn emit_num_bin(
        &mut self,
        op: NumBin,
        ops: BinOperands,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let (dst, lhs, rhs, slot) = ops;
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let non_num = bits & (type_bits::STRING | type_bits::BIGINT | type_bits::OTHER);
        let l_str = self.frame.state_ty[usize::from(lhs)] == TypeSet::STRING;
        let r_str = self.frame.state_ty[usize::from(rhs)] == TypeSet::STRING;
        if matches!(op, NumBin::Add) && (non_num != 0 || l_str || r_str) && !self.in_inline_ctor() {
            let after_fs = self.after_call_frame_state(next_pc, dst)?;
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            let is_owned_append =
                self.frame.inline_frame.is_none() && self.owned_str_append_pcs.contains(&pc);
            let rt_fn = if is_owned_append {
                self.is_pure_read_only = false;
                RuntimeFn::StringAppendOwned
            } else {
                RuntimeFn::AddGeneric
            };
            let res = self
                .b
                .emit_val(Op::CallRuntime(rt_fn, vec![lv, rv]), Some(after_fs));
            let res_ty = if l_str || r_str || is_owned_append {
                TypeSet::STRING
            } else {
                TypeSet::ANY_JS
            };
            self.set_reg(dst, res, res_ty);
            return Some(false);
        }
        let use_float = matches!(op, NumBin::Div)
            || (bits & (type_bits::DOUBLE | type_bits::INT32_OVERFLOWED)) != 0
            || self.frame.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.frame.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;

        if non_num != 0 || l_str || r_str || (matches!(op, NumBin::Mod) && use_float) {
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::TypeMismatch,
            });
            return Some(true);
        }
        if use_float {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            let mir_op = match op {
                NumBin::Add => Op::AddF64(a, b),
                NumBin::Sub => Op::SubF64(a, b),
                NumBin::Mul => Op::MulF64(a, b),
                NumBin::Div => Op::DivF64(a, b),
                NumBin::Mod => unreachable!(),
            };
            let res = self.b.emit_val(mir_op, None);
            self.box_set_f64(dst, res);
            return Some(false);
        }
        let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
        if matches!(op, NumBin::Mod) {
            let zero = self.c_i32(0);
            let non_neg = self.b.emit_val(Op::CmpI32(IntCmp::Ge, a, zero), None);
            self.emit_deopt_if_false(non_neg, fs, DeoptReason::Overflow);
        }
        let mir_op = match op {
            NumBin::Add => Op::AddI32(a, b, OnOverflow::Deopt),
            NumBin::Sub => Op::SubI32(a, b, OnOverflow::Deopt),
            NumBin::Mul => Op::MulI32(a, b, OnOverflow::Deopt),
            NumBin::Mod => Op::ModI32(a, b, OnOverflow::Deopt),
            NumBin::Div => unreachable!(),
        };
        let res = self.b.emit_val(mir_op, Some(fs));
        self.box_set_i32(dst, res);
        Some(false)
    }

    fn guard_to_i32_for_bit(
        &mut self,
        reg: RegisterOperand,
        allow_float: bool,
        fs: FsId,
    ) -> ValueId {
        if allow_float && self.frame.state_ty[usize::from(reg)] != TypeSet::INT32 {
            let f = self.guard_unbox_f64(reg, fs);
            let abs_f = self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::MathAbsF64(f)), None);
            // `2^63`: every finite `f64` with `|f| < 2^63` has `|trunc(f)| <= 2^63 - 1024 <= i64::MAX`,
            // so `TruncateToInt32(f)` (`fcvt_to_sint(I64) as i32`) is 100% bit-exact with ECMA-262
            // `ToInt32(f)`. NaN / Inf / `|f| >= 2^63` compare false and deoptimize to T1/T0.
            let limit = self.c_f64(9_223_372_036_854_775_808.0);
            let in_range = self
                .b
                .emit_val(Op::CmpF64(FloatCmp::Lt, abs_f, limit), None);
            self.emit_deopt_if_false(in_range, fs, DeoptReason::Overflow);
            return self.b.emit_val(Op::TruncateToInt32(f), None);
        }
        self.guard_unbox_i32(reg, fs)
    }

    pub(super) fn emit_bit(&mut self, op: BitOp, ops: BinOperands, pc: u32) -> Option<()> {
        let (dst, lhs, rhs, slot) = ops;
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let allow_float = (bits & (type_bits::DOUBLE | type_bits::INT32_OVERFLOWED)) != 0
            || self.frame.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.frame.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;
        let a = self.guard_to_i32_for_bit(lhs, allow_float, fs);
        let b = self.guard_to_i32_for_bit(rhs, allow_float, fs);
        let res = self.b.emit_val(Op::BitOpI32(op, a, b), None);
        if matches!(op, BitOp::Ushr) {
            let zero = self.c_i32(0);
            let fits_i32 = self.b.emit_val(Op::CmpI32(IntCmp::Ge, res, zero), None);
            if allow_float {
                let (i32_bb, f64_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let out_param = self.b.add_block_param(
                    merge_bb,
                    Repr::Tagged,
                    TypeSet::INT32.union(TypeSet::DOUBLE),
                );
                self.b.br(fits_i32, i32_bb, f64_bb);
                self.b.switch_to_block(i32_bb);
                let boxed_int = self.b.emit_val(Op::BoxInt32(res), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![boxed_int],
                });
                self.b.switch_to_block(f64_bb);
                let as_f64 = self.b.emit_val(Op::Uint32ToFloat64(res), None);
                let boxed_float = self.b.emit_val(Op::BoxFloat64(as_f64), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![boxed_float],
                });
                self.b.switch_to_block(merge_bb);
                self.set_reg(dst, out_param, TypeSet::INT32.union(TypeSet::DOUBLE));
                return Some(());
            }
            self.emit_deopt_if_false(fits_i32, fs, DeoptReason::Overflow);
        }
        self.box_set_i32(dst, res);
        Some(())
    }

    pub(super) fn emit_inc_dec(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        pc: u32,
    ) -> Option<()> {
        let fs = self.frame_state(pc)?;
        if self.frame.state_ty[usize::from(src)] == TypeSet::DOUBLE {
            let (a, one) = (self.guard_unbox_f64(src, fs), self.c_f64(1.0));
            let res = self.b.emit_val(
                if is_inc {
                    Op::AddF64(a, one)
                } else {
                    Op::SubF64(a, one)
                },
                None,
            );
            self.box_set_f64(dst, res);
            return Some(());
        }
        let (a, one) = (self.guard_unbox_i32(src, fs), self.c_i32(1));
        let op = if is_inc {
            Op::AddI32(a, one, OnOverflow::Deopt)
        } else {
            Op::SubI32(a, one, OnOverflow::Deopt)
        };
        let res = self.b.emit_val(op, Some(fs));
        self.box_set_i32(dst, res);
        Some(())
    }

    pub(super) fn emit_neg(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let fs = self.frame_state(pc)?;
        if self.frame.state_ty[usize::from(value)] != TypeSet::INT32 {
            let (f, m1) = (self.guard_unbox_f64(value, fs), self.c_f64(-1.0));
            let res = self.b.emit_val(Op::MulF64(f, m1), None);
            self.box_set_f64(value, res);
            return Some(());
        }
        let (x, zero) = (self.guard_unbox_i32(value, fs), self.c_i32(0));
        let non_zero = self.b.emit_val(Op::CmpI32(IntCmp::Ne, x, zero), None);
        self.emit_deopt_if_false(non_zero, fs, DeoptReason::Overflow);
        let res = self
            .b
            .emit_val(Op::SubI32(zero, x, OnOverflow::Deopt), Some(fs));
        self.box_set_i32(value, res);
        Some(())
    }

    pub(super) fn emit_bit_not(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let fs = self.frame_state(pc)?;
        let (x, m1) = (self.guard_unbox_i32(value, fs), self.c_i32(-1));
        let res = self.b.emit_val(Op::BitOpI32(BitOp::Xor, x, m1), None);
        self.box_set_i32(value, res);
        Some(())
    }

    pub(super) fn emit_logical_not(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let cur = self.reg_val(value);
        if let Some(&(raw_cond, inverted)) = self.bool_conds.get(&cur) {
            let boxed = self.box_bool_inverted(raw_cond, !inverted);
            self.set_reg(value, boxed, TypeSet::BOOL);
            return Some(());
        }
        let fs = self.frame_state(pc)?;
        let cond = self.emit_to_bool_fast(value, fs);
        let boxed = self.box_bool_inverted(cond, true);
        self.set_reg(value, boxed, TypeSet::BOOL);
        Some(())
    }

    pub(in crate::opt) fn seed_block_latin1_chars(&mut self, leader_pc: u32) {
        if self.frame.inline_frame.is_some() {
            return;
        }
        let Some(&mask) = self.latin1_char_reg_in.get(&leader_pc) else {
            return;
        };
        if mask == 0 {
            return;
        }
        let limit = (self.frame.reg_count + 1).min(128);
        let mut bits = mask;
        while bits != 0 {
            let idx = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if idx < limit {
                let val = self.frame.state[idx];
                self.frame.state_ty[idx] = TypeSet::STRING;
                self.perm_str_vals.insert(val);
                self.latin1_char_vals.entry(val).or_insert(None);
            }
        }
    }

    fn latin1_char_byte_val(&mut self, reg: RegisterOperand) -> Option<ValueId> {
        let v = self.reg_val(reg);
        let opt_byte = *self.latin1_char_vals.get(&v)?;
        Some(match opt_byte {
            Some(b) => self.c_i32(i32::from(b)),
            None => self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::Latin1CharByte(v)), None),
        })
    }

    pub(super) fn emit_case(
        &mut self,
        address: Address,
        value: RegisterOperand,
        condition: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        if !self.frame.vstack.is_empty() {
            return None;
        }
        let cond = self.emit_strict_eq_bool_inner(value, condition, None, pc)?;
        let jump_bb = *self.frame.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.frame.pc_to_block.get(&next_pc)?;
        self.branch_state(cond, jump_bb, fall_bb);
        Some(true)
    }

    fn emit_cmp_bool(
        &mut self,
        op: RelCmp,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let (l_ty, r_ty) = (
            self.frame.state_ty[usize::from(lhs)],
            self.frame.state_ty[usize::from(rhs)],
        );
        let has_str = l_ty == TypeSet::STRING
            || r_ty == TypeSet::STRING
            || (bits & compare_bits::STRING) != 0;
        if has_str {
            if self.latin1_char_vals.contains_key(&self.reg_val(lhs))
                && self.latin1_char_vals.contains_key(&self.reg_val(rhs))
                && let (Some(a), Some(b)) = (
                    self.latin1_char_byte_val(lhs),
                    self.latin1_char_byte_val(rhs),
                )
            {
                return Some(self.b.emit_val(Op::CmpI32(op.to_int(), a, b), None));
            }
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_void(Op::GuardString(lv), Some(fs));
            self.b.emit_void(Op::GuardString(rv), Some(fs));
            let cmp_raw = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::StringCmp, vec![lv, rv]),
                Some(fs),
            );
            let cmp_i32 = self.b.emit_val(Op::UnboxInt32(cmp_raw), None);
            let zero = self.c_i32(0);
            return Some(
                self.b
                    .emit_val(Op::CmpI32(op.to_int(), cmp_i32, zero), None),
            );
        }
        let use_float = (bits & compare_bits::NUMBER) != 0
            || l_ty == TypeSet::DOUBLE
            || r_ty == TypeSet::DOUBLE;
        if use_float {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            return Some(self.b.emit_val(Op::CmpF64(op.to_float(), a, b), None));
        }
        let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
        Some(self.b.emit_val(Op::CmpI32(op.to_int(), a, b), None))
    }

    pub(super) fn emit_cmp_store(
        &mut self,
        op: RelCmp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<()> {
        let (cond, invert) = match op {
            RelCmp::StrictEq => (self.emit_strict_eq_bool(lhs, rhs, slot, pc)?, false),
            RelCmp::StrictNe => (self.emit_strict_eq_bool(lhs, rhs, slot, pc)?, true),
            RelCmp::AbstractEq => (self.emit_abstract_eq_bool(lhs, rhs, slot, pc)?, false),
            RelCmp::AbstractNe => (self.emit_abstract_eq_bool(lhs, rhs, slot, pc)?, true),
            RelCmp::Lt | RelCmp::Le | RelCmp::Gt | RelCmp::Ge => {
                (self.emit_cmp_bool(op, lhs, rhs, slot, pc)?, false)
            }
        };
        let boxed = self.box_bool_inverted(cond, invert);
        self.set_reg(dst, boxed, TypeSet::BOOL);
        Some(())
    }

    pub(super) fn emit_strict_eq_bool(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        self.emit_strict_eq_bool_inner(lhs, rhs, Some(slot), pc)
    }

    /// Fuses `typeof x ===/!==/==/!= "<type>"` into branchless `TestTypeTag` or `TestObjKind`
    /// with a cold runtime fallback for `Proxy`/`Host`/`Boxed` objects so the unused
    /// `CallRuntime(RuntimeFn::TypeOf)` on the hot path is eliminated by MIR DCE.
    /// Returns `true` when `Instruction::TypeOf { value }` is immediately followed (possibly
    /// across one pure constant-string `StoreLiteral` into a distinct register) by a strict/loose
    /// comparison that consumes `value` and leaves it dead afterward.
    pub(super) fn is_typeof_immediately_compared(
        &self,
        value: RegisterOperand,
        block_tail: &[super::DecodedInst],
    ) -> bool {
        let reg = usize::from(value);
        let is_dead_after = |next_pc: u32, dst_opt: Option<RegisterOperand>| -> bool {
            if dst_opt.is_some_and(|d| usize::from(d) == reg) {
                return true;
            }
            if reg >= self.frame.reg_count || reg >= 128 {
                return false;
            }
            let mask = self
                .frame
                .live_in
                .get(&next_pc)
                .copied()
                .unwrap_or(u128::MAX);
            ((mask >> reg) & 1) == 0
        };
        let check_cmp = |item: &super::DecodedInst, lit_reg_opt: Option<usize>| -> bool {
            match item.instr {
                Instruction::StrictEq { dst, lhs, rhs, .. }
                | Instruction::StrictNotEq { dst, lhs, rhs, .. }
                | Instruction::Eq { dst, lhs, rhs, .. }
                | Instruction::NotEq { dst, lhs, rhs, .. } => {
                    let (l, r) = (usize::from(lhs), usize::from(rhs));
                    let other = if l == reg {
                        r
                    } else if r == reg {
                        l
                    } else {
                        return false;
                    };
                    let other_is_str = lit_reg_opt == Some(other)
                        || self.const_str_vals.contains_key(&self.frame.state[other]);
                    other_is_str && is_dead_after(item.next_pc, Some(dst))
                }
                Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                    let (l, r) = (usize::from(lhs), usize::from(rhs));
                    let other = if l == reg {
                        r
                    } else if r == reg {
                        l
                    } else {
                        return false;
                    };
                    let other_is_str = lit_reg_opt == Some(other)
                        || self.const_str_vals.contains_key(&self.frame.state[other]);
                    other_is_str
                        && is_dead_after(item.next_pc, None)
                        && is_dead_after(u32::from(address), None)
                }
                _ => false,
            }
        };
        let Some(first) = block_tail.first() else {
            return false;
        };
        if check_cmp(first, None) {
            return true;
        }
        if let Instruction::StoreLiteral { dst, index } = first.instr
            && usize::from(dst) != reg
            && self
                .frame
                .snap
                .string_literals
                .get(usize::from(index))
                .and_then(|o| o.as_ref())
                .is_some()
            && let Some(second) = block_tail.get(1)
        {
            return check_cmp(second, Some(usize::from(dst)));
        }
        if let Instruction::Move { dst, src } = first.instr
            && usize::from(dst) != reg
            && usize::from(src) != reg
            && let Some(second) = block_tail.get(1)
        {
            return check_cmp(second, None);
        }
        false
    }

    pub(in crate::opt) fn can_keep_deferred_typeof(&self, instr: &Instruction) -> bool {
        let Some((reg, _, _)) = self.deferred_typeof else {
            return false;
        };
        match *instr {
            Instruction::StoreLiteral { dst, .. } => usize::from(dst) != reg,
            Instruction::Move { dst, src } => usize::from(dst) != reg && usize::from(src) != reg,
            Instruction::StrictEq { lhs, rhs, .. }
            | Instruction::StrictNotEq { lhs, rhs, .. }
            | Instruction::Eq { lhs, rhs, .. }
            | Instruction::NotEq { lhs, rhs, .. }
            | Instruction::JumpIfNotEqual { lhs, rhs, .. } => {
                usize::from(lhs) == reg || usize::from(rhs) == reg
            }
            _ => false,
        }
    }

    pub(in crate::opt) fn flush_deferred_typeof(&mut self) {
        if let Some((reg, v, pre_fs)) = self.deferred_typeof.take() {
            let res = self
                .b
                .emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![v]), None);
            self.typeof_src_vals.insert(res, v);
            self.recent_typeof_fs = pre_fs.map(|fs| (res, fs));
            self.frame.state[reg] = res;
            self.frame.state_ty[reg] = TypeSet::STRING;
            self.frame.reg_known_fns[reg] = None;
        }
    }

    pub(super) fn try_emit_typeof_cmp(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
    ) -> Option<ValueId> {
        let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
        let (orig_v, lit_val, lit_str, pre_fs) =
            if let Some((def_reg, src, pre_fs)) = self.deferred_typeof {
                if usize::from(lhs) == def_reg
                    && let Some(s) = self.const_str_vals.get(&rv).cloned()
                {
                    self.deferred_typeof = None;
                    (src, rv, s, pre_fs)
                } else if usize::from(rhs) == def_reg
                    && let Some(s) = self.const_str_vals.get(&lv).cloned()
                {
                    self.deferred_typeof = None;
                    (src, lv, s, pre_fs)
                } else {
                    self.flush_deferred_typeof();
                    return None;
                }
            } else {
                let (ty_res, orig_v, lit_val, lit_str) = if let Some(&src) =
                    self.typeof_src_vals.get(&lv)
                    && let Some(s) = self.const_str_vals.get(&rv).cloned()
                {
                    (lv, src, rv, s)
                } else if let Some(&src) = self.typeof_src_vals.get(&rv)
                    && let Some(s) = self.const_str_vals.get(&lv).cloned()
                {
                    (rv, src, lv, s)
                } else {
                    self.recent_typeof_fs = None;
                    return None;
                };
                let pre_fs = self
                    .recent_typeof_fs
                    .take()
                    .filter(|&(r, _)| r == ty_res)
                    .map(|(_, fs)| fs);
                (orig_v, lit_val, lit_str, pre_fs)
            };
        let tag = match lit_str.as_str().as_latin1() {
            Some(b"number") => Some(JsTypeTag::Number),
            Some(b"string") => Some(JsTypeTag::String),
            Some(b"boolean") => Some(JsTypeTag::Boolean),
            Some(b"symbol") => Some(JsTypeTag::Symbol),
            Some(b"bigint") => Some(JsTypeTag::BigInt),
            #[cfg(not(feature = "annex-b"))]
            Some(b"undefined") => Some(JsTypeTag::Undefined),
            #[cfg(feature = "annex-b")]
            Some(b"undefined") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfUndefined,
                    pre_fs,
                ));
            }
            Some(b"object") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfObject,
                    pre_fs,
                ));
            }
            Some(b"function") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfFunction,
                    pre_fs,
                ));
            }
            _ => return Some(self.c_val(ConstVal::Bool(false))),
        };
        tag.map(|t| {
            self.b
                .emit_val(Op::Intrinsic(IntrinsicOp::TestTypeTag(orig_v, t)), None)
        })
    }

    fn emit_typeof_obj_kind_bool(
        &mut self,
        orig_v: ValueId,
        lit_val: ValueId,
        kind: ObjKindTest,
        pre_fs: Option<FsId>,
    ) -> ValueId {
        let k = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::TestObjKind(orig_v, kind)), None);
        let two = self.c_i32(2);
        if let Some(fs) = pre_fs {
            let is_fast = self.b.emit_val(Op::CmpI32(IntCmp::Ne, k, two), None);
            self.emit_deopt_if_false(is_fast, fs, DeoptReason::GuardFail);
            let one = self.c_i32(1);
            return self.b.emit_val(Op::CmpI32(IntCmp::Eq, k, one), None);
        }
        let is_slow = self.b.emit_val(Op::CmpI32(IntCmp::Eq, k, two), None);
        let (fast_bb, slow_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let out = self.b.add_block_param(merge_bb, Repr::Bool, TypeSet::BOOL);
        self.b.br(is_slow, slow_bb, fast_bb);

        self.b.switch_to_block(fast_bb);
        let one = self.c_i32(1);
        let fast_res = self.b.emit_val(Op::CmpI32(IntCmp::Eq, k, one), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![fast_res],
        });

        self.b.switch_to_block(slow_bb);
        let slow_ty = self
            .b
            .emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![orig_v]), None);
        let raw_eq = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::StrictEq, vec![slow_ty, lit_val]),
            None,
        );
        let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
        let slow_res = self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        out
    }

    fn emit_strict_eq_bool_inner(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: Option<IndexOperand>,
        pc: u32,
    ) -> Option<ValueId> {
        if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            return Some(fused);
        }
        let (l_ty, r_ty) = (
            self.frame.state_ty[usize::from(lhs)],
            self.frame.state_ty[usize::from(rhs)],
        );
        let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
        if self.latin1_char_vals.contains_key(&lv)
            && self.latin1_char_vals.contains_key(&rv)
            && let (Some(a), Some(b)) = (
                self.latin1_char_byte_val(lhs),
                self.latin1_char_byte_val(rhs),
            )
        {
            return Some(self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None));
        }
        if self.perm_str_vals.contains(&lv) && self.perm_str_vals.contains(&rv) {
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        if let Some((other, len, packed)) = self.short_latin1_const_pair(lv, rv) {
            let fs = self.frame_state(pc)?;
            return Some(self.emit_short_latin1_strict_eq(lv, rv, other, len, packed, fs));
        }
        if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        let fs = self.frame_state(pc)?;
        let bits = slot.map_or(0, |s| self.slot_bits(s));
        let has_id_only = (bits
            & (compare_bits::RECEIVER | compare_bits::NULLISH | compare_bits::OTHER))
            != 0
            && (bits & (compare_bits::INT32 | compare_bits::NUMBER | compare_bits::STRING)) == 0;
        if has_id_only {
            self.emit_guard_identity_safe(lv, fs);
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        let has_str = l_ty == TypeSet::STRING
            || r_ty == TypeSet::STRING
            || (bits & compare_bits::STRING) != 0;
        if has_str {
            let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
            let safe_bit_eq = l_ty == TypeSet::STRING
                || r_ty == TypeSet::STRING
                || (bits & compare_bits::NUMBER) == 0;
            if safe_bit_eq {
                let same = self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None);
                let (eq_bb, slow_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let out = self.b.add_block_param(merge_bb, Repr::Bool, TypeSet::BOOL);
                self.b.br(same, eq_bb, slow_bb);
                self.b.switch_to_block(eq_bb);
                let t_bool = self.c_val(ConstVal::Bool(true));
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![t_bool],
                });
                self.b.switch_to_block(slow_bb);
                let raw_eq = self
                    .b
                    .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
                let is_t = self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![is_t],
                });
                self.b.switch_to_block(merge_bb);
                return Some(out);
            }
            let raw_eq = self
                .b
                .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None));
        }
        let has_non_num = (bits
            & (compare_bits::SYMBOL
                | compare_bits::RECEIVER
                | compare_bits::NULLISH
                | compare_bits::OTHER))
            != 0;
        if let Some(slot) = slot
            && !has_non_num
            && (bits & (compare_bits::INT32 | compare_bits::NUMBER)) != 0
        {
            return self.emit_cmp_bool(RelCmp::StrictEq, lhs, rhs, slot, pc);
        }
        if !has_non_num && (l_ty == TypeSet::DOUBLE || r_ty == TypeSet::DOUBLE) {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            return Some(self.b.emit_val(Op::CmpF64(FloatCmp::Eq, a, b), None));
        }
        if !has_non_num && (l_ty == TypeSet::INT32 || r_ty == TypeSet::INT32) {
            let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
            return Some(self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None));
        }
        let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
        let raw_eq = self
            .b
            .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
        Some(self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None))
    }

    fn short_latin1_const_pair(&self, lv: ValueId, rv: ValueId) -> Option<(ValueId, u8, u64)> {
        let pack = |val: ValueId| -> Option<(u8, u64)> {
            let s = self.const_str_vals.get(&val)?;
            let js = s.as_str();
            let bytes = js.as_latin1()?;
            if bytes.len() > 8 {
                return None;
            }
            let mut packed = 0u64;
            for (i, &b) in bytes.iter().enumerate() {
                packed |= u64::from(b) << (i * 8);
            }
            Some((bytes.len() as u8, packed))
        };
        if let Some((len, packed)) = pack(rv) {
            return Some((lv, len, packed));
        }
        if let Some((len, packed)) = pack(lv) {
            return Some((rv, len, packed));
        }
        None
    }

    fn emit_short_latin1_strict_eq(
        &mut self,
        lv: ValueId,
        rv: ValueId,
        other: ValueId,
        len: u8,
        packed: u64,
        fs: FsId,
    ) -> ValueId {
        let same = self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None);
        let eq_bb = self.b.create_block();
        let check_bb = self.b.create_block();
        let fast_bb = self.b.create_block();
        let slow_bb = self.b.create_block();
        let merge_bb = self.b.create_block();
        let out = self.b.add_block_param(merge_bb, Repr::Bool, TypeSet::BOOL);

        self.b.br(same, eq_bb, check_bb);

        self.b.switch_to_block(eq_bb);
        let t_bool = self.c_val(ConstVal::Bool(true));
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![t_bool],
        });

        self.b.switch_to_block(check_bb);
        let code = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::StringEqShortLatin1(other, len, packed)),
            None,
        );
        let c2 = self.c_i32(2);
        let is_fast = self.b.emit_val(Op::CmpI32(IntCmp::Lt, code, c2), None);
        self.b.br(is_fast, fast_bb, slow_bb);

        self.b.switch_to_block(fast_bb);
        let c0 = self.c_i32(0);
        let fast_eq = self.b.emit_val(Op::CmpI32(IntCmp::Ne, code, c0), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![fast_eq],
        });

        self.b.switch_to_block(slow_bb);
        let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
        let raw_eq = self
            .b
            .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
        let slow_eq = self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_eq],
        });

        self.b.switch_to_block(merge_bb);
        out
    }

    pub(super) fn emit_abstract_eq_bool(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            return Some(fused);
        }
        let (l_ty, r_ty) = (
            self.frame.state_ty[usize::from(lhs)],
            self.frame.state_ty[usize::from(rhs)],
        );
        let l_nullish = matches!(l_ty, TypeSet::NULL | TypeSet::UNDEFINED);
        let r_nullish = matches!(r_ty, TypeSet::NULL | TypeSet::UNDEFINED);
        if l_nullish || r_nullish {
            let other = if l_nullish {
                self.reg_val(rhs)
            } else {
                self.reg_val(lhs)
            };
            let fs = self.frame_state(pc)?;
            return Some(self.emit_is_nullish_abstract(other, fs));
        }
        let bits = self.slot_bits(slot);
        if bits != 0
            && (bits & compare_bits::RECEIVER) != 0
            && (bits & !compare_bits::RECEIVER) == 0
        {
            let fs = self.frame_state(pc)?;
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_void(Op::GuardObject(lv), Some(fs));
            self.b.emit_void(Op::GuardObject(rv), Some(fs));
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        self.emit_cmp_bool(RelCmp::AbstractEq, lhs, rhs, slot, pc)
    }

    fn emit_guard_identity_safe(&mut self, v: ValueId, fs: FsId) {
        let ok_bb = self.b.create_block();
        for raw in [
            RawValue::NULL,
            RawValue::UNDEFINED,
            RawValue::TRUE,
            RawValue::FALSE,
        ] {
            let next_bb = self.b.create_block();
            let c = self.c_val(ConstVal::Raw(raw));
            let hit = self.b.emit_val(Op::CmpTaggedIdentity(v, c), None);
            self.b.br(hit, ok_bb, next_bb);
            self.b.switch_to_block(next_bb);
        }
        self.b.emit_void(Op::GuardObject(v), Some(fs));
        self.b.jmp(ok_bb);
        self.b.switch_to_block(ok_bb);
    }

    fn emit_is_nullish_abstract(&mut self, v: ValueId, fs: FsId) -> ValueId {
        let merge = self.b.create_block();
        let res = self.b.add_block_param(merge, Repr::Bool, TypeSet::BOOL);
        let t_val = self.c_val(ConstVal::Bool(true));
        let f_val = self.c_val(ConstVal::Bool(false));
        for raw in [RawValue::NULL, RawValue::UNDEFINED] {
            let next = self.b.create_block();
            let c = self.c_val(ConstVal::Raw(raw));
            let hit = self.b.emit_val(Op::CmpTaggedIdentity(v, c), None);
            self.b.terminate(Terminator::Branch {
                cond: hit,
                then_target: merge,
                then_args: vec![t_val],
                else_target: next,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(next);
        }
        // Under Annex B, `IsHTMLDDA` objects (InstanceType::Host) are loosely equal to null/undefined.
        #[cfg(feature = "annex-b")]
        {
            let _ = self.b.emit_val(Op::ToBool(v), Some(fs));
        }
        #[cfg(not(feature = "annex-b"))]
        let _ = fs;
        self.b.terminate(Terminator::Jump {
            target: merge,
            args: vec![f_val],
        });
        self.b.switch_to_block(merge);
        res
    }

    pub(super) fn emit_fused_jump(
        &mut self,
        op: RelCmp,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        span: (u32, u32),
    ) -> Option<bool> {
        let (pc, next_pc) = span;
        let cond = self.emit_cmp_bool(op, lhs, rhs, slot, pc)?;
        let jump_bb = *self.frame.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.frame.pc_to_block.get(&next_pc)?;
        // `JumpIfNot*` jumps when comparison is `false` (including `NaN`).
        self.branch_state(cond, fall_bb, jump_bb);
        Some(true)
    }

    pub(super) fn emit_jump_truthy(
        &mut self,
        jump_if_true: bool,
        address: Address,
        value: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let v = self.reg_val(value);
        let (cond, eff_jump_if_true) = if let Some(&(raw_cond, inverted)) = self.bool_conds.get(&v)
        {
            (raw_cond, jump_if_true ^ inverted)
        } else {
            let fs = self.frame_state(pc)?;
            (self.emit_to_bool_fast(value, fs), jump_if_true)
        };
        let jump_bb = *self.frame.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.frame.pc_to_block.get(&next_pc)?;
        let (then_target, else_target) = if eff_jump_if_true {
            (jump_bb, fall_bb)
        } else {
            (fall_bb, jump_bb)
        };
        self.branch_state(cond, then_target, else_target);
        Some(true)
    }

    pub(super) fn branch_state(
        &mut self,
        cond: ValueId,
        then_target: BlockId,
        else_target: BlockId,
    ) {
        self.b.terminate(Terminator::Branch {
            cond,
            then_target,
            then_args: self.frame.state.clone(),
            else_target,
            else_args: self.frame.state.clone(),
        });
    }

    pub(super) fn emit_jump_nullish(
        &mut self,
        kind: NullishJump,
        address: Address,
        value: RegisterOperand,
        next_pc: u32,
    ) -> Option<bool> {
        if !self.frame.vstack.is_empty() {
            return None;
        }
        let v = self.reg_val(value);
        let (jump_bb, fall_bb) = (
            *self.frame.pc_to_block.get(&u32::from(address))?,
            *self.frame.pc_to_block.get(&next_pc)?,
        );
        let undef = self.b.emit_val(Op::Const(ConstVal::Undefined), None);
        let is_undef = self.b.emit_val(Op::CmpTaggedIdentity(v, undef), None);
        if matches!(kind, NullishJump::NotUndef) {
            self.branch_state(is_undef, fall_bb, jump_bb);
            return Some(true);
        }
        let (on_null, on_other) = if matches!(kind, NullishJump::Nullish) {
            (jump_bb, fall_bb)
        } else {
            (fall_bb, jump_bb)
        };
        let check_null = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_undef,
            then_target: on_null,
            then_args: self.frame.state.clone(),
            else_target: check_null,
            else_args: Vec::new(),
        });
        self.b.switch_to_block(check_null);
        let null = self.b.emit_val(Op::Const(ConstVal::Null), None);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(v, null), None);
        self.branch_state(is_null, on_null, on_other);
        Some(true)
    }

    fn emit_to_bool_fast(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let (v, ty) = (self.reg_val(reg), self.frame.state_ty[usize::from(reg)]);
        if ty == TypeSet::BOOL {
            let t = self.c_val(ConstVal::Raw(RawValue::TRUE));
            return self.b.emit_val(Op::CmpTaggedIdentity(v, t), None);
        }
        if ty == TypeSet::INT32 {
            let (x, z) = (self.b.emit_val(Op::UnboxInt32(v), None), self.c_i32(0));
            return self.b.emit_val(Op::CmpI32(IntCmp::Ne, x, z), None);
        }
        if matches!(ty, TypeSet::NULL | TypeSet::UNDEFINED) {
            return self.c_val(ConstVal::Bool(false));
        }
        self.b.emit_val(Op::ToBool(v), Some(fs))
    }

    pub(in crate::opt) fn box_bool_inverted(&mut self, cond: ValueId, invert: bool) -> ValueId {
        let (t_bb, f_bb, merge) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let out = self.b.add_block_param(merge, Repr::Tagged, TypeSet::BOOL);
        let (then_raw, else_raw) = if invert {
            (RawValue::FALSE, RawValue::TRUE)
        } else {
            (RawValue::TRUE, RawValue::FALSE)
        };
        self.b.br(cond, t_bb, f_bb);
        for (bb, raw) in [(t_bb, then_raw), (f_bb, else_raw)] {
            self.b.switch_to_block(bb);
            let val = self.b.emit_val(Op::Const(ConstVal::Raw(raw)), None);
            self.b.terminate(Terminator::Jump {
                target: merge,
                args: vec![val],
            });
        }
        self.b.switch_to_block(merge);
        self.bool_conds.insert(out, (cond, invert));
        out
    }

    pub(in crate::opt) fn emit_deopt_if_false(
        &mut self,
        cond: ValueId,
        fs: FsId,
        reason: DeoptReason,
    ) {
        let (ok_bb, deopt_bb) = (self.b.create_block(), self.b.create_block());
        self.b.br(cond, ok_bb, deopt_bb);
        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt { fs, reason });
        self.b.switch_to_block(ok_bb);
    }
}

#[inline]
pub(super) const fn is_identity_safe_ty(ty: TypeSet) -> bool {
    matches!(
        ty,
        TypeSet::NULL | TypeSet::UNDEFINED | TypeSet::BOOL | TypeSet::OBJECT
    )
}

//! Basic-block emission and top-level bytecode instruction dispatch for [`GraphCtx`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::RawValue;
use boa_jit_abi::RuntimeFn;
use boa_mir::{ConstVal, DeoptReason, FloatCmp, IntCmp, Op, Terminator, TypeSet, ValueId};

use boa_core::vm::opcode::{Address, Instruction, RegisterOperand};

use super::emit_ops::is_identity_safe_ty;
use super::{
    BuildFailure, DecodedInst, GraphCtx, NullishJump, as_bit_op, as_cmp_op, as_fused_jump,
    as_num_bin, is_supported_instr,
};

impl GraphCtx {
    pub(in crate::opt) fn emit_blocks(
        &mut self,
        decoded: &[DecodedInst],
        leaders: &[u32],
    ) -> Result<(), BuildFailure> {
        self.emit_blocks_in(decoded, leaders, leaders)
    }

    pub(in crate::opt) fn emit_blocks_in(
        &mut self,
        decoded: &[DecodedInst],
        all_leaders: &[u32],
        reachable: &[u32],
    ) -> Result<(), BuildFailure> {
        for &leader_pc in reachable {
            let pos = all_leaders.binary_search(&leader_pc).unwrap_or(0);
            let next_leader = all_leaders.get(pos + 1).copied();
            let next_pc_bound = next_leader.unwrap_or(u32::MAX);
            let bb = self.frame.pc_to_block[&leader_pc];
            self.b.switch_to_block(bb);
            self.frame.cur_block_is_header = leader_pc == 0;
            self.frame.state = self.frame.block_params[&bb].clone();
            self.frame.state_ty.fill(TypeSet::ANY_JS);
            self.seed_block_latin1_chars(leader_pc);
            for slot in &mut self.frame.reg_known_fns {
                *slot = None;
            }
            self.frame.pending_poly_method = None;
            self.frame.vstack.clear();
            self.frame.binding_stack.clear();
            self.deferred_typeof = None;
            self.recent_typeof_fs = None;
            self.fresh_nursery_objs.clear();

            if let Some(va_entry_fs) = self
                .frame
                .virtual_args
                .as_ref()
                .filter(|va| va.cold_escape_blocks.contains(&leader_pc))
                .map(|va| va.entry_fs)
            {
                let fs = match va_entry_fs {
                    Some(efs) => efs,
                    None => self
                        .frame_state(leader_pc)
                        .ok_or(BuildFailure::Unsupported)?,
                };
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::Unreached,
                });
                continue;
            }

            let start = decoded.partition_point(|d| d.pc < leader_pc);
            let end =
                next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
            let block_slice = &decoded[start..end];
            let mut terminated = false;
            for (idx, item) in block_slice.iter().enumerate() {
                if item.pc >= next_pc_bound || terminated {
                    break;
                }
                if self.frame.inline_frame.is_none() {
                    self.cur_outer_pc = item.pc;
                }
                let ctor_special = self.frame.inline_is_ctor
                    && matches!(
                        item.instr,
                        Instruction::SuperCall { .. }
                            | Instruction::SuperCallDerived
                            | Instruction::BindThisValue { .. }
                    );
                let virtual_args_ok = self.frame.virtual_args.is_some()
                    && matches!(
                        item.instr,
                        Instruction::CreateUnmappedArgumentsObject { .. }
                    );
                if !(is_supported_instr(&item.instr)
                    || self.for_of.is_managed_pc(item.pc)
                    || ctor_special
                    || virtual_args_ok)
                {
                    if !self.frame.cur_block_is_header
                        && self.frame.vstack.is_empty()
                        && self.frame.binding_stack.is_empty()
                        && self.frame.pending_poly_method.is_none()
                        && !self.in_inline_ctor()
                    {
                        let fs = self.frame_state(item.pc).ok_or(BuildFailure::Unsupported)?;
                        self.b.terminate(Terminator::Deopt {
                            fs,
                            reason: DeoptReason::Unreached,
                        });
                        terminated = true;
                        break;
                    }
                    return Err(BuildFailure::Unsupported);
                }
                self.maybe_activate_ctor_tail_frame(item.pc);
                if self.deferred_typeof.is_some() && !self.can_keep_deferred_typeof(&item.instr) {
                    self.flush_deferred_typeof();
                }
                if !self.fresh_nursery_objs.is_empty()
                    && !matches!(
                        item.instr,
                        Instruction::InitInObjectSlot { .. }
                            | Instruction::Move { .. }
                            | Instruction::StoreUndefined { .. }
                            | Instruction::StoreNull { .. }
                            | Instruction::StoreTrue { .. }
                            | Instruction::StoreFalse { .. }
                            | Instruction::StoreZero { .. }
                            | Instruction::StoreOne { .. }
                            | Instruction::StoreInt8 { .. }
                            | Instruction::StoreInt16 { .. }
                            | Instruction::StoreInt32 { .. }
                            | Instruction::StoreFloat { .. }
                            | Instruction::StoreDouble { .. }
                            | Instruction::StoreLiteral { .. }
                            | Instruction::GetArgument { .. }
                            | Instruction::This { .. }
                    )
                {
                    self.fresh_nursery_objs.clear();
                }
                terminated =
                    self.emit_instr(&item.instr, item.pc, item.next_pc, &block_slice[idx + 1..])?;
            }

            if !terminated {
                self.flush_try_vstack()?;
            }
            if !self.frame.vstack.is_empty()
                || !self.frame.binding_stack.is_empty()
                || self.frame.pending_poly_method.is_some()
            {
                return Err(BuildFailure::Unsupported);
            }
            if !terminated {
                if let Some(fallthrough_pc) = next_leader
                    && let Some(&target) = self.frame.pc_to_block.get(&fallthrough_pc)
                {
                    self.b.terminate(Terminator::Jump {
                        target,
                        args: self.frame.state.clone(),
                    });
                } else {
                    self.terminate_return();
                }
            }
        }
        Ok(())
    }

    pub(in crate::opt) fn terminate_return(&mut self) {
        let (ret_val, ret_ty) = if self.frame.inline_is_ctor {
            (self.frame.this_param, TypeSet::OBJECT)
        } else {
            (
                self.frame.state[self.frame.reg_count],
                self.frame.state_ty[self.frame.reg_count],
            )
        };
        if self.frame.inline_frame.is_some() {
            self.frame.inline_ret_ty = self.frame.inline_ret_ty.union(ret_ty);
        }
        if self.frame.inline_in_place {
            self.frame.inline_ret_val = Some(ret_val);
            return;
        }
        if let Some(ret_bb) = self.frame.inline_return_bb {
            self.b.terminate(Terminator::Jump {
                target: ret_bb,
                args: vec![ret_val],
            });
        } else {
            self.b.terminate(Terminator::Return(ret_val));
        }
    }

    pub(in crate::opt) fn c_val(&mut self, c: ConstVal) -> ValueId {
        self.b.emit_val(Op::Const(c), None)
    }

    pub(in crate::opt) fn c_i32(&mut self, n: i32) -> ValueId {
        self.c_val(ConstVal::Int32(n))
    }

    pub(super) fn c_f64(&mut self, x: f64) -> ValueId {
        self.c_val(ConstVal::Float64(x.to_bits()))
    }

    pub(in crate::opt) fn emit_instr(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        let keep_recent_typeof = matches!(
            *instr,
            Instruction::Move { .. }
                | Instruction::StoreUndefined { .. }
                | Instruction::StoreNull { .. }
                | Instruction::StoreTrue { .. }
                | Instruction::StoreFalse { .. }
                | Instruction::StoreZero { .. }
                | Instruction::StoreOne { .. }
                | Instruction::StoreInt8 { .. }
                | Instruction::StoreInt16 { .. }
                | Instruction::StoreInt32 { .. }
                | Instruction::StoreFloat { .. }
                | Instruction::StoreDouble { .. }
                | Instruction::StoreLiteral { .. }
                | Instruction::GetArgument { .. }
                | Instruction::This { .. }
                | Instruction::StrictEq { .. }
                | Instruction::StrictNotEq { .. }
                | Instruction::Eq { .. }
                | Instruction::NotEq { .. }
                | Instruction::JumpIfNotEqual { .. }
                | Instruction::Case { .. }
        );
        if !keep_recent_typeof {
            self.recent_typeof_fs = None;
        }
        if let Some((const_argc, is_len_read, elem_restart_pc)) =
            self.frame.virtual_args.as_ref().map(|va| {
                (
                    va.const_argc,
                    va.len_read_pcs.contains(&pc),
                    va.elem_read_pcs.get(&pc).copied(),
                )
            })
        {
            match *instr {
                Instruction::CreateUnmappedArgumentsObject { dst } => {
                    let undef = self.c_val(ConstVal::Undefined);
                    self.set_reg(dst, undef, TypeSet::UNDEFINED);
                    return Ok(false);
                }
                Instruction::GetLengthProperty { dst, .. }
                | Instruction::GetPropertyByName { dst, .. }
                    if is_len_read =>
                {
                    if let Some(argc) = const_argc {
                        self.emit_const_i32(dst, argc);
                    } else {
                        let argc_val = self
                            .b
                            .emit_val(Op::CallRuntime(RuntimeFn::GetActualArgc, Vec::new()), None);
                        self.set_reg(dst, argc_val, TypeSet::INT32);
                    }
                    return Ok(false);
                }
                Instruction::GetPropertyByValue { dst, key, .. }
                    if let Some(restart_pc) = elem_restart_pc =>
                {
                    let fs = self
                        .frame_state(restart_pc)
                        .ok_or(BuildFailure::Unsupported)?;
                    let key_val = self.reg_val(key);
                    let arg_val = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetActualArg, vec![key_val]),
                        None,
                    );
                    self.b.emit_void(Op::GuardNotHole(arg_val), Some(fs));
                    self.set_reg(dst, arg_val, TypeSet::ANY_JS);
                    return Ok(false);
                }
                _ => {}
            }
        }
        match *instr {
            Instruction::Move { dst, src } => {
                let s = usize::from(src);
                let fns = self.frame.reg_known_fns[s].clone();
                self.set_reg(dst, self.frame.state[s], self.frame.state_ty[s]);
                self.frame.reg_known_fns[usize::from(dst)] = fns;
            }
            Instruction::StoreUndefined { dst } => {
                let v = self.c_val(ConstVal::Undefined);
                self.set_reg(dst, v, TypeSet::UNDEFINED);
            }
            Instruction::StoreNull { dst } => {
                let v = self.c_val(ConstVal::Null);
                self.set_reg(dst, v, TypeSet::NULL);
            }
            Instruction::StoreTrue { dst } => {
                let v = self.c_val(ConstVal::Raw(RawValue::TRUE));
                self.set_reg(dst, v, TypeSet::BOOL);
            }
            Instruction::StoreFalse { dst } => {
                let v = self.c_val(ConstVal::Raw(RawValue::FALSE));
                self.set_reg(dst, v, TypeSet::BOOL);
            }
            Instruction::StoreZero { dst } => self.emit_const_i32(dst, 0),
            Instruction::StoreOne { dst } => self.emit_const_i32(dst, 1),
            Instruction::StoreInt8 { dst, value } => self.emit_const_i32(dst, i32::from(value)),
            Instruction::StoreInt16 { dst, value } => self.emit_const_i32(dst, i32::from(value)),
            Instruction::StoreInt32 { dst, value } => self.emit_const_i32(dst, value),
            Instruction::StoreFloat { dst, value } => self.emit_const_f64(dst, f64::from(value)),
            Instruction::StoreDouble { dst, value } => self.emit_const_f64(dst, value),
            Instruction::StoreLiteral { dst, index } => self.emit_store_literal(dst, index)?,
            Instruction::StoreRegexp {
                dst,
                pattern_index,
                flags_index,
            } => self.emit_store_regexp(dst, pattern_index, flags_index, next_pc)?,
            Instruction::ConcatToString { dst, ref values } => {
                if values.len() > 64 {
                    return Err(BuildFailure::Unsupported);
                }
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let vals: Vec<ValueId> = values.iter().map(|&r| self.reg_val(r)).collect();
                let res = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::ConcatSlice, vals),
                    Some(after_fs),
                );
                self.set_reg(dst, res, TypeSet::STRING);
            }
            Instruction::GetArgument { index, dst } => {
                let idx = u16::try_from(u32::from(index)).map_err(|_| BuildFailure::Unsupported)?;
                let v = self.param_val(idx).ok_or(BuildFailure::Unsupported)?;
                let ty = self
                    .frame
                    .param_tys
                    .get(usize::from(idx))
                    .copied()
                    .unwrap_or(TypeSet::ANY_JS);
                self.set_reg(dst, v, ty);
            }
            Instruction::This { dst } => self.emit_this_load(dst),
            Instruction::ValueNotNullOrUndefined { src } => {
                // 解构允许字符串、数字等原始值。仅空值在检查指令处退出，
                // 让解释器抛出原始异常，不重放此前的 getter 或默认表达式。
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                let input = self.reg_val(src);
                let check_null = self.b.create_block();
                let pass = self.b.create_block();
                let failed = self.b.create_block();
                for (constant, next) in [(ConstVal::Undefined, check_null), (ConstVal::Null, pass)]
                {
                    let sentinel = self.c_val(constant);
                    let is_nullish = self
                        .b
                        .emit_val(Op::CmpTaggedIdentity(input, sentinel), None);
                    self.b.terminate(Terminator::Branch {
                        cond: is_nullish,
                        then_target: failed,
                        then_args: Vec::new(),
                        else_target: next,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(next);
                }
                self.b.switch_to_block(failed);
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::GuardFail,
                });
                self.b.switch_to_block(pass);
            }
            Instruction::GetFunctionObject { function_object } => {
                if self.frame.inline_is_ctor {
                    self.emit_inlined_ctor_get_fn_obj(function_object)?;
                } else {
                    self.emit_get_function_object(function_object)?;
                }
            }
            Instruction::GetHomeObject { function } => {
                self.emit_get_home_object(function, pc)?;
            }
            Instruction::IsObject { value } => {
                return self.emit_is_object(value, pc);
            }
            Instruction::TypeOf { value } => {
                let ty = self.frame.state_ty[usize::from(value)];
                let folded =
                    if ty == TypeSet::INT32 || ty == TypeSet::DOUBLE || ty == TypeSet::NUMBER {
                        Some(boa_core::js_string!("number"))
                    } else if ty == TypeSet::STRING {
                        Some(boa_core::js_string!("string"))
                    } else if ty == TypeSet::BOOL {
                        Some(boa_core::js_string!("boolean"))
                    } else if ty == TypeSet::UNDEFINED {
                        Some(boa_core::js_string!("undefined"))
                    } else if ty == TypeSet::NULL {
                        Some(boa_core::js_string!("object"))
                    } else if ty == TypeSet::SYMBOL {
                        Some(boa_core::js_string!("symbol"))
                    } else if ty == TypeSet::BIGINT {
                        Some(boa_core::js_string!("bigint"))
                    } else {
                        None
                    };
                let res = if let Some(s) = folded {
                    let raw = boa_core::value::inner::pack_string_leaf(s.clone());
                    self.string_consts.push(s.clone());
                    let v = self.c_val(ConstVal::Raw(raw));
                    self.const_str_vals.insert(v, s);
                    self.set_reg(value, v, TypeSet::STRING);
                    None
                } else {
                    let pre_fs = (self.frame.snap.deopt_count == 0)
                        .then(|| self.frame_state(pc))
                        .flatten();
                    let v = self.reg_val(value);
                    if self.is_typeof_immediately_compared(value, block_tail) {
                        self.deferred_typeof = Some((usize::from(value), v, pre_fs));
                        None
                    } else {
                        let res = self
                            .b
                            .emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![v]), None);
                        self.typeof_src_vals.insert(res, v);
                        self.recent_typeof_fs = pre_fs.map(|fs| (res, fs));
                        Some(res)
                    }
                };
                if let Some(res) = res {
                    self.set_reg(value, res, TypeSet::STRING);
                }
            }
            Instruction::In { dst, lhs, rhs } => {
                self.is_pure_read_only = false;
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
                let res = self
                    .b
                    .emit_val(Op::CallRuntime(RuntimeFn::In, vec![lv, rv]), Some(after_fs));
                self.set_reg(dst, res, TypeSet::BOOL);
            }
            Instruction::InstanceOf { dst, lhs, rhs } => {
                self.is_pure_read_only = false;
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
                let res = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::InstanceOf, vec![lv, rv]),
                    Some(after_fs),
                );
                self.set_reg(dst, res, TypeSet::BOOL);
            }
            Instruction::GetPrototype { object } => {
                if self.frame.inline_is_ctor {
                    self.emit_inlined_ctor_get_super_proto(object)?;
                } else {
                    self.emit_get_prototype(object, pc)?;
                }
            }
            Instruction::SetAccumulator { src } => {
                let s = usize::from(src);
                self.frame.state[self.frame.reg_count] = self.frame.state[s];
                self.frame.state_ty[self.frame.reg_count] = self.frame.state_ty[s];
            }
            Instruction::SetRegisterFromAccumulator { dst } => {
                let (acc, ty) = (
                    self.frame.state[self.frame.reg_count],
                    self.frame.state_ty[self.frame.reg_count],
                );
                self.set_reg(dst, acc, ty);
            }
            Instruction::PushFromRegister { src } => {
                let s = usize::from(src);
                self.frame
                    .vstack
                    .push((self.frame.state[s], self.frame.state_ty[s]));
            }
            Instruction::PopIntoRegister { dst } => {
                let (v, ty) = if let Some(pair) = self.frame.vstack.pop() {
                    pair
                } else if self.has_try_vstack() {
                    let flag_slot = self.frame.reg_count + 1;
                    let val_slot = self.frame.reg_count + 2;
                    let pair = (self.frame.state[val_slot], self.frame.state_ty[val_slot]);
                    let f_val = self.c_val(ConstVal::Raw(RawValue::FALSE));
                    let undef = self.c_val(ConstVal::Undefined);
                    self.frame.state[flag_slot] = f_val;
                    self.frame.state_ty[flag_slot] = TypeSet::BOOL;
                    self.frame.state[val_slot] = undef;
                    self.frame.state_ty[val_slot] = TypeSet::UNDEFINED;
                    pair
                } else {
                    return Err(BuildFailure::Unsupported);
                };
                self.set_reg(dst, v, ty);
            }
            Instruction::SuperCall { argument_count } => {
                self.emit_inlined_super_call(usize::from(argument_count))?;
            }
            Instruction::SuperCallDerived => {
                self.emit_inlined_super_call_derived()?;
            }
            Instruction::BindThisValue { .. } => {
                if !self.frame.inline_is_ctor {
                    return Err(BuildFailure::Unsupported);
                }
            }
            Instruction::Pop => {
                if self.frame.vstack.pop().is_none() {
                    if self.has_try_vstack() {
                        let flag_slot = self.frame.reg_count + 1;
                        let val_slot = self.frame.reg_count + 2;
                        let f_val = self.c_val(ConstVal::Raw(RawValue::FALSE));
                        let undef = self.c_val(ConstVal::Undefined);
                        self.frame.state[flag_slot] = f_val;
                        self.frame.state_ty[flag_slot] = TypeSet::BOOL;
                        self.frame.state[val_slot] = undef;
                        self.frame.state_ty[val_slot] = TypeSet::UNDEFINED;
                    } else {
                        return Err(BuildFailure::Unsupported);
                    }
                }
            }
            Instruction::CheckReturn => {}
            Instruction::Return => {
                if !self.frame.vstack.is_empty() {
                    return Err(BuildFailure::Unsupported);
                }
                self.terminate_return();
                return Ok(true);
            }
            Instruction::Throw { .. } | Instruction::ThrowNewTypeError { .. } => {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::GuardFail,
                });
                return Ok(true);
            }
            Instruction::Jump { address } | Instruction::JumpLoop { address } => {
                self.flush_try_vstack()?;
                let target = *self
                    .frame
                    .pc_to_block
                    .get(&u32::from(address))
                    .ok_or(BuildFailure::Unsupported)?;
                self.b.terminate(Terminator::Jump {
                    target,
                    args: self.frame.state.clone(),
                });
                return Ok(true);
            }
            Instruction::JumpTable {
                index,
                ref addresses,
            } => {
                self.flush_try_vstack()?;
                let idx_usize = index as usize;
                if idx_usize >= self.frame.reg_count {
                    return Err(BuildFailure::Unsupported);
                }
                let idx_val = self.frame.state[idx_usize];
                for (i, &addr) in addresses.iter().enumerate() {
                    let target = *self
                        .frame
                        .pc_to_block
                        .get(&u32::from(addr))
                        .ok_or(BuildFailure::Unsupported)?;
                    let i_i32 = i32::try_from(i).map_err(|_| BuildFailure::Unsupported)?;
                    let k_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(i_i32)));
                    let matched = self.b.emit_val(Op::CmpTaggedIdentity(idx_val, k_raw), None);
                    let next_bb = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: matched,
                        then_target: target,
                        then_args: self.frame.state.clone(),
                        else_target: next_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(next_bb);
                }
                if let Some(&fallthrough) = self.frame.pc_to_block.get(&next_pc) {
                    self.b.terminate(Terminator::Jump {
                        target: fallthrough,
                        args: self.frame.state.clone(),
                    });
                } else {
                    self.terminate_return();
                }
                return Ok(true);
            }
            _ => return self.emit_mem_or_compute(instr, pc, next_pc, block_tail),
        }
        Ok(false)
    }

    fn emit_mem_or_compute(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        match *instr {
            Instruction::GetName { dst, binding_index } => {
                self.emit_get_name(dst, binding_index, pc)?;
                Ok(false)
            }
            Instruction::GetLocator { binding_index } => {
                let meta = self
                    .frame
                    .snap
                    .bindings
                    .get(usize::from(binding_index))
                    .copied()
                    .unwrap_or(crate::opt::snapshot::BindingMeta::Other);
                if matches!(
                    meta,
                    crate::opt::snapshot::BindingMeta::GlobalDeclarative(_)
                        | crate::opt::snapshot::BindingMeta::StackDeclarative {
                            can_store: true,
                            ..
                        }
                ) {
                    self.frame.binding_stack.push(binding_index);
                    Ok(false)
                } else if !self.frame.cur_block_is_header
                    && self.frame.vstack.is_empty()
                    && self.frame.binding_stack.is_empty()
                    && self.frame.pending_poly_method.is_none()
                    && !self.in_inline_ctor()
                {
                    let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                    self.b.terminate(Terminator::Deopt {
                        fs,
                        reason: DeoptReason::Unreached,
                    });
                    Ok(true)
                } else {
                    Err(BuildFailure::Unsupported)
                }
            }
            Instruction::GetNameAndLocator { dst, binding_index } => {
                let meta = self
                    .frame
                    .snap
                    .bindings
                    .get(usize::from(binding_index))
                    .copied()
                    .unwrap_or(crate::opt::snapshot::BindingMeta::Other);
                if matches!(
                    meta,
                    crate::opt::snapshot::BindingMeta::GlobalDeclarative(_)
                        | crate::opt::snapshot::BindingMeta::StackDeclarative {
                            can_store: true,
                            ..
                        }
                ) {
                    self.emit_get_name(dst, binding_index, pc)?;
                    self.frame.binding_stack.push(binding_index);
                    Ok(false)
                } else if !self.frame.cur_block_is_header
                    && self.frame.vstack.is_empty()
                    && self.frame.binding_stack.is_empty()
                    && self.frame.pending_poly_method.is_none()
                    && !self.in_inline_ctor()
                {
                    let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                    self.b.terminate(Terminator::Deopt {
                        fs,
                        reason: DeoptReason::Unreached,
                    });
                    Ok(true)
                } else {
                    Err(BuildFailure::Unsupported)
                }
            }
            Instruction::SetName { src, binding_index } => {
                self.emit_set_name(src, binding_index, pc)?;
                Ok(false)
            }
            Instruction::SetNameByLocator { src } => {
                let &binding_index = self
                    .frame
                    .binding_stack
                    .last()
                    .ok_or(BuildFailure::Unsupported)?;
                // Peek before emitting so any `FrameState` captured at `pc` preserves `binding_index`
                // on `CallFrame::binding_stack` for T0/T1 re-execution of `SetNameByLocator`.
                self.emit_set_name(src, binding_index, pc)?;
                let _ = self.frame.binding_stack.pop();
                Ok(false)
            }
            Instruction::GetNameGlobal {
                dst,
                binding_index,
                ic_index,
                slot,
            } => self.emit_get_name_global(dst, binding_index, ic_index, slot, pc),
            Instruction::GetPropertyByName {
                dst,
                value,
                ic_index,
                slot,
                ..
            }
            | Instruction::GetLengthProperty {
                dst,
                value,
                ic_index,
                slot,
                ..
            } => self.emit_get_named(dst, value, ic_index, slot, pc, next_pc, block_tail),
            Instruction::GetPropertyByNameWithThis {
                dst,
                value,
                ic_index,
                ..
            } => self.emit_get_named_with_this(dst, value, ic_index, pc),
            Instruction::SetPropertyByName {
                value,
                object,
                ic_index,
                slot,
            } => self.emit_set_named(value, object, ic_index, slot, pc, next_pc),
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            }
            | Instruction::GetPropertyByValuePush {
                dst,
                key,
                receiver,
                object,
                slot,
            } => self.emit_get_keyed(dst, key, receiver, object, slot, pc, next_pc),
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => self.emit_set_keyed(value, key, receiver, object, slot, pc, next_pc),
            Instruction::StoreEmptyObject { dst } => {
                self.emit_store_empty_object(dst, pc)?;
                Ok(false)
            }
            Instruction::StoreObjectLiteral { dst, index } => {
                self.emit_store_object_literal(dst, index, pc)
            }
            Instruction::InitInObjectSlot {
                object,
                value,
                index,
            } => {
                self.emit_init_in_object_slot(object, value, index, pc, next_pc)?;
                Ok(false)
            }
            Instruction::StoreNewArray { dst } => {
                self.emit_store_new_array(dst, pc, block_tail)?;
                Ok(false)
            }
            Instruction::StoreArrayLiteral { dst, index } => {
                self.emit_store_array_literal(dst, index, pc)
            }
            Instruction::PushValueToArray { value, array } => {
                self.emit_push_value_to_array(value, array, pc, next_pc)?;
                Ok(false)
            }
            Instruction::CallReg {
                dst,
                this,
                func,
                args_start,
                argument_count,
                slot,
            } => self.emit_call_reg(
                dst,
                this,
                func,
                args_start,
                argument_count,
                slot,
                pc,
                next_pc,
                block_tail,
            ),
            Instruction::ConstructReg {
                dst,
                func,
                args_start,
                argument_count,
                slot,
            } => self.emit_construct_reg(dst, func, args_start, argument_count, slot, pc, next_pc),
            Instruction::GetIterator { src } => {
                self.emit_for_of_get_iterator(src, pc)?;
                Ok(false)
            }
            Instruction::CreateForInIterator { src } => {
                self.emit_for_in_create(src, pc)?;
                Ok(false)
            }
            Instruction::IteratorNext => self.emit_for_of_step(pc),
            Instruction::IteratorValue { .. } if self.for_of.by_iter_val.contains_key(&pc) => {
                Ok(false)
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => self
                .emit_jump_not_eq(address, lhs, rhs, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
            Instruction::Case {
                address,
                value,
                condition,
            } => self
                .emit_case(address, value, condition, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
            _ => self
                .emit_arith_or_bit(instr, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
        }
    }

    fn emit_jump_not_eq(
        &mut self,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let fs = self.frame_state(pc)?;
        let (l_ty, r_ty) = (
            self.frame.state_ty[usize::from(lhs)],
            self.frame.state_ty[usize::from(rhs)],
        );
        let jump_bb = *self.frame.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.frame.pc_to_block.get(&next_pc)?;
        // `null != <object>` is always true per Abstract Equality Comparison (used by `super`).
        if (l_ty == TypeSet::NULL && r_ty == TypeSet::OBJECT)
            || (r_ty == TypeSet::NULL && l_ty == TypeSet::OBJECT)
        {
            self.b.terminate(Terminator::Jump {
                target: jump_bb,
                args: self.frame.state.clone(),
            });
            return Some(true);
        }
        let cond = if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            fused
        } else if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            let (a, b) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_val(Op::CmpTaggedIdentity(a, b), None)
        } else if l_ty == TypeSet::DOUBLE || r_ty == TypeSet::DOUBLE {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            self.b.emit_val(Op::CmpF64(FloatCmp::Eq, a, b), None)
        } else {
            let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
            self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None)
        };
        self.branch_state(cond, fall_bb, jump_bb);
        Some(true)
    }

    fn emit_arith_or_bit(&mut self, instr: &Instruction, pc: u32, next_pc: u32) -> Option<bool> {
        if let Some((op, ops)) = as_num_bin(instr) {
            return self.emit_num_bin(op, ops, pc, next_pc);
        }
        if let Some((op, ops)) = as_bit_op(instr) {
            self.emit_bit(op, ops, pc)?;
            return Some(false);
        }
        match *instr {
            Instruction::Inc { dst, src } => self.emit_inc_dec(true, dst, src, pc)?,
            Instruction::Dec { dst, src } => self.emit_inc_dec(false, dst, src, pc)?,
            Instruction::Neg { value } => self.emit_neg(value, pc)?,
            Instruction::BitNot { value } => self.emit_bit_not(value, pc)?,
            Instruction::LogicalNot { value } => self.emit_logical_not(value, pc)?,
            _ => return self.emit_cmp_or_branch(instr, pc, next_pc),
        }
        Some(false)
    }

    fn emit_cmp_or_branch(&mut self, instr: &Instruction, pc: u32, next_pc: u32) -> Option<bool> {
        if let Some((op, (dst, lhs, rhs, slot))) = as_cmp_op(instr) {
            self.emit_cmp_store(op, dst, lhs, rhs, slot, pc)?;
            return Some(false);
        }
        if let Some((op, address, lhs, rhs, slot)) = as_fused_jump(instr) {
            return self.emit_fused_jump(op, address, lhs, rhs, slot, (pc, next_pc));
        }
        match *instr {
            Instruction::JumpIfTrue { address, value }
            | Instruction::LogicalOr { address, value } => {
                self.emit_jump_truthy(true, address, value, pc, next_pc)
            }
            Instruction::JumpIfFalse { address, value }
            | Instruction::LogicalAnd { address, value } => {
                self.emit_jump_truthy(false, address, value, pc, next_pc)
            }
            Instruction::JumpIfNotUndefined { address, value } => {
                self.emit_jump_nullish(NullishJump::NotUndef, address, value, next_pc)
            }
            Instruction::JumpIfNullOrUndefined { address, value } => {
                self.emit_jump_nullish(NullishJump::Nullish, address, value, next_pc)
            }
            Instruction::Coalesce { address, value } => {
                self.emit_jump_nullish(NullishJump::NotNullish, address, value, next_pc)
            }
            _ => None,
        }
    }
}
